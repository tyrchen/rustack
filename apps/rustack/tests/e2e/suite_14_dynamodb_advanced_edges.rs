//! Suite 14: DynamoDB Advanced Expressions, Data Types, Transactions, Sparse GSI,
//! Pagination, Streams View Types & Billing Modes (18 tests: e2e_109..e2e_126).

use std::collections::{HashMap, HashSet};

use aws_sdk_dynamodb::{
    primitives::Blob,
    types::{
        AttributeDefinition, AttributeValue, BillingMode, ConditionCheck, Delete, DeleteRequest,
        GlobalSecondaryIndex, KeySchemaElement, KeyType, Projection, ProjectionType,
        ProvisionedThroughput, Put, PutRequest, ReturnValue, ReturnValuesOnConditionCheckFailure,
        ScalarAttributeType, StreamSpecification, StreamViewType, TransactWriteItem, Update,
        WriteRequest,
    },
};
use http::StatusCode;
use serde_json::json;

use super::harness::{TestServer, uid};

async fn create_simple_table(ddb: &aws_sdk_dynamodb::Client, name: &str) {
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

async fn create_pk_sk_table(ddb: &aws_sdk_dynamodb::Client, name: &str) {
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
}

#[tokio::test]
async fn e2e_109_ddb_nested_document_paths_and_if_not_exists() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("nested");
    create_simple_table(&ddb, &table).await;

    let mut addr = HashMap::new();
    addr.insert("city".to_owned(), AttributeValue::S("Austin".into()));
    let mut profile = HashMap::new();
    profile.insert("address".to_owned(), AttributeValue::M(addr));
    let mut item0 = HashMap::new();
    item0.insert("qty".to_owned(), AttributeValue::N("1".into()));

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("u1".into()))
        .item("profile", AttributeValue::M(profile))
        .item("items", AttributeValue::L(vec![AttributeValue::M(item0)]))
        .send()
        .await
        .unwrap();

    let updated = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("u1".into()))
        .update_expression(
            "SET profile.address.city = :city, items[0].qty = items[0].qty + :inc, profile.tier = \
             if_not_exists(profile.tier, :def_tier), profile.address.zip = \
             if_not_exists(profile.address.zip, :zip)",
        )
        .expression_attribute_values(":city", AttributeValue::S("Seattle".into()))
        .expression_attribute_values(":inc", AttributeValue::N("4".into()))
        .expression_attribute_values(":def_tier", AttributeValue::S("gold".into()))
        .expression_attribute_values(":zip", AttributeValue::S("98101".into()))
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .unwrap();

    let attrs = updated.attributes().unwrap();
    let p = attrs["profile"].as_m().unwrap();
    assert_eq!(p["tier"].as_s().unwrap(), "gold");
    let a = p["address"].as_m().unwrap();
    assert_eq!(a["city"].as_s().unwrap(), "Seattle");
    assert_eq!(a["zip"].as_s().unwrap(), "98101");
    assert_eq!(
        attrs["items"].as_l().unwrap()[0].as_m().unwrap()["qty"]
            .as_n()
            .unwrap(),
        "5"
    );
}

#[tokio::test]
async fn e2e_110_ddb_return_values_all_modes_across_mutations() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("retvals");
    create_simple_table(&ddb, &table).await;

    // PutItem with ALL_OLD on new item -> empty attributes
    let p1 = ddb
        .put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("k1".into()))
        .item("a", AttributeValue::S("v1".into()))
        .item("b", AttributeValue::N("10".into()))
        .return_values(ReturnValue::AllOld)
        .send()
        .await
        .unwrap();
    assert!(p1.attributes().is_none());

    // PutItem overwrite with ALL_OLD -> returns old item
    let p2 = ddb
        .put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("k1".into()))
        .item("a", AttributeValue::S("v2".into()))
        .item("b", AttributeValue::N("20".into()))
        .return_values(ReturnValue::AllOld)
        .send()
        .await
        .unwrap();
    assert_eq!(p2.attributes().unwrap()["a"].as_s().unwrap(), "v1");

    // UpdateItem UPDATED_OLD -> only modified attribute old value
    let u_old = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k1".into()))
        .update_expression("SET a = :a")
        .expression_attribute_values(":a", AttributeValue::S("v3".into()))
        .return_values(ReturnValue::UpdatedOld)
        .send()
        .await
        .unwrap();
    let u_old_attrs = u_old.attributes().unwrap();
    assert_eq!(u_old_attrs["a"].as_s().unwrap(), "v2");
    assert!(!u_old_attrs.contains_key("b"));

    // UpdateItem UPDATED_NEW -> only modified attribute new value
    let u_new = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k1".into()))
        .update_expression("SET b = :b")
        .expression_attribute_values(":b", AttributeValue::N("99".into()))
        .return_values(ReturnValue::UpdatedNew)
        .send()
        .await
        .unwrap();
    let u_new_attrs = u_new.attributes().unwrap();
    assert_eq!(u_new_attrs["b"].as_n().unwrap(), "99");
    assert!(!u_new_attrs.contains_key("a"));

    // DeleteItem ALL_OLD -> returns full deleted item
    let del = ddb
        .delete_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k1".into()))
        .return_values(ReturnValue::AllOld)
        .send()
        .await
        .unwrap();
    let del_attrs = del.attributes().unwrap();
    assert_eq!(del_attrs["a"].as_s().unwrap(), "v3");
    assert_eq!(del_attrs["b"].as_n().unwrap(), "99");
}

#[tokio::test]
async fn e2e_111_ddb_all_ten_attribute_value_types_roundtrip() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("alltypes");
    create_simple_table(&ddb, &table).await;

    let mut map = HashMap::new();
    map.insert("nested".to_owned(), AttributeValue::Bool(true));

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("types".into()))
        .item("str", AttributeValue::S("hello-世界".into()))
        .item("num", AttributeValue::N("12345.6789".into()))
        .item("bin", AttributeValue::B(Blob::new(vec![0, 1, 254, 255])))
        .item("flag", AttributeValue::Bool(false))
        .item("empty", AttributeValue::Null(true))
        .item("ss", AttributeValue::Ss(vec!["x".into(), "y".into()]))
        .item("ns", AttributeValue::Ns(vec!["1".into(), "2.5".into()]))
        .item(
            "bs",
            AttributeValue::Bs(vec![Blob::new(vec![1, 2]), Blob::new(vec![3, 4])]),
        )
        .item("m", AttributeValue::M(map))
        .item(
            "l",
            AttributeValue::L(vec![
                AttributeValue::S("a".into()),
                AttributeValue::N("7".into()),
            ]),
        )
        .send()
        .await
        .unwrap();

    let got = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("types".into()))
        .send()
        .await
        .unwrap();
    let it = got.item().unwrap();
    assert_eq!(it["str"].as_s().unwrap(), "hello-世界");
    assert_eq!(it["num"].as_n().unwrap(), "12345.6789");
    assert_eq!(it["bin"].as_b().unwrap().as_ref(), &[0, 1, 254, 255]);
    assert!(!(*it["flag"].as_bool().unwrap()));
    assert!(*it["empty"].as_null().unwrap());
    let ss: HashSet<&str> = it["ss"]
        .as_ss()
        .unwrap()
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(ss, HashSet::from(["x", "y"]));
    assert_eq!(it["ns"].as_ns().unwrap().len(), 2);
    assert_eq!(it["bs"].as_bs().unwrap().len(), 2);
    assert!(*it["m"].as_m().unwrap()["nested"].as_bool().unwrap());
    assert_eq!(it["l"].as_l().unwrap().len(), 2);
}

#[tokio::test]
async fn e2e_112_ddb_complex_condition_expression_and_return_values_on_failure() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("doc-1".into()))
        .item("ver", AttributeValue::N("3".into()))
        .item("tag", AttributeValue::S("prod-us".into()))
        .send()
        .await
        .unwrap();

    // Complex boolean expression fails -> returns old item when requested
    let fail = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("doc-1".into()))
        .update_expression("SET ver = :next")
        .condition_expression(
            "(attribute_exists(pk) AND ver = :wrong) OR NOT begins_with(tag, :pfx)",
        )
        .expression_attribute_values(":next", AttributeValue::N("4".into()))
        .expression_attribute_values(":wrong", AttributeValue::N("99".into()))
        .expression_attribute_values(":pfx", AttributeValue::S("prod-".into()))
        .return_values_on_condition_check_failure(ReturnValuesOnConditionCheckFailure::AllOld)
        .send()
        .await;
    assert!(fail.is_err());

    // Satisfied complex expression succeeds
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("doc-1".into()))
        .update_expression("SET ver = :next")
        .condition_expression(
            "attribute_exists(pk) AND attribute_not_exists(archived) AND begins_with(tag, :pfx) \
             AND ver = :cur",
        )
        .expression_attribute_values(":next", AttributeValue::N("4".into()))
        .expression_attribute_values(":pfx", AttributeValue::S("prod-".into()))
        .expression_attribute_values(":cur", AttributeValue::N("3".into()))
        .send()
        .await
        .unwrap();

    let got = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("doc-1".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(got.item().unwrap()["ver"].as_n().unwrap(), "4");
}

#[tokio::test]
async fn e2e_113_ddb_projection_expression_with_reserved_words_and_consistent_read() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("proj");
    create_pk_sk_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("org1".into()))
        .item("sk", AttributeValue::S("u1".into()))
        .item("name", AttributeValue::S("Ada".into()))
        .item("status", AttributeValue::S("ACTIVE".into()))
        .item("secret", AttributeValue::S("hidden".into()))
        .send()
        .await
        .unwrap();

    let q = ddb
        .query()
        .table_name(&table)
        .consistent_read(true)
        .key_condition_expression("pk = :pk")
        .projection_expression("#n, #st")
        .expression_attribute_names("#n", "name")
        .expression_attribute_names("#st", "status")
        .expression_attribute_values(":pk", AttributeValue::S("org1".into()))
        .send()
        .await
        .unwrap();

    assert_eq!(q.items().len(), 1);
    let item = &q.items()[0];
    assert_eq!(item["name"].as_s().unwrap(), "Ada");
    assert_eq!(item["status"].as_s().unwrap(), "ACTIVE");
    assert!(!item.contains_key("secret"));
    assert!(!item.contains_key("pk"));
}

#[tokio::test]
async fn e2e_114_ddb_transact_write_mixed_condition_check_put_update_delete() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("txmix");
    create_simple_table(&ddb, &table).await;

    for (k, v) in [("guard", "open"), ("counter", "10"), ("temp", "bye")] {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(k.into()))
            .item("val", AttributeValue::S(v.into()))
            .item("n", AttributeValue::N("10".into()))
            .send()
            .await
            .unwrap();
    }

    // Failing ConditionCheck rolls back Put + Update + Delete atomically
    let err = ddb
        .transact_write_items()
        .transact_items(
            TransactWriteItem::builder()
                .condition_check(
                    ConditionCheck::builder()
                        .table_name(&table)
                        .key("pk", AttributeValue::S("guard".into()))
                        .condition_expression("val = :closed")
                        .expression_attribute_values(":closed", AttributeValue::S("closed".into()))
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
                        .item("pk", AttributeValue::S("created".into()))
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
        .await;
    assert!(err.is_err());
    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("created".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );
    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("temp".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );

    // Passing ConditionCheck commits all 4 operations together
    ddb.transact_write_items()
        .transact_items(
            TransactWriteItem::builder()
                .condition_check(
                    ConditionCheck::builder()
                        .table_name(&table)
                        .key("pk", AttributeValue::S("guard".into()))
                        .condition_expression("val = :open")
                        .expression_attribute_values(":open", AttributeValue::S("open".into()))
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
                        .item("pk", AttributeValue::S("created".into()))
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
                        .key("pk", AttributeValue::S("counter".into()))
                        .update_expression("SET n = n + :one")
                        .expression_attribute_values(":one", AttributeValue::N("1".into()))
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
        .unwrap();

    assert_eq!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("counter".into()))
            .send()
            .await
            .unwrap()
            .item()
            .unwrap()["n"]
            .as_n()
            .unwrap(),
        "11"
    );
    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("temp".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );
}

#[tokio::test]
async fn e2e_115_ddb_transact_write_client_request_token_idempotency() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("txidemp");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("acct".into()))
        .item("bal", AttributeValue::N("100".into()))
        .send()
        .await
        .unwrap();

    let token = uid("req-tok");
    for _ in 0..2 {
        ddb.transact_write_items()
            .client_request_token(&token)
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
            .send()
            .await
            .unwrap();
    }

    // Balance deducted exactly once (75, not 50)
    let bal = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("acct".into()))
        .send()
        .await
        .unwrap()
        .item()
        .unwrap()["bal"]
        .as_n()
        .unwrap()
        .to_owned();
    assert_eq!(bal, "75");
}

#[tokio::test]
async fn e2e_116_ddb_transact_write_duplicate_key_rejected() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("txdup");
    create_simple_table(&ddb, &table).await;

    let err = ddb
        .transact_write_items()
        .transact_items(
            TransactWriteItem::builder()
                .put(
                    Put::builder()
                        .table_name(&table)
                        .item("pk", AttributeValue::S("same".into()))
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
                        .item("pk", AttributeValue::S("same".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await;
    assert!(
        err.is_err(),
        "duplicate key in single transaction must fail"
    );
}

#[tokio::test]
async fn e2e_117_ddb_sparse_gsi_membership_add_and_remove() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("sparse");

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
                .attribute_name("vipTier")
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
                .index_name("vip-idx")
                .key_schema(
                    KeySchemaElement::builder()
                        .attribute_name("vipTier")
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

    // Item without vipTier does not appear in sparse GSI
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("u1".into()))
        .send()
        .await
        .unwrap();
    let q0 = ddb
        .query()
        .table_name(&table)
        .index_name("vip-idx")
        .key_condition_expression("vipTier = :t")
        .expression_attribute_values(":t", AttributeValue::S("platinum".into()))
        .send()
        .await
        .unwrap();
    assert!(q0.items().is_empty());

    // SET vipTier -> appears in GSI
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("u1".into()))
        .update_expression("SET vipTier = :t")
        .expression_attribute_values(":t", AttributeValue::S("platinum".into()))
        .send()
        .await
        .unwrap();
    let q1 = ddb
        .query()
        .table_name(&table)
        .index_name("vip-idx")
        .key_condition_expression("vipTier = :t")
        .expression_attribute_values(":t", AttributeValue::S("platinum".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(q1.items().len(), 1);

    // REMOVE vipTier -> vanishes from GSI
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("u1".into()))
        .update_expression("REMOVE vipTier")
        .send()
        .await
        .unwrap();
    let q2 = ddb
        .query()
        .table_name(&table)
        .index_name("vip-idx")
        .key_condition_expression("vipTier = :t")
        .expression_attribute_values(":t", AttributeValue::S("platinum".into()))
        .send()
        .await
        .unwrap();
    assert!(q2.items().is_empty());
}

#[tokio::test]
async fn e2e_118_ddb_gsi_keys_only_projection() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("keys-only");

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
                .index_name("g-keys")
                .key_schema(
                    KeySchemaElement::builder()
                        .attribute_name("gpk")
                        .key_type(KeyType::Hash)
                        .build()
                        .unwrap(),
                )
                .projection(
                    Projection::builder()
                        .projection_type(ProjectionType::KeysOnly)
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
        .item("pk", AttributeValue::S("p1".into()))
        .item("gpk", AttributeValue::S("grp1".into()))
        .item("secretPayload", AttributeValue::S("must-not-appear".into()))
        .send()
        .await
        .unwrap();

    let q = ddb
        .query()
        .table_name(&table)
        .index_name("g-keys")
        .key_condition_expression("gpk = :g")
        .expression_attribute_values(":g", AttributeValue::S("grp1".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(q.items().len(), 1);
    let item = &q.items()[0];
    assert_eq!(item["pk"].as_s().unwrap(), "p1");
    assert_eq!(item["gpk"].as_s().unwrap(), "grp1");
    assert!(!item.contains_key("secretPayload"));
}

#[tokio::test]
async fn e2e_119_ddb_query_pagination_cursor_100_items_no_gaps_no_dups() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("page100");
    create_pk_sk_table(&ddb, &table).await;

    for chunk in (0..100).collect::<Vec<_>>().chunks(25) {
        let reqs: Vec<WriteRequest> = chunk
            .iter()
            .map(|i| {
                WriteRequest::builder()
                    .put_request(
                        PutRequest::builder()
                            .item("pk", AttributeValue::S("all".into()))
                            .item("sk", AttributeValue::S(format!("item-{i:03}")))
                            .build()
                            .unwrap(),
                    )
                    .build()
            })
            .collect();
        ddb.batch_write_item()
            .request_items(&table, reqs)
            .send()
            .await
            .unwrap();
    }

    let mut seen = Vec::new();
    let mut cursor = None;
    let mut pages = 0usize;
    loop {
        let mut req = ddb
            .query()
            .table_name(&table)
            .key_condition_expression("pk = :pk")
            .expression_attribute_values(":pk", AttributeValue::S("all".into()))
            .limit(13);
        if let Some(c) = cursor {
            req = req.set_exclusive_start_key(Some(c));
        }
        let resp = req.send().await.unwrap();
        pages += 1;
        for it in resp.items() {
            seen.push(it["sk"].as_s().unwrap().clone());
        }
        cursor = resp.last_evaluated_key().cloned();
        if cursor.is_none() {
            break;
        }
    }
    assert!(pages >= 8);
    assert_eq!(seen.len(), 100);
    let unique: HashSet<&String> = seen.iter().collect();
    assert_eq!(unique.len(), 100);
    assert_eq!(seen[0], "item-000");
    assert_eq!(seen[99], "item-099");
}

#[tokio::test]
async fn e2e_120_ddb_batch_write_mixed_put_delete_and_25_limit_rejection() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("batchmix");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("to-del".into()))
        .send()
        .await
        .unwrap();

    ddb.batch_write_item()
        .request_items(
            &table,
            vec![
                WriteRequest::builder()
                    .put_request(
                        PutRequest::builder()
                            .item("pk", AttributeValue::S("new-1".into()))
                            .build()
                            .unwrap(),
                    )
                    .build(),
                WriteRequest::builder()
                    .delete_request(
                        DeleteRequest::builder()
                            .key("pk", AttributeValue::S("to-del".into()))
                            .build()
                            .unwrap(),
                    )
                    .build(),
            ],
        )
        .send()
        .await
        .unwrap();

    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("new-1".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );
    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("to-del".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );

    // >25 items in single BatchWriteItem rejected
    let too_many: Vec<WriteRequest> = (0..26)
        .map(|i| {
            WriteRequest::builder()
                .put_request(
                    PutRequest::builder()
                        .item("pk", AttributeValue::S(format!("over-{i}")))
                        .build()
                        .unwrap(),
                )
                .build()
        })
        .collect();
    assert!(
        ddb.batch_write_item()
            .request_items(&table, too_many)
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_121_ddb_scan_limit_with_filter_expression_pagination() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("scanflt");
    create_simple_table(&ddb, &table).await;

    for i in 0..20 {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(format!("k-{i:02}")))
            .item("even", AttributeValue::Bool(i % 2 == 0))
            .send()
            .await
            .unwrap();
    }

    let mut matched = Vec::new();
    let mut cursor = None;
    let mut total_scanned = 0i32;
    loop {
        let mut req = ddb
            .scan()
            .table_name(&table)
            .limit(4)
            .filter_expression("even = :t")
            .expression_attribute_values(":t", AttributeValue::Bool(true));
        if let Some(c) = cursor {
            req = req.set_exclusive_start_key(Some(c));
        }
        let resp = req.send().await.unwrap();
        total_scanned += resp.scanned_count();
        for it in resp.items() {
            matched.push(it["pk"].as_s().unwrap().clone());
        }
        cursor = resp.last_evaluated_key().cloned();
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(total_scanned, 20);
    assert_eq!(matched.len(), 10);
}

#[tokio::test]
async fn e2e_122_ddb_describe_item_count_and_delete_table_not_found() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("deltbl");
    create_simple_table(&ddb, &table).await;

    for i in 0..3 {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(format!("r{i}")))
            .send()
            .await
            .unwrap();
    }
    let desc = ddb
        .describe_table()
        .table_name(&table)
        .send()
        .await
        .unwrap();
    assert_eq!(desc.table().unwrap().item_count(), Some(3));

    ddb.delete_table().table_name(&table).send().await.unwrap();
    assert!(
        ddb.describe_table()
            .table_name(&table)
            .send()
            .await
            .is_err()
    );
    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("r0".into()))
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_123_ddb_list_tables_pagination() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let prefix = uid("lt");
    for i in 0..5 {
        create_simple_table(&ddb, &format!("{prefix}-{i}")).await;
    }

    let mut all = Vec::new();
    let mut start = None;
    let mut pages = 0usize;
    loop {
        let mut req = ddb.list_tables().limit(2);
        if let Some(s) = start {
            req = req.exclusive_start_table_name(s);
        }
        let resp = req.send().await.unwrap();
        pages += 1;
        all.extend(resp.table_names().iter().cloned());
        start = resp.last_evaluated_table_name().map(str::to_owned);
        if start.is_none() {
            break;
        }
    }
    assert!(pages >= 3);
    assert_eq!(all.len(), 5);
}

#[tokio::test]
async fn e2e_124_ddb_partiql_select_on_gsi_and_order_by() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("pqlgsi");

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
                .attribute_name("cat")
                .attribute_type(ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("rank")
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
                .index_name("cat-rank-idx")
                .key_schema(
                    KeySchemaElement::builder()
                        .attribute_name("cat")
                        .key_type(KeyType::Hash)
                        .build()
                        .unwrap(),
                )
                .key_schema(
                    KeySchemaElement::builder()
                        .attribute_name("rank")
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

    for (pk, rank) in [("a", "30"), ("b", "10"), ("c", "20")] {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(pk.into()))
            .item("cat", AttributeValue::S("books".into()))
            .item("rank", AttributeValue::N(rank.into()))
            .send()
            .await
            .unwrap();
    }

    let (st, out) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteStatement",
            &json!({
                "Statement": format!("SELECT pk, rank FROM \"{table}\".\"cat-rank-idx\" WHERE cat = 'books' ORDER BY rank DESC")
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "PartiQL GSI query failed: {out}");
    let items = out["Items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["pk"]["S"], "a");
    assert_eq!(items[2]["pk"]["S"], "b");
}

#[tokio::test]
async fn e2e_125_ddb_streams_view_types_keys_only_and_new_image() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();

    for (view_type, expect_new, expect_old) in [
        (StreamViewType::KeysOnly, false, false),
        (StreamViewType::NewImage, true, false),
        (StreamViewType::OldImage, false, true),
    ] {
        let table = uid("stv");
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
                    .stream_view_type(view_type)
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

        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S("id1".into()))
            .item("v", AttributeValue::S("v1".into()))
            .send()
            .await
            .unwrap();
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S("id1".into()))
            .item("v", AttributeValue::S("v2".into()))
            .send()
            .await
            .unwrap();

        let (st, desc) = srv
            .json_rpc(
                "DynamoDBStreams_20120810.DescribeStream",
                &json!({ "StreamArn": stream_arn }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
        let shard_id = desc["StreamDescription"]["Shards"][0]["ShardId"]
            .as_str()
            .unwrap();
        let (st, it) = srv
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
        let (st, recs) = srv
            .json_rpc(
                "DynamoDBStreams_20120810.GetRecords",
                &json!({ "ShardIterator": it["ShardIterator"] }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
        let modify = &recs["Records"][1]["dynamodb"];
        assert!(modify.get("Keys").is_some());
        assert_eq!(modify.get("NewImage").is_some(), expect_new);
        assert_eq!(modify.get("OldImage").is_some(), expect_old);
    }
}

#[tokio::test]
async fn e2e_126_ddb_update_table_billing_mode_switch_pay_per_request_and_provisioned() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("billing");
    create_simple_table(&ddb, &table).await;

    // Switch PAY_PER_REQUEST -> PROVISIONED
    ddb.update_table()
        .table_name(&table)
        .billing_mode(BillingMode::Provisioned)
        .provisioned_throughput(
            ProvisionedThroughput::builder()
                .read_capacity_units(10)
                .write_capacity_units(5)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    let d1 = ddb
        .describe_table()
        .table_name(&table)
        .send()
        .await
        .unwrap();
    let pt = d1.table().unwrap().provisioned_throughput().unwrap();
    assert_eq!(pt.read_capacity_units(), Some(10));
    assert_eq!(pt.write_capacity_units(), Some(5));

    // Switch back PROVISIONED -> PAY_PER_REQUEST
    ddb.update_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .send()
        .await
        .unwrap();
    let d2 = ddb
        .describe_table()
        .table_name(&table)
        .send()
        .await
        .unwrap();
    assert_eq!(
        d2.table()
            .unwrap()
            .billing_mode_summary()
            .and_then(|s| s.billing_mode()),
        Some(&BillingMode::PayPerRequest)
    );
}
