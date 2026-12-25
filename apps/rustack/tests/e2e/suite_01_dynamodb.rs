//! Suite 01: DynamoDB, DynamoDB Streams, PartiQL, TTL, Transactions & GSI Lag (8 tests).

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, GlobalSecondaryIndex, KeySchemaElement,
    KeyType, Projection, ProjectionType, Put, PutRequest, ScalarAttributeType, StreamSpecification,
    StreamViewType, TransactWriteItem, WriteRequest,
};
use http::StatusCode;
use serde_json::json;

use super::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_01_ddb_sdk_crud_and_conditional_check_failure() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("crud");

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
        .expect("create_table");

    // PutItem with attribute_not_exists succeeds first time
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("item-1".into()))
        .item("count", AttributeValue::N("10".into()))
        .condition_expression("attribute_not_exists(pk)")
        .send()
        .await
        .expect("initial put");

    // Duplicate PutItem with attribute_not_exists must fail with ConditionalCheckFailedException
    let err = ddb
        .put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("item-1".into()))
        .condition_expression("attribute_not_exists(pk)")
        .send()
        .await
        .unwrap_err();
    assert!(
        format!("{err:?}").contains("ConditionalCheckFailed"),
        "expected ConditionalCheckFailed, got {err:?}"
    );

    // UpdateItem atomic increment + GetItem verification
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("item-1".into()))
        .update_expression("SET #c = #c + :inc, #tag = :t")
        .expression_attribute_names("#c", "count")
        .expression_attribute_names("#tag", "tag")
        .expression_attribute_values(":inc", AttributeValue::N("5".into()))
        .expression_attribute_values(":t", AttributeValue::S("active".into()))
        .send()
        .await
        .expect("update_item");

    let got = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("item-1".into()))
        .send()
        .await
        .expect("get_item");
    let item = got.item().expect("item exists");
    assert_eq!(item["count"].as_n().unwrap(), "15");
    assert_eq!(item["tag"].as_s().unwrap(), "active");

    // DeleteItem and confirm absence
    ddb.delete_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("item-1".into()))
        .send()
        .await
        .expect("delete_item");
    let after = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("item-1".into()))
        .send()
        .await
        .expect("get after delete");
    assert!(after.item().is_none());
}

#[tokio::test]
async fn e2e_02_ddb_sdk_query_gsi_pagination_and_batch_write() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("orders");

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
                .attribute_name("tenant")
                .attribute_type(ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("createdAt")
                .attribute_type(ScalarAttributeType::N)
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
        .global_secondary_indexes(
            GlobalSecondaryIndex::builder()
                .index_name("by-tenant")
                .key_schema(
                    KeySchemaElement::builder()
                        .attribute_name("tenant")
                        .key_type(KeyType::Hash)
                        .build()
                        .unwrap(),
                )
                .key_schema(
                    KeySchemaElement::builder()
                        .attribute_name("createdAt")
                        .key_type(KeyType::Range)
                        .build()
                        .unwrap(),
                )
                .projection(
                    Projection::builder()
                        .projection_type(ProjectionType::All)
                        .build(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("create gsi table");

    // BatchWriteItem 10 items across 2 tenants
    let mut reqs = Vec::new();
    for i in 0..10 {
        let tenant = if i < 6 { "acme" } else { "globex" };
        reqs.push(
            WriteRequest::builder()
                .put_request(
                    PutRequest::builder()
                        .item("pk", AttributeValue::S(format!("ord-{i}")))
                        .item("tenant", AttributeValue::S(tenant.into()))
                        .item("createdAt", AttributeValue::N((1000 + i).to_string()))
                        .build()
                        .unwrap(),
                )
                .build(),
        );
    }
    ddb.batch_write_item()
        .request_items(&table, reqs)
        .send()
        .await
        .expect("batch_write_item");

    // Query GSI with pagination (limit=2) and verify total 6 items for tenant "acme"
    let mut collected = Vec::new();
    let mut eks = None;
    loop {
        let mut q = ddb
            .query()
            .table_name(&table)
            .index_name("by-tenant")
            .key_condition_expression("tenant = :t AND createdAt >= :min")
            .expression_attribute_values(":t", AttributeValue::S("acme".into()))
            .expression_attribute_values(":min", AttributeValue::N("1000".into()))
            .limit(2);
        if let Some(key) = eks {
            q = q.set_exclusive_start_key(Some(key));
        }
        let resp = q.send().await.expect("query gsi");
        collected.extend(resp.items().iter().cloned());
        if let Some(last) = resp.last_evaluated_key() {
            eks = Some(last.clone());
        } else {
            break;
        }
    }
    assert_eq!(collected.len(), 6);
}

#[tokio::test]
async fn e2e_03_ddb_sdk_transact_write_atomicity_and_rollback() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("ledger");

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
        .expect("create ledger");

    // Seed existing row so the 2nd item in transaction will fail condition check
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("acct-existing".into()))
        .send()
        .await
        .expect("seed");

    // TransactWriteItems: 1st item valid, 2nd item fails condition -> whole tx MUST roll back
    let tx_err = ddb
        .transact_write_items()
        .transact_items(
            TransactWriteItem::builder()
                .put(
                    Put::builder()
                        .table_name(&table)
                        .item("pk", AttributeValue::S("acct-should-rollback".into()))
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
                        .item("pk", AttributeValue::S("acct-existing".into()))
                        .condition_expression("attribute_not_exists(pk)")
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .unwrap_err();
    assert!(
        format!("{tx_err:?}").contains("TransactionCanceled"),
        "expected TransactionCanceledException, got {tx_err:?}"
    );

    // Confirm 1st item was NOT committed
    let rolled = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("acct-should-rollback".into()))
        .send()
        .await
        .expect("get rolled");
    assert!(
        rolled.item().is_none(),
        "aborted tx must not leave partial writes"
    );
}

#[tokio::test]
async fn e2e_04_ddb_partiql_crud_params_and_validation_errors() {
    let srv = TestServer::spawn().await;
    let table = uid("pql");

    let (st, _) = srv
        .json_rpc(
            "DynamoDB_20120810.CreateTable",
            &json!({
                "TableName": table,
                "AttributeDefinitions": [{"AttributeName": "pk", "AttributeType": "S"}],
                "KeySchema": [{"AttributeName": "pk", "KeyType": "HASH"}],
                "BillingMode": "PAY_PER_REQUEST"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // INSERT with positional parameter
    let (st, _) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteStatement",
            &json!({
                "Statement": format!("INSERT INTO \"{table}\" VALUE {{'pk': 'u-1', 'role': ?, 'tier': 'gold'}}"),
                "Parameters": [{"S": "admin"}]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // SELECT with projection and primary key fast path
    let (st, out) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteStatement",
            &json!({
                "Statement": format!("SELECT role, tier FROM \"{table}\" WHERE pk = ?"),
                "Parameters": [{"S": "u-1"}]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(out["Items"][0]["role"]["S"], "admin");
    assert!(out["Items"][0].get("pk").is_none());

    // UPDATE with RETURNING ALL NEW *
    let (st, out) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteStatement",
            &json!({
                "Statement": format!("UPDATE \"{table}\" SET tier = 'platinum' WHERE pk = 'u-1' RETURNING ALL NEW *")
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(out["Items"][0]["tier"]["S"], "platinum");

    // Negative: missing parameter for `?` returns 400 ValidationException
    let (st, _) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteStatement",
            &json!({
                "Statement": format!("SELECT * FROM \"{table}\" WHERE pk = ?"),
                "Parameters": []
            }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // DELETE & confirm gone
    let (st, _) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteStatement",
            &json!({
                "Statement": format!("DELETE FROM \"{table}\" WHERE pk = 'u-1'")
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, out) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteStatement",
            &json!({ "Statement": format!("SELECT * FROM \"{table}\" WHERE pk = 'u-1'") }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(out["Items"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn e2e_05_ddb_partiql_batch_execute_partial_failure() {
    let srv = TestServer::spawn().await;
    let table = uid("pqlb");

    let (st, _) = srv
        .json_rpc(
            "DynamoDB_20120810.CreateTable",
            &json!({
                "TableName": table,
                "AttributeDefinitions": [{"AttributeName": "pk", "AttributeType": "S"}],
                "KeySchema": [{"AttributeName": "pk", "KeyType": "HASH"}],
                "BillingMode": "PAY_PER_REQUEST"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, out) = srv
        .json_rpc(
            "DynamoDB_20120810.BatchExecuteStatement",
            &json!({
                "Statements": [
                    {"Statement": format!("INSERT INTO \"{table}\" VALUE {{'pk': 'k1', 'v': 'ok'}}")},
                    {"Statement": "SELECT * FROM \"no_such_table\" WHERE pk = 'x'"},
                    {"Statement": format!("SELECT * FROM \"{table}\" WHERE pk = 'k1'")}
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let resps = out["Responses"].as_array().unwrap();
    assert_eq!(resps.len(), 3);
    assert!(resps[0].get("Error").is_none());
    assert!(
        resps[1].get("Error").is_some(),
        "missing table must populate per-statement Error"
    );
    assert_eq!(resps[2]["Item"]["v"]["S"], "ok");
}

#[tokio::test]
async fn e2e_06_ddb_ttl_expiration_with_sim_clock_advance() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("ttl");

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
        .expect("create ttl table");

    let (st, _) = srv
        .json_rpc(
            "DynamoDB_20120810.UpdateTimeToLive",
            &json!({
                "TableName": table,
                "TimeToLiveSpecification": {"Enabled": true, "AttributeName": "expiresAt"}
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("ephemeral".into()))
        .item("expiresAt", AttributeValue::N((now_secs + 600).to_string()))
        .send()
        .await
        .expect("put ttl item");

    // Still alive before clock jump
    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("ephemeral".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );

    // Jump SimClock +1200s and reap TTL
    let adv = srv.advance_clock(1200, true).await;
    assert!(adv["reapedTtlItems"].as_u64().unwrap_or(0) >= 1);

    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("ephemeral".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none(),
        "expired item must be reaped after SimClock advance"
    );
}

#[tokio::test]
async fn e2e_07_ddb_streams_cdc_insert_modify_remove_lifecycle() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cdc");

    let created = ddb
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
        .stream_specification(
            StreamSpecification::builder()
                .stream_enabled(true)
                .stream_view_type(StreamViewType::NewAndOldImages)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("create stream table");
    let stream_arn = created
        .table_description()
        .and_then(|d| d.latest_stream_arn())
        .expect("stream arn")
        .to_owned();

    // Perform INSERT -> MODIFY -> REMOVE
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("r1".into()))
        .item("val", AttributeValue::S("v1".into()))
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("r1".into()))
        .item("val", AttributeValue::S("v2".into()))
        .send()
        .await
        .unwrap();
    ddb.delete_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("r1".into()))
        .send()
        .await
        .unwrap();

    // Read stream records via DynamoDBStreams_20120810 API
    let (st, desc) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.DescribeStream",
            &json!({ "StreamArn": stream_arn }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let shard_id = desc["StreamDescription"]["Shards"][0]["ShardId"]
        .as_str()
        .expect("shard id");

    let (st, iter_out) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.GetShardIterator",
            &json!({
                "StreamArn": stream_arn,
                "ShardId": shard_id,
                "ShardIteratorType": "TRIM_HORIZON"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let iterator = iter_out["ShardIterator"].as_str().expect("iterator");

    let (st, recs_out) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.GetRecords",
            &json!({ "ShardIterator": iterator }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let recs = recs_out["Records"].as_array().unwrap();
    assert_eq!(recs.len(), 3);
    assert_eq!(recs[0]["eventName"], "INSERT");
    assert_eq!(recs[1]["eventName"], "MODIFY");
    assert_eq!(recs[1]["dynamodb"]["OldImage"]["val"]["S"], "v1");
    assert_eq!(recs[1]["dynamodb"]["NewImage"]["val"]["S"], "v2");
    assert_eq!(recs[2]["eventName"], "REMOVE");
}

#[tokio::test]
async fn e2e_08_ddb_gsi_eventual_consistency_lag_with_realistic_physics() {
    let srv = TestServer::spawn_with(&["--enable-faults", "--physics", "aws-realistic"], &[]).await;
    // Fetch current physics config and set a deterministic 5000ms eventual-consistency lag.
    let (st, cur_bytes) = srv
        .raw_http(http::Method::GET, "/_rustack/physics", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let mut cfg =
        serde_json::from_slice::<serde_json::Value>(&cur_bytes).unwrap()["config"].clone();
    cfg["ddbEventualConsistencyMs"] = json!(5000);
    let (st, _) = srv
        .raw_http(
            http::Method::POST,
            "/_rustack/physics",
            &[("content-type", "application/json")],
            Some(bytes::Bytes::from(cfg.to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let ddb = srv.ddb();
    let table = uid("gsilag");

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
                .attribute_name("gpk")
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
        .global_secondary_indexes(
            GlobalSecondaryIndex::builder()
                .index_name("idx")
                .key_schema(
                    KeySchemaElement::builder()
                        .attribute_name("gpk")
                        .key_type(KeyType::Hash)
                        .build()
                        .unwrap(),
                )
                .projection(
                    Projection::builder()
                        .projection_type(ProjectionType::All)
                        .build(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("create gsi lag table");

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("p1".into()))
        .item("gpk", AttributeValue::S("grp-1".into()))
        .send()
        .await
        .expect("put item");

    // Immediately after write, GSI query should see 0 items due to 5s replication lag
    let immediate = ddb
        .query()
        .table_name(&table)
        .index_name("idx")
        .key_condition_expression("gpk = :g")
        .expression_attribute_values(":g", AttributeValue::S("grp-1".into()))
        .send()
        .await
        .expect("immediate gsi query");
    assert_eq!(
        immediate.items().len(),
        0,
        "GSI should lag behind base table write"
    );

    // Advance SimClock past 5s lag -> GSI now shows the item
    srv.advance_clock(6, false).await;
    let settled = ddb
        .query()
        .table_name(&table)
        .index_name("idx")
        .key_condition_expression("gpk = :g")
        .expression_attribute_values(":g", AttributeValue::S("grp-1".into()))
        .send()
        .await
        .expect("settled gsi query");
    assert_eq!(settled.items().len(), 1);
}
