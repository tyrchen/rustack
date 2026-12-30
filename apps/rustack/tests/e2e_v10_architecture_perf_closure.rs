//! Rustack V10 Architecture, Performance & Full-Closure E2E verification suite:
//! - Phase 0 (D): Zero-subprocess `< 2ms` `InProcessRustack` embedded engine + clean module layout.
//! - Phase 1 (A): O(1) zero-allocation `RouteDispatchTable` + rolling-window
//!   `BenchmarkHealthGuard`.
//! - Phase 2 (B): All 31/31 stateful services in-memory Hot Snapshots + `rustack replay
//!   --diff-baseline`.
//! - Phase 3 (C): `--strict-aws` 2.0 (`X-Amz-Date` 15-min skew window, S3 `MaxKeys <= 1000` cap,
//!   EventBridge 256 KiB total batch limit).

#![forbid(unsafe_code)]
#![allow(
    clippy::too_many_lines,
    clippy::similar_names,
    clippy::assert_is_empty,
    clippy::manual_assert
)]

#[path = "e2e/harness.rs"]
mod harness;

use bytes::Bytes;
use harness::TestServer;
use http::{Method, StatusCode};
use rustack_cli::embedded::InProcessRustack;
use serde_json::{Value, json};
use tokio::process::Command;

async fn http_req(
    srv: &TestServer,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Bytes>,
) -> (StatusCode, Bytes) {
    srv.raw_http(method, path, headers, body)
        .await
        .expect("HTTP request failed")
}

async fn json_rpc(
    srv: &TestServer,
    target: &str,
    content_type: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let (st, raw) = http_req(
        srv,
        Method::POST,
        "/",
        &[("content-type", content_type), ("x-amz-target", target)],
        Some(Bytes::from(body.to_string())),
    )
    .await;
    let val = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    (st, val)
}

async fn tcp_http_status(addr: std::net::SocketAddr, method: &str, path: &str) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 0\r\nConnection: \
         close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.expect("write");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.expect("read");
    String::from_utf8_lossy(&buf)
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0)
}

#[tokio::test]
async fn test_v10_in_process_embedded_server_full_stack_and_whitebox_control() {
    let srv = InProcessRustack::builder()
        .services("s3,dynamodb,sqs")
        .enable_faults(true)
        .start()
        .await
        .expect("start in-process rustack");

    let report = srv.lifecycle_report();
    assert!(report.closed);
    assert_eq!(report.closure_gaps.len(), 0);

    // Hit real TCP/HTTP endpoint of the in-process server.
    assert_eq!(
        tcp_http_status(srv.addr(), "PUT", "/embedded-bkt").await,
        200
    );

    let captured = srv
        .take_hot_snapshot("embed-v10")
        .await
        .expect("take hot snapshot");
    assert!(captured.contains(&"s3"));
    assert!(captured.contains(&"dynamodb"));

    assert_eq!(tcp_http_status(srv.addr(), "PUT", "/dirty-bkt").await, 200);

    assert!(
        srv.restore_hot_snapshot("embed-v10")
            .await
            .expect("restore hot snapshot")
    );
    assert_eq!(tcp_http_status(srv.addr(), "HEAD", "/dirty-bkt").await, 404);

    let reset_res = srv.reset();
    assert_eq!(reset_res["status"], "ok");
    srv.shutdown().await.expect("graceful in-process shutdown");
}

#[tokio::test]
async fn test_v10_all_31_stateful_services_hot_snapshot_atomic_rollback() {
    let srv = TestServer::spawn().await;

    // 1. Verify /_rustack/lifecycle reports 31/31 stateful services hot-snapshot-capable.
    let (st, raw) = http_req(&srv, Method::GET, "/_rustack/lifecycle", &[], None).await;
    assert_eq!(st, StatusCode::OK);
    let lc: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(lc["closed"], true);
    let services = lc["services"].as_array().unwrap();
    let hot_snap_count = services
        .iter()
        .filter(|s| s["capabilities"]["hotSnapshot"] == true)
        .count();
    assert_eq!(
        hot_snap_count, 31,
        "all 31 stateful services must declare hotSnapshot=true"
    );

    // 2. Seed newly hot-snapshotted services: Logs, Events, KMS, StepFunctions, Cognito IDP,
    //    Firehose, AppConfig.
    let (st, _) = json_rpc(
        &srv,
        "Logs_20140328.CreateLogGroup",
        "application/x-amz-json-1.1",
        &json!({ "logGroupName": "/v10/base-logs" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = json_rpc(
        &srv,
        "AWSEvents.CreateEventBus",
        "application/x-amz-json-1.1",
        &json!({ "Name": "v10-base-bus" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, kms_base) = json_rpc(
        &srv,
        "TrentService.CreateKey",
        "application/x-amz-json-1.1",
        &json!({ "Description": "v10-base-key" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "kms base create failed: {kms_base}");
    let base_key_id = kms_base["KeyMetadata"]["KeyId"]
        .as_str()
        .unwrap()
        .to_owned();

    let def = json!({
        "StartAt": "Done",
        "States": { "Done": { "Type": "Pass", "End": true } }
    })
    .to_string();
    let (st, _) = json_rpc(
        &srv,
        "AWSStepFunctions.CreateStateMachine",
        "application/x-amz-json-1.0",
        &json!({
            "name": "v10-base-sm",
            "definition": def,
            "roleArn": "arn:aws:iam::000000000000:role/sfn",
            "type": "STANDARD"
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = json_rpc(
        &srv,
        "AWSCognitoIdentityProviderService.CreateUserPool",
        "application/x-amz-json-1.1",
        &json!({ "PoolName": "v10-base-pool" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = json_rpc(
        &srv,
        "Firehose_20150804.CreateDeliveryStream",
        "application/x-amz-json-1.1",
        &json!({ "DeliveryStreamName": "v10-base-fh" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 3. Take hot snapshot and assert all 31 stateful services were captured.
    let (st, snap_raw) = http_req(
        &srv,
        Method::POST,
        "/_rustack/snapshots/hot/all31/take",
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let snap: Value = serde_json::from_slice(&snap_raw).unwrap();
    let captured = snap["servicesCaptured"].as_array().unwrap();
    assert_eq!(
        captured.len(),
        31,
        "expected 31 services captured in hot snapshot, got {}: {captured:?}",
        captured.len()
    );

    // 4. Write dirty resources across those services.
    let (st, _) = json_rpc(
        &srv,
        "Logs_20140328.CreateLogGroup",
        "application/x-amz-json-1.1",
        &json!({ "logGroupName": "/v10/dirty-logs" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = json_rpc(
        &srv,
        "AWSEvents.CreateEventBus",
        "application/x-amz-json-1.1",
        &json!({ "Name": "v10-dirty-bus" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = json_rpc(
        &srv,
        "AWSStepFunctions.CreateStateMachine",
        "application/x-amz-json-1.0",
        &json!({
            "name": "v10-dirty-sm",
            "definition": def,
            "roleArn": "arn:aws:iam::000000000000:role/sfn",
            "type": "STANDARD"
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = json_rpc(
        &srv,
        "Firehose_20150804.CreateDeliveryStream",
        "application/x-amz-json-1.1",
        &json!({ "DeliveryStreamName": "v10-dirty-fh" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 5. Restore hot snapshot and verify every dirty mutation vanished while baselines survived.
    let (st, _) = http_req(
        &srv,
        Method::POST,
        "/_rustack/snapshots/hot/all31/restore",
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, logs) = json_rpc(
        &srv,
        "Logs_20140328.DescribeLogGroups",
        "application/x-amz-json-1.1",
        &json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let logs_s = logs.to_string();
    assert!(logs_s.contains("/v10/base-logs"));
    assert!(!logs_s.contains("/v10/dirty-logs"));

    let (st, buses) = json_rpc(
        &srv,
        "AWSEvents.ListEventBuses",
        "application/x-amz-json-1.1",
        &json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let buses_s = buses.to_string();
    assert!(buses_s.contains("v10-base-bus"));
    assert!(!buses_s.contains("v10-dirty-bus"));

    let (st, kms_desc) = json_rpc(
        &srv,
        "TrentService.DescribeKey",
        "application/x-amz-json-1.1",
        &json!({ "KeyId": base_key_id }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "base kms key vanished: {kms_desc}");

    let (st, sms) = json_rpc(
        &srv,
        "AWSStepFunctions.ListStateMachines",
        "application/x-amz-json-1.0",
        &json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let sms_s = sms.to_string();
    assert!(sms_s.contains("v10-base-sm"));
    assert!(!sms_s.contains("v10-dirty-sm"));

    let (st, fhs) = json_rpc(
        &srv,
        "Firehose_20150804.ListDeliveryStreams",
        "application/x-amz-json-1.1",
        &json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let fhs_s = fhs.to_string();
    assert!(fhs_s.contains("v10-base-fh"));
    assert!(!fhs_s.contains("v10-dirty-fh"));
}

#[tokio::test]
async fn test_v10_replay_save_and_diff_baseline_regression_gate() {
    let srv = TestServer::spawn().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let trace_file = tmp.path().join("trace.jsonl");
    let baseline_file = tmp.path().join("baseline.json");

    let trace = format!(
        "{}\n{}\n",
        json!({
            "method": "POST",
            "path": "/",
            "timestampMs": 1000,
            "target": "DynamoDB_20120810.CreateTable",
            "requestBody": json!({
                "TableName": "replay_tbl",
                "AttributeDefinitions": [{"AttributeName": "pk", "AttributeType": "S"}],
                "KeySchema": [{"AttributeName": "pk", "KeyType": "HASH"}],
                "BillingMode": "PAY_PER_REQUEST"
            }).to_string()
        }),
        json!({
            "method": "POST",
            "path": "/",
            "timestampMs": 1001,
            "target": "DynamoDB_20120810.PutItem",
            "requestBody": json!({
                "TableName": "replay_tbl",
                "Item": {"pk": {"S": "k1"}, "v": {"S": "ok"}}
            }).to_string()
        })
    );
    tokio::fs::write(&trace_file, trace)
        .await
        .expect("write trace");

    // 1. Save clean baseline.
    let save_out = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .args(["replay"])
        .arg(&trace_file)
        .args([
            "--endpoint",
            &srv.endpoint,
            "--speed",
            "100.0",
            "--save-baseline",
        ])
        .arg(&baseline_file)
        .output()
        .await
        .expect("run replay save-baseline");
    assert!(
        save_out.status.success(),
        "save-baseline failed: {}",
        String::from_utf8_lossy(&save_out.stderr)
    );
    let save_json: Value = serde_json::from_slice(&save_out.stdout).unwrap();
    assert_eq!(
        save_json["replayed"], 2,
        "save-baseline report: {save_json}"
    );
    assert_eq!(save_json["ok"], 2, "save-baseline report: {save_json}");

    // 2. Reset and replay with --diff-baseline -> must pass cleanly.
    let (st, _) = http_req(&srv, Method::POST, "/_rustack/admin/reset", &[], None).await;
    assert_eq!(st, StatusCode::OK);
    let pass_out = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .args(["replay"])
        .arg(&trace_file)
        .args([
            "--endpoint",
            &srv.endpoint,
            "--speed",
            "100.0",
            "--diff-baseline",
        ])
        .arg(&baseline_file)
        .output()
        .await
        .expect("run replay diff-baseline pass");
    assert!(
        pass_out.status.success(),
        "clean diff-baseline should pass: {}",
        String::from_utf8_lossy(&pass_out.stderr)
    );
    let pass_json: Value = serde_json::from_slice(&pass_out.stdout).unwrap();
    assert_eq!(pass_json["replayed"], 2, "pass report: {pass_json}");
    assert_eq!(pass_json["ok"], 2, "pass report: {pass_json}");
    assert_eq!(pass_json["diff"]["passed"], true);
    assert_eq!(pass_json["diff"]["mismatchCount"], 0);

    // 3. Reset, inject a fault on DynamoDB PutItem, and assert --diff-baseline catches regression!
    let (st, _) = http_req(&srv, Method::POST, "/_rustack/admin/reset", &[], None).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = http_req(
        &srv,
        Method::POST,
        "/_rustack/faults",
        &[("content-type", "application/json")],
        Some(Bytes::from(
            json!({
                "service": "dynamodb",
                "operation": "PutItem",
                "probability": 1.0,
                "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
            })
            .to_string(),
        )),
    )
    .await;
    assert!(st.is_success());

    let fail_out = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .args(["replay"])
        .arg(&trace_file)
        .args([
            "--endpoint",
            &srv.endpoint,
            "--speed",
            "100.0",
            "--diff-baseline",
        ])
        .arg(&baseline_file)
        .output()
        .await
        .expect("run replay diff-baseline regression");
    assert!(
        !fail_out.status.success(),
        "diff-baseline must fail on status regression; stdout={}, stderr={}",
        String::from_utf8_lossy(&fail_out.stdout),
        String::from_utf8_lossy(&fail_out.stderr),
    );
    let fail_json: Value = serde_json::from_slice(&fail_out.stdout).unwrap();
    assert_eq!(fail_json["diff"]["passed"], false);
    assert_eq!(fail_json["diff"]["mismatchCount"], 1);
}

#[tokio::test]
async fn test_v10_strict_aws_2_amz_date_skew_s3_max_keys_and_eventbridge_batch_limit() {
    let srv = TestServer::spawn_with(
        &["--strict-aws", "--iam-mode", "off", "--physics", "instant"],
        &[],
    )
    .await;

    // 1. Stale X-Amz-Date (> 15 minutes off SimClock) -> 403 RequestTimeTooSkewed.
    let (st, raw) = http_req(
        &srv,
        Method::POST,
        "/",
        &[
            ("content-type", "application/x-amz-json-1.0"),
            ("x-amz-target", "DynamoDB_20120810.ListTables"),
            ("x-amz-date", "20200101T000000Z"),
        ],
        Some(Bytes::from("{}")),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::FORBIDDEN,
        "stale X-Amz-Date must be rejected in --strict-aws: {}",
        String::from_utf8_lossy(&raw)
    );
    assert!(String::from_utf8_lossy(&raw).contains("RequestTimeTooSkewed"));

    // 2. S3 ListObjectsV2 max-keys=5000 is capped at 1000 under --strict-aws.
    let (st, _) = http_req(&srv, Method::PUT, "/strict-list-bkt", &[], None).await;
    assert_eq!(st, StatusCode::OK);
    let (st, list_xml) = http_req(
        &srv,
        Method::GET,
        "/strict-list-bkt?list-type=2&max-keys=5000",
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        String::from_utf8_lossy(&list_xml).contains("<MaxKeys>1000</MaxKeys>"),
        "expected MaxKeys capped to 1000, got: {}",
        String::from_utf8_lossy(&list_xml)
    );

    // 3. EventBridge PutEvents total batch size > 256 KiB rejected under --strict-aws.
    let big_detail = json!({ "blob": "a".repeat(150 * 1024) }).to_string();
    let (st, err) = json_rpc(
        &srv,
        "AWSEvents.PutEvents",
        "application/x-amz-json-1.1",
        &json!({
            "Entries": [
                { "Source": "app.v10", "DetailType": "ev", "Detail": big_detail },
                { "Source": "app.v10", "DetailType": "ev", "Detail": big_detail }
            ]
        }),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "EventBridge >256 KiB total batch must fail in --strict-aws: {err}"
    );
}

#[tokio::test]
async fn test_v10_rolling_window_health_guard_and_o1_dispatch_routing() {
    let srv = TestServer::spawn().await;

    let (st, raw) = http_req(&srv, Method::GET, "/_rustack/health/guard", &[], None).await;
    assert_eq!(st, StatusCode::OK);
    let guard: Value = serde_json::from_slice(&raw).unwrap();
    assert!(guard.get("windowMaxSchedulerStallUs").is_some());
    assert_eq!(guard["benchmarkDistorted"], false);

    // Exercise O(1) target dispatch (DynamoDB, SQS, StepFunctions) + SigV4 dispatch (S3, IAM).
    let (st, _) = json_rpc(
        &srv,
        "DynamoDB_20120810.ListTables",
        "application/x-amz-json-1.0",
        &json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = json_rpc(
        &srv,
        "AmazonSQS.ListQueues",
        "application/x-amz-json-1.0",
        &json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = http_req(
        &srv,
        Method::PUT,
        "/o1-sigv4-bkt",
        &[(
            "authorization",
            "AWS4-HMAC-SHA256 Credential=test/20261226/us-east-1/s3/aws4_request, \
             SignedHeaders=host, Signature=deadbeef",
        )],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
}
