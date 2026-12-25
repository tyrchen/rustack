//! Suite 03: DynamoDB Query, Scan, LSI, GSI & Tagging (`e2e_547` – `e2e_567`, 21 tests).

use std::collections::{HashMap, HashSet};

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, CreateGlobalSecondaryIndexAction,
    DeleteGlobalSecondaryIndexAction, GlobalSecondaryIndex, GlobalSecondaryIndexUpdate,
    KeySchemaElement, KeyType, LocalSecondaryIndex, Projection, ProjectionType,
    ProvisionedThroughput, ScalarAttributeType, Select, Tag,
};

use crate::harness::{TestServer, uid};

fn attr_def(name: &str, kind: ScalarAttributeType) -> AttributeDefinition {
    AttributeDefinition::builder()
        .attribute_name(name)
        .attribute_type(kind)
        .build()
        .unwrap()
}

fn key_el(name: &str, kind: KeyType) -> KeySchemaElement {
    KeySchemaElement::builder()
        .attribute_name(name)
        .key_type(kind)
        .build()
        .unwrap()
}

#[tokio::test]
async fn e2e_547_ddb_lsi_keys_only_projection() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("lsi-ko");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .attribute_definitions(attr_def("sk", ScalarAttributeType::S))
        .attribute_definitions(attr_def("lsi_sk", ScalarAttributeType::N))
        .key_schema(key_el("pk", KeyType::Hash))
        .key_schema(key_el("sk", KeyType::Range))
        .local_secondary_indexes(
            LocalSecondaryIndex::builder()
                .index_name("lsi-keys")
                .key_schema(key_el("pk", KeyType::Hash))
                .key_schema(key_el("lsi_sk", KeyType::Range))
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
        .expect("create table with LSI");

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("u1".into()))
        .item("sk", AttributeValue::S("ord-1".into()))
        .item("lsi_sk", AttributeValue::N("200".into()))
        .item("extra", AttributeValue::S("secret".into()))
        .send()
        .await
        .unwrap();

    let out = ddb
        .query()
        .table_name(&table)
        .index_name("lsi-keys")
        .key_condition_expression("pk = :p AND lsi_sk >= :n")
        .expression_attribute_values(":p", AttributeValue::S("u1".into()))
        .expression_attribute_values(":n", AttributeValue::N("100".into()))
        .send()
        .await
        .expect("query LSI");

    let items = out.items();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["pk"].as_s().unwrap(), "u1");
    assert_eq!(items[0]["sk"].as_s().unwrap(), "ord-1");
    assert_eq!(items[0]["lsi_sk"].as_n().unwrap(), "200");
    assert!(
        !items[0].contains_key("extra"),
        "KEYS_ONLY must omit non-key attributes"
    );
}

#[tokio::test]
async fn e2e_548_ddb_lsi_include_and_all_projections() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("lsi-inc-all");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .attribute_definitions(attr_def("sk", ScalarAttributeType::S))
        .attribute_definitions(attr_def("ts", ScalarAttributeType::N))
        .attribute_definitions(attr_def("cat", ScalarAttributeType::S))
        .key_schema(key_el("pk", KeyType::Hash))
        .key_schema(key_el("sk", KeyType::Range))
        .local_secondary_indexes(
            LocalSecondaryIndex::builder()
                .index_name("lsi-inc")
                .key_schema(key_el("pk", KeyType::Hash))
                .key_schema(key_el("ts", KeyType::Range))
                .projection(
                    Projection::builder()
                        .projection_type(ProjectionType::Include)
                        .non_key_attributes("kept")
                        .build(),
                )
                .build()
                .unwrap(),
        )
        .local_secondary_indexes(
            LocalSecondaryIndex::builder()
                .index_name("lsi-all")
                .key_schema(key_el("pk", KeyType::Hash))
                .key_schema(key_el("cat", KeyType::Range))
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
        .item("pk", AttributeValue::S("p1".into()))
        .item("sk", AttributeValue::S("s1".into()))
        .item("ts", AttributeValue::N("10".into()))
        .item("cat", AttributeValue::S("books".into()))
        .item("kept", AttributeValue::S("yes".into()))
        .item("omitted", AttributeValue::S("no".into()))
        .send()
        .await
        .unwrap();

    let inc = ddb
        .query()
        .table_name(&table)
        .index_name("lsi-inc")
        .key_condition_expression("pk = :p")
        .expression_attribute_values(":p", AttributeValue::S("p1".into()))
        .send()
        .await
        .unwrap();
    let it_inc = &inc.items()[0];
    assert_eq!(it_inc["kept"].as_s().unwrap(), "yes");
    assert!(!it_inc.contains_key("omitted"));

    let all = ddb
        .query()
        .table_name(&table)
        .index_name("lsi-all")
        .key_condition_expression("pk = :p")
        .expression_attribute_values(":p", AttributeValue::S("p1".into()))
        .send()
        .await
        .unwrap();
    let it_all = &all.items()[0];
    assert_eq!(it_all["kept"].as_s().unwrap(), "yes");
    assert_eq!(it_all["omitted"].as_s().unwrap(), "no");
}

#[tokio::test]
async fn e2e_549_ddb_gsi_keys_only_include_all_projections() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("gsi-proj");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .attribute_definitions(attr_def("gpk", ScalarAttributeType::S))
        .key_schema(key_el("pk", KeyType::Hash))
        .global_secondary_indexes(
            GlobalSecondaryIndex::builder()
                .index_name("g-ko")
                .key_schema(key_el("gpk", KeyType::Hash))
                .projection(
                    Projection::builder()
                        .projection_type(ProjectionType::KeysOnly)
                        .build(),
                )
                .build()
                .unwrap(),
        )
        .global_secondary_indexes(
            GlobalSecondaryIndex::builder()
                .index_name("g-inc")
                .key_schema(key_el("gpk", KeyType::Hash))
                .projection(
                    Projection::builder()
                        .projection_type(ProjectionType::Include)
                        .non_key_attributes("a")
                        .build(),
                )
                .build()
                .unwrap(),
        )
        .global_secondary_indexes(
            GlobalSecondaryIndex::builder()
                .index_name("g-all")
                .key_schema(key_el("gpk", KeyType::Hash))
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
        .item("pk", AttributeValue::S("k1".into()))
        .item("gpk", AttributeValue::S("grp1".into()))
        .item("a", AttributeValue::S("va".into()))
        .item("b", AttributeValue::S("vb".into()))
        .send()
        .await
        .unwrap();

    let ko = ddb
        .query()
        .table_name(&table)
        .index_name("g-ko")
        .key_condition_expression("gpk = :g")
        .expression_attribute_values(":g", AttributeValue::S("grp1".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(ko.items()[0].len(), 2);

    let inc = ddb
        .query()
        .table_name(&table)
        .index_name("g-inc")
        .key_condition_expression("gpk = :g")
        .expression_attribute_values(":g", AttributeValue::S("grp1".into()))
        .send()
        .await
        .unwrap();
    assert!(inc.items()[0].contains_key("a"));
    assert!(!inc.items()[0].contains_key("b"));

    let all = ddb
        .query()
        .table_name(&table)
        .index_name("g-all")
        .key_condition_expression("gpk = :g")
        .expression_attribute_values(":g", AttributeValue::S("grp1".into()))
        .send()
        .await
        .unwrap();
    assert!(all.items()[0].contains_key("a"));
    assert!(all.items()[0].contains_key("b"));
}

#[tokio::test]
async fn e2e_550_ddb_sparse_gsi_omission_and_reappearance() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("gsi-sparse");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .attribute_definitions(attr_def("badge", ScalarAttributeType::S))
        .key_schema(key_el("pk", KeyType::Hash))
        .global_secondary_indexes(
            GlobalSecondaryIndex::builder()
                .index_name("by-badge")
                .key_schema(key_el("badge", KeyType::Hash))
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

    // Put without `badge` -> omitted from sparse GSI
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("u1".into()))
        .send()
        .await
        .unwrap();

    let q0 = ddb
        .query()
        .table_name(&table)
        .index_name("by-badge")
        .key_condition_expression("badge = :b")
        .expression_attribute_values(":b", AttributeValue::S("vip".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(q0.count(), 0);

    // Add `badge` via UpdateItem -> appears in GSI
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("u1".into()))
        .update_expression("SET badge = :b")
        .expression_attribute_values(":b", AttributeValue::S("vip".into()))
        .send()
        .await
        .unwrap();

    let q1 = ddb
        .query()
        .table_name(&table)
        .index_name("by-badge")
        .key_condition_expression("badge = :b")
        .expression_attribute_values(":b", AttributeValue::S("vip".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(q1.count(), 1);

    // Remove `badge` -> disappears again
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("u1".into()))
        .update_expression("REMOVE badge")
        .send()
        .await
        .unwrap();

    let q2 = ddb
        .query()
        .table_name(&table)
        .index_name("by-badge")
        .key_condition_expression("badge = :b")
        .expression_attribute_values(":b", AttributeValue::S("vip".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(q2.count(), 0);
}

#[tokio::test]
async fn e2e_551_ddb_query_scan_index_forward_true_and_false() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("qry-fwd");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .attribute_definitions(attr_def("sk", ScalarAttributeType::N))
        .key_schema(key_el("pk", KeyType::Hash))
        .key_schema(key_el("sk", KeyType::Range))
        .send()
        .await
        .unwrap();

    for n in [30, 10, 40, 20] {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S("p".into()))
            .item("sk", AttributeValue::N(n.to_string()))
            .send()
            .await
            .unwrap();
    }

    let asc = ddb
        .query()
        .table_name(&table)
        .key_condition_expression("pk = :p")
        .expression_attribute_values(":p", AttributeValue::S("p".into()))
        .scan_index_forward(true)
        .send()
        .await
        .unwrap();
    let asc_sks: Vec<&str> = asc
        .items()
        .iter()
        .map(|i| i["sk"].as_n().unwrap().as_str())
        .collect();
    assert_eq!(asc_sks, vec!["10", "20", "30", "40"]);

    let desc = ddb
        .query()
        .table_name(&table)
        .key_condition_expression("pk = :p")
        .expression_attribute_values(":p", AttributeValue::S("p".into()))
        .scan_index_forward(false)
        .send()
        .await
        .unwrap();
    let desc_sks: Vec<&str> = desc
        .items()
        .iter()
        .map(|i| i["sk"].as_n().unwrap().as_str())
        .collect();
    assert_eq!(desc_sks, vec!["40", "30", "20", "10"]);
}

#[tokio::test]
async fn e2e_552_ddb_query_limit_and_exclusive_start_key_with_filter() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("qry-page");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .attribute_definitions(attr_def("sk", ScalarAttributeType::N))
        .key_schema(key_el("pk", KeyType::Hash))
        .key_schema(key_el("sk", KeyType::Range))
        .send()
        .await
        .unwrap();

    for i in 1..=10 {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S("p".into()))
            .item("sk", AttributeValue::N(i.to_string()))
            .item("even", AttributeValue::Bool(i % 2 == 0))
            .send()
            .await
            .unwrap();
    }

    let mut collected = Vec::new();
    let mut last_key = None;
    let mut pages = 0;
    loop {
        pages += 1;
        let mut req = ddb
            .query()
            .table_name(&table)
            .key_condition_expression("pk = :p")
            .filter_expression("even = :t")
            .expression_attribute_values(":p", AttributeValue::S("p".into()))
            .expression_attribute_values(":t", AttributeValue::Bool(true))
            .limit(3);
        if let Some(lek) = last_key {
            req = req.set_exclusive_start_key(Some(lek));
        }
        let resp = req.send().await.unwrap();
        for item in resp.items() {
            collected.push(item["sk"].as_n().unwrap().parse::<i32>().unwrap());
        }
        last_key = resp.last_evaluated_key().cloned();
        if last_key.is_none() {
            break;
        }
    }

    assert!(
        pages >= 4,
        "expected multiple pages with limit=3, got {pages}"
    );
    assert_eq!(collected, vec![2, 4, 6, 8, 10]);
}

#[tokio::test]
async fn e2e_553_ddb_scan_limit_and_exclusive_start_key_with_filter() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("scan-page");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .key_schema(key_el("pk", KeyType::Hash))
        .send()
        .await
        .unwrap();

    for i in 0..12 {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(format!("item-{i:02}")))
            .item("keep", AttributeValue::Bool(i % 3 == 0))
            .send()
            .await
            .unwrap();
    }

    let mut found = HashSet::new();
    let mut last_key = None;
    let mut pages = 0;
    loop {
        pages += 1;
        let mut req = ddb
            .scan()
            .table_name(&table)
            .filter_expression("keep = :t")
            .expression_attribute_values(":t", AttributeValue::Bool(true))
            .limit(4);
        if let Some(lek) = last_key {
            req = req.set_exclusive_start_key(Some(lek));
        }
        let resp = req.send().await.unwrap();
        for it in resp.items() {
            found.insert(it["pk"].as_s().unwrap().clone());
        }
        last_key = resp.last_evaluated_key().cloned();
        if last_key.is_none() {
            break;
        }
    }

    assert!(pages >= 3);
    let expected: HashSet<String> = [0, 3, 6, 9]
        .iter()
        .map(|i| format!("item-{i:02}"))
        .collect();
    assert_eq!(found, expected);
}

#[tokio::test]
async fn e2e_554_ddb_parallel_scan_four_segments_disjoint_union() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("par-scan");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .key_schema(key_el("pk", KeyType::Hash))
        .send()
        .await
        .unwrap();

    let total_items = 40;
    for i in 0..total_items {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(format!("k-{i:03}")))
            .send()
            .await
            .unwrap();
    }

    let mut union = HashSet::new();
    for seg in 0..4 {
        let mut last_key = None;
        loop {
            let mut req = ddb
                .scan()
                .table_name(&table)
                .total_segments(4)
                .segment(seg)
                .limit(5);
            if let Some(lek) = last_key {
                req = req.set_exclusive_start_key(Some(lek));
            }
            let resp = req.send().await.expect("parallel scan segment");
            for item in resp.items() {
                let pk = item["pk"].as_s().unwrap().clone();
                assert!(
                    union.insert(pk.clone()),
                    "duplicate item {pk} across parallel scan segments"
                );
            }
            last_key = resp.last_evaluated_key().cloned();
            if last_key.is_none() {
                break;
            }
        }
    }
    assert_eq!(union.len(), total_items);
}

#[tokio::test]
async fn e2e_555_ddb_parallel_scan_validation_errors() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("par-scan-err");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .key_schema(key_el("pk", KeyType::Hash))
        .send()
        .await
        .unwrap();

    // Segment >= TotalSegments
    let err1 = ddb
        .scan()
        .table_name(&table)
        .total_segments(4)
        .segment(4)
        .send()
        .await
        .expect_err("segment == total_segments must fail");
    assert!(format!("{err1:?}").contains("ValidationException"));

    // Only TotalSegments without Segment
    let err2 = ddb
        .scan()
        .table_name(&table)
        .total_segments(2)
        .send()
        .await
        .expect_err("missing segment must fail");
    assert!(format!("{err2:?}").contains("ValidationException"));

    // Only Segment without TotalSegments
    let err3 = ddb
        .scan()
        .table_name(&table)
        .segment(0)
        .send()
        .await
        .expect_err("missing total_segments must fail");
    assert!(format!("{err3:?}").contains("ValidationException"));
}

#[tokio::test]
async fn e2e_556_ddb_query_select_count_specific_and_all_projected() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("qry-sel");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .attribute_definitions(attr_def("gpk", ScalarAttributeType::S))
        .key_schema(key_el("pk", KeyType::Hash))
        .global_secondary_indexes(
            GlobalSecondaryIndex::builder()
                .index_name("g1")
                .key_schema(key_el("gpk", KeyType::Hash))
                .projection(
                    Projection::builder()
                        .projection_type(ProjectionType::Include)
                        .non_key_attributes("shown")
                        .build(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    for i in 0..3 {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(format!("k{i}")))
            .item("gpk", AttributeValue::S("grp".into()))
            .item("shown", AttributeValue::S(format!("s{i}")))
            .item("hidden", AttributeValue::S("h".into()))
            .send()
            .await
            .unwrap();
    }

    let cnt = ddb
        .query()
        .table_name(&table)
        .index_name("g1")
        .key_condition_expression("gpk = :g")
        .expression_attribute_values(":g", AttributeValue::S("grp".into()))
        .select(Select::Count)
        .send()
        .await
        .unwrap();
    assert_eq!(cnt.count(), 3);
    assert!(cnt.items().is_empty());

    let proj = ddb
        .query()
        .table_name(&table)
        .index_name("g1")
        .key_condition_expression("gpk = :g")
        .expression_attribute_values(":g", AttributeValue::S("grp".into()))
        .select(Select::AllProjectedAttributes)
        .send()
        .await
        .unwrap();
    assert_eq!(proj.items().len(), 3);
    assert!(proj.items()[0].contains_key("shown"));
    assert!(!proj.items()[0].contains_key("hidden"));

    let spec = ddb
        .query()
        .table_name(&table)
        .index_name("g1")
        .key_condition_expression("gpk = :g")
        .expression_attribute_values(":g", AttributeValue::S("grp".into()))
        .select(Select::SpecificAttributes)
        .projection_expression("pk")
        .send()
        .await
        .unwrap();
    assert_eq!(spec.items()[0].len(), 1);
    assert!(spec.items()[0].contains_key("pk"));
}

#[tokio::test]
async fn e2e_557_ddb_query_select_validation_conflicts() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("qry-sel-err");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .key_schema(key_el("pk", KeyType::Hash))
        .send()
        .await
        .unwrap();

    // Select=COUNT + ProjectionExpression is invalid
    let err1 = ddb
        .query()
        .table_name(&table)
        .key_condition_expression("pk = :p")
        .expression_attribute_values(":p", AttributeValue::S("x".into()))
        .select(Select::Count)
        .projection_expression("pk")
        .send()
        .await
        .expect_err("COUNT with ProjectionExpression must fail");
    assert!(format!("{err1:?}").contains("ValidationException"));

    // ALL_PROJECTED_ATTRIBUTES on base table without IndexName is invalid
    let err2 = ddb
        .query()
        .table_name(&table)
        .key_condition_expression("pk = :p")
        .expression_attribute_values(":p", AttributeValue::S("x".into()))
        .select(Select::AllProjectedAttributes)
        .send()
        .await
        .expect_err("ALL_PROJECTED_ATTRIBUTES on base table must fail");
    assert!(format!("{err2:?}").contains("ValidationException"));
}

#[tokio::test]
async fn e2e_558_ddb_gsi_sk_between_and_begins_with() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("gsi-sk-str");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .attribute_definitions(attr_def("gpk", ScalarAttributeType::S))
        .attribute_definitions(attr_def("gsk", ScalarAttributeType::S))
        .key_schema(key_el("pk", KeyType::Hash))
        .global_secondary_indexes(
            GlobalSecondaryIndex::builder()
                .index_name("g-str")
                .key_schema(key_el("gpk", KeyType::Hash))
                .key_schema(key_el("gsk", KeyType::Range))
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

    for (id, gsk) in [
        ("1", "2026-01-05"),
        ("2", "2026-02-10"),
        ("3", "2026-02-20"),
        ("4", "2026-03-01"),
    ] {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(id.into()))
            .item("gpk", AttributeValue::S("acct".into()))
            .item("gsk", AttributeValue::S(gsk.into()))
            .send()
            .await
            .unwrap();
    }

    let bw = ddb
        .query()
        .table_name(&table)
        .index_name("g-str")
        .key_condition_expression("gpk = :g AND begins_with(gsk, :pre)")
        .expression_attribute_values(":g", AttributeValue::S("acct".into()))
        .expression_attribute_values(":pre", AttributeValue::S("2026-02".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(bw.count(), 2);

    let btw = ddb
        .query()
        .table_name(&table)
        .index_name("g-str")
        .key_condition_expression("gpk = :g AND gsk BETWEEN :a AND :b")
        .expression_attribute_values(":g", AttributeValue::S("acct".into()))
        .expression_attribute_values(":a", AttributeValue::S("2026-01-01".into()))
        .expression_attribute_values(":b", AttributeValue::S("2026-02-15".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(btw.count(), 2);
}

#[tokio::test]
async fn e2e_559_ddb_gsi_sk_comparison_operators_lt_le_gt_ge() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("gsi-sk-num");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .attribute_definitions(attr_def("gpk", ScalarAttributeType::S))
        .attribute_definitions(attr_def("gsk", ScalarAttributeType::N))
        .key_schema(key_el("pk", KeyType::Hash))
        .global_secondary_indexes(
            GlobalSecondaryIndex::builder()
                .index_name("g-num")
                .key_schema(key_el("gpk", KeyType::Hash))
                .key_schema(key_el("gsk", KeyType::Range))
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

    for n in [10, 20, 30, 40] {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(format!("k{n}")))
            .item("gpk", AttributeValue::S("g".into()))
            .item("gsk", AttributeValue::N(n.to_string()))
            .send()
            .await
            .unwrap();
    }

    for (op, expected) in [("<", 1), ("<=", 2), (">", 2), (">=", 3)] {
        let out = ddb
            .query()
            .table_name(&table)
            .index_name("g-num")
            .key_condition_expression(format!("gpk = :g AND gsk {op} :v"))
            .expression_attribute_values(":g", AttributeValue::S("g".into()))
            .expression_attribute_values(":v", AttributeValue::N("20".into()))
            .send()
            .await
            .unwrap();
        assert_eq!(out.count(), expected, "failed for op {op}");
    }
}

#[tokio::test]
async fn e2e_560_ddb_lsi_sk_comparison_operators_and_begins_with() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("lsi-ops");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .attribute_definitions(attr_def("sk", ScalarAttributeType::S))
        .attribute_definitions(attr_def("lsk", ScalarAttributeType::S))
        .key_schema(key_el("pk", KeyType::Hash))
        .key_schema(key_el("sk", KeyType::Range))
        .local_secondary_indexes(
            LocalSecondaryIndex::builder()
                .index_name("lsi1")
                .key_schema(key_el("pk", KeyType::Hash))
                .key_schema(key_el("lsk", KeyType::Range))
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

    for (sk, lsk) in [("1", "a-1"), ("2", "a-2"), ("3", "b-1"), ("4", "c-1")] {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S("p".into()))
            .item("sk", AttributeValue::S(sk.into()))
            .item("lsk", AttributeValue::S(lsk.into()))
            .send()
            .await
            .unwrap();
    }

    let bw = ddb
        .query()
        .table_name(&table)
        .index_name("lsi1")
        .key_condition_expression("pk = :p AND begins_with(lsk, :pre)")
        .expression_attribute_values(":p", AttributeValue::S("p".into()))
        .expression_attribute_values(":pre", AttributeValue::S("a-".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(bw.count(), 2);

    let btw = ddb
        .query()
        .table_name(&table)
        .index_name("lsi1")
        .key_condition_expression("pk = :p AND lsk BETWEEN :lo AND :hi")
        .expression_attribute_values(":p", AttributeValue::S("p".into()))
        .expression_attribute_values(":lo", AttributeValue::S("a-2".into()))
        .expression_attribute_values(":hi", AttributeValue::S("b-9".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(btw.count(), 2);

    let gt = ddb
        .query()
        .table_name(&table)
        .index_name("lsi1")
        .key_condition_expression("pk = :p AND lsk > :v")
        .expression_attribute_values(":p", AttributeValue::S("p".into()))
        .expression_attribute_values(":v", AttributeValue::S("b-1".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(gt.count(), 1);
}

#[tokio::test]
async fn e2e_561_ddb_update_table_create_gsi_backfills_existing_items() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-tbl-addgsi");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .key_schema(key_el("pk", KeyType::Hash))
        .send()
        .await
        .unwrap();

    // Seed items before GSI exists
    for i in 0..3 {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(format!("u{i}")))
            .item("email", AttributeValue::S(format!("u{i}@example.com")))
            .send()
            .await
            .unwrap();
    }

    ddb.update_table()
        .table_name(&table)
        .attribute_definitions(attr_def("email", ScalarAttributeType::S))
        .global_secondary_index_updates(
            GlobalSecondaryIndexUpdate::builder()
                .create(
                    CreateGlobalSecondaryIndexAction::builder()
                        .index_name("by-email")
                        .key_schema(key_el("email", KeyType::Hash))
                        .projection(
                            Projection::builder()
                                .projection_type(ProjectionType::All)
                                .build(),
                        )
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .expect("UpdateTable create GSI");

    let q = ddb
        .query()
        .table_name(&table)
        .index_name("by-email")
        .key_condition_expression("email = :e")
        .expression_attribute_values(":e", AttributeValue::S("u1@example.com".into()))
        .send()
        .await
        .expect("query backfilled GSI");
    assert_eq!(q.count(), 1);
    assert_eq!(q.items()[0]["pk"].as_s().unwrap(), "u1");
}

#[tokio::test]
async fn e2e_562_ddb_update_table_delete_gsi_removes_index() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-tbl-delgsi");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .attribute_definitions(attr_def("gpk", ScalarAttributeType::S))
        .key_schema(key_el("pk", KeyType::Hash))
        .global_secondary_indexes(
            GlobalSecondaryIndex::builder()
                .index_name("to-remove")
                .key_schema(key_el("gpk", KeyType::Hash))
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

    ddb.update_table()
        .table_name(&table)
        .global_secondary_index_updates(
            GlobalSecondaryIndexUpdate::builder()
                .delete(
                    DeleteGlobalSecondaryIndexAction::builder()
                        .index_name("to-remove")
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .expect("delete GSI");

    let err = ddb
        .query()
        .table_name(&table)
        .index_name("to-remove")
        .key_condition_expression("gpk = :g")
        .expression_attribute_values(":g", AttributeValue::S("x".into()))
        .send()
        .await
        .expect_err("deleted GSI must not be queryable");
    assert!(format!("{err:?}").contains("ValidationException"));
}

#[tokio::test]
async fn e2e_563_ddb_update_table_billing_mode_and_provisioned_throughput() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-tbl-bill");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .key_schema(key_el("pk", KeyType::Hash))
        .send()
        .await
        .unwrap();

    ddb.update_table()
        .table_name(&table)
        .billing_mode(BillingMode::Provisioned)
        .provisioned_throughput(
            ProvisionedThroughput::builder()
                .read_capacity_units(15)
                .write_capacity_units(25)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("switch to Provisioned");

    let desc = ddb
        .describe_table()
        .table_name(&table)
        .send()
        .await
        .unwrap();
    let tbl = desc.table().unwrap();
    let pt = tbl.provisioned_throughput().unwrap();
    assert_eq!(pt.read_capacity_units(), Some(15));
    assert_eq!(pt.write_capacity_units(), Some(25));
}

#[tokio::test]
async fn e2e_564_ddb_query_consistent_read_on_gsi_rejected() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("gsi-cr-err");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .attribute_definitions(attr_def("gpk", ScalarAttributeType::S))
        .key_schema(key_el("pk", KeyType::Hash))
        .global_secondary_indexes(
            GlobalSecondaryIndex::builder()
                .index_name("g1")
                .key_schema(key_el("gpk", KeyType::Hash))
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

    let err = ddb
        .query()
        .table_name(&table)
        .index_name("g1")
        .consistent_read(true)
        .key_condition_expression("gpk = :g")
        .expression_attribute_values(":g", AttributeValue::S("x".into()))
        .send()
        .await
        .expect_err("ConsistentRead on GSI must be rejected");
    assert!(format!("{err:?}").contains("ValidationException"));
}

#[tokio::test]
async fn e2e_565_ddb_table_tag_untag_list_tags_full_lifecycle() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("tbl-tags");

    let created = ddb
        .create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .key_schema(key_el("pk", KeyType::Hash))
        .send()
        .await
        .unwrap();
    let arn = created
        .table_description()
        .unwrap()
        .table_arn()
        .unwrap()
        .to_owned();

    ddb.tag_resource()
        .resource_arn(&arn)
        .tags(Tag::builder().key("env").value("staging").build().unwrap())
        .tags(Tag::builder().key("team").value("core").build().unwrap())
        .send()
        .await
        .expect("tag_resource");

    // Overwrite `env` tag
    ddb.tag_resource()
        .resource_arn(&arn)
        .tags(Tag::builder().key("env").value("prod").build().unwrap())
        .send()
        .await
        .unwrap();

    let listed = ddb
        .list_tags_of_resource()
        .resource_arn(&arn)
        .send()
        .await
        .unwrap();
    let map: HashMap<_, _> = listed.tags().iter().map(|t| (t.key(), t.value())).collect();
    assert_eq!(map.get("env"), Some(&"prod"));
    assert_eq!(map.get("team"), Some(&"core"));

    ddb.untag_resource()
        .resource_arn(&arn)
        .tag_keys("team")
        .send()
        .await
        .expect("untag_resource");

    let after = ddb
        .list_tags_of_resource()
        .resource_arn(&arn)
        .send()
        .await
        .unwrap();
    assert_eq!(after.tags().len(), 1);
    assert_eq!(after.tags()[0].key(), "env");
}

#[tokio::test]
async fn e2e_566_ddb_query_projection_nested_paths_and_list_index() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("qry-proj-nest");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .key_schema(key_el("pk", KeyType::Hash))
        .send()
        .await
        .unwrap();

    let mut meta = HashMap::new();
    meta.insert("author".to_owned(), AttributeValue::S("ada".into()));
    meta.insert("secret".to_owned(), AttributeValue::S("hide".into()));

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("doc1".into()))
        .item("meta", AttributeValue::M(meta))
        .item(
            "tags",
            AttributeValue::L(vec![
                AttributeValue::S("first".into()),
                AttributeValue::S("second".into()),
            ]),
        )
        .item("body", AttributeValue::S("large".into()))
        .send()
        .await
        .unwrap();

    let out = ddb
        .query()
        .table_name(&table)
        .key_condition_expression("pk = :p")
        .expression_attribute_values(":p", AttributeValue::S("doc1".into()))
        .projection_expression("meta.author, tags[0]")
        .send()
        .await
        .unwrap();

    let it = &out.items()[0];
    assert!(!it.contains_key("body"));
    let m = it["meta"].as_m().unwrap();
    assert_eq!(m["author"].as_s().unwrap(), "ada");
    assert!(!m.contains_key("secret"));
    assert_eq!(it["tags"].as_l().unwrap().len(), 1);
    assert_eq!(it["tags"].as_l().unwrap()[0].as_s().unwrap(), "first");
}

#[tokio::test]
async fn e2e_567_ddb_scan_on_gsi_only_scans_projected_sparse_items() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("scan-gsi");

    ddb.create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(attr_def("pk", ScalarAttributeType::S))
        .attribute_definitions(attr_def("gpk", ScalarAttributeType::S))
        .key_schema(key_el("pk", KeyType::Hash))
        .global_secondary_indexes(
            GlobalSecondaryIndex::builder()
                .index_name("sparse-idx")
                .key_schema(key_el("gpk", KeyType::Hash))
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
        .item("pk", AttributeValue::S("in-idx".into()))
        .item("gpk", AttributeValue::S("g1".into()))
        .item("extra", AttributeValue::S("nope".into()))
        .send()
        .await
        .unwrap();

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("not-in-idx".into()))
        .send()
        .await
        .unwrap();

    let scan = ddb
        .scan()
        .table_name(&table)
        .index_name("sparse-idx")
        .send()
        .await
        .unwrap();
    assert_eq!(scan.count(), 1);
    assert_eq!(scan.items()[0]["pk"].as_s().unwrap(), "in-idx");
    assert!(!scan.items()[0].contains_key("extra"));
}
