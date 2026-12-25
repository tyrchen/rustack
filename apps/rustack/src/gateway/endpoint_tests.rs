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
            stream.take(8193).read_to_end(&mut bytes).await.unwrap();
            assert!(bytes.len() <= 8192);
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

    let workers = Arc::new(RuntimeWorkers {
        dynamodb: Some(Arc::clone(&ddb)),
        s3: Some(Arc::clone(&s3)),
        ..RuntimeWorkers::default()
    });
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
    let ddb_http = DynamoDBHttpService::new(
        Arc::new(RustackDynamoDBHandler::new(Arc::new(ddb))),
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
    let s3_http = S3HttpService::new(crate::handler::RustackHandler(s3), S3HttpConfig::default());

    GatewayService::new(vec![
        Box::new(crate::service::DynamoDBServiceRouter::new(ddb_http)),
        Box::new(crate::service::S3ServiceRouter::new(s3_http)),
    ])
    .with_faults(faults)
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
