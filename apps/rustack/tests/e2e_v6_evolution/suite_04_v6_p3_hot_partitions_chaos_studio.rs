use std::collections::HashMap;

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use aws_sdk_sqs::types::QueueAttributeName;
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::harness::{TestServer, uid};

#[tokio::test]
async fn v6_010_ddb_hot_partition_physics_throttles_only_hot_key_and_reports_hot_partitions_api() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("v6-hot-pk");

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

    // Freeze SimClock so token buckets never refill between writes.
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/clock/freeze",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "epochMs": 1_800_000_000_000_i64 }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    // Configure strict per-partition DynamoDB WCU budget (2 WCU/s, 1s burst = 2 tokens per PK).
    let (st, _) = srv
        .raw_http(
            Method::PUT,
            "/_rustack/physics",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "profile": "instant",
                    "ddbPartitionWcuPerSec": 2.0,
                    "ddbPartitionRcuPerSec": 0.0,
                    "ddbBurstSeconds": 1.0,
                    "ddbEventualConsistencyMs": 0,
                    "s3PrefixWritePerSec": 0.0,
                    "s3PrefixReadPerSec": 0.0,
                    "ddbBaseLatencyUs": 0,
                    "ddbJitterUs": 0,
                    "s3BaseLatencyUs": 0,
                    "s3JitterUs": 0
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    // First 2 writes to pk="hot" consume the 2 burst tokens and succeed.
    for i in 0..2 {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S("hot".to_owned()))
            .item("seq", AttributeValue::N(i.to_string()))
            .send()
            .await
            .expect("first two writes within partition WCU budget must succeed");
    }

    // 3rd write to pk="hot" exceeds per-partition WCU and MUST throttle.
    let hot_err = ddb
        .put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("hot".to_owned()))
        .item("seq", AttributeValue::N("2".to_owned()))
        .send()
        .await
        .expect_err(
            "3rd write to hot partition must trigger ProvisionedThroughputExceededException",
        );
    assert!(
        format!("{hot_err:?}").contains("ProvisionedThroughputExceededException"),
        "expected ProvisionedThroughputExceededException, got {hot_err:?}"
    );

    // Meanwhile, a cold partition pk="cold" has its own independent bucket and MUST succeed!
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("cold".to_owned()))
        .item("seq", AttributeValue::N("0".to_owned()))
        .send()
        .await
        .expect("cold partition must not be throttled by hot partition");

    // Verify dedicated GET /_rustack/physics/hot-partitions API surfaces the exact hot key.
    let (st, raw) = srv
        .raw_http(
            Method::GET,
            "/_rustack/physics/hot-partitions?limit=10",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let report: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(report["active"], true);
    assert!(
        report["throttledTotal"].as_u64().unwrap_or(0) >= 1,
        "throttledTotal must reflect hot partition throttle: {report}"
    );
    let hot_list = report["hotPartitions"].as_array().unwrap();
    let hot_entry = hot_list
        .iter()
        .find(|e| {
            e["bucketKey"]
                .as_str()
                .is_some_and(|k| k.contains(&table) && k.ends_with(":hot"))
        })
        .expect("hot partition entry must be reported by /_rustack/physics/hot-partitions");
    assert!(
        hot_entry["throttled"].as_u64().unwrap_or(0) >= 1,
        "hot partition throttled counter must be >= 1: {hot_entry}"
    );
    assert!(
        hot_entry["requests"].as_u64().unwrap_or(0) >= 3,
        "hot partition requests counter must be >= 3: {hot_entry}"
    );
}

#[tokio::test]
async fn v6_011_sqs_poison_pill_dlq_and_start_message_move_task_redrive_recovery() {
    let srv = TestServer::spawn_with(&["--enable-faults"], &[]).await;
    let sqs = srv.sqs();

    let dlq_name = uid("v6-dlq");
    let src_name = uid("v6-src");
    let dlq_url = sqs
        .create_queue()
        .queue_name(&dlq_name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let dlq_arn = format!("arn:aws:sqs:us-east-1:000000000000:{dlq_name}");
    let src_arn = format!("arn:aws:sqs:us-east-1:000000000000:{src_name}");

    let mut attrs = HashMap::new();
    attrs.insert(
        QueueAttributeName::RedrivePolicy,
        json!({ "deadLetterTargetArn": dlq_arn, "maxReceiveCount": "1" }).to_string(),
    );
    attrs.insert(QueueAttributeName::VisibilityTimeout, "10".to_owned());
    let src_url = sqs
        .create_queue()
        .queue_name(&src_name)
        .set_attributes(Some(attrs))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    // Send a legitimate message, then inject a PoisonPill chaos rule so consumer cannot parse/ack
    // it.
    sqs.send_message()
        .queue_url(&src_url)
        .message_body(r#"{"orderId":"ord-v6-42","amount":199}"#)
        .send()
        .await
        .unwrap();

    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "service": "sqs",
                    "operation": "ReceiveMessage",
                    "probability": 1.0,
                    "action": {
                        "type": "poisonPill",
                        "corruptBody": "{malformed-poison-json"
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    // Consumer receives poisoned payload, refuses to delete it.
    let poisoned = sqs
        .receive_message()
        .queue_url(&src_url)
        .send()
        .await
        .unwrap();
    assert_eq!(poisoned.messages().len(), 1);
    assert_eq!(
        poisoned.messages()[0].body(),
        Some("{malformed-poison-json")
    );

    // Clear the chaos fault, advance SimClock past VisibilityTimeout -> next poll moves message to
    // DLQ.
    let (st, _) = srv
        .raw_http(Method::DELETE, "/_rustack/faults", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    srv.advance_clock(15, false).await;

    let empty_src = sqs
        .receive_message()
        .queue_url(&src_url)
        .send()
        .await
        .unwrap();
    assert_eq!(
        empty_src.messages().len(),
        0,
        "exceeding maxReceiveCount=1 must move message to DLQ"
    );

    // Trigger DLQ redrive via StartMessageMoveTask back into the source queue.
    let (st, move_resp) = srv
        .json_rpc(
            "AmazonSQS.StartMessageMoveTask",
            &json!({
                "SourceArn": dlq_arn,
                "DestinationArn": src_arn
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(move_resp["TaskHandle"].as_str().is_some());

    let (st, list_resp) = srv
        .json_rpc(
            "AmazonSQS.ListMessageMoveTasks",
            &json!({ "SourceArn": dlq_arn }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(list_resp["Results"][0]["Status"], "COMPLETED");

    // Verify original message payload is recovered in the source queue and DLQ is empty.
    let recovered = sqs
        .receive_message()
        .queue_url(&src_url)
        .send()
        .await
        .unwrap();
    assert_eq!(recovered.messages().len(), 1);
    assert_eq!(
        recovered.messages()[0].body(),
        Some(r#"{"orderId":"ord-v6-42","amount":199}"#)
    );
    let dlq_remaining = sqs
        .receive_message()
        .queue_url(&dlq_url)
        .send()
        .await
        .unwrap();
    assert_eq!(dlq_remaining.messages().len(), 0);
}

#[tokio::test]
async fn v6_012_chaos_studio_inspector_ui_serves_scorecard_fis_bedrock_and_hot_partitions() {
    let srv = TestServer::spawn().await;

    let (st, body) = srv
        .raw_http(Method::GET, "/_rustack/ui", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let html = String::from_utf8(body.to_vec()).unwrap();

    for marker in [
        "Chaos Studio",
        "/_rustack/chaos/scorecard",
        "/_rustack/physics/hot-partitions",
        "/_rustack/bedrock/rules",
        "/experiments",
        "dependencyOutage",
        "poisonPill",
        "sqsLeaseExpiryRace",
        "postExecution",
        "rampUp",
        "width: 100%",
    ] {
        assert!(
            html.contains(marker),
            "Chaos Studio Inspector UI HTML must include '{marker}'"
        );
    }
}
