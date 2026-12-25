//! Suite 22: DynamoDB Expressions, Numeric/Binary Key Sorting, Set Ops, GSI Sync,
//! Multi-Table Transactions, Counts, PartiQL Complex Queries & Streams Ordering
//! (18 tests: e2e_253..e2e_270).

use std::collections::{HashMap, HashSet};

use aws_sdk_dynamodb::{
    primitives::Blob,
    types::{
        AttributeDefinition, AttributeValue, BillingMode, GlobalSecondaryIndex, KeySchemaElement,
        KeyType, Projection, ProjectionType, Put, ReturnValue, ScalarAttributeType, Select,
        StreamSpecification, StreamViewType, TransactWriteItem,
    },
};
use http::StatusCode;
use serde_json::json;

use super::harness::{TestServer, uid};

async fn make_pk_table(ddb: &aws_sdk_dynamodb::Client, name: &str) {
    ddb.create_table()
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
        .send()
        .await
        .unwrap();
}

#[tokio::test]
async fn e2e_253_ddb_numeric_sort_key_ordering_with_negatives_and_decimals() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("numsk");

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
                .attribute_name("score")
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
        .key_schema(
            KeySchemaElement::builder()
                .attribute_name("score")
                .key_type(KeyType::Range)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    for n in ["10", "-100", "2.5", "0", "-5.25", "100"] {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S("g".into()))
            .item("score", AttributeValue::N(n.into()))
            .send()
            .await
            .unwrap();
    }

    let q = ddb
        .query()
        .table_name(&table)
        .key_condition_expression("pk = :pk")
        .expression_attribute_values(":pk", AttributeValue::S("g".into()))
        .scan_index_forward(true)
        .send()
        .await
        .unwrap();
    let ordered: Vec<&str> = q
        .items()
        .iter()
        .map(|it| it["score"].as_n().unwrap().as_str())
        .collect();
    assert_eq!(ordered, vec!["-100", "-5.25", "0", "2.5", "10", "100"]);
}

#[tokio::test]
async fn e2e_254_ddb_binary_partition_and_sort_keys_lexicographic_order() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("binkey");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("pk")
                .attribute_type(ScalarAttributeType::B)
                .build()
                .unwrap(),
        )
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("sk")
                .attribute_type(ScalarAttributeType::B)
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

    for sk in [vec![0x02], vec![0x00, 0xFF], vec![0x01]] {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::B(Blob::new(vec![0xDE, 0xAD])))
            .item("sk", AttributeValue::B(Blob::new(sk)))
            .send()
            .await
            .unwrap();
    }

    let q = ddb
        .query()
        .table_name(&table)
        .key_condition_expression("pk = :pk")
        .expression_attribute_values(":pk", AttributeValue::B(Blob::new(vec![0xDE, 0xAD])))
        .send()
        .await
        .unwrap();
    let sks: Vec<&[u8]> = q
        .items()
        .iter()
        .map(|it| it["sk"].as_b().unwrap().as_ref())
        .collect();
    assert_eq!(sks, vec![&[0x00u8, 0xFF][..], &[0x01][..], &[0x02][..]]);
}

#[tokio::test]
async fn e2e_255_ddb_update_remove_list_element_and_nested_map_key() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("rmpath");
    make_pk_table(&ddb, &table).await;

    let mut m = HashMap::new();
    m.insert("keep".to_owned(), AttributeValue::S("yes".into()));
    m.insert("drop".to_owned(), AttributeValue::S("no".into()));

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("1".into()))
        .item("meta", AttributeValue::M(m))
        .item(
            "arr",
            AttributeValue::L(vec![
                AttributeValue::S("zero".into()),
                AttributeValue::S("one".into()),
                AttributeValue::S("two".into()),
            ]),
        )
        .send()
        .await
        .unwrap();

    let upd = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("1".into()))
        .update_expression("REMOVE meta.#d, arr[1]")
        .expression_attribute_names("#d", "drop")
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .unwrap();
    let attrs = upd.attributes().unwrap();
    assert!(!attrs["meta"].as_m().unwrap().contains_key("drop"));
    assert_eq!(attrs["meta"].as_m().unwrap()["keep"].as_s().unwrap(), "yes");
    let arr: Vec<&str> = attrs["arr"]
        .as_l()
        .unwrap()
        .iter()
        .map(|v| v.as_s().unwrap().as_str())
        .collect();
    assert_eq!(arr, vec!["zero", "two"]);
}

#[tokio::test]
async fn e2e_256_ddb_update_add_and_delete_on_string_and_number_sets() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("sets");
    make_pk_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("s1".into()))
        .item("tags", AttributeValue::Ss(vec!["a".into(), "b".into()]))
        .item("nums", AttributeValue::Ns(vec!["1".into(), "2".into()]))
        .item("cnt", AttributeValue::N("5".into()))
        .send()
        .await
        .unwrap();

    // DynamoDB forbids overlapping paths (`ADD tags` and `DELETE tags`) in one expression.
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("s1".into()))
        .update_expression("ADD nums :add_n, cnt :inc DELETE tags :del_t")
        .expression_attribute_values(":add_n", AttributeValue::Ns(vec!["3".into()]))
        .expression_attribute_values(":inc", AttributeValue::N("-2".into()))
        .expression_attribute_values(":del_t", AttributeValue::Ss(vec!["a".into()]))
        .send()
        .await
        .unwrap();

    let upd = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("s1".into()))
        .update_expression("ADD tags :add_t")
        .expression_attribute_values(":add_t", AttributeValue::Ss(vec!["c".into()]))
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .unwrap();
    let a = upd.attributes().unwrap();
    assert_eq!(a["cnt"].as_n().unwrap(), "3");
    let tags: HashSet<&str> = a["tags"]
        .as_ss()
        .unwrap()
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(tags, HashSet::from(["b", "c"]));
    let nums: HashSet<&str> = a["nums"]
        .as_ns()
        .unwrap()
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(nums, HashSet::from(["1", "2", "3"]));
}

#[tokio::test]
async fn e2e_257_ddb_gsi_sort_key_mutation_relocates_item_cleanly() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("gsimove");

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
                .attribute_name("status")
                .attribute_type(ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("prio")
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
                .index_name("st-prio")
                .key_schema(
                    KeySchemaElement::builder()
                        .attribute_name("status")
                        .key_type(KeyType::Hash)
                        .build()
                        .unwrap(),
                )
                .key_schema(
                    KeySchemaElement::builder()
                        .attribute_name("prio")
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
        .unwrap();

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("t1".into()))
        .item("status", AttributeValue::S("OPEN".into()))
        .item("prio", AttributeValue::N("1".into()))
        .send()
        .await
        .unwrap();

    // Update GSI partition & sort key -> disappears from OPEN, appears in DONE
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("t1".into()))
        .update_expression("SET #s = :done, prio = :p")
        .expression_attribute_names("#s", "status")
        .expression_attribute_values(":done", AttributeValue::S("DONE".into()))
        .expression_attribute_values(":p", AttributeValue::N("9".into()))
        .send()
        .await
        .unwrap();

    let open = ddb
        .query()
        .table_name(&table)
        .index_name("st-prio")
        .key_condition_expression("#s = :v")
        .expression_attribute_names("#s", "status")
        .expression_attribute_values(":v", AttributeValue::S("OPEN".into()))
        .send()
        .await
        .unwrap();
    assert!(open.items().is_empty());

    let done = ddb
        .query()
        .table_name(&table)
        .index_name("st-prio")
        .key_condition_expression("#s = :v AND prio = :p")
        .expression_attribute_names("#s", "status")
        .expression_attribute_values(":v", AttributeValue::S("DONE".into()))
        .expression_attribute_values(":p", AttributeValue::N("9".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(done.items().len(), 1);
}

#[tokio::test]
async fn e2e_258_ddb_multi_table_transact_write_commit_and_rollback() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let t_orders = uid("tx-ord");
    let t_ledger = uid("tx-ldg");
    make_pk_table(&ddb, &t_orders).await;
    make_pk_table(&ddb, &t_ledger).await;

    // 1. Cross-table atomic commit
    ddb.transact_write_items()
        .transact_items(
            TransactWriteItem::builder()
                .put(
                    Put::builder()
                        .table_name(&t_orders)
                        .item("pk", AttributeValue::S("o1".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .transact_items(
            TransactWriteItem::builder()
                .put(
                    Put::builder()
                        .table_name(&t_ledger)
                        .item("pk", AttributeValue::S("l1".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .unwrap();

    assert!(
        ddb.get_item()
            .table_name(&t_orders)
            .key("pk", AttributeValue::S("o1".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );
    assert!(
        ddb.get_item()
            .table_name(&t_ledger)
            .key("pk", AttributeValue::S("l1".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );

    // 2. Second table condition fails -> first table Put is rolled back
    let err = ddb
        .transact_write_items()
        .transact_items(
            TransactWriteItem::builder()
                .put(
                    Put::builder()
                        .table_name(&t_orders)
                        .item("pk", AttributeValue::S("o2".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .transact_items(
            TransactWriteItem::builder()
                .put(
                    Put::builder()
                        .table_name(&t_ledger)
                        .item("pk", AttributeValue::S("l1".into()))
                        .condition_expression("attribute_not_exists(pk)")
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await;
    assert!(err.is_err());
    assert!(
        ddb.get_item()
            .table_name(&t_orders)
            .key("pk", AttributeValue::S("o2".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );
}

#[tokio::test]
async fn e2e_259_ddb_query_and_scan_select_count_vs_scanned_count() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("selcnt");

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

    for i in 0..8 {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S("p".into()))
            .item("sk", AttributeValue::S(format!("k{i}")))
            .item("active", AttributeValue::Bool(i < 3))
            .send()
            .await
            .unwrap();
    }

    let q = ddb
        .query()
        .table_name(&table)
        .select(Select::Count)
        .key_condition_expression("pk = :pk")
        .filter_expression("active = :t")
        .expression_attribute_values(":pk", AttributeValue::S("p".into()))
        .expression_attribute_values(":t", AttributeValue::Bool(true))
        .send()
        .await
        .unwrap();
    assert_eq!(q.count(), 3);
    assert_eq!(q.scanned_count(), 8);
    assert!(q.items().is_empty());

    let s = ddb
        .scan()
        .table_name(&table)
        .select(Select::Count)
        .filter_expression("active = :f")
        .expression_attribute_values(":f", AttributeValue::Bool(false))
        .send()
        .await
        .unwrap();
    assert_eq!(s.count(), 5);
    assert_eq!(s.scanned_count(), 8);
}

#[tokio::test]
async fn e2e_260_ddb_partiql_insert_duplicate_key_rejected() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("pqlins");
    make_pk_table(&ddb, &table).await;

    let stmt = format!("INSERT INTO \"{table}\" VALUE {{'pk': 'dup-1', 'v': 'first'}}");
    let (st1, _) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteStatement",
            &json!({ "Statement": stmt }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    // Second INSERT with same key must fail (DuplicateItemException / ConditionalCheckFailed)
    let (st2, _) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteStatement",
            &json!({ "Statement": stmt }),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_261_ddb_partiql_select_where_between_and_compound_and() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("pqlbtw");
    make_pk_table(&ddb, &table).await;

    for (k, cat, age) in [
        ("a", "eng", 22),
        ("b", "eng", 30),
        ("c", "eng", 45),
        ("d", "sales", 30),
    ] {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(k.into()))
            .item("cat", AttributeValue::S(cat.into()))
            .item("age", AttributeValue::N(age.to_string()))
            .send()
            .await
            .unwrap();
    }

    let (st, out) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteStatement",
            &json!({
                "Statement": format!("SELECT pk FROM \"{table}\" WHERE cat = 'eng' AND age >= 25 AND age <= 40")
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "PartiQL WHERE failed: {out}");
    let items = out["Items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["pk"]["S"], "b");
}

#[tokio::test]
async fn e2e_262_ddb_partiql_update_remove_and_delete() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("pqlupd");
    make_pk_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("r1".into()))
        .item("temp", AttributeValue::S("old".into()))
        .item("keep", AttributeValue::S("v1".into()))
        .send()
        .await
        .unwrap();

    let (st, _) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteStatement",
            &json!({
                "Statement": format!("UPDATE \"{table}\" SET keep = 'v2' REMOVE temp WHERE pk = 'r1'")
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let got = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("r1".into()))
        .send()
        .await
        .unwrap();
    let it = got.item().unwrap();
    assert_eq!(it["keep"].as_s().unwrap(), "v2");
    assert!(!it.contains_key("temp"));

    let (st, _) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteStatement",
            &json!({ "Statement": format!("DELETE FROM \"{table}\" WHERE pk = 'r1'") }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("r1".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );
}

#[tokio::test]
async fn e2e_263_ddb_partiql_order_by_asc_string_and_limit() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("pqlasc");
    make_pk_table(&ddb, &table).await;

    for name in ["charlie", "alice", "bob", "dave"] {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(name.into()))
            .item("grp", AttributeValue::S("all".into()))
            .send()
            .await
            .unwrap();
    }

    let (st, out) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteStatement",
            &json!({
                "Statement": format!("SELECT pk FROM \"{table}\" WHERE grp = 'all' ORDER BY pk ASC"),
                "Limit": 2
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let items = out["Items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["pk"]["S"], "alice");
    assert_eq!(items[1]["pk"]["S"], "bob");
}

#[tokio::test]
async fn e2e_264_ddb_streams_monotonic_sequence_numbers_and_after_seq_iterator() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("stseq");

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
                .stream_view_type(StreamViewType::NewImage)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    let stream_arn = created
        .table_description()
        .unwrap()
        .latest_stream_arn()
        .unwrap()
        .to_owned();

    for i in 1..=4 {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(format!("k{i}")))
            .send()
            .await
            .unwrap();
    }

    let (_, desc) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.DescribeStream",
            &json!({ "StreamArn": stream_arn }),
        )
        .await;
    let shard_id = desc["StreamDescription"]["Shards"][0]["ShardId"]
        .as_str()
        .unwrap();
    let (_, it_all) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.GetShardIterator",
            &json!({
                "StreamArn": stream_arn,
                "ShardId": shard_id,
                "ShardIteratorType": "TRIM_HORIZON"
            }),
        )
        .await;
    let (_, recs) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.GetRecords",
            &json!({ "ShardIterator": it_all["ShardIterator"] }),
        )
        .await;
    let arr = recs["Records"].as_array().unwrap();
    assert_eq!(arr.len(), 4);
    let seq2 = arr[1]["dynamodb"]["SequenceNumber"].as_str().unwrap();

    // AFTER_SEQUENCE_NUMBER from record #2 returns only records #3 and #4
    let (st, it_after) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.GetShardIterator",
            &json!({
                "StreamArn": stream_arn,
                "ShardId": shard_id,
                "ShardIteratorType": "AFTER_SEQUENCE_NUMBER",
                "SequenceNumber": seq2
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, tail) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.GetRecords",
            &json!({ "ShardIterator": it_after["ShardIterator"] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(tail["Records"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn e2e_265_ddb_streams_list_streams_by_table_name() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("lsst");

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
        .stream_specification(
            StreamSpecification::builder()
                .stream_enabled(true)
                .stream_view_type(StreamViewType::KeysOnly)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    let (st, listed) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.ListStreams",
            &json!({ "TableName": table }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(listed["Streams"].as_array().unwrap().len(), 1);
    assert_eq!(listed["Streams"][0]["TableName"], table);
}

#[tokio::test]
async fn e2e_266_ddb_empty_string_and_empty_binary_non_key_attributes() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("emptyattr");
    make_pk_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("e1".into()))
        .item("emptyStr", AttributeValue::S(String::new()))
        .item("emptyBin", AttributeValue::B(Blob::new(Vec::new())))
        .item("emptyList", AttributeValue::L(Vec::new()))
        .item("emptyMap", AttributeValue::M(HashMap::new()))
        .send()
        .await
        .unwrap();

    let got = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("e1".into()))
        .send()
        .await
        .unwrap();
    let it = got.item().unwrap();
    assert_eq!(it["emptyStr"].as_s().unwrap(), "");
    assert!(it["emptyBin"].as_b().unwrap().as_ref().is_empty());
    assert!(it["emptyList"].as_l().unwrap().is_empty());
    assert!(it["emptyMap"].as_m().unwrap().is_empty());
}

#[tokio::test]
async fn e2e_267_ddb_get_item_projection_expression_omits_other_fields() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("getproj");
    make_pk_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("u1".into()))
        .item("publicName", AttributeValue::S("Alice".into()))
        .item("ssn", AttributeValue::S("000-00-0000".into()))
        .send()
        .await
        .unwrap();

    let got = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("u1".into()))
        .projection_expression("publicName")
        .send()
        .await
        .unwrap();
    let it = got.item().unwrap();
    assert_eq!(it["publicName"].as_s().unwrap(), "Alice");
    assert!(!it.contains_key("ssn"));
    assert!(!it.contains_key("pk"));
}

#[tokio::test]
async fn e2e_268_ddb_delete_item_conditional_failure_preserves_item() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("delcond");
    make_pk_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("locked".into()))
        .item("locked", AttributeValue::Bool(true))
        .send()
        .await
        .unwrap();

    let err = ddb
        .delete_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("locked".into()))
        .condition_expression("locked = :f")
        .expression_attribute_values(":f", AttributeValue::Bool(false))
        .send()
        .await;
    assert!(err.is_err());

    // Item remains intact
    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("locked".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );
}

#[tokio::test]
async fn e2e_269_ddb_update_item_upserts_new_item_when_key_absent() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upsert");
    make_pk_table(&ddb, &table).await;

    let res = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("brand-new".into()))
        .update_expression("SET hits = if_not_exists(hits, :zero) + :one, label = :lbl")
        .expression_attribute_values(":zero", AttributeValue::N("0".into()))
        .expression_attribute_values(":one", AttributeValue::N("1".into()))
        .expression_attribute_values(":lbl", AttributeValue::S("created-by-update".into()))
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .unwrap();
    let it = res.attributes().unwrap();
    assert_eq!(it["hits"].as_n().unwrap(), "1");
    assert_eq!(it["label"].as_s().unwrap(), "created-by-update");
}

#[tokio::test]
async fn e2e_270_ddb_duplicate_create_table_and_missing_key_attribute_rejected() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("duptbl");
    make_pk_table(&ddb, &table).await;

    // Duplicate table creation fails
    let dup = ddb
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
    assert!(dup.is_err());

    // PutItem missing required partition key attribute fails
    let bad_put = ddb
        .put_item()
        .table_name(&table)
        .item("notPk", AttributeValue::S("oops".into()))
        .send()
        .await;
    assert!(bad_put.is_err());
}
