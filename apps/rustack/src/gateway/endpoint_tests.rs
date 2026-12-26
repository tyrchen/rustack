#[cfg(feature = "lambda")]
use std::sync::Arc;
use std::time::Duration;

use http::Method;
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
#[cfg(feature = "lambda")]
use rustack_lambda_core::docker::{GatewayInstanceId, GatewayReply};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

use super::GatewayService;
#[cfg(feature = "lambda")]
use crate::runtime::RuntimeWorkers;

async fn exchange(gateway: GatewayService, method: &str, path: &str) -> String {
    timeout(Duration::from_secs(10), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = async {
            let (stream, _) = listener.accept().await.unwrap();
            http1::Builder::new()
                .serve_connection(TokioIo::new(stream), gateway)
                .await
                .unwrap();
        };
        let client = async {
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream
                .write_all(
                    format!(
                        "{method} {path} HTTP/1.1\r\nHost: fixture\r\nConnection: \
                         close\r\nContent-Length: 0\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut bytes = Vec::new();
            stream.take(65_537).read_to_end(&mut bytes).await.unwrap();
            assert!(bytes.len() <= 65_536);
            String::from_utf8(bytes).unwrap()
        };
        let ((), wire) = tokio::join!(server, client);
        wire
    })
    .await
    .unwrap()
}
#[tokio::test]
async fn test_should_return_disabled_probe_404_without_claiming_an_identity() {
    let wire = exchange(
        GatewayService::new(Vec::new()),
        "GET",
        "/_rustack/runtime-probe",
    )
    .await;
    assert!(wire.starts_with("HTTP/1.1 404"));
    assert!(wire.contains("cache-control: no-store"));
    assert!(!wire.contains("instanceId"));
}
#[cfg(feature = "lambda")]
#[tokio::test]
async fn test_should_preserve_probe_identity_across_workers_clone_closed_and_saturated_admission() {
    let id = GatewayInstanceId::generate().unwrap();
    let gateway = GatewayService::new(Vec::new())
        .with_runtime_identity(id)
        .with_workers(Arc::new(RuntimeWorkers::default()))
        .health_only();
    let _permits = gateway
        .admission
        .clone()
        .acquire_many_owned(u32::try_from(gateway.budgets.requests).unwrap())
        .await
        .unwrap();
    gateway.state().drain();
    let wire = exchange(gateway.clone(), "GET", "/_rustack/runtime-probe").await;
    assert!(wire.starts_with("HTTP/1.1 200"));
    assert!(wire.contains("cache-control: no-store"));
    let (_, body) = wire.split_once("\r\n\r\n").unwrap();
    let reply: GatewayReply = serde_json::from_str(body).unwrap();
    assert_eq!(reply.instance_id(), id);
    assert!(
        exchange(gateway, "GET", "/bucket")
            .await
            .starts_with("HTTP/1.1 503")
    );
}
#[cfg(feature = "lambda")]
#[tokio::test]
async fn test_should_bound_head_reply_framing_and_reject_probe_business_methods() {
    let gateway = GatewayService::new(Vec::new())
        .with_runtime_identity(GatewayInstanceId::generate().unwrap());
    let wire = exchange(gateway.clone(), "HEAD", "/_rustack/runtime-probe").await;
    assert!(wire.starts_with("HTTP/1.1 200"));
    assert_eq!(wire.split_once("\r\n\r\n").unwrap().1, "");
    assert!(wire.contains("content-length:"));
    let wire = exchange(gateway, "POST", "/_rustack/runtime-probe").await;
    assert!(wire.starts_with("HTTP/1.1 405"));
    assert!(wire.contains("allow: GET, HEAD"));
}
#[test]
fn test_should_keep_probe_method_outside_normal_health_aliases() {
    assert!(!super::is_health_check(
        &Method::POST,
        "/_rustack/runtime-probe"
    ));
}

#[cfg(all(feature = "dynamodb", feature = "s3"))]
#[tokio::test]
async fn test_should_serve_admin_stats_and_reset_endpoints() {
    use rustack_dynamodb_core::{
        config::DynamoDBConfig, handler::RustackDynamoDBHandler, provider::RustackDynamoDB,
    };
    use rustack_dynamodb_http::dispatch::DynamoDBHandler;
    use rustack_s3_core::{RustackS3, S3Config};
    use rustack_s3_model::input::CreateBucketInput;

    let ddb = Arc::new(RustackDynamoDB::new(DynamoDBConfig::default()));
    let ddb_handler = RustackDynamoDBHandler::new(Arc::clone(&ddb));
    let create_body = bytes::Bytes::from_static(
        br#"{
            "TableName": "AdminStatsTable",
            "AttributeDefinitions": [{"AttributeName": "pk", "AttributeType": "S"}],
            "KeySchema": [{"AttributeName": "pk", "KeyType": "HASH"}],
            "BillingMode": "PAY_PER_REQUEST"
        }"#,
    );
    let create_resp = ddb_handler
        .handle_operation(
            rustack_dynamodb_http::router::resolve_operation(&{
                let mut h = http::HeaderMap::new();
                h.insert(
                    "x-amz-target",
                    http::HeaderValue::from_static("DynamoDB_20120810.CreateTable"),
                );
                h
            })
            .unwrap(),
            create_body,
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), http::StatusCode::OK);

    let put_body = bytes::Bytes::from_static(
        br#"{
            "TableName": "AdminStatsTable",
            "Item": {"pk": {"S": "row1"}}
        }"#,
    );
    let put_resp = ddb_handler
        .handle_operation(
            rustack_dynamodb_http::router::resolve_operation(&{
                let mut h = http::HeaderMap::new();
                h.insert(
                    "x-amz-target",
                    http::HeaderValue::from_static("DynamoDB_20120810.PutItem"),
                );
                h
            })
            .unwrap(),
            put_body,
        )
        .await
        .unwrap();
    assert_eq!(put_resp.status(), http::StatusCode::OK);

    let s3 = Arc::new(RustackS3::new(S3Config::default()));
    s3.handle_create_bucket(CreateBucketInput {
        bucket: "admin-bucket".to_owned(),
        ..Default::default()
    })
    .await
    .unwrap();

    let mut workers = RuntimeWorkers {
        enabled_services: vec![
            rustack_core::ServiceId::DynamoDb,
            rustack_core::ServiceId::S3,
        ],
        dynamodb: Some(Arc::clone(&ddb)),
        s3: Some(Arc::clone(&s3)),
        ..RuntimeWorkers::default()
    };
    workers.register_resettable(
        rustack_core::ServiceId::DynamoDb,
        Arc::clone(&ddb),
        RustackDynamoDB::reset,
    );
    workers.register_resettable(
        rustack_core::ServiceId::S3,
        Arc::clone(&s3),
        RustackS3::reset,
    );
    let workers = Arc::new(workers);
    let gateway = GatewayService::new(Vec::new()).with_workers(workers);

    let stats_wire = exchange(gateway.clone(), "GET", "/_rustack/admin/stats").await;
    assert!(stats_wire.starts_with("HTTP/1.1 200"));
    let (_, stats_body) = stats_wire.split_once("\r\n\r\n").unwrap();
    let stats_json: serde_json::Value = serde_json::from_str(stats_body).unwrap();
    assert_eq!(stats_json["dynamodb"]["tableCount"], 1);
    assert_eq!(stats_json["dynamodb"]["totalItems"], 1);
    assert_eq!(stats_json["s3"]["bucketCount"], 1);

    // Wrong HTTP method on admin reset -> 405.
    let bad_method = exchange(gateway.clone(), "GET", "/_rustack/admin/reset").await;
    assert!(bad_method.starts_with("HTTP/1.1 405"));

    // POST reset clears DynamoDB & S3 state.
    let reset_wire = exchange(gateway.clone(), "POST", "/_rustack/admin/reset").await;
    assert!(reset_wire.starts_with("HTTP/1.1 200"));

    let after_wire = exchange(gateway, "GET", "/_rustack/admin/stats").await;
    let (_, after_body) = after_wire.split_once("\r\n\r\n").unwrap();
    let after_json: serde_json::Value = serde_json::from_str(after_body).unwrap();
    assert_eq!(after_json["dynamodb"]["tableCount"], 0);
    assert_eq!(after_json["s3"]["bucketCount"], 0);
}

#[cfg(all(feature = "dynamodb", feature = "s3"))]
async fn exchange_raw(gateway: GatewayService, raw_request: &str) -> Vec<u8> {
    timeout(Duration::from_secs(10), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = async {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), gateway)
                .await;
        };
        let client = async {
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream.write_all(raw_request.as_bytes()).await.unwrap();
            let mut bytes = Vec::new();
            let _ = stream.take(16_384).read_to_end(&mut bytes).await;
            bytes
        };
        let ((), wire) = tokio::join!(server, client);
        wire
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn test_should_return_404_for_faults_api_when_disabled() {
    let wire = exchange(GatewayService::new(Vec::new()), "GET", "/_rustack/faults").await;
    assert!(wire.starts_with("HTTP/1.1 404"));
}

#[cfg(all(feature = "dynamodb", feature = "s3"))]
async fn post_fault_rule(gateway: GatewayService, body: &str) -> String {
    let req = format!(
        "POST /_rustack/faults HTTP/1.1\r\nHost: fixture\r\nConnection: close\r\nContent-Type: \
         application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    String::from_utf8(exchange_raw(gateway, &req).await).unwrap()
}

#[cfg(all(feature = "dynamodb", feature = "s3"))]
async fn build_chaos_gateway() -> GatewayService {
    use rustack_core::faults::FaultRegistry;
    use rustack_dynamodb_core::{
        config::DynamoDBConfig, handler::RustackDynamoDBHandler, provider::RustackDynamoDB,
    };
    use rustack_dynamodb_http::service::{DynamoDBHttpConfig, DynamoDBHttpService};
    use rustack_s3_core::{RustackS3, S3Config};
    use rustack_s3_http::service::{S3HttpConfig, S3HttpService};
    use rustack_s3_model::{
        input::{CreateBucketInput, PutObjectInput},
        request::StreamingBlob,
    };

    let faults = Arc::new(FaultRegistry::new(true));

    let mut ddb = RustackDynamoDB::new(DynamoDBConfig::default());
    ddb.set_faults(Arc::clone(&faults));
    let ddb_arc = Arc::new(ddb);
    let ddb_http = DynamoDBHttpService::new(
        Arc::new(RustackDynamoDBHandler::new(Arc::clone(&ddb_arc))),
        DynamoDBHttpConfig::default(),
    );

    let s3 = RustackS3::new(S3Config::default());
    s3.handle_create_bucket(CreateBucketInput {
        bucket: "chaos-bucket".to_owned(),
        ..Default::default()
    })
    .await
    .unwrap();
    s3.handle_put_object(PutObjectInput {
        bucket: "chaos-bucket".to_owned(),
        key: "payload.bin".to_owned(),
        body: Some(StreamingBlob::new(bytes::Bytes::from_static(
            b"0123456789abcdef0123456789abcdef",
        ))),
        ..Default::default()
    })
    .await
    .unwrap();
    let s3_arc = Arc::new(s3.clone());
    let s3_http = S3HttpService::new(crate::handler::RustackHandler(s3), S3HttpConfig::default());

    let workers = Arc::new(crate::runtime::RuntimeWorkers {
        dynamodb: Some(ddb_arc),
        s3: Some(s3_arc),
        ..crate::runtime::RuntimeWorkers::default()
    });

    GatewayService::new(vec![
        Box::new(crate::service::DynamoDBServiceRouter::new(ddb_http)),
        Box::new(crate::service::S3ServiceRouter::new(s3_http)),
    ])
    .with_faults(faults)
    .with_workers(workers)
}

#[cfg(all(feature = "dynamodb", feature = "s3"))]
#[tokio::test]
async fn test_should_inject_dynamodb_and_s3_faults_via_control_plane() {
    let gateway = build_chaos_gateway().await;

    // 1. Install a DynamoDB TransactionConflict fault rule via POST /_rustack/faults.
    let post_resp = post_fault_rule(
        gateway.clone(),
        r#"{"service":"dynamodb","operation":"TransactWriteItems","count":1,"action":{"type":"error","code":"TransactionCanceledException","message":"conflict","cancellationReason":"TransactionConflict"}}"#,
    )
    .await;
    assert!(post_resp.starts_with("HTTP/1.1 201"));
    let (_, post_body) = post_resp.split_once("\r\n\r\n").unwrap();
    let rule_id = serde_json::from_str::<serde_json::Value>(post_body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let ddb_req = "POST / HTTP/1.1\r\nHost: fixture\r\nConnection: close\r\nx-amz-target: \
                   DynamoDB_20120810.TransactWriteItems\r\nContent-Type: \
                   application/x-amz-json-1.0\r\nContent-Length: 2\r\n\r\n{}";
    let ddb_resp = String::from_utf8(exchange_raw(gateway.clone(), ddb_req).await).unwrap();
    assert!(ddb_resp.starts_with("HTTP/1.1 400"));
    assert!(ddb_resp.contains("TransactionCanceledException"));
    assert!(ddb_resp.contains("TransactionConflict"));

    let list_wire = exchange(gateway.clone(), "GET", "/_rustack/faults").await;
    assert!(list_wire.starts_with("HTTP/1.1 200"));
    assert!(list_wire.contains(&rule_id));
    assert!(list_wire.contains("\"hits\":1"));
    assert!(
        exchange(
            gateway.clone(),
            "DELETE",
            &format!("/_rustack/faults/{rule_id}"),
        )
        .await
        .starts_with("HTTP/1.1 200")
    );

    // 2. Inject S3 503 SlowDown XML error.
    assert!(
        post_fault_rule(
            gateway.clone(),
            r#"{"service":"s3","operation":"GetObject","resource":"chaos-bucket","count":1,"action":{"type":"error","code":"SlowDown","message":"please slow down"}}"#,
        )
        .await
        .starts_with("HTTP/1.1 201")
    );
    let s3_get = exchange(gateway.clone(), "GET", "/chaos-bucket/payload.bin").await;
    assert!(s3_get.starts_with("HTTP/1.1 503"));
    assert!(s3_get.contains("<Code>SlowDown</Code>"));

    // 3. Inject TruncateBody on S3 GetObject (32-byte object truncated to 8 bytes).
    assert!(
        post_fault_rule(
            gateway.clone(),
            r#"{"service":"s3","operation":"GetObject","keyPrefix":"payload","count":1,"action":{"type":"truncateBody","afterBytes":8}}"#,
        )
        .await
        .starts_with("HTTP/1.1 201")
    );
    let trunc_wire = exchange_raw(
        gateway.clone(),
        "GET /chaos-bucket/payload.bin HTTP/1.1\r\nHost: fixture\r\nConnection: close\r\n\r\n",
    )
    .await;
    let trunc_str = String::from_utf8_lossy(&trunc_wire);
    assert!(trunc_str.starts_with("HTTP/1.1 200"));
    assert!(
        trunc_str
            .to_ascii_lowercase()
            .contains("content-length: 32")
    );
    assert_eq!(trunc_str.split_once("\r\n\r\n").unwrap().1, "01234567");

    // 4. DELETE /_rustack/faults clears all remaining rules.
    assert!(
        exchange(gateway, "DELETE", "/_rustack/faults")
            .await
            .starts_with("HTTP/1.1 200")
    );
}

#[cfg(all(feature = "dynamodb", feature = "s3"))]
#[tokio::test]
async fn test_should_serve_metrics_recorder_clock_physics_finops_iam_hot_snapshots_and_ui() {
    let gateway = build_chaos_gateway().await;

    // 1. UI Inspector renders HTML.
    let ui = exchange(gateway.clone(), "GET", "/_rustack/ui").await;
    assert!(ui.starts_with("HTTP/1.1 200"));
    assert!(ui.contains("Rustack") && ui.contains("Digital Twin"));

    // 2. Enable Request Recorder, run an S3 GET, and verify Metrics + Recorder + FinOps.
    let rec_on = "POST /_rustack/recorder HTTP/1.1\r\nHost: fixture\r\nConnection: \
                  close\r\nContent-Type: application/json\r\nContent-Length: \
                  16\r\n\r\n{\"enabled\":true}";
    let rec_on_resp = String::from_utf8(exchange_raw(gateway.clone(), rec_on).await).unwrap();
    assert!(rec_on_resp.starts_with("HTTP/1.1 200"));

    let s3_get = exchange(gateway.clone(), "GET", "/chaos-bucket/payload.bin").await;
    assert!(s3_get.starts_with("HTTP/1.1 200"));

    let metrics = exchange(gateway.clone(), "GET", "/_rustack/metrics").await;
    assert!(metrics.starts_with("HTTP/1.1 200"));
    assert!(metrics.contains("rustack_requests_total"));
    assert!(metrics.contains("GetObject"));

    let rec_list = exchange(gateway.clone(), "GET", "/_rustack/recorder?limit=10").await;
    assert!(rec_list.starts_with("HTTP/1.1 200"));
    assert!(rec_list.contains("GetObject"));

    let finops = exchange(gateway.clone(), "GET", "/_rustack/finops/report").await;
    assert!(finops.starts_with("HTTP/1.1 200"));
    assert!(finops.contains("projectedMonthlyUsd"));

    // 3. Virtual clock advance + reset.
    let adv_body = r#"{"seconds":3600,"reapTtl":true}"#;
    let adv_req = format!(
        "POST /_rustack/clock/advance HTTP/1.1\r\nHost: fixture\r\nConnection: \
         close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{adv_body}",
        adv_body.len()
    );
    let adv_resp = String::from_utf8(exchange_raw(gateway.clone(), &adv_req).await).unwrap();
    assert!(adv_resp.starts_with("HTTP/1.1 200"));
    assert!(adv_resp.contains("reapedTtlItems"));
    let _ = exchange(gateway.clone(), "POST", "/_rustack/clock/reset").await;

    // 4. IAM Enforce mode denies unauthorized S3 GET with 403 AccessDenied & logs audit.
    let iam_body = r#"{"mode":"enforce"}"#;
    let iam_req = format!(
        "PUT /_rustack/iam/mode HTTP/1.1\r\nHost: fixture\r\nConnection: close\r\nContent-Type: \
         application/json\r\nContent-Length: {}\r\n\r\n{iam_body}",
        iam_body.len()
    );
    assert!(
        String::from_utf8(exchange_raw(gateway.clone(), &iam_req).await)
            .unwrap()
            .starts_with("HTTP/1.1 200")
    );
    let denied = exchange(gateway.clone(), "GET", "/chaos-bucket/payload.bin").await;
    assert!(denied.starts_with("HTTP/1.1 403"));
    assert!(denied.contains("<Code>AccessDenied</Code>"));

    let audit = exchange(gateway.clone(), "GET", "/_rustack/iam/audit").await;
    assert!(audit.starts_with("HTTP/1.1 200"));
    assert!(audit.contains("leastPrivilegePolicy"));

    // Reset IAM back to Off and verify Physics throttling + CorruptBody + Hot Snapshot.
    let iam_off = r#"{"mode":"off"}"#;
    let iam_off_req = format!(
        "PUT /_rustack/iam/mode HTTP/1.1\r\nHost: fixture\r\nConnection: close\r\nContent-Type: \
         application/json\r\nContent-Length: {}\r\n\r\n{iam_off}",
        iam_off.len()
    );
    let _ = exchange_raw(gateway.clone(), &iam_off_req).await;

    // CorruptBody flips byte 0 of payload.bin ('0' -> 0x30 ^ 0xFF = 0xCF).
    assert!(
        post_fault_rule(
            gateway.clone(),
            r#"{"service":"s3","operation":"GetObject","count":1,"action":{"type":"corruptBody","offset":0}}"#,
        )
        .await
        .starts_with("HTTP/1.1 201")
    );
    let corrupted = exchange_raw(
        gateway.clone(),
        "GET /chaos-bucket/payload.bin HTTP/1.1\r\nHost: fixture\r\nConnection: close\r\n\r\n",
    )
    .await;
    let split = corrupted.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let payload = &corrupted[split + 4..];
    assert_eq!(payload[0], b'0' ^ 0xFF);
    assert_eq!(&payload[1..4], b"123");

    // Hot snapshot take + list + restore + delete.
    let take = exchange(gateway.clone(), "POST", "/_rustack/snapshots/hot/base/take").await;
    assert!(take.starts_with("HTTP/1.1 201"));
    let list = exchange(gateway.clone(), "GET", "/_rustack/snapshots/hot").await;
    assert!(list.contains("\"base\""));
    let restore = exchange(
        gateway.clone(),
        "POST",
        "/_rustack/snapshots/hot/base/restore",
    )
    .await;
    assert!(restore.starts_with("HTTP/1.1 200"));
    let del = exchange(gateway, "DELETE", "/_rustack/snapshots/hot/base").await;
    assert!(del.starts_with("HTTP/1.1 200"));
}

#[cfg(all(feature = "dynamodb", feature = "s3"))]
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn test_should_serve_v2_health_guard_traces_namespaces_repro_finops_diff_and_well_architected()
 {
    let gateway = build_chaos_gateway().await;

    // 1. Trace propagation (traceparent + x-amzn-trace-id) + true S3 namespace isolation.
    let create_ns_bucket = concat!(
        "PUT /chaos-bucket HTTP/1.1\r\n",
        "Host: fixture\r\n",
        "Connection: close\r\n",
        "x-rustack-namespace: ci-job-7\r\n\r\n",
    );
    let _ = exchange_raw(gateway.clone(), create_ns_bucket).await;
    let put_ns_obj = concat!(
        "PUT /chaos-bucket/payload.bin HTTP/1.1\r\n",
        "Host: fixture\r\n",
        "Connection: close\r\n",
        "Content-Length: 4\r\n",
        "x-rustack-namespace: ci-job-7\r\n\r\n",
        "ns77",
    );
    let _ = exchange_raw(gateway.clone(), put_ns_obj).await;
    let traced_req = concat!(
        "GET /chaos-bucket/payload.bin HTTP/1.1\r\n",
        "Host: fixture\r\n",
        "Connection: close\r\n",
        "traceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01\r\n",
        "x-rustack-namespace: ci-job-7\r\n\r\n",
    );
    let resp = String::from_utf8(exchange_raw(gateway.clone(), traced_req).await).unwrap();
    assert!(resp.starts_with("HTTP/1.1 200"));
    assert!(resp.ends_with("ns77"));
    assert!(resp.contains("traceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-"));
    assert!(resp.contains("x-amzn-trace-id: Root=1-4bf92f35-"));

    // 2. Distributed traces JSON + OTLP export.
    let traces = exchange(gateway.clone(), "GET", "/_rustack/traces").await;
    assert!(traces.starts_with("HTTP/1.1 200"));
    assert!(traces.contains("4bf92f3577b34da6a3ce929d0e0e4736"));
    let otlp = exchange(gateway.clone(), "GET", "/_rustack/traces?format=otlp").await;
    assert!(otlp.starts_with("HTTP/1.1 200"));
    assert!(otlp.contains("\"resourceSpans\""));

    // 3. Multi-tenant namespaces listing + deletion (cleans up isolated bucket!).
    let ns_list = exchange(gateway.clone(), "GET", "/_rustack/namespaces").await;
    assert!(ns_list.starts_with("HTTP/1.1 200"));
    assert!(ns_list.contains("\"ci-job-7\""));
    let ns_del = exchange(gateway.clone(), "DELETE", "/_rustack/namespaces/ci-job-7").await;
    assert!(ns_del.starts_with("HTTP/1.1 200"));
    assert!(ns_del.contains("\"deletedBuckets\":1"));

    // 4. Benchmark Validity Guard + Prometheus new gauges.
    let guard = exchange(gateway.clone(), "GET", "/_rustack/health/guard").await;
    assert!(guard.starts_with("HTTP/1.1 200"));
    assert!(guard.contains("\"benchmarkDistorted\":false"));
    assert!(guard.contains("\"memoryGovernor\""));
    let prom = exchange(gateway.clone(), "GET", "/_rustack/metrics").await;
    assert!(prom.contains("rustack_benchmark_distorted"));
    assert!(prom.contains("rustack_memory_used_bytes"));
    assert!(prom.contains("rustack_stale_reads_total"));

    // 5. FinOps baseline + diff gate + What-If optimizer.
    let base_body = r#"{"label":"main-baseline"}"#;
    let base_req = format!(
        "POST /_rustack/finops/baseline HTTP/1.1\r\nHost: fixture\r\nConnection: \
         close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{base_body}",
        base_body.len()
    );
    let base_resp = String::from_utf8(exchange_raw(gateway.clone(), &base_req).await).unwrap();
    assert!(base_resp.starts_with("HTTP/1.1 201"));
    let diff = exchange(gateway.clone(), "GET", "/_rustack/finops/diff").await;
    assert!(diff.starts_with("HTTP/1.1 200"));
    assert!(diff.contains("\"main-baseline\""));
    let what_if = exchange(gateway.clone(), "GET", "/_rustack/finops/what-if").await;
    assert!(what_if.starts_with("HTTP/1.1 200"));
    assert!(what_if.contains("ddb_provisioned_autoscaling_70pct"));

    // 6. Deterministic .rustack-repro export + load.
    let repro = exchange(gateway.clone(), "GET", "/_rustack/repro/export").await;
    assert!(repro.starts_with("HTTP/1.1 200"));
    assert!(repro.contains("\"rustack-repro-v1\""));
    let load_body = r#"{"seed":7777,"iamMode":"audit","faultRules":[]}"#;
    let load_req = format!(
        "POST /_rustack/repro/load HTTP/1.1\r\nHost: fixture\r\nConnection: \
         close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{load_body}",
        load_body.len()
    );
    let load_resp = String::from_utf8(exchange_raw(gateway.clone(), &load_req).await).unwrap();
    assert!(load_resp.starts_with("HTTP/1.1 200"));
    assert!(load_resp.contains("\"seed\":7777"));

    // 7. Data Browser APIs + Hot Snapshot State Diff Engine.
    let browse_s3 = exchange(gateway.clone(), "GET", "/_rustack/browse/s3").await;
    assert!(browse_s3.starts_with("HTTP/1.1 200"));
    assert!(browse_s3.contains("\"chaos-bucket\""));
    let browse_bucket = exchange(gateway.clone(), "GET", "/_rustack/browse/s3/chaos-bucket").await;
    assert!(browse_bucket.starts_with("HTTP/1.1 200"));
    assert!(browse_bucket.contains("\"payload.bin\""));
    let browse_ddb = exchange(gateway.clone(), "GET", "/_rustack/browse/dynamodb").await;
    assert!(browse_ddb.starts_with("HTTP/1.1 200"));

    assert!(
        exchange(
            gateway.clone(),
            "POST",
            "/_rustack/snapshots/hot/snap_a/take"
        )
        .await
        .starts_with("HTTP/1.1 201")
    );
    let put_new = concat!(
        "PUT /chaos-bucket/added.txt HTTP/1.1\r\n",
        "Host: fixture\r\n",
        "Connection: close\r\n",
        "Content-Length: 3\r\n\r\n",
        "new",
    );
    let _ = exchange_raw(gateway.clone(), put_new).await;
    assert!(
        exchange(
            gateway.clone(),
            "POST",
            "/_rustack/snapshots/hot/snap_b/take"
        )
        .await
        .starts_with("HTTP/1.1 201")
    );
    let snap_diff = exchange(
        gateway.clone(),
        "GET",
        "/_rustack/snapshots/hot/snap_a/diff/snap_b",
    )
    .await;
    assert!(snap_diff.starts_with("HTTP/1.1 200"));
    assert!(snap_diff.contains("\"added.txt\""));

    // 8. Well-Architected Simulation Report + upgraded v3.0 Inspector UI.
    let wa = exchange(gateway.clone(), "GET", "/_rustack/report/well-architected").await;
    assert!(wa.starts_with("HTTP/1.1 200"));
    assert!(wa.contains("\"benchmarkValidity\""));
    assert!(wa.contains("\"finopsDiff\""));
    let ui = exchange(gateway, "GET", "/_rustack/ui").await;
    assert!(ui.starts_with("HTTP/1.1 200"));
    assert!(ui.contains("Rustack") && ui.contains("Digital Twin"));
    assert!(ui.contains("browse-out"));
}
