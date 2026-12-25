use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::harness::{TestServer, uid};

#[tokio::test]
async fn v5_020_ddb_cached_expressions_execute_consistently_across_repeated_updates_and_queries() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("ast-cache-tbl");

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
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("sk")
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
        .key_schema(
            KeySchemaElement::builder()
                .attribute_name("sk")
                .key_type(KeyType::Range)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    // Repeat identical condition + update expressions 30 times with distinct values
    // (exercises AST compilation cache hits on PutItem, UpdateItem, Query, Projection).
    for i in 0..30_u32 {
        let sk = format!("item-{i:03}");
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S("tenant-1".to_owned()))
            .item("sk", AttributeValue::S(sk.clone()))
            .item("cnt", AttributeValue::N(i.to_string()))
            .item("secret", AttributeValue::S("hidden".to_owned()))
            .condition_expression("attribute_not_exists(pk)")
            .send()
            .await
            .unwrap();

        ddb.update_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("tenant-1".to_owned()))
            .key("sk", AttributeValue::S(sk))
            .update_expression("SET #cnt = #cnt + :inc")
            .condition_expression("#cnt >= :min")
            .expression_attribute_names("#cnt", "cnt")
            .expression_attribute_values(":inc", AttributeValue::N("10".to_owned()))
            .expression_attribute_values(":min", AttributeValue::N("0".to_owned()))
            .send()
            .await
            .unwrap();
    }

    let q = ddb
        .query()
        .table_name(&table)
        .key_condition_expression("pk = :p AND begins_with(sk, :prefix)")
        .filter_expression("#cnt >= :floor")
        .projection_expression("pk, sk, #cnt")
        .expression_attribute_names("#cnt", "cnt")
        .expression_attribute_values(":p", AttributeValue::S("tenant-1".to_owned()))
        .expression_attribute_values(":prefix", AttributeValue::S("item-".to_owned()))
        .expression_attribute_values(":floor", AttributeValue::N("25".to_owned()))
        .send()
        .await
        .unwrap();

    // Items with initial i in 15..30 have cnt in 25..40 => 15 matching items.
    assert_eq!(q.items().len(), 15);
    for item in q.items() {
        assert!(item.contains_key("cnt"));
        assert!(!item.contains_key("secret"), "projection must omit secret");
    }
}

#[tokio::test]
async fn v5_021_bedrock_runtime_invoke_converse_stream_and_programmable_chaos_rules() {
    let srv = TestServer::spawn().await;

    // 1. Install a deterministic rule matching Claude + prompt substring "order".
    let (st, raw) = srv
        .raw_http(
            Method::POST,
            "/_rustack/bedrock/rules",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "modelPattern": "anthropic.claude",
                    "promptContains": "order",
                    "responseText": "Order #42 confirmed deterministically",
                    "stopReason": "end_turn"
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let rule: Value = serde_json::from_slice(&raw).unwrap();
    assert!(rule["id"].as_str().is_some());

    // 2. InvokeModel (`POST /model/{modelId}/invoke`) returns Anthropic Claude format.
    let (st, raw) = srv
        .raw_http(
            Method::POST,
            "/model/anthropic.claude-3-5-sonnet-20241022-v2%3A0/invoke",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "anthropic_version": "bedrock-2023-05-31",
                    "max_tokens": 256,
                    "messages": [{ "role": "user", "content": "Check my order status" }]
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let inv: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(
        inv["content"][0]["text"],
        "Order #42 confirmed deterministically"
    );
    assert_eq!(inv["stop_reason"], "end_turn");

    // 3. Converse (`POST /model/{modelId}/converse`) returns Bedrock Converse JSON.
    let (st, raw) = srv
        .raw_http(
            Method::POST,
            "/model/anthropic.claude-3-5-sonnet-20241022-v2:0/converse",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "messages": [{
                        "role": "user",
                        "content": [{ "text": "Where is my order?" }]
                    }]
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let conv: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(
        conv["output"]["message"]["content"][0]["text"],
        "Order #42 confirmed deterministically"
    );
    assert_eq!(conv["stopReason"], "end_turn");
    assert!(conv["usage"]["totalTokens"].as_u64().unwrap() >= 2);

    // 4. ConverseStream returns valid AWS EventStream binary frames with messageStart..metadata.
    let (st, hdrs, raw) = srv
        .raw_http_with_headers(
            Method::POST,
            "/model/anthropic.claude-3-5-sonnet-20241022-v2:0/converse-stream",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "messages": [{
                        "role": "user",
                        "content": [{ "text": "Stream my order details" }]
                    }]
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        hdrs.get("content-type").and_then(|v| v.to_str().ok()),
        Some("application/vnd.amazon.eventstream")
    );
    let raw_lossy = String::from_utf8_lossy(&raw);
    assert!(raw_lossy.contains("messageStart"));
    assert!(raw_lossy.contains("contentBlockDelta"));
    assert!(raw_lossy.contains("Order "));
    assert!(raw_lossy.contains("#42 "));
    assert!(raw_lossy.contains("deterministically"));
    assert!(raw_lossy.contains("messageStop"));
    assert!(raw_lossy.contains("metadata"));

    // 5. Install Bedrock throttle chaos rule -> 429 ThrottlingException!
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/bedrock/rules",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "modelPattern": "amazon.nova",
                    "throttle": true
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let (st, hdrs, _) = srv
        .raw_http_with_headers(
            Method::POST,
            "/model/amazon.nova-pro-v1:0/converse",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "messages": [{ "role": "user", "content": [{ "text": "hello" }] }]
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        hdrs.get("x-amzn-errortype").and_then(|v| v.to_str().ok()),
        Some("ThrottlingException")
    );

    // 6. Install stream-truncation rule -> omits messageStop/metadata for client recovery testing!
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/bedrock/rules",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "modelPattern": "meta.llama",
                    "responseText": "alpha beta gamma delta",
                    "truncateStream": true
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let (st, raw) = srv
        .raw_http(
            Method::POST,
            "/model/meta.llama3-70b-instruct-v1:0/converse-stream",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "messages": [{ "role": "user", "content": [{ "text": "go" }] }]
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let truncated = String::from_utf8_lossy(&raw);
    assert!(truncated.contains("contentBlockDelta"));
    assert!(
        !truncated.contains("messageStop"),
        "stream must truncate before messageStop"
    );

    // 7. Full lifecycle closure: health, lifecycle report, and admin/reset!
    let (st, raw) = srv
        .raw_http(Method::GET, "/_rustack/lifecycle", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let report: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(report["closed"], Value::Bool(true), "gaps: {report}");
    assert!(report["closureGaps"].as_array().unwrap().is_empty());

    let (st, _) = srv
        .raw_http(Method::POST, "/_rustack/admin/reset", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let (st, raw) = srv
        .raw_http(Method::GET, "/_rustack/bedrock/rules", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let snap: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(snap["totalInvocations"].as_u64().unwrap(), 0);
    assert!(snap["rules"].as_array().unwrap().is_empty());
}
