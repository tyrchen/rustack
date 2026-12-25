//! Suite 13: Chaos Physics, SimClock Lifecycle, Admin Token Security, Web Inspector
//! & CLI Automation Deep Coverage (6 tests: e2e_103..e2e_108).

use std::time::{Duration, Instant};

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType, PutRequest,
    ScalarAttributeType, WriteRequest,
};
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::process::Command;

use super::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_103_chaos_delay_fault_and_partial_batch_unprocessed_items() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("chaos-batch");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("pk")
                .attribute_type(ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .key_schema(
            KeySchemaElement::builder()
                .attribute_name("pk")
                .key_type(KeyType::Hash)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    // 1. Inject partialBatch fault (unprocessedCount=2) on DynamoDB BatchWriteItem
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "id": "partial-2",
                    "service": "dynamodb",
                    "operation": "BatchWriteItem",
                    "probability": 1.0,
                    "action": { "type": "partialBatch", "unprocessedCount": 2 }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let reqs: Vec<WriteRequest> = (0..4)
        .map(|i| {
            WriteRequest::builder()
                .put_request(
                    PutRequest::builder()
                        .item("pk", AttributeValue::S(format!("k{i}")))
                        .build()
                        .unwrap(),
                )
                .build()
        })
        .collect();
    let out = ddb
        .batch_write_item()
        .request_items(&table, reqs)
        .send()
        .await
        .unwrap();
    let unprocessed = out
        .unprocessed_items()
        .and_then(|m| m.get(&table))
        .map_or(0, Vec::len);
    assert_eq!(
        unprocessed, 2,
        "partialBatch fault must return exactly 2 UnprocessedItems"
    );

    // Clear faults, then inject deterministic 120ms delay on ListTables
    let _ = srv
        .raw_http(Method::DELETE, "/_rustack/faults", &[], None)
        .await
        .unwrap();
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "id": "delay-120",
                    "service": "dynamodb",
                    "operation": "ListTables",
                    "probability": 1.0,
                    "action": { "type": "delay", "delayMs": 120 }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let t0 = Instant::now();
    ddb.list_tables().send().await.unwrap();
    let elapsed = t0.elapsed();
    assert!(
        elapsed >= Duration::from_millis(100),
        "delay fault must inject >= 100ms latency (got {elapsed:?})"
    );
}

#[tokio::test]
async fn e2e_104_sim_clock_freeze_advance_resume_and_reset() {
    let srv = TestServer::spawn().await;

    // Freeze clock
    let (st, freeze_bytes) = srv
        .raw_http(
            Method::POST,
            "/_rustack/clock/freeze",
            &[("content-type", "application/json")],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let frozen: Value = serde_json::from_slice(&freeze_bytes).unwrap();
    assert_eq!(frozen["frozen"], true);

    // Advance by +600s while frozen
    let adv = srv.advance_clock(600, false).await;
    assert_eq!(adv["clock"]["frozen"], true);
    let t_frozen = adv["clock"]["nowSecs"].as_i64().unwrap();

    // GET /_rustack/clock reflects same frozen timestamp
    let (st, cur_bytes) = srv
        .raw_http(Method::GET, "/_rustack/clock", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let cur: Value = serde_json::from_slice(&cur_bytes).unwrap();
    assert_eq!(cur["nowSecs"].as_i64().unwrap(), t_frozen);

    // Resume clock
    let (st, res_bytes) = srv
        .raw_http(
            Method::POST,
            "/_rustack/clock/resume",
            &[("content-type", "application/json")],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let resumed: Value = serde_json::from_slice(&res_bytes).unwrap();
    assert_eq!(resumed["frozen"], false);

    // Reset clock clears offset back to 0
    let (st, rst_bytes) = srv
        .raw_http(
            Method::POST,
            "/_rustack/clock/reset",
            &[("content-type", "application/json")],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let reset: Value = serde_json::from_slice(&rst_bytes).unwrap();
    assert_eq!(reset["offsetMs"].as_i64().unwrap(), 0);
}

#[tokio::test]
async fn e2e_105_admin_token_auth_protects_control_plane_endpoints() {
    let srv = TestServer::spawn_with(
        &["--enable-faults"],
        &[("RUSTACK_ADMIN_TOKEN", "secret-admin-42")],
    )
    .await;

    // 1. Unauthenticated mutating control-plane call -> 401 Unauthorized
    let (st_unauth, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/clock/advance",
            &[("content-type", "application/json")],
            Some(Bytes::from_static(br#"{"seconds":10}"#)),
        )
        .await
        .unwrap();
    assert_eq!(st_unauth, StatusCode::UNAUTHORIZED);

    // 2. Wrong token -> 401 Unauthorized
    let (st_wrong, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/clock/advance",
            &[
                ("content-type", "application/json"),
                ("authorization", "Bearer wrong-token"),
            ],
            Some(Bytes::from_static(br#"{"seconds":10}"#)),
        )
        .await
        .unwrap();
    assert_eq!(st_wrong, StatusCode::UNAUTHORIZED);

    // 3. Correct Bearer token -> 200 OK
    let (st_bearer, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/clock/advance",
            &[
                ("content-type", "application/json"),
                ("authorization", "Bearer secret-admin-42"),
            ],
            Some(Bytes::from_static(br#"{"seconds":10}"#)),
        )
        .await
        .unwrap();
    assert_eq!(st_bearer, StatusCode::OK);

    // 4. Correct X-Rustack-Admin-Token header -> 200 OK
    let (st_hdr, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/clock/reset",
            &[
                ("content-type", "application/json"),
                ("x-rustack-admin-token", "secret-admin-42"),
            ],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st_hdr, StatusCode::OK);
}

#[tokio::test]
async fn e2e_106_control_plane_inspector_ui_and_resource_browser() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();
    let sqs = srv.sqs();

    let table = uid("browse-tbl");
    let bucket = uid("browse-bkt");
    let queue = uid("browse-q");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("pk")
                .attribute_type(ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .key_schema(
            KeySchemaElement::builder()
                .attribute_name("pk")
                .key_type(KeyType::Hash)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("row-1".into()))
        .send()
        .await
        .unwrap();

    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("hello.txt")
        .body(b"hi".to_vec().into())
        .send()
        .await
        .unwrap();

    sqs.create_queue().queue_name(&queue).send().await.unwrap();

    // 1. Embedded HTML5 Web Inspector UI
    let (st_ui, ui_bytes) = srv
        .raw_http(Method::GET, "/_rustack/ui", &[], None)
        .await
        .unwrap();
    assert_eq!(st_ui, StatusCode::OK);
    let ui_html = String::from_utf8_lossy(&ui_bytes);
    assert!(ui_html.contains("Rustack") && ui_html.contains("<html"));

    // 2. Resource browser JSON endpoints
    let (st, ddb_bytes) = srv
        .raw_http(Method::GET, "/_rustack/browse/dynamodb", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&ddb_bytes).contains(&table));

    let (st, ddb_items) = srv
        .raw_http(
            Method::GET,
            &format!("/_rustack/browse/dynamodb/{table}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&ddb_items).contains("row-1"));

    let (st, s3_bytes) = srv
        .raw_http(Method::GET, "/_rustack/browse/s3", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&s3_bytes).contains(&bucket));

    let (st, s3_objs) = srv
        .raw_http(
            Method::GET,
            &format!("/_rustack/browse/s3/{bucket}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&s3_objs).contains("hello.txt"));

    let (st, sqs_bytes) = srv
        .raw_http(Method::GET, "/_rustack/browse/sqs", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&sqs_bytes).contains(&queue));
}

#[tokio::test]
async fn e2e_107_chaos_golden_presets_with_junit_and_markdown_reports() {
    let srv = TestServer::spawn().await;
    let bin = env!("CARGO_BIN_EXE_rustack");
    let dir = TempDir::new().unwrap();
    let junit_path = dir.path().join("chaos.xml");
    let md_path = dir.path().join("chaos.md");

    let out = Command::new(bin)
        .args([
            "chaos",
            "run",
            "--preset",
            "sqs-duplicate-storm",
            "--endpoint",
            &srv.endpoint,
            "--junit",
            junit_path.to_str().unwrap(),
            "--markdown",
            md_path.to_str().unwrap(),
        ])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "chaos preset failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let junit = tokio::fs::read_to_string(&junit_path).await.unwrap();
    let md = tokio::fs::read_to_string(&md_path).await.unwrap();
    assert!(junit.contains("<testsuite") && junit.contains("sqs-duplicate-storm"));
    assert!(md.contains("Rustack Chaos Report") && md.contains("sqs-duplicate-storm"));
}

#[tokio::test]
async fn e2e_108_cli_deploy_json_template_idempotent_rerun_and_replay_trace() {
    let srv = TestServer::spawn().await;
    let bin = env!("CARGO_BIN_EXE_rustack");
    let dir = TempDir::new().unwrap();

    // 1. Deploy JSON template twice (must be 100% idempotent)
    let tpl_path = dir.path().join("infra.json");
    let bucket = uid("json-bkt");
    let table = uid("json-tbl");
    let tpl = json!({
        "Resources": {
            "DataBucket": {
                "Type": "AWS::S3::Bucket",
                "Properties": { "BucketName": bucket }
            },
            "ItemsTable": {
                "Type": "AWS::DynamoDB::Table",
                "Properties": {
                    "TableName": table,
                    "BillingMode": "PAY_PER_REQUEST",
                    "AttributeDefinitions": [{ "AttributeName": "pk", "AttributeType": "S" }],
                    "KeySchema": [{ "AttributeName": "pk", "KeyType": "HASH" }]
                }
            }
        }
    });
    tokio::fs::write(&tpl_path, serde_json::to_string_pretty(&tpl).unwrap())
        .await
        .unwrap();

    for attempt in 1..=2 {
        let out = Command::new(bin)
            .args([
                "deploy",
                tpl_path.to_str().unwrap(),
                "--endpoint",
                &srv.endpoint,
            ])
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "deploy attempt {attempt} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 2. Replay a JSONL trace file that writes and reads a DynamoDB item
    let trace_path = dir.path().join("trace.jsonl");
    let put_body = json!({
        "TableName": table,
        "Item": { "pk": { "S": "replayed-1" }, "v": { "S": "ok" } }
    })
    .to_string();
    let get_body = json!({
        "TableName": table,
        "Key": { "pk": { "S": "replayed-1" } }
    })
    .to_string();
    let line1 = json!({
        "method": "POST",
        "path": "/",
        "timestampMs": 1000,
        "target": "DynamoDB_20120810.PutItem",
        "requestBody": put_body
    })
    .to_string();
    let line2 = json!({
        "method": "POST",
        "path": "/",
        "timestampMs": 1010,
        "target": "DynamoDB_20120810.GetItem",
        "requestBody": get_body
    })
    .to_string();
    tokio::fs::write(&trace_path, format!("{line1}\n{line2}\n"))
        .await
        .unwrap();

    let replay_out = Command::new(bin)
        .args([
            "replay",
            trace_path.to_str().unwrap(),
            "--endpoint",
            &srv.endpoint,
            "--speed",
            "100",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        replay_out.status.success(),
        "rustack replay failed: {}",
        String::from_utf8_lossy(&replay_out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&replay_out.stdout).unwrap();
    assert_eq!(parsed["replayed"], 2);
    assert_eq!(parsed["ok"], 2);

    // Verify replayed item actually exists in DynamoDB
    let got = srv
        .ddb()
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("replayed-1".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(got.item().unwrap().get("v").unwrap().as_s().unwrap(), "ok");
}
