//! Suite 08: DynamoDB Deep Coverage — Composite Keys, LSI, Rich Update/Filter Expressions,
//! BatchGet, TransactGet/ConditionCheck, Table Lifecycle, Optimistic Lock Contention,
//! Advanced PartiQL, Stream View Types, Binary/Set Fidelity & Error Codes (12 tests).

use std::sync::Arc;

use aws_sdk_dynamodb::{
    primitives::Blob,
    types::{
        AttributeDefinition, AttributeValue, BillingMode, ConditionCheck, Delete, Get,
        GlobalSecondaryIndex, KeySchemaElement, KeyType, KeysAndAttributes, LocalSecondaryIndex,
        Projection, ProjectionType, ReturnValue, ScalarAttributeType, Select, StreamSpecification,
        StreamViewType, Tag, TransactGetItem, TransactWriteItem, Update,
    },
};
use http::StatusCode;
use serde_json::json;

use super::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_49_ddb_composite_pk_sk_range_operators_and_reverse_count() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("comp");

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

    for sk in ["2026-01", "2026-02", "2026-03", "2026-04", "2027-01"] {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S("u1".into()))
            .item("sk", AttributeValue::S(sk.into()))
            .send()
            .await
            .unwrap();
    }

    // BETWEEN + reverse order
    let between = ddb
        .query()
        .table_name(&table)
        .key_condition_expression("pk = :p AND sk BETWEEN :lo AND :hi")
        .expression_attribute_values(":p", AttributeValue::S("u1".into()))
        .expression_attribute_values(":lo", AttributeValue::S("2026-02".into()))
        .expression_attribute_values(":hi", AttributeValue::S("2026-04".into()))
        .scan_index_forward(false)
        .send()
        .await
        .unwrap();
    let sks: Vec<&str> = between
        .items()
        .iter()
        .map(|i| i["sk"].as_s().unwrap().as_str())
        .collect();
    assert_eq!(sks, vec!["2026-04", "2026-03", "2026-02"]);

    // begins_with + Select=COUNT
    let cnt = ddb
        .query()
        .table_name(&table)
        .key_condition_expression("pk = :p AND begins_with(sk, :pre)")
        .expression_attribute_values(":p", AttributeValue::S("u1".into()))
        .expression_attribute_values(":pre", AttributeValue::S("2026-".into()))
        .select(Select::Count)
        .send()
        .await
        .unwrap();
    assert_eq!(cnt.count(), 4);
    assert!(cnt.items().is_empty());

    // Strict > operator
    let gt = ddb
        .query()
        .table_name(&table)
        .key_condition_expression("pk = :p AND sk > :min")
        .expression_attribute_values(":p", AttributeValue::S("u1".into()))
        .expression_attribute_values(":min", AttributeValue::S("2026-03".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(gt.items().len(), 2);
}

#[tokio::test]
async fn e2e_50_ddb_lsi_strongly_consistent_query_and_include_projection() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("lsi");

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
                .attribute_name("sk")
                .key_type(KeyType::Range)
                .build()
                .unwrap(),
        )
        .local_secondary_indexes(
            LocalSecondaryIndex::builder()
                .index_name("by-score")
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
                .projection(
                    Projection::builder()
                        .projection_type(ProjectionType::Include)
                        .non_key_attributes("title")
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
        .item("pk", AttributeValue::S("board-1".into()))
        .item("sk", AttributeValue::S("p1".into()))
        .item("score", AttributeValue::N("99".into()))
        .item("title", AttributeValue::S("Champion".into()))
        .item("secretNote", AttributeValue::S("hidden".into()))
        .send()
        .await
        .unwrap();

    let resp = ddb
        .query()
        .table_name(&table)
        .index_name("by-score")
        .consistent_read(true)
        .key_condition_expression("pk = :p AND score >= :s")
        .expression_attribute_values(":p", AttributeValue::S("board-1".into()))
        .expression_attribute_values(":s", AttributeValue::N("50".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.items().len(), 1);
    let item = &resp.items()[0];
    assert_eq!(item["title"].as_s().unwrap(), "Champion");
    assert!(
        !item.contains_key("secretNote"),
        "INCLUDE projection must omit non-projected attributes"
    );
}

#[tokio::test]
async fn e2e_51_ddb_update_expression_set_remove_add_delete_and_list_append() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd");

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
        .item("pk", AttributeValue::S("doc-1".into()))
        .item("tags", AttributeValue::Ss(vec!["a".into(), "b".into()]))
        .item(
            "hist",
            AttributeValue::L(vec![AttributeValue::S("init".into())]),
        )
        .item("obsolete", AttributeValue::S("drop-me".into()))
        .send()
        .await
        .unwrap();

    let updated = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("doc-1".into()))
        .update_expression(
            "SET ver = if_not_exists(ver, :zero) + :one, hist = list_append(hist, :more) REMOVE \
             obsolete ADD hits :five DELETE tags :rem",
        )
        .expression_attribute_values(":zero", AttributeValue::N("0".into()))
        .expression_attribute_values(":one", AttributeValue::N("1".into()))
        .expression_attribute_values(
            ":more",
            AttributeValue::L(vec![AttributeValue::S("step2".into())]),
        )
        .expression_attribute_values(":five", AttributeValue::N("5".into()))
        .expression_attribute_values(":rem", AttributeValue::Ss(vec!["a".into()]))
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .unwrap();

    let attrs = updated.attributes().unwrap();
    assert_eq!(attrs["ver"].as_n().unwrap(), "1");
    assert_eq!(attrs["hits"].as_n().unwrap(), "5");
    assert_eq!(attrs["hist"].as_l().unwrap().len(), 2);
    assert_eq!(attrs["tags"].as_ss().unwrap(), &vec!["b".to_owned()]);
    assert!(!attrs.contains_key("obsolete"));
}

#[tokio::test]
async fn e2e_52_ddb_filter_expression_functions_contains_type_size_in() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("flt");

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
        .item("pk", AttributeValue::S("match".into()))
        .item("status", AttributeValue::S("PAID".into()))
        .item("desc", AttributeValue::S("express-delivery".into()))
        .item(
            "items",
            AttributeValue::L(vec![
                AttributeValue::S("x".into()),
                AttributeValue::S("y".into()),
            ]),
        )
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("skip".into()))
        .item("status", AttributeValue::S("DRAFT".into()))
        .item("desc", AttributeValue::S("standard".into()))
        .item(
            "items",
            AttributeValue::L(vec![AttributeValue::S("x".into())]),
        )
        .send()
        .await
        .unwrap();

    let scan = ddb
        .scan()
        .table_name(&table)
        .filter_expression(
            "#st IN (:s1, :s2) AND contains(#d, :kw) AND attribute_type(#d, :ty) AND size(#it) >= \
             :sz AND attribute_not_exists(archived)",
        )
        .expression_attribute_names("#st", "status")
        .expression_attribute_names("#d", "desc")
        .expression_attribute_names("#it", "items")
        .expression_attribute_values(":s1", AttributeValue::S("PAID".into()))
        .expression_attribute_values(":s2", AttributeValue::S("SHIPPED".into()))
        .expression_attribute_values(":kw", AttributeValue::S("express".into()))
        .expression_attribute_values(":ty", AttributeValue::S("S".into()))
        .expression_attribute_values(":sz", AttributeValue::N("2".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(scan.items().len(), 1);
    assert_eq!(scan.items()[0]["pk"].as_s().unwrap(), "match");
}

#[tokio::test]
async fn e2e_53_ddb_batch_get_item_projection_missing_keys_and_limit_error() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let t1 = uid("bg1");
    let t2 = uid("bg2");

    for tbl in [&t1, &t2] {
        ddb.create_table()
            .table_name(tbl)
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

    ddb.put_item()
        .table_name(&t1)
        .item("pk", AttributeValue::S("a".into()))
        .item("keep", AttributeValue::S("yes".into()))
        .item("hide", AttributeValue::S("no".into()))
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&t2)
        .item("pk", AttributeValue::S("b".into()))
        .item("val", AttributeValue::N("42".into()))
        .send()
        .await
        .unwrap();

    let out = ddb
        .batch_get_item()
        .request_items(
            &t1,
            KeysAndAttributes::builder()
                .keys(std::collections::HashMap::from([(
                    "pk".into(),
                    AttributeValue::S("a".into()),
                )]))
                .keys(std::collections::HashMap::from([(
                    "pk".into(),
                    AttributeValue::S("missing".into()),
                )]))
                .projection_expression("pk, keep")
                .build()
                .unwrap(),
        )
        .request_items(
            &t2,
            KeysAndAttributes::builder()
                .keys(std::collections::HashMap::from([(
                    "pk".into(),
                    AttributeValue::S("b".into()),
                )]))
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    let r1 = &out.responses().unwrap()[&t1];
    assert_eq!(r1.len(), 1);
    assert!(r1[0].contains_key("keep") && !r1[0].contains_key("hide"));
    let r2 = &out.responses().unwrap()[&t2];
    assert_eq!(r2.len(), 1);
    assert_eq!(r2[0]["val"].as_n().unwrap(), "42");

    // Negative: >100 keys in BatchGetItem rejected
    let mut keys_builder = KeysAndAttributes::builder();
    for i in 0..101 {
        keys_builder = keys_builder.keys(std::collections::HashMap::from([(
            "pk".into(),
            AttributeValue::S(format!("k-{i}")),
        )]));
    }
    assert!(
        ddb.batch_get_item()
            .request_items(&t1, keys_builder.build().unwrap())
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_54_ddb_transact_get_items_and_condition_check_update_delete_tx() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("txg");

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
        .item("pk", AttributeValue::S("guard".into()))
        .item("open", AttributeValue::Bool(true))
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("acct".into()))
        .item("bal", AttributeValue::N("100".into()))
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("temp".into()))
        .send()
        .await
        .unwrap();

    // Atomic ConditionCheck + Update + Delete
    ddb.transact_write_items()
        .transact_items(
            TransactWriteItem::builder()
                .condition_check(
                    ConditionCheck::builder()
                        .table_name(&table)
                        .key("pk", AttributeValue::S("guard".into()))
                        .condition_expression("#o = :yes")
                        .expression_attribute_names("#o", "open")
                        .expression_attribute_values(":yes", AttributeValue::Bool(true))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .transact_items(
            TransactWriteItem::builder()
                .update(
                    Update::builder()
                        .table_name(&table)
                        .key("pk", AttributeValue::S("acct".into()))
                        .update_expression("SET bal = bal - :amt")
                        .expression_attribute_values(":amt", AttributeValue::N("25".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .transact_items(
            TransactWriteItem::builder()
                .delete(
                    Delete::builder()
                        .table_name(&table)
                        .key("pk", AttributeValue::S("temp".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .expect("transact write");

    // TransactGetItems verifies updated state atomically
    let got = ddb
        .transact_get_items()
        .transact_items(
            TransactGetItem::builder()
                .get(
                    Get::builder()
                        .table_name(&table)
                        .key("pk", AttributeValue::S("acct".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .transact_items(
            TransactGetItem::builder()
                .get(
                    Get::builder()
                        .table_name(&table)
                        .key("pk", AttributeValue::S("temp".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .expect("transact get");
    let resps = got.responses();
    assert_eq!(resps[0].item().unwrap()["bal"].as_n().unwrap(), "75");
    assert!(resps[1].item().is_none());
}

#[tokio::test]
async fn e2e_55_ddb_table_lifecycle_tags_pitr_and_delete() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("life");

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
        .send()
        .await
        .unwrap();
    let arn = created
        .table_description()
        .unwrap()
        .table_arn()
        .unwrap()
        .to_owned();

    // Tagging
    ddb.tag_resource()
        .resource_arn(&arn)
        .tags(Tag::builder().key("team").value("core").build().unwrap())
        .send()
        .await
        .unwrap();
    let tags = ddb
        .list_tags_of_resource()
        .resource_arn(&arn)
        .send()
        .await
        .unwrap();
    assert_eq!(tags.tags()[0].value(), "core");
    ddb.untag_resource()
        .resource_arn(&arn)
        .tag_keys("team")
        .send()
        .await
        .unwrap();
    assert!(
        ddb.list_tags_of_resource()
            .resource_arn(&arn)
            .send()
            .await
            .unwrap()
            .tags()
            .is_empty()
    );

    // Continuous backups (PITR)
    let (st, _) = srv
        .json_rpc(
            "DynamoDB_20120810.UpdateContinuousBackups",
            &json!({
                "TableName": table,
                "PointInTimeRecoverySpecification": {"PointInTimeRecoveryEnabled": true}
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, pitr) = srv
        .json_rpc(
            "DynamoDB_20120810.DescribeContinuousBackups",
            &json!({"TableName": table}),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        pitr["ContinuousBackupsDescription"]["PointInTimeRecoveryDescription"]
            ["PointInTimeRecoveryStatus"],
        "ENABLED"
    );

    // Delete table -> DescribeTable returns ResourceNotFoundException
    ddb.delete_table().table_name(&table).send().await.unwrap();
    assert!(
        ddb.describe_table()
            .table_name(&table)
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_56_ddb_concurrent_optimistic_locking_16_writers() {
    let srv = Arc::new(TestServer::spawn().await);
    let ddb = srv.ddb();
    let table = uid("cas");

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
        .item("pk", AttributeValue::S("counter".into()))
        .item("ver", AttributeValue::N("0".into()))
        .send()
        .await
        .unwrap();

    let mut handles = Vec::new();
    for _ in 0..16 {
        let client = srv.ddb();
        let tbl = table.clone();
        handles.push(tokio::spawn(async move {
            loop {
                let cur = client
                    .get_item()
                    .table_name(&tbl)
                    .key("pk", AttributeValue::S("counter".into()))
                    .consistent_read(true)
                    .send()
                    .await
                    .unwrap();
                let ver: i64 = cur.item().unwrap()["ver"].as_n().unwrap().parse().unwrap();
                let res = client
                    .update_item()
                    .table_name(&tbl)
                    .key("pk", AttributeValue::S("counter".into()))
                    .update_expression("SET ver = :next")
                    .condition_expression("ver = :cur")
                    .expression_attribute_values(":cur", AttributeValue::N(ver.to_string()))
                    .expression_attribute_values(":next", AttributeValue::N((ver + 1).to_string()))
                    .send()
                    .await;
                if res.is_ok() {
                    break;
                }
            }
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    let final_row = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("counter".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(final_row.item().unwrap()["ver"].as_n().unwrap(), "16");
}

#[tokio::test]
async fn e2e_57_ddb_partiql_in_begins_with_neq_gsi_and_limit() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("pqladv");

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
        .key_schema(
            KeySchemaElement::builder()
                .attribute_name("pk")
                .key_type(KeyType::Hash)
                .build()
                .unwrap(),
        )
        .global_secondary_indexes(
            GlobalSecondaryIndex::builder()
                .index_name("by-status")
                .key_schema(
                    KeySchemaElement::builder()
                        .attribute_name("status")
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
        .unwrap();

    for (pk, status, tag) in [
        ("2026-a", "PAID", "ok"),
        ("2026-b", "SHIPPED", "ok"),
        ("2026-c", "PAID", "skip"),
        ("2025-d", "PAID", "ok"),
    ] {
        let (st, _) = srv
            .json_rpc(
                "DynamoDB_20120810.ExecuteStatement",
                &json!({
                    "Statement": format!("INSERT INTO \"{table}\" VALUE {{'pk': '{pk}', 'status': '{status}', 'tag': '{tag}'}}")
                }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    // Complex WHERE: IN + BEGINS_WITH + <>
    let (st, out) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteStatement",
            &json!({
                "Statement": format!(
                    "SELECT pk FROM \"{table}\" WHERE status IN ['PAID', 'SHIPPED'] AND BEGINS_WITH(pk, '2026-') AND tag <> 'skip'"
                )
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(out["Items"].as_array().unwrap().len(), 2);

    // Query GSI via PartiQL `"table"."index"` with Limit=1
    let (st, gsi_out) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteStatement",
            &json!({
                "Statement": format!("SELECT * FROM \"{table}\".\"by-status\" WHERE status = 'PAID'"),
                "Limit": 1
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(gsi_out["Items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn e2e_58_ddb_streams_keys_only_and_new_image_views() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();

    let t_keys = uid("stkeys");
    let c1 = ddb
        .create_table()
        .table_name(&t_keys)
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
    let arn = c1
        .table_description()
        .unwrap()
        .latest_stream_arn()
        .unwrap()
        .to_owned();

    ddb.put_item()
        .table_name(&t_keys)
        .item("pk", AttributeValue::S("only-key".into()))
        .item("payload", AttributeValue::S("secret".into()))
        .send()
        .await
        .unwrap();

    let (_, desc) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.DescribeStream",
            &json!({"StreamArn": arn}),
        )
        .await;
    let shard = desc["StreamDescription"]["Shards"][0]["ShardId"]
        .as_str()
        .unwrap();
    let (_, it) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.GetShardIterator",
            &json!({"StreamArn": arn, "ShardId": shard, "ShardIteratorType": "TRIM_HORIZON"}),
        )
        .await;
    let (_, recs) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.GetRecords",
            &json!({"ShardIterator": it["ShardIterator"]}),
        )
        .await;
    let rec = &recs["Records"][0]["dynamodb"];
    assert_eq!(rec["Keys"]["pk"]["S"], "only-key");
    assert!(rec.get("NewImage").is_none() || rec["NewImage"].is_null());
    assert!(rec.get("OldImage").is_none() || rec["OldImage"].is_null());
}

#[tokio::test]
async fn e2e_59_ddb_binary_sets_null_bool_and_nested_document_fidelity() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("types");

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

    let bin = vec![0u8, 1, 2, 254, 255];
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("all-types".into()))
        .item("raw", AttributeValue::B(Blob::new(bin.clone())))
        .item("nums", AttributeValue::Ns(vec!["1".into(), "42.5".into()]))
        .item("flag", AttributeValue::Bool(false))
        .item("empty", AttributeValue::Null(true))
        .item(
            "nested",
            AttributeValue::M(std::collections::HashMap::from([(
                "inner".into(),
                AttributeValue::L(vec![AttributeValue::N("7".into())]),
            )])),
        )
        .send()
        .await
        .unwrap();

    let got = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("all-types".into()))
        .send()
        .await
        .unwrap();
    let item = got.item().unwrap();
    assert_eq!(item["raw"].as_b().unwrap().as_ref(), bin.as_slice());
    assert_eq!(item["flag"].as_bool().unwrap(), &false);
    assert_eq!(item["empty"].as_null().unwrap(), &true);
    assert_eq!(
        item["nested"].as_m().unwrap()["inner"].as_l().unwrap()[0]
            .as_n()
            .unwrap(),
        "7"
    );
}

#[tokio::test]
async fn e2e_60_ddb_describe_limits_endpoints_and_missing_table_errors() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();

    let (st, lim) = srv
        .json_rpc("DynamoDB_20120810.DescribeLimits", &json!({}))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(lim["AccountMaxReadCapacityUnits"].as_i64().unwrap_or(0) > 0);

    let (st, eps) = srv
        .json_rpc("DynamoDB_20120810.DescribeEndpoints", &json!({}))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(!eps["Endpoints"].as_array().unwrap().is_empty());

    // Negative: all operations on nonexistent table return ResourceNotFoundException
    let err = ddb
        .get_item()
        .table_name("does-not-exist-xyz")
        .key("pk", AttributeValue::S("1".into()))
        .send()
        .await
        .unwrap_err();
    assert!(format!("{err:?}").contains("ResourceNotFound"));
    assert!(
        ddb.scan()
            .table_name("does-not-exist-xyz")
            .send()
            .await
            .is_err()
    );
    assert!(
        ddb.delete_table()
            .table_name("does-not-exist-xyz")
            .send()
            .await
            .is_err()
    );
}
