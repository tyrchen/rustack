//! Suite 31: Chaos & Physics Fault Matrix — `after`, Time Windows (`startAfterMs`/`durationMs`),
//! Resource/KeyPrefix/Region/AZ Scoping, Body Corruption/Truncation, Lambda 429, SQS Duplicate,
//! EventBridge Drop, Deterministic Seeds & Golden Presets (18 tests: e2e_415..e2e_432).

use std::time::Duration;

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use aws_sdk_sqs::types::QueueAttributeName;
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::process::Command;

use super::harness::{TestServer, uid};

async fn add_fault(srv: &TestServer, spec: Value) -> Value {
    let (st, b) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(spec.to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED, "add_fault failed: {b:?}");
    serde_json::from_slice(&b).unwrap()
}

#[tokio::test]
async fn e2e_415_chaos_after_skips_first_n_requests_before_firing() {
    let srv = TestServer::spawn().await;
    add_fault(
        &srv,
        json!({
            "service": "dynamodb",
            "operation": "ListTables",
            "after": 2,
            "probability": 1.0,
            "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
        }),
    )
    .await;

    // First 2 requests succeed; 3rd fails
    assert!(srv.ddb().list_tables().send().await.is_ok());
    assert!(srv.ddb().list_tables().send().await.is_ok());
    assert!(srv.ddb().list_tables().send().await.is_err());
}

#[tokio::test]
async fn e2e_416_chaos_time_window_start_after_and_duration_driven_by_sim_clock() {
    let srv = TestServer::spawn().await;
    add_fault(
        &srv,
        json!({
            "service": "dynamodb",
            "operation": "ListTables",
            "startAfterMs": 10000,
            "durationMs": 20000,
            "probability": 1.0,
            "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
        }),
    )
    .await;

    // t=0: before window -> OK
    assert!(srv.ddb().list_tables().send().await.is_ok());

    // t=+15s: inside [10s, 30s) window -> FAILS
    srv.advance_clock(15, false).await;
    assert!(srv.ddb().list_tables().send().await.is_err());

    // t=+35s: past window -> OK again
    srv.advance_clock(20, false).await;
    assert!(srv.ddb().list_tables().send().await.is_ok());
}

#[tokio::test]
async fn e2e_417_chaos_resource_scoped_fault_hits_only_target_table() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let t_bad = uid("fault-bad");
    let t_ok = uid("fault-ok");
    for t in [&t_bad, &t_ok] {
        ddb.create_table()
            .table_name(t)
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
    }

    add_fault(
        &srv,
        json!({
            "service": "dynamodb",
            "operation": "PutItem",
            "resource": t_bad,
            "probability": 1.0,
            "action": { "type": "error", "code": "ProvisionedThroughputExceededException", "statusCode": 400 }
        }),
    )
    .await;

    assert!(
        ddb.put_item()
            .table_name(&t_bad)
            .item("pk", AttributeValue::S("1".into()))
            .send()
            .await
            .is_err()
    );
    assert!(
        ddb.put_item()
            .table_name(&t_ok)
            .item("pk", AttributeValue::S("1".into()))
            .send()
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn e2e_418_chaos_s3_key_prefix_scoped_fault() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bkt = uid("kpfx");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("hot/a.txt")
        .body(b"1".to_vec().into())
        .send()
        .await
        .unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("cold/b.txt")
        .body(b"2".to_vec().into())
        .send()
        .await
        .unwrap();

    add_fault(
        &srv,
        json!({
            "service": "s3",
            "operation": "GetObject",
            "keyPrefix": "hot/",
            "probability": 1.0,
            "action": { "type": "error", "code": "SlowDown", "statusCode": 503 }
        }),
    )
    .await;

    assert!(
        s3.get_object()
            .bucket(&bkt)
            .key("hot/a.txt")
            .send()
            .await
            .is_err()
    );
    assert!(
        s3.get_object()
            .bucket(&bkt)
            .key("cold/b.txt")
            .send()
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn e2e_419_chaos_region_gray_failure_only_affects_matching_region() {
    let srv = TestServer::spawn().await;
    add_fault(
        &srv,
        json!({
            "service": "dynamodb",
            "operation": "ListTables",
            "region": "eu-west-1",
            "probability": 1.0,
            "action": { "type": "error", "code": "ServiceUnavailable", "statusCode": 503 }
        }),
    )
    .await;

    // us-east-1 succeeds
    let (st_us, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.ListTables"),
                ("content-type", "application/x-amz-json-1.0"),
                (
                    "authorization",
                    "AWS4-HMAC-SHA256 Credential=test/20260101/us-east-1/dynamodb/aws4_request, \
                     SignedHeaders=host, Signature=00",
                ),
            ],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st_us, StatusCode::OK);

    // eu-west-1 fails
    let (st_eu, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.ListTables"),
                ("content-type", "application/x-amz-json-1.0"),
                (
                    "authorization",
                    "AWS4-HMAC-SHA256 Credential=test/20260101/eu-west-1/dynamodb/aws4_request, \
                     SignedHeaders=host, Signature=00",
                ),
            ],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st_eu, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn e2e_420_chaos_az_header_gray_failure_isolates_single_zone() {
    let srv = TestServer::spawn().await;
    add_fault(
        &srv,
        json!({
            "service": "dynamodb",
            "operation": "ListTables",
            "az": "us-east-1b",
            "probability": 1.0,
            "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
        }),
    )
    .await;

    let (st_a, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.ListTables"),
                ("content-type", "application/x-amz-json-1.0"),
                ("x-rustack-az", "us-east-1a"),
            ],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st_a, StatusCode::OK);

    let (st_b, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.ListTables"),
                ("content-type", "application/x-amz-json-1.0"),
                ("x-rustack-az", "us-east-1b"),
            ],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st_b, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn e2e_421_chaos_corrupt_body_flips_response_byte() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bkt = uid("corrupt");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    let original = b"0123456789ABCDEF";
    s3.put_object()
        .bucket(&bkt)
        .key("file.txt")
        .body(original.to_vec().into())
        .send()
        .await
        .unwrap();

    add_fault(
        &srv,
        json!({
            "service": "s3",
            "operation": "GetObject",
            "probability": 1.0,
            "action": { "type": "corruptBody", "offset": 4 }
        }),
    )
    .await;

    let (st, bytes) = srv
        .raw_http(Method::GET, &format!("/{bkt}/file.txt"), &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(bytes.len(), original.len());
    assert_ne!(bytes.as_ref(), original);
    assert_ne!(bytes[4], original[4]);
}

#[tokio::test]
async fn e2e_422_chaos_truncate_body_cuts_response_after_n_bytes() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bkt = uid("trunc");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("full.txt")
        .body(b"0123456789ABCDEFGHIJ".to_vec().into())
        .send()
        .await
        .unwrap();

    add_fault(
        &srv,
        json!({
            "service": "s3",
            "operation": "GetObject",
            "probability": 1.0,
            "action": { "type": "truncateBody", "afterBytes": 6 }
        }),
    )
    .await;

    let res = srv
        .raw_http(Method::GET, &format!("/{bkt}/full.txt"), &[], None)
        .await;
    // Truncation either returns <= 6 bytes or triggers an incomplete-body transport error
    if let Ok((_, bytes)) = res {
        assert!(
            bytes.len() <= 6,
            "expected truncated body, got {} bytes",
            bytes.len()
        );
    }
}

#[tokio::test]
async fn e2e_423_chaos_lambda_throttle_429_injection() {
    let srv = TestServer::spawn().await;
    add_fault(
        &srv,
        json!({
            "service": "lambda",
            "probability": 1.0,
            "action": { "type": "lambdaThrottle429" }
        }),
    )
    .await;

    let (st, _) = srv
        .raw_http(Method::GET, "/2015-03-31/functions", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn e2e_424_chaos_sqs_duplicate_async_mesh_delivery_on_s3_event() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let sqs = srv.sqs();
    let bkt = uid("s3dup");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();

    let q_url = sqs
        .create_queue()
        .queue_name(uid("s3dup-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let q_arn = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone();

    let xml = format!(
        "<NotificationConfiguration><QueueConfiguration><Id>d</Id><Queue>{q_arn}</Queue><Event>s3:\
         ObjectCreated:Put</Event></QueueConfiguration></NotificationConfiguration>"
    );
    let _ = srv
        .raw_http(
            Method::PUT,
            &format!("/{bkt}?notification"),
            &[("content-type", "application/xml")],
            Some(Bytes::from(xml)),
        )
        .await
        .unwrap();

    add_fault(
        &srv,
        json!({
            "service": "sqs",
            "probability": 1.0,
            "action": { "type": "sqsDuplicate", "copies": 3 }
        }),
    )
    .await;

    s3.put_object()
        .bucket(&bkt)
        .key("once.txt")
        .body(b"1".to_vec().into())
        .send()
        .await
        .unwrap();

    let mut total = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < deadline && total < 3 {
        let r = sqs
            .receive_message()
            .queue_url(&q_url)
            .max_number_of_messages(10)
            .send()
            .await
            .unwrap();
        total += r.messages().len();
        if total < 3 {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }
    assert_eq!(
        total, 3,
        "sqsDuplicate(copies=3) must deliver 3 copies to SQS"
    );
}

#[tokio::test]
async fn e2e_425_chaos_eventbridge_drop_silently_drops_event_delivery() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("ebdrop-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let q_arn = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone();

    let rule = uid("ebdrop-r");
    let _ = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({ "Name": rule, "EventPattern": "{\"source\":[\"dropme\"]}", "State": "ENABLED" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({ "Rule": rule, "Targets": [{ "Id": "t1", "Arn": q_arn }] }),
        )
        .await;

    add_fault(
        &srv,
        json!({
            "service": "events",
            "probability": 1.0,
            "action": { "type": "eventBridgeDrop" }
        }),
    )
    .await;

    let _ = srv
        .json_rpc(
            "AWSEvents.PutEvents",
            &json!({ "Entries": [{ "Source": "dropme", "DetailType": "X", "Detail": "{}" }] }),
        )
        .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        sqs.receive_message()
            .queue_url(&q_url)
            .send()
            .await
            .unwrap()
            .messages()
            .is_empty(),
        "eventBridgeDrop must suppress delivery to SQS target"
    );
}

#[tokio::test]
async fn e2e_426_chaos_rule_matched_and_hits_counters_tracked() {
    let srv = TestServer::spawn().await;
    let created = add_fault(
        &srv,
        json!({
            "service": "dynamodb",
            "operation": "ListTables",
            "after": 1,
            "probability": 1.0,
            "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
        }),
    )
    .await;
    let id = created["id"].as_str().unwrap().to_owned();

    let _ = srv.ddb().list_tables().send().await;
    let _ = srv.ddb().list_tables().send().await;
    let _ = srv.ddb().list_tables().send().await;

    let (st, b) = srv
        .raw_http(Method::GET, "/_rustack/faults", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let list: Value = serde_json::from_slice(&b).unwrap();
    let rule = list["rules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id)
        .unwrap();
    assert_eq!(rule["matched"], 3);
    assert_eq!(rule["hits"], 2);
}

#[tokio::test]
async fn e2e_427_chaos_clear_all_rules_returns_exact_count() {
    let srv = TestServer::spawn().await;
    for op in ["ListTables", "DescribeTable", "PutItem"] {
        add_fault(
            &srv,
            json!({
                "service": "dynamodb",
                "operation": op,
                "probability": 1.0,
                "action": { "type": "delay", "delayMs": 1 }
            }),
        )
        .await;
    }

    let (st, b) = srv
        .raw_http(Method::DELETE, "/_rustack/faults", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["cleared"], 3);
}

#[tokio::test]
async fn e2e_428_chaos_deterministic_seed_reproduces_identical_outcomes() {
    let mut seqs = Vec::new();
    for _ in 0..2 {
        let srv = TestServer::spawn_with(&["--enable-faults", "--chaos-seed", "424242"], &[]).await;
        add_fault(
            &srv,
            json!({
                "service": "dynamodb",
                "operation": "ListTables",
                "probability": 0.5,
                "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
            }),
        )
        .await;
        let mut outcomes = Vec::new();
        for _ in 0..12 {
            outcomes.push(srv.ddb().list_tables().send().await.is_ok());
        }
        seqs.push(outcomes);
    }
    assert_eq!(
        seqs[0], seqs[1],
        "same --chaos-seed must reproduce identical probabilistic fault sequence"
    );
}

#[tokio::test]
async fn e2e_429_physics_aws_stressed_config_reflects_elevated_profile() {
    let srv = TestServer::spawn_with(&["--physics", "aws_stressed"], &[]).await;
    let (st, b) = srv
        .raw_http(Method::GET, "/_rustack/physics", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert!(
        v["active"].as_bool().unwrap_or(false),
        "physics payload: {v}"
    );
}

#[tokio::test]
async fn e2e_430_chaos_cli_preset_hot_partition() {
    let srv = TestServer::spawn().await;
    let out = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .args([
            "chaos",
            "run",
            "--preset",
            "hot-partition",
            "--endpoint",
            &srv.endpoint,
        ])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "hot-partition preset failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn e2e_431_chaos_cli_preset_s3_slowdown_cascade() {
    let srv = TestServer::spawn().await;
    let out = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .args([
            "chaos",
            "run",
            "--preset",
            "s3-slowdown-cascade",
            "--endpoint",
            &srv.endpoint,
        ])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "s3-slowdown-cascade preset failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn e2e_432_chaos_cli_preset_lambda_cold_start_storm() {
    let srv = TestServer::spawn().await;
    let out = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .args([
            "chaos",
            "run",
            "--preset",
            "lambda-cold-start-storm",
            "--endpoint",
            &srv.endpoint,
        ])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "lambda-cold-start-storm preset failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
