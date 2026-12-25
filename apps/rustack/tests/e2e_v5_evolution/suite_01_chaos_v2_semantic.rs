//! V5-P0: Semantic Chaos 2.0 (`PostExecution`, `StaleRead`, `ClockSkew`,
//! `SqsReorder`, and the Chaos Resilience Scorecard).

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use aws_sdk_s3::primitives::ByteStream;
use http::{Method, StatusCode};
use serde_json::json;

use crate::harness::{TestServer, uid};

async fn create_simple_table(ddb: &aws_sdk_dynamodb::Client, name: &str) {
    ddb.create_table()
        .table_name(name)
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
        .billing_mode(BillingMode::PayPerRequest)
        .send()
        .await
        .unwrap();
}

#[tokio::test]
async fn v5_001_post_execution_ddb_put_commits_before_returning_500_error() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("postexec-ddb");
    create_simple_table(&ddb, &table).await;

    // Install PostExecution error rule: PutItem commits state, then fails with 500.
    let (st, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "dynamodb",
                "operation": "PutItem",
                "phase": "postExecution",
                "count": 1,
                "action": {
                    "type": "error",
                    "code": "InternalServerError",
                    "statusCode": 500,
                    "message": "simulated response drop after commit"
                }
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    let first = ddb
        .put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("order-1".into()))
        .item("amount", AttributeValue::N("100".into()))
        .condition_expression("attribute_not_exists(pk)")
        .send()
        .await;
    assert!(first.is_err(), "client must receive post-execution 500");

    // Verify write actually committed on server despite 500 response!
    let got = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("order-1".into()))
        .consistent_read(true)
        .send()
        .await
        .unwrap();
    let item = got.item().expect("item must be persisted despite 500");
    assert_eq!(item["amount"], AttributeValue::N("100".into()));

    // Retrying with idempotency condition correctly rejects duplicate write!
    let retry = ddb
        .put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("order-1".into()))
        .item("amount", AttributeValue::N("100".into()))
        .condition_expression("attribute_not_exists(pk)")
        .send()
        .await;
    assert!(retry.is_err(), "idempotent retry must detect prior commit");
}

#[tokio::test]
async fn v5_002_post_execution_s3_put_commits_before_tcp_reset() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("postexec-s3");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let (st, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "s3",
                "operation": "PutObject",
                "resource": bucket,
                "phase": "postExecution",
                "count": 1,
                "action": { "type": "tcpReset" }
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    let first = s3
        .put_object()
        .bucket(&bucket)
        .key("invoice.pdf")
        .body(ByteStream::from_static(b"committed-payload"))
        .send()
        .await;
    assert!(first.is_err(), "client must see transport failure");

    // Object must already exist in S3 despite transport reset!
    let obj = s3
        .get_object()
        .bucket(&bucket)
        .key("invoice.pdf")
        .send()
        .await
        .unwrap();
    let body = obj.body.collect().await.unwrap().into_bytes();
    assert_eq!(body.as_ref(), b"committed-payload");
}

#[tokio::test]
async fn v5_003_post_execution_sqs_send_enqueues_before_503() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("postexec-sqs"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let (st, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "sqs",
                "operation": "SendMessage",
                "phase": "postExecution",
                "count": 1,
                "action": {
                    "type": "error",
                    "code": "ServiceUnavailable",
                    "statusCode": 503
                }
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    let send_res = sqs
        .send_message()
        .queue_url(&q_url)
        .message_body("paid-event-42")
        .send()
        .await;
    assert!(send_res.is_err());

    let recv = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(recv.messages().len(), 1);
    assert_eq!(recv.messages()[0].body(), Some("paid-event-42"));
}

#[tokio::test]
async fn v5_004_ddb_stale_read_returns_previous_version_and_converges_over_simclock() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("stale-ver");
    create_simple_table(&ddb, &table).await;

    // Write v1 and advance clock well past lag window so v1 is replicated.
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("item-1".into()))
        .item("ver", AttributeValue::S("v1".into()))
        .send()
        .await
        .unwrap();
    srv.advance_clock(10, false).await;

    // Install targeted StaleRead chaos rule (5000ms lag) in Instant physics mode.
    let (st, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "dynamodb",
                "resource": table,
                "action": { "type": "staleRead", "lagMs": 5000 }
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    // Overwrite with v2.
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("item-1".into()))
        .item("ver", AttributeValue::S("v2".into()))
        .send()
        .await
        .unwrap();

    // Eventually consistent read returns stale v1!
    let ec = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("item-1".into()))
        .consistent_read(false)
        .send()
        .await
        .unwrap();
    assert_eq!(ec.item().unwrap()["ver"], AttributeValue::S("v1".into()));

    // Strongly consistent read returns latest v2!
    let sc = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("item-1".into()))
        .consistent_read(true)
        .send()
        .await
        .unwrap();
    assert_eq!(sc.item().unwrap()["ver"], AttributeValue::S("v2".into()));

    // Advance SimClock past 5s lag -> eventually consistent read now sees v2!
    srv.advance_clock(6, false).await;
    let converged = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("item-1".into()))
        .consistent_read(false)
        .send()
        .await
        .unwrap();
    assert_eq!(
        converged.item().unwrap()["ver"],
        AttributeValue::S("v2".into())
    );
}

#[tokio::test]
async fn v5_005_ddb_stale_read_phantom_miss_on_brand_new_item() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("stale-miss");
    create_simple_table(&ddb, &table).await;

    let (st, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "dynamodb",
                "resource": table,
                "action": { "type": "staleRead", "lagMs": 5000 }
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("fresh-1".into()))
        .send()
        .await
        .unwrap();

    let ec = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("fresh-1".into()))
        .consistent_read(false)
        .send()
        .await
        .unwrap();
    assert!(ec.item().is_none(), "brand new item must phantom-miss");

    let sc = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("fresh-1".into()))
        .consistent_read(true)
        .send()
        .await
        .unwrap();
    assert!(sc.item().is_some(), "strong read must see fresh item");
}

#[tokio::test]
async fn v5_006_clock_skew_fault_returns_request_time_too_skewed() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("skew-bkt");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let (st, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "s3",
                "operation": "GetObject",
                "count": 1,
                "action": { "type": "clockSkew", "driftSeconds": 420 }
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    let (get_st, body) = srv
        .raw_http(Method::GET, &format!("/{bucket}/k1"), &[], None)
        .await
        .unwrap();
    assert_eq!(get_st, StatusCode::FORBIDDEN);
    let xml = String::from_utf8_lossy(&body);
    assert!(xml.contains("RequestTimeTooSkewed"), "got: {xml}");
}

#[tokio::test]
async fn v5_007_sqs_reorder_scrambles_standard_queue_but_preserves_fifo_order() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    let std_name = uid("std-reorder");
    let std_url = sqs
        .create_queue()
        .queue_name(&std_name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let fifo_name = format!("{}.fifo", uid("fifo-order"));
    let fifo_url = sqs
        .create_queue()
        .queue_name(&fifo_name)
        .attributes(aws_sdk_sqs::types::QueueAttributeName::FifoQueue, "true")
        .attributes(
            aws_sdk_sqs::types::QueueAttributeName::ContentBasedDeduplication,
            "true",
        )
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    for body in ["m1", "m2", "m3"] {
        sqs.send_message()
            .queue_url(&std_url)
            .message_body(body)
            .send()
            .await
            .unwrap();
        sqs.send_message()
            .queue_url(&fifo_url)
            .message_group_id("g1")
            .message_body(body)
            .send()
            .await
            .unwrap();
    }

    let (st, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "sqs",
                "action": { "type": "sqsReorder" }
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    let std_recv = sqs
        .receive_message()
        .queue_url(&std_url)
        .max_number_of_messages(10)
        .send()
        .await
        .unwrap();
    let std_bodies: Vec<&str> = std_recv
        .messages()
        .iter()
        .filter_map(|m| m.body())
        .collect();
    assert_eq!(std_bodies, vec!["m3", "m2", "m1"]);

    let mut fifo_bodies = Vec::new();
    for _ in 0..3 {
        let fifo_recv = sqs
            .receive_message()
            .queue_url(&fifo_url)
            .max_number_of_messages(1)
            .send()
            .await
            .unwrap();
        assert_eq!(fifo_recv.messages().len(), 1);
        let msg = &fifo_recv.messages()[0];
        fifo_bodies.push(msg.body().unwrap().to_owned());
        sqs.delete_message()
            .queue_url(&fifo_url)
            .receipt_handle(msg.receipt_handle().unwrap())
            .send()
            .await
            .unwrap();
    }
    assert_eq!(fifo_bodies, vec!["m1", "m2", "m3"]);
}

#[tokio::test]
async fn v5_008_chaos_resilience_scorecard_tracks_faults_stale_reads_and_resets() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("score-tbl");
    create_simple_table(&ddb, &table).await;

    // Install PostExecution error + trigger it once.
    let (st, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "dynamodb",
                "operation": "PutItem",
                "phase": "postExecution",
                "count": 1,
                "action": {
                    "type": "error",
                    "code": "InternalServerError",
                    "statusCode": 500
                }
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    let _ = ddb
        .put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("k1".into()))
        .send()
        .await;

    let (sc_st, card) = srv
        .control_json(Method::GET, "/_rustack/chaos/scorecard", None)
        .await;
    assert_eq!(sc_st, StatusCode::OK);
    assert!(card["totalRequests"].as_u64().unwrap() >= 2);
    assert_eq!(card["faultInjectedRequests"], 1);
    assert_eq!(card["postExecutionFaults"], 1);
    assert!(card["resilienceScore"].as_u64().unwrap() <= 100);
    assert!(card["grade"].as_str().is_some());

    // Reset scorecard zeroes counters cleanly.
    let (rst_st, _) = srv
        .control_json(Method::POST, "/_rustack/chaos/scorecard/reset", None)
        .await;
    assert_eq!(rst_st, StatusCode::OK);

    let (_, after) = srv
        .control_json(Method::GET, "/_rustack/chaos/scorecard", None)
        .await;
    assert_eq!(after["totalRequests"], 0);
    assert_eq!(after["faultInjectedRequests"], 0);
    assert_eq!(after["postExecutionFaults"], 0);
}
