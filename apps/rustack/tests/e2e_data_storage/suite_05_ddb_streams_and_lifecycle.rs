//! Suite 05: DynamoDB Streams & Table Lifecycle (`e2e_589` – `e2e_609`, 21 tests).

use std::collections::HashSet;

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    PointInTimeRecoverySpecification, Put, PutRequest, ScalarAttributeType, StreamSpecification,
    StreamViewType, TimeToLiveSpecification, TransactWriteItem, WriteRequest,
};
use http::StatusCode;
use serde_json::{Value, json};

use crate::harness::{TestServer, uid};

async fn create_stream_table(
    ddb: &aws_sdk_dynamodb::Client,
    name: &str,
    view_type: StreamViewType,
) -> String {
    let created = ddb
        .create_table()
        .table_name(name)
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
        .stream_specification(
            StreamSpecification::builder()
                .stream_enabled(true)
                .stream_view_type(view_type)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("create_stream_table");

    created
        .table_description()
        .unwrap()
        .latest_stream_arn()
        .expect("stream arn")
        .to_owned()
}

async fn get_first_shard_id(srv: &TestServer, stream_arn: &str) -> String {
    let (st, desc) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.DescribeStream",
            &json!({ "StreamArn": stream_arn }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "DescribeStream failed: {desc}");
    desc["StreamDescription"]["Shards"][0]["ShardId"]
        .as_str()
        .expect("shard id")
        .to_owned()
}

async fn get_shard_iterator(
    srv: &TestServer,
    stream_arn: &str,
    shard_id: &str,
    iter_type: &str,
    seq: Option<&str>,
) -> String {
    let mut payload = json!({
        "StreamArn": stream_arn,
        "ShardId": shard_id,
        "ShardIteratorType": iter_type,
    });
    if let Some(s) = seq {
        payload["SequenceNumber"] = json!(s);
    }
    let (st, resp) = srv
        .json_rpc("DynamoDBStreams_20120810.GetShardIterator", &payload)
        .await;
    assert_eq!(st, StatusCode::OK, "GetShardIterator failed: {resp}");
    resp["ShardIterator"].as_str().unwrap().to_owned()
}

async fn get_records(srv: &TestServer, iter: &str, limit: Option<usize>) -> Value {
    let mut payload = json!({ "ShardIterator": iter });
    if let Some(l) = limit {
        payload["Limit"] = json!(l);
    }
    let (st, resp) = srv
        .json_rpc("DynamoDBStreams_20120810.GetRecords", &payload)
        .await;
    assert_eq!(st, StatusCode::OK, "GetRecords failed: {resp}");
    resp
}

#[tokio::test]
async fn e2e_589_ddb_stream_view_type_keys_only() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("str-ko");
    let arn = create_stream_table(&ddb, &table, StreamViewType::KeysOnly).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("k1".into()))
        .item("v", AttributeValue::S("v1".into()))
        .send()
        .await
        .unwrap();
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k1".into()))
        .update_expression("SET v = :v2")
        .expression_attribute_values(":v2", AttributeValue::S("v2".into()))
        .send()
        .await
        .unwrap();
    ddb.delete_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k1".into()))
        .send()
        .await
        .unwrap();

    let shard = get_first_shard_id(&srv, &arn).await;
    let iter = get_shard_iterator(&srv, &arn, &shard, "TRIM_HORIZON", None).await;
    let recs = get_records(&srv, &iter, None).await;
    let list = recs["Records"].as_array().unwrap();
    assert_eq!(list.len(), 3);
    for r in list {
        assert_eq!(r["dynamodb"]["Keys"]["pk"]["S"], "k1");
        assert!(r["dynamodb"].get("NewImage").is_none());
        assert!(r["dynamodb"].get("OldImage").is_none());
    }
}

#[tokio::test]
async fn e2e_590_ddb_stream_view_type_new_image() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("str-new");
    let arn = create_stream_table(&ddb, &table, StreamViewType::NewImage).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("k1".into()))
        .item("v", AttributeValue::S("v1".into()))
        .send()
        .await
        .unwrap();
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k1".into()))
        .update_expression("SET v = :v2")
        .expression_attribute_values(":v2", AttributeValue::S("v2".into()))
        .send()
        .await
        .unwrap();
    ddb.delete_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k1".into()))
        .send()
        .await
        .unwrap();

    let shard = get_first_shard_id(&srv, &arn).await;
    let iter = get_shard_iterator(&srv, &arn, &shard, "TRIM_HORIZON", None).await;
    let recs = get_records(&srv, &iter, None).await;
    let list = recs["Records"].as_array().unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(list[0]["dynamodb"]["NewImage"]["v"]["S"], "v1");
    assert!(list[0]["dynamodb"].get("OldImage").is_none());
    assert_eq!(list[1]["dynamodb"]["NewImage"]["v"]["S"], "v2");
    assert!(list[1]["dynamodb"].get("OldImage").is_none());
    assert!(list[2]["dynamodb"].get("NewImage").is_none());
    assert!(list[2]["dynamodb"].get("OldImage").is_none());
}

#[tokio::test]
async fn e2e_591_ddb_stream_view_type_old_image() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("str-old");
    let arn = create_stream_table(&ddb, &table, StreamViewType::OldImage).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("k1".into()))
        .item("v", AttributeValue::S("v1".into()))
        .send()
        .await
        .unwrap();
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k1".into()))
        .update_expression("SET v = :v2")
        .expression_attribute_values(":v2", AttributeValue::S("v2".into()))
        .send()
        .await
        .unwrap();
    ddb.delete_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k1".into()))
        .send()
        .await
        .unwrap();

    let shard = get_first_shard_id(&srv, &arn).await;
    let iter = get_shard_iterator(&srv, &arn, &shard, "TRIM_HORIZON", None).await;
    let recs = get_records(&srv, &iter, None).await;
    let list = recs["Records"].as_array().unwrap();
    assert_eq!(list.len(), 3);
    // INSERT has no OldImage
    assert!(list[0]["dynamodb"].get("OldImage").is_none());
    assert!(list[0]["dynamodb"].get("NewImage").is_none());
    // MODIFY has OldImage=v1, no NewImage
    assert_eq!(list[1]["dynamodb"]["OldImage"]["v"]["S"], "v1");
    assert!(list[1]["dynamodb"].get("NewImage").is_none());
    // REMOVE has OldImage=v2, no NewImage
    assert_eq!(list[2]["dynamodb"]["OldImage"]["v"]["S"], "v2");
    assert!(list[2]["dynamodb"].get("NewImage").is_none());
}

#[tokio::test]
async fn e2e_592_ddb_stream_view_type_new_and_old_images() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("str-both");
    let arn = create_stream_table(&ddb, &table, StreamViewType::NewAndOldImages).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("k1".into()))
        .item("v", AttributeValue::S("v1".into()))
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("k1".into()))
        .item("v", AttributeValue::S("v2".into()))
        .send()
        .await
        .unwrap();
    ddb.delete_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k1".into()))
        .send()
        .await
        .unwrap();

    let shard = get_first_shard_id(&srv, &arn).await;
    let iter = get_shard_iterator(&srv, &arn, &shard, "TRIM_HORIZON", None).await;
    let recs = get_records(&srv, &iter, None).await;
    let list = recs["Records"].as_array().unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(list[0]["eventName"], "INSERT");
    assert_eq!(list[0]["dynamodb"]["NewImage"]["v"]["S"], "v1");
    assert!(list[0]["dynamodb"].get("OldImage").is_none());

    assert_eq!(list[1]["eventName"], "MODIFY");
    assert_eq!(list[1]["dynamodb"]["OldImage"]["v"]["S"], "v1");
    assert_eq!(list[1]["dynamodb"]["NewImage"]["v"]["S"], "v2");

    assert_eq!(list[2]["eventName"], "REMOVE");
    assert_eq!(list[2]["dynamodb"]["OldImage"]["v"]["S"], "v2");
    assert!(list[2]["dynamodb"].get("NewImage").is_none());
}

#[tokio::test]
async fn e2e_593_ddb_stream_event_sequence_insert_modify_remove_order() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("str-seq");
    let arn = create_stream_table(&ddb, &table, StreamViewType::NewAndOldImages).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("k".into()))
        .item("n", AttributeValue::N("1".into()))
        .send()
        .await
        .unwrap();
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k".into()))
        .update_expression("SET n = :n")
        .expression_attribute_values(":n", AttributeValue::N("2".into()))
        .send()
        .await
        .unwrap();
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k".into()))
        .update_expression("SET n = :n")
        .expression_attribute_values(":n", AttributeValue::N("3".into()))
        .send()
        .await
        .unwrap();
    ddb.delete_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k".into()))
        .send()
        .await
        .unwrap();

    let shard = get_first_shard_id(&srv, &arn).await;
    let iter = get_shard_iterator(&srv, &arn, &shard, "TRIM_HORIZON", None).await;
    let recs = get_records(&srv, &iter, None).await;
    let list = recs["Records"].as_array().unwrap();
    let events: Vec<&str> = list
        .iter()
        .map(|r| r["eventName"].as_str().unwrap())
        .collect();
    assert_eq!(events, vec!["INSERT", "MODIFY", "MODIFY", "REMOVE"]);

    let seqs: Vec<&str> = list
        .iter()
        .map(|r| r["dynamodb"]["SequenceNumber"].as_str().unwrap())
        .collect();
    for pair in seqs.windows(2) {
        assert!(
            pair[0] < pair[1],
            "sequence numbers must strictly increase: {} vs {}",
            pair[0],
            pair[1]
        );
    }
}

#[tokio::test]
async fn e2e_594_ddb_stream_iterator_trim_horizon_vs_latest() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("str-lat");
    let arn = create_stream_table(&ddb, &table, StreamViewType::NewImage).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("before".into()))
        .send()
        .await
        .unwrap();

    let shard = get_first_shard_id(&srv, &arn).await;
    let latest_iter = get_shard_iterator(&srv, &arn, &shard, "LATEST", None).await;

    // Write after obtaining LATEST iterator
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("after".into()))
        .send()
        .await
        .unwrap();

    let from_latest = get_records(&srv, &latest_iter, None).await;
    let latest_recs = from_latest["Records"].as_array().unwrap();
    assert_eq!(latest_recs.len(), 1);
    assert_eq!(latest_recs[0]["dynamodb"]["Keys"]["pk"]["S"], "after");

    let trim_iter = get_shard_iterator(&srv, &arn, &shard, "TRIM_HORIZON", None).await;
    let from_trim = get_records(&srv, &trim_iter, None).await;
    assert_eq!(from_trim["Records"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn e2e_595_ddb_stream_iterator_at_sequence_number() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("str-atseq");
    let arn = create_stream_table(&ddb, &table, StreamViewType::KeysOnly).await;

    for k in ["k1", "k2", "k3"] {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(k.into()))
            .send()
            .await
            .unwrap();
    }

    let shard = get_first_shard_id(&srv, &arn).await;
    let trim = get_shard_iterator(&srv, &arn, &shard, "TRIM_HORIZON", None).await;
    let all = get_records(&srv, &trim, None).await;
    let seq2 = all["Records"][1]["dynamodb"]["SequenceNumber"]
        .as_str()
        .unwrap();

    let at_iter = get_shard_iterator(&srv, &arn, &shard, "AT_SEQUENCE_NUMBER", Some(seq2)).await;
    let sliced = get_records(&srv, &at_iter, None).await;
    let keys: Vec<&str> = sliced["Records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["dynamodb"]["Keys"]["pk"]["S"].as_str().unwrap())
        .collect();
    assert_eq!(keys, vec!["k2", "k3"]);
}

#[tokio::test]
async fn e2e_596_ddb_stream_iterator_after_sequence_number() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("str-aftseq");
    let arn = create_stream_table(&ddb, &table, StreamViewType::KeysOnly).await;

    for k in ["a", "b", "c"] {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(k.into()))
            .send()
            .await
            .unwrap();
    }

    let shard = get_first_shard_id(&srv, &arn).await;
    let trim = get_shard_iterator(&srv, &arn, &shard, "TRIM_HORIZON", None).await;
    let all = get_records(&srv, &trim, None).await;
    let seq1 = all["Records"][0]["dynamodb"]["SequenceNumber"]
        .as_str()
        .unwrap();

    let after_iter =
        get_shard_iterator(&srv, &arn, &shard, "AFTER_SEQUENCE_NUMBER", Some(seq1)).await;
    let sliced = get_records(&srv, &after_iter, None).await;
    let keys: Vec<&str> = sliced["Records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["dynamodb"]["Keys"]["pk"]["S"].as_str().unwrap())
        .collect();
    assert_eq!(keys, vec!["b", "c"]);
}

#[tokio::test]
async fn e2e_597_ddb_stream_get_records_limit_and_iterator_chaining() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("str-limit");
    let arn = create_stream_table(&ddb, &table, StreamViewType::KeysOnly).await;

    for i in 0..5 {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(format!("k{i}")))
            .send()
            .await
            .unwrap();
    }

    let shard = get_first_shard_id(&srv, &arn).await;
    let mut iter = get_shard_iterator(&srv, &arn, &shard, "TRIM_HORIZON", None).await;
    let mut collected = Vec::new();
    for _ in 0..3 {
        let resp = get_records(&srv, &iter, Some(2)).await;
        let recs = resp["Records"].as_array().unwrap();
        for r in recs {
            collected.push(
                r["dynamodb"]["Keys"]["pk"]["S"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
        }
        iter = resp["NextShardIterator"].as_str().unwrap().to_owned();
    }
    assert_eq!(collected, vec!["k0", "k1", "k2", "k3", "k4"]);

    // Fourth poll at tail returns empty batch (Records may be omitted when empty)
    let tail = get_records(&srv, &iter, Some(2)).await;
    assert_eq!(
        tail.get("Records")
            .and_then(|v| v.as_array())
            .map_or(0, Vec::len),
        0
    );
}

#[tokio::test]
async fn e2e_598_ddb_stream_describe_stream_metadata_and_exclusive_start_shard() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("str-desc");
    let arn = create_stream_table(&ddb, &table, StreamViewType::NewAndOldImages).await;

    let (st, desc) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.DescribeStream",
            &json!({ "StreamArn": arn }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let sd = &desc["StreamDescription"];
    assert_eq!(sd["StreamStatus"], "ENABLED");
    assert_eq!(sd["StreamViewType"], "NEW_AND_OLD_IMAGES");
    assert_eq!(sd["TableName"], table);
    let shard_id = sd["Shards"][0]["ShardId"].as_str().unwrap();

    // ExclusiveStartShardId equal to the only shard yields empty Shards
    let (st2, desc2) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.DescribeStream",
            &json!({ "StreamArn": arn, "ExclusiveStartShardId": shard_id }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(
        desc2["StreamDescription"]
            .get("Shards")
            .and_then(|v| v.as_array())
            .map_or(0, Vec::len),
        0
    );
}

#[tokio::test]
async fn e2e_599_ddb_stream_list_streams_pagination_and_table_filter() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let mut expected_arns = HashSet::new();
    let mut target_table = String::new();
    let mut target_arn = String::new();

    for i in 0..4 {
        let t = uid(&format!("ls-t{i}"));
        let arn = create_stream_table(&ddb, &t, StreamViewType::KeysOnly).await;
        if i == 1 {
            target_table.clone_from(&t);
            target_arn.clone_from(&arn);
        }
        expected_arns.insert(arn);
    }

    // Paginate ListStreams with Limit=2
    let mut seen = HashSet::new();
    let mut start_arn: Option<String> = None;
    let mut pages = 0;
    loop {
        pages += 1;
        let mut req = json!({ "Limit": 2 });
        if let Some(ref sa) = start_arn {
            req["ExclusiveStartStreamArn"] = json!(sa);
        }
        let (st, resp) = srv
            .json_rpc("DynamoDBStreams_20120810.ListStreams", &req)
            .await;
        assert_eq!(st, StatusCode::OK);
        for s in resp["Streams"].as_array().unwrap() {
            seen.insert(s["StreamArn"].as_str().unwrap().to_owned());
        }
        start_arn = resp["LastEvaluatedStreamArn"].as_str().map(str::to_owned);
        if start_arn.is_none() {
            break;
        }
    }
    assert!(pages >= 2);
    assert_eq!(seen, expected_arns);

    // Filter by TableName
    let (st_f, filtered) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.ListStreams",
            &json!({ "TableName": target_table }),
        )
        .await;
    assert_eq!(st_f, StatusCode::OK);
    let streams = filtered["Streams"].as_array().unwrap();
    assert_eq!(streams.len(), 1);
    assert_eq!(streams[0]["StreamArn"], target_arn);
}

#[tokio::test]
async fn e2e_600_ddb_stream_ttl_reap_emits_remove_with_user_identity() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("str-ttl");
    let arn = create_stream_table(&ddb, &table, StreamViewType::NewAndOldImages).await;

    ddb.update_time_to_live()
        .table_name(&table)
        .time_to_live_specification(
            TimeToLiveSpecification::builder()
                .enabled(true)
                .attribute_name("expires_at")
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("enable TTL");

    // Insert item with TTL 60 seconds in the future from current SimClock
    let (_, clock) = srv
        .control_json(http::Method::GET, "/_rustack/clock", None)
        .await;
    let now_secs = clock["epochSeconds"].as_i64().unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    });
    let exp = now_secs + 60;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("ephemeral".into()))
        .item("expires_at", AttributeValue::N(exp.to_string()))
        .send()
        .await
        .unwrap();

    // Advance SimClock by 120s and trigger TTL reap
    srv.advance_clock(120, true).await;

    let shard = get_first_shard_id(&srv, &arn).await;
    let iter = get_shard_iterator(&srv, &arn, &shard, "TRIM_HORIZON", None).await;
    let recs = get_records(&srv, &iter, None).await;
    let list = recs["Records"].as_array().unwrap();
    let remove = list
        .iter()
        .find(|r| r["eventName"] == "REMOVE")
        .expect("TTL REMOVE record");
    assert_eq!(remove["userIdentity"]["Type"], "Service");
    assert_eq!(
        remove["userIdentity"]["PrincipalId"],
        "dynamodb.amazonaws.com"
    );
    assert_eq!(remove["dynamodb"]["OldImage"]["pk"]["S"], "ephemeral");
}

#[tokio::test]
async fn e2e_601_ddb_stream_enable_and_disable_via_update_table() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("str-toggle");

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

    // Enable stream via UpdateTable
    let enabled = ddb
        .update_table()
        .table_name(&table)
        .stream_specification(
            StreamSpecification::builder()
                .stream_enabled(true)
                .stream_view_type(StreamViewType::NewImage)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("enable stream");
    let arn = enabled
        .table_description()
        .unwrap()
        .latest_stream_arn()
        .expect("stream arn after enable")
        .to_owned();

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("ev1".into()))
        .send()
        .await
        .unwrap();

    let shard = get_first_shard_id(&srv, &arn).await;
    let iter = get_shard_iterator(&srv, &arn, &shard, "TRIM_HORIZON", None).await;
    let recs = get_records(&srv, &iter, None).await;
    assert_eq!(recs["Records"].as_array().unwrap().len(), 1);

    // Disable stream via UpdateTable
    ddb.update_table()
        .table_name(&table)
        .stream_specification(
            StreamSpecification::builder()
                .stream_enabled(false)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("disable stream");

    let (st, desc) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.DescribeStream",
            &json!({ "StreamArn": arn }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(desc["StreamDescription"]["StreamStatus"], "DISABLED");
}

#[tokio::test]
async fn e2e_602_ddb_stream_transact_and_batch_writes_emit_events() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("str-tx-bw");
    let arn = create_stream_table(&ddb, &table, StreamViewType::NewImage).await;

    // BatchWriteItem emits 2 INSERTs
    ddb.batch_write_item()
        .request_items(
            &table,
            vec![
                WriteRequest::builder()
                    .put_request(
                        PutRequest::builder()
                            .item("pk", AttributeValue::S("b1".into()))
                            .build()
                            .unwrap(),
                    )
                    .build(),
                WriteRequest::builder()
                    .put_request(
                        PutRequest::builder()
                            .item("pk", AttributeValue::S("b2".into()))
                            .build()
                            .unwrap(),
                    )
                    .build(),
            ],
        )
        .send()
        .await
        .unwrap();

    // Rolled-back TransactWriteItems must emit ZERO records
    let _ = ddb
        .transact_write_items()
        .transact_items(
            TransactWriteItem::builder()
                .put(
                    Put::builder()
                        .table_name(&table)
                        .item("pk", AttributeValue::S("ghost".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .transact_items(
            TransactWriteItem::builder()
                .put(
                    Put::builder()
                        .table_name(&table)
                        .item("pk", AttributeValue::S("b1".into()))
                        .condition_expression("attribute_not_exists(pk)")
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .unwrap_err();

    // Committed TransactWriteItems emits 1 INSERT
    ddb.transact_write_items()
        .transact_items(
            TransactWriteItem::builder()
                .put(
                    Put::builder()
                        .table_name(&table)
                        .item("pk", AttributeValue::S("tx1".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .unwrap();

    let shard = get_first_shard_id(&srv, &arn).await;
    let iter = get_shard_iterator(&srv, &arn, &shard, "TRIM_HORIZON", None).await;
    let recs = get_records(&srv, &iter, None).await;
    let keys: HashSet<String> = recs["Records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            r["dynamodb"]["Keys"]["pk"]["S"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(keys.len(), 3);
    assert!(keys.contains("b1"));
    assert!(keys.contains("b2"));
    assert!(keys.contains("tx1"));
    assert!(!keys.contains("ghost"));
}

#[tokio::test]
async fn e2e_603_ddb_stream_error_cases_invalid_arn_shard_iterator() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("str-err");
    let arn = create_stream_table(&ddb, &table, StreamViewType::KeysOnly).await;
    let shard = get_first_shard_id(&srv, &arn).await;

    // Unknown StreamArn
    let (st1, b1) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.DescribeStream",
            &json!({ "StreamArn": "arn:aws:dynamodb:us-east-1:000000000000:table/no/stream/0" }),
        )
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);
    assert!(
        b1["__type"]
            .as_str()
            .unwrap_or("")
            .contains("ResourceNotFoundException")
    );

    // Unknown ShardId
    let (st2, b2) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.GetShardIterator",
            &json!({
                "StreamArn": arn,
                "ShardId": "shardId-nonexistent",
                "ShardIteratorType": "TRIM_HORIZON"
            }),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
    assert!(
        b2["__type"]
            .as_str()
            .unwrap_or("")
            .contains("ResourceNotFoundException")
    );

    // Missing SequenceNumber for AT_SEQUENCE_NUMBER
    let (st3, b3) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.GetShardIterator",
            &json!({
                "StreamArn": arn,
                "ShardId": shard,
                "ShardIteratorType": "AT_SEQUENCE_NUMBER"
            }),
        )
        .await;
    assert_eq!(st3, StatusCode::BAD_REQUEST);
    assert!(
        b3["__type"]
            .as_str()
            .unwrap_or("")
            .contains("ValidationException")
    );

    // Malformed ShardIterator
    let (st4, b4) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.GetRecords",
            &json!({ "ShardIterator": "not-a-valid-iterator" }),
        )
        .await;
    assert_eq!(st4, StatusCode::BAD_REQUEST);
    assert!(
        b4["__type"]
            .as_str()
            .unwrap_or("")
            .contains("ExpiredIteratorException")
            || b4["__type"]
                .as_str()
                .unwrap_or("")
                .contains("ValidationException")
    );
}

#[tokio::test]
async fn e2e_604_ddb_describe_limits_and_describe_endpoints() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();

    let limits = ddb.describe_limits().send().await.expect("describe_limits");
    assert!(limits.account_max_read_capacity_units().unwrap_or(0) > 0);
    assert!(limits.account_max_write_capacity_units().unwrap_or(0) > 0);
    assert!(limits.table_max_read_capacity_units().unwrap_or(0) > 0);
    assert!(limits.table_max_write_capacity_units().unwrap_or(0) > 0);

    let eps = ddb
        .describe_endpoints()
        .send()
        .await
        .expect("describe_endpoints");
    assert!(!eps.endpoints().is_empty());
    assert!(!eps.endpoints()[0].address().is_empty());
    assert!(eps.endpoints()[0].cache_period_in_minutes() > 0);
}

#[tokio::test]
async fn e2e_605_ddb_list_tables_pagination_limit_and_exclusive_start() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();

    let mut created = HashSet::new();
    for i in 0..5 {
        let name = format!("pg-tbl-{i}-{}", uid("x"));
        ddb.create_table()
            .table_name(&name)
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
        created.insert(name);
    }

    let mut seen = Vec::new();
    let mut start: Option<String> = None;
    let mut pages = 0;
    loop {
        pages += 1;
        let mut req = ddb.list_tables().limit(2);
        if let Some(ref s) = start {
            req = req.exclusive_start_table_name(s);
        }
        let resp = req.send().await.unwrap();
        seen.extend(resp.table_names().iter().cloned());
        start = resp.last_evaluated_table_name().map(str::to_owned);
        if start.is_none() {
            break;
        }
    }

    assert!(pages >= 3);
    let seen_set: HashSet<String> = seen.iter().cloned().collect();
    assert_eq!(seen_set, created);
    let mut sorted = seen.clone();
    sorted.sort();
    assert_eq!(seen, sorted, "ListTables must be lexicographically sorted");
}

#[tokio::test]
async fn e2e_606_ddb_error_resource_not_found_across_operations() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let missing = uid("no-such-tbl");

    let e1 = ddb
        .describe_table()
        .table_name(&missing)
        .send()
        .await
        .unwrap_err();
    let e2 = ddb
        .delete_table()
        .table_name(&missing)
        .send()
        .await
        .unwrap_err();
    let e3 = ddb
        .get_item()
        .table_name(&missing)
        .key("pk", AttributeValue::S("x".into()))
        .send()
        .await
        .unwrap_err();
    let e4 = ddb
        .put_item()
        .table_name(&missing)
        .item("pk", AttributeValue::S("x".into()))
        .send()
        .await
        .unwrap_err();
    let e5 = ddb.scan().table_name(&missing).send().await.unwrap_err();

    for (idx, msg) in [
        format!("{e1:?}"),
        format!("{e2:?}"),
        format!("{e3:?}"),
        format!("{e4:?}"),
        format!("{e5:?}"),
    ]
    .iter()
    .enumerate()
    {
        assert!(
            msg.contains("ResourceNotFoundException"),
            "op {idx} expected ResourceNotFoundException, got {msg}"
        );
    }
}

#[tokio::test]
async fn e2e_607_ddb_error_resource_in_use_duplicate_table() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("dup-tbl");

    for attempt in 0..2 {
        let res = ddb
            .create_table()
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
            .await;
        if attempt == 0 {
            res.expect("first create succeeds");
        } else {
            let err = res.expect_err("duplicate table must fail");
            assert!(
                format!("{err:?}").contains("ResourceInUseException"),
                "expected ResourceInUseException, got {err:?}"
            );
        }
    }
}

#[tokio::test]
async fn e2e_608_ddb_error_validation_key_schema_and_type_mismatch() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("val-key");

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

    // Missing key attribute
    let e1 = ddb
        .put_item()
        .table_name(&table)
        .item("other", AttributeValue::S("v".into()))
        .send()
        .await
        .unwrap_err();
    assert!(format!("{e1:?}").contains("ValidationException"));

    // Wrong key attribute type (N instead of S)
    let e2 = ddb
        .put_item()
        .table_name(&table)
        .item("pk", AttributeValue::N("123".into()))
        .send()
        .await
        .unwrap_err();
    assert!(format!("{e2:?}").contains("ValidationException"));

    // Empty string key attribute
    let e3 = ddb
        .put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S(String::new()))
        .send()
        .await
        .unwrap_err();
    assert!(format!("{e3:?}").contains("ValidationException"));
}

#[tokio::test]
async fn e2e_609_ddb_continuous_backups_pitr_toggle_and_ttl_describe() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("pitr-ttl");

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

    // Default PITR is DISABLED
    let cb0 = ddb
        .describe_continuous_backups()
        .table_name(&table)
        .send()
        .await
        .unwrap();
    assert_eq!(
        cb0.continuous_backups_description()
            .unwrap()
            .point_in_time_recovery_description()
            .unwrap()
            .point_in_time_recovery_status()
            .unwrap()
            .as_str(),
        "DISABLED"
    );

    // Enable PITR
    ddb.update_continuous_backups()
        .table_name(&table)
        .point_in_time_recovery_specification(
            PointInTimeRecoverySpecification::builder()
                .point_in_time_recovery_enabled(true)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("enable PITR");

    let cb1 = ddb
        .describe_continuous_backups()
        .table_name(&table)
        .send()
        .await
        .unwrap();
    assert_eq!(
        cb1.continuous_backups_description()
            .unwrap()
            .point_in_time_recovery_description()
            .unwrap()
            .point_in_time_recovery_status()
            .unwrap()
            .as_str(),
        "ENABLED"
    );

    // TTL default DISABLED -> ENABLED -> DISABLED
    let ttl0 = ddb
        .describe_time_to_live()
        .table_name(&table)
        .send()
        .await
        .unwrap();
    assert_eq!(
        ttl0.time_to_live_description()
            .unwrap()
            .time_to_live_status()
            .unwrap()
            .as_str(),
        "DISABLED"
    );

    ddb.update_time_to_live()
        .table_name(&table)
        .time_to_live_specification(
            TimeToLiveSpecification::builder()
                .enabled(true)
                .attribute_name("exp")
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    let ttl1 = ddb
        .describe_time_to_live()
        .table_name(&table)
        .send()
        .await
        .unwrap();
    let td = ttl1.time_to_live_description().unwrap();
    assert_eq!(td.time_to_live_status().unwrap().as_str(), "ENABLED");
    assert_eq!(td.attribute_name(), Some("exp"));
}
