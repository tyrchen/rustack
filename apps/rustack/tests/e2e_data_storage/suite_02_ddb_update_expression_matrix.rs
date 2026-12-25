//! Suite 02: DynamoDB Update Expression & Return Matrix (`e2e_526` – `e2e_546`, 21 tests).

use std::collections::HashMap;

use aws_sdk_dynamodb::{
    primitives::Blob,
    types::{
        AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
        ReturnConsumedCapacity, ReturnValue, ScalarAttributeType,
    },
};
use http::StatusCode;
use serde_json::json;

use crate::harness::{TestServer, uid};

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
        .expect("create_table");
}

#[tokio::test]
async fn e2e_526_ddb_update_set_arithmetic_add_sub_integers() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-arith-int");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("a1".into()))
        .item("credits", AttributeValue::N("100".into()))
        .item("debits", AttributeValue::N("40".into()))
        .send()
        .await
        .unwrap();

    let out = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("a1".into()))
        .update_expression("SET credits = credits + :add, debits = debits - :sub")
        .expression_attribute_values(":add", AttributeValue::N("25".into()))
        .expression_attribute_values(":sub", AttributeValue::N("15".into()))
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .expect("arithmetic update");

    let attrs = out.attributes().unwrap();
    assert_eq!(attrs["credits"].as_n().unwrap(), "125");
    assert_eq!(attrs["debits"].as_n().unwrap(), "25");
}

#[tokio::test]
async fn e2e_527_ddb_update_set_arithmetic_decimals_and_negatives() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-arith-dec");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("d1".into()))
        .item("bal", AttributeValue::N("10.25".into()))
        .send()
        .await
        .unwrap();

    let out = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("d1".into()))
        .update_expression("SET bal = bal - :amt")
        .expression_attribute_values(":amt", AttributeValue::N("15.75".into()))
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .expect("decimal subtraction");

    let val: f64 = out.attributes().unwrap()["bal"]
        .as_n()
        .unwrap()
        .parse()
        .unwrap();
    assert!((val - (-5.5)).abs() < 1e-9, "expected -5.5, got {val}");

    let out2 = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("d1".into()))
        .update_expression("SET bal = bal + :delta")
        .expression_attribute_values(":delta", AttributeValue::N("-2.25".into()))
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .expect("add negative");

    let val2: f64 = out2.attributes().unwrap()["bal"]
        .as_n()
        .unwrap()
        .parse()
        .unwrap();
    assert!((val2 - (-7.75)).abs() < 1e-9, "expected -7.75, got {val2}");
}

#[tokio::test]
async fn e2e_528_ddb_update_set_if_not_exists_absent_vs_present() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-ine");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("k1".into()))
        .item("existing", AttributeValue::S("keep-me".into()))
        .send()
        .await
        .unwrap();

    // Absent gets default; present retains original; composed with `+` initializes then adds
    let out = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k1".into()))
        .update_expression(
            "SET existing = if_not_exists(existing, :def1), fresh = if_not_exists(fresh, :def2), \
             hits = if_not_exists(hits, :zero) + :one",
        )
        .expression_attribute_values(":def1", AttributeValue::S("overwrite".into()))
        .expression_attribute_values(":def2", AttributeValue::S("initialized".into()))
        .expression_attribute_values(":zero", AttributeValue::N("0".into()))
        .expression_attribute_values(":one", AttributeValue::N("1".into()))
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .expect("if_not_exists update");

    let attrs = out.attributes().unwrap();
    assert_eq!(attrs["existing"].as_s().unwrap(), "keep-me");
    assert_eq!(attrs["fresh"].as_s().unwrap(), "initialized");
    assert_eq!(attrs["hits"].as_n().unwrap(), "1");

    // Second increment uses existing `hits`
    let out2 = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k1".into()))
        .update_expression("SET hits = if_not_exists(hits, :zero) + :one")
        .expression_attribute_values(":zero", AttributeValue::N("0".into()))
        .expression_attribute_values(":one", AttributeValue::N("1".into()))
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .unwrap();
    assert_eq!(out2.attributes().unwrap()["hits"].as_n().unwrap(), "2");
}

#[tokio::test]
async fn e2e_529_ddb_update_set_list_append_append_and_prepend() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-lapp");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("l1".into()))
        .item(
            "seq",
            AttributeValue::L(vec![
                AttributeValue::S("mid1".into()),
                AttributeValue::S("mid2".into()),
            ]),
        )
        .send()
        .await
        .unwrap();

    // Append to end
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("l1".into()))
        .update_expression("SET seq = list_append(seq, :tail)")
        .expression_attribute_values(
            ":tail",
            AttributeValue::L(vec![AttributeValue::S("end".into())]),
        )
        .send()
        .await
        .expect("append");

    // Prepend to front
    let out = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("l1".into()))
        .update_expression("SET seq = list_append(:head, seq)")
        .expression_attribute_values(
            ":head",
            AttributeValue::L(vec![AttributeValue::S("start".into())]),
        )
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .expect("prepend");

    let vals: Vec<&str> = out.attributes().unwrap()["seq"]
        .as_l()
        .unwrap()
        .iter()
        .map(|v| v.as_s().unwrap().as_str())
        .collect();
    assert_eq!(vals, vec!["start", "mid1", "mid2", "end"]);
}

#[tokio::test]
async fn e2e_530_ddb_update_set_nested_map_deep_paths() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-deep");
    create_simple_table(&ddb, &table).await;

    let mut leaf = HashMap::new();
    leaf.insert("x".to_owned(), AttributeValue::N("1".into()));
    leaf.insert("keep".to_owned(), AttributeValue::S("untouched".into()));
    let mut mid = HashMap::new();
    mid.insert("inner".to_owned(), AttributeValue::M(leaf));

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("m1".into()))
        .item("root", AttributeValue::M(mid))
        .send()
        .await
        .unwrap();

    let out = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("m1".into()))
        .update_expression("SET root.inner.x = root.inner.x + :inc, root.inner.added = :newv")
        .expression_attribute_values(":inc", AttributeValue::N("9".into()))
        .expression_attribute_values(":newv", AttributeValue::S("ok".into()))
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .expect("deep path set");

    let inner = out.attributes().unwrap()["root"].as_m().unwrap()["inner"]
        .as_m()
        .unwrap();
    assert_eq!(inner["x"].as_n().unwrap(), "10");
    assert_eq!(inner["keep"].as_s().unwrap(), "untouched");
    assert_eq!(inner["added"].as_s().unwrap(), "ok");
}

#[tokio::test]
async fn e2e_531_ddb_update_set_list_index_replace_and_append_beyond_end() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-lidx");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("li1".into()))
        .item(
            "arr",
            AttributeValue::L(vec![
                AttributeValue::S("a".into()),
                AttributeValue::S("b".into()),
                AttributeValue::S("c".into()),
            ]),
        )
        .send()
        .await
        .unwrap();

    // Replace index 1 and write beyond end (index 99 appends per DynamoDB semantics)
    let out = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("li1".into()))
        .update_expression("SET arr[1] = :b2, arr[99] = :d")
        .expression_attribute_values(":b2", AttributeValue::S("B".into()))
        .expression_attribute_values(":d", AttributeValue::S("d".into()))
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .expect("list index set");

    let vals: Vec<&str> = out.attributes().unwrap()["arr"]
        .as_l()
        .unwrap()
        .iter()
        .map(|v| v.as_s().unwrap().as_str())
        .collect();
    assert_eq!(vals, vec!["a", "B", "c", "d"]);
}

#[tokio::test]
async fn e2e_532_ddb_update_remove_multiple_attributes_and_nested_keys() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-rem");
    create_simple_table(&ddb, &table).await;

    let mut nested = HashMap::new();
    nested.insert("drop_me".to_owned(), AttributeValue::S("bye".into()));
    nested.insert("stay".to_owned(), AttributeValue::S("here".into()));

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("r1".into()))
        .item("a", AttributeValue::S("1".into()))
        .item("b", AttributeValue::S("2".into()))
        .item("c", AttributeValue::S("3".into()))
        .item("meta", AttributeValue::M(nested))
        .send()
        .await
        .unwrap();

    let out = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("r1".into()))
        .update_expression("REMOVE a, b, meta.drop_me, nonexistent")
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .expect("multi remove");

    let attrs = out.attributes().unwrap();
    assert!(!attrs.contains_key("a"));
    assert!(!attrs.contains_key("b"));
    assert_eq!(attrs["c"].as_s().unwrap(), "3");
    let meta = attrs["meta"].as_m().unwrap();
    assert!(!meta.contains_key("drop_me"));
    assert_eq!(meta["stay"].as_s().unwrap(), "here");
}

#[tokio::test]
async fn e2e_533_ddb_update_remove_list_indices_shifts_remaining() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-reml");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("rl1".into()))
        .item(
            "arr",
            AttributeValue::L(vec![
                AttributeValue::S("zero".into()),
                AttributeValue::S("one".into()),
                AttributeValue::S("two".into()),
                AttributeValue::S("three".into()),
            ]),
        )
        .send()
        .await
        .unwrap();

    let out = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("rl1".into()))
        .update_expression("REMOVE arr[0], arr[2]")
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .expect("remove list indices");

    let vals: Vec<&str> = out.attributes().unwrap()["arr"]
        .as_l()
        .unwrap()
        .iter()
        .map(|v| v.as_s().unwrap().as_str())
        .collect();
    assert_eq!(vals, vec!["one", "three"]);
}

#[tokio::test]
async fn e2e_534_ddb_update_add_number_existing_and_absent_initializes() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-addn");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("an1".into()))
        .item("existing", AttributeValue::N("10".into()))
        .send()
        .await
        .unwrap();

    let out = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("an1".into()))
        .update_expression("ADD existing :neg, brand_new :init")
        .expression_attribute_values(":neg", AttributeValue::N("-3".into()))
        .expression_attribute_values(":init", AttributeValue::N("42".into()))
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .expect("ADD numbers");

    let attrs = out.attributes().unwrap();
    assert_eq!(attrs["existing"].as_n().unwrap(), "7");
    assert_eq!(attrs["brand_new"].as_n().unwrap(), "42");
}

#[tokio::test]
async fn e2e_535_ddb_update_add_sets_ss_ns_bs_union_dedup() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-adds");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("as1".into()))
        .item("ss", AttributeValue::Ss(vec!["a".into(), "b".into()]))
        .item("ns", AttributeValue::Ns(vec!["1".into()]))
        .item("bs", AttributeValue::Bs(vec![Blob::new(b"x".as_slice())]))
        .send()
        .await
        .unwrap();

    let out = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("as1".into()))
        .update_expression("ADD ss :ss, ns :ns, bs :bs")
        .expression_attribute_values(":ss", AttributeValue::Ss(vec!["b".into(), "c".into()]))
        .expression_attribute_values(":ns", AttributeValue::Ns(vec!["1".into(), "2".into()]))
        .expression_attribute_values(
            ":bs",
            AttributeValue::Bs(vec![Blob::new(b"x".as_slice()), Blob::new(b"y".as_slice())]),
        )
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .expect("ADD sets");

    let attrs = out.attributes().unwrap();
    let mut ss = attrs["ss"].as_ss().unwrap().clone();
    ss.sort();
    assert_eq!(ss, vec!["a", "b", "c"]);

    let mut ns = attrs["ns"].as_ns().unwrap().clone();
    ns.sort();
    assert_eq!(ns, vec!["1", "2"]);

    assert_eq!(attrs["bs"].as_bs().unwrap().len(), 2);
}

#[tokio::test]
async fn e2e_536_ddb_update_delete_sets_ss_ns_bs_and_empty_removal() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-dels");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("ds1".into()))
        .item("ss", AttributeValue::Ss(vec!["a".into(), "b".into()]))
        .item("ns", AttributeValue::Ns(vec!["1".into()]))
        .item(
            "bs",
            AttributeValue::Bs(vec![Blob::new(b"p".as_slice()), Blob::new(b"q".as_slice())]),
        )
        .send()
        .await
        .unwrap();

    // Deleting last element of `ns` must drop `ns` completely (DynamoDB forbids empty sets)
    let out = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("ds1".into()))
        .update_expression("DELETE ss :ss, ns :ns, bs :bs")
        .expression_attribute_values(":ss", AttributeValue::Ss(vec!["a".into()]))
        .expression_attribute_values(":ns", AttributeValue::Ns(vec!["1".into()]))
        .expression_attribute_values(":bs", AttributeValue::Bs(vec![Blob::new(b"p".as_slice())]))
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .expect("DELETE sets");

    let attrs = out.attributes().unwrap();
    assert_eq!(attrs["ss"].as_ss().unwrap(), &vec!["b".to_owned()]);
    assert!(!attrs.contains_key("ns"), "empty set must be removed");
    assert_eq!(
        attrs["bs"].as_bs().unwrap(),
        &vec![Blob::new(b"q".as_slice())]
    );
}

#[tokio::test]
async fn e2e_537_ddb_update_combined_set_remove_add_delete_single_call() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-combo");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("cb1".into()))
        .item("title", AttributeValue::S("old".into()))
        .item("obsolete", AttributeValue::S("drop".into()))
        .item("views", AttributeValue::N("5".into()))
        .item(
            "roles",
            AttributeValue::Ss(vec!["viewer".into(), "temp".into()]),
        )
        .send()
        .await
        .unwrap();

    let out = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("cb1".into()))
        .update_expression("SET title = :t REMOVE obsolete ADD views :inc DELETE roles :rm")
        .expression_attribute_values(":t", AttributeValue::S("new".into()))
        .expression_attribute_values(":inc", AttributeValue::N("3".into()))
        .expression_attribute_values(":rm", AttributeValue::Ss(vec!["temp".into()]))
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .expect("combined 4-clause update");

    let attrs = out.attributes().unwrap();
    assert_eq!(attrs["title"].as_s().unwrap(), "new");
    assert!(!attrs.contains_key("obsolete"));
    assert_eq!(attrs["views"].as_n().unwrap(), "8");
    assert_eq!(attrs["roles"].as_ss().unwrap(), &vec!["viewer".to_owned()]);
}

#[tokio::test]
async fn e2e_538_ddb_update_return_values_none_and_all_old() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-rv-old");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("rv1".into()))
        .item("a", AttributeValue::S("v1".into()))
        .item("untouched", AttributeValue::S("keep".into()))
        .send()
        .await
        .unwrap();

    // NONE returns no attributes
    let none_out = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("rv1".into()))
        .update_expression("SET a = :v2")
        .expression_attribute_values(":v2", AttributeValue::S("v2".into()))
        .return_values(ReturnValue::None)
        .send()
        .await
        .unwrap();
    assert!(none_out.attributes().is_none());

    // ALL_OLD returns complete prior item including untouched attributes
    let old_out = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("rv1".into()))
        .update_expression("SET a = :v3")
        .expression_attribute_values(":v3", AttributeValue::S("v3".into()))
        .return_values(ReturnValue::AllOld)
        .send()
        .await
        .unwrap();
    let attrs = old_out.attributes().unwrap();
    assert_eq!(attrs["pk"].as_s().unwrap(), "rv1");
    assert_eq!(attrs["a"].as_s().unwrap(), "v2");
    assert_eq!(attrs["untouched"].as_s().unwrap(), "keep");
}

#[tokio::test]
async fn e2e_539_ddb_update_return_values_all_new() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-rv-new");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("rv2".into()))
        .item("a", AttributeValue::N("1".into()))
        .item("keep", AttributeValue::S("yes".into()))
        .send()
        .await
        .unwrap();

    let out = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("rv2".into()))
        .update_expression("SET a = :a2, added = :add")
        .expression_attribute_values(":a2", AttributeValue::N("2".into()))
        .expression_attribute_values(":add", AttributeValue::Bool(true))
        .return_values(ReturnValue::AllNew)
        .send()
        .await
        .unwrap();

    let attrs = out.attributes().unwrap();
    assert_eq!(attrs.len(), 4);
    assert_eq!(attrs["a"].as_n().unwrap(), "2");
    assert_eq!(attrs["keep"].as_s().unwrap(), "yes");
    assert_eq!(attrs["added"].as_bool().unwrap(), &true);
}

#[tokio::test]
async fn e2e_540_ddb_update_return_values_updated_old_and_updated_new() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-rv-upd");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("rv3".into()))
        .item("a", AttributeValue::S("old-a".into()))
        .item("untouched", AttributeValue::S("stay".into()))
        .send()
        .await
        .unwrap();

    let uold = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("rv3".into()))
        .update_expression("SET a = :a2, added = :n")
        .expression_attribute_values(":a2", AttributeValue::S("mid-a".into()))
        .expression_attribute_values(":n", AttributeValue::N("1".into()))
        .return_values(ReturnValue::UpdatedOld)
        .send()
        .await
        .unwrap();
    let old_attrs = uold.attributes().unwrap();
    assert_eq!(old_attrs["a"].as_s().unwrap(), "old-a");
    assert!(!old_attrs.contains_key("untouched"));
    assert!(!old_attrs.contains_key("pk"));

    let unew = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("rv3".into()))
        .update_expression("SET a = :a3")
        .expression_attribute_values(":a3", AttributeValue::S("new-a".into()))
        .return_values(ReturnValue::UpdatedNew)
        .send()
        .await
        .unwrap();
    let new_attrs = unew.attributes().unwrap();
    assert_eq!(new_attrs.len(), 1);
    assert_eq!(new_attrs["a"].as_s().unwrap(), "new-a");
}

#[tokio::test]
async fn e2e_541_ddb_put_and_delete_return_values_all_old() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-rv-pd");
    create_simple_table(&ddb, &table).await;

    // First PutItem with ALL_OLD returns None (no prior item)
    let first = ddb
        .put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("pd1".into()))
        .item("v", AttributeValue::S("v1".into()))
        .return_values(ReturnValue::AllOld)
        .send()
        .await
        .unwrap();
    assert!(first.attributes().is_none());

    // Overwrite returns v1
    let second = ddb
        .put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("pd1".into()))
        .item("v", AttributeValue::S("v2".into()))
        .return_values(ReturnValue::AllOld)
        .send()
        .await
        .unwrap();
    assert_eq!(second.attributes().unwrap()["v"].as_s().unwrap(), "v1");

    // DeleteItem returns v2
    let deleted = ddb
        .delete_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("pd1".into()))
        .return_values(ReturnValue::AllOld)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.attributes().unwrap()["v"].as_s().unwrap(), "v2");
}

#[tokio::test]
async fn e2e_542_ddb_return_values_on_condition_check_failure_put() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-rvccf-put");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("c1".into()))
        .item("owner", AttributeValue::S("alice".into()))
        .send()
        .await
        .unwrap();

    // Use raw JSON RPC to inspect exact `Item` field on ConditionalCheckFailedException
    let (st, body) = srv
        .json_rpc(
            "DynamoDB_20120810.PutItem",
            &json!({
                "TableName": table,
                "Item": { "pk": { "S": "c1" }, "owner": { "S": "bob" } },
                "ConditionExpression": "attribute_not_exists(pk)",
                "ReturnValuesOnConditionCheckFailure": "ALL_OLD"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "body: {body}");
    assert!(
        body["__type"]
            .as_str()
            .unwrap_or("")
            .contains("ConditionalCheckFailedException")
    );
    assert_eq!(body["Item"]["owner"]["S"], "alice");
}

#[tokio::test]
async fn e2e_543_ddb_return_values_on_condition_check_failure_update_delete() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-rvccf-ud");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("c2".into()))
        .item("ver", AttributeValue::N("5".into()))
        .send()
        .await
        .unwrap();

    let (st_u, body_u) = srv
        .json_rpc(
            "DynamoDB_20120810.UpdateItem",
            &json!({
                "TableName": table,
                "Key": { "pk": { "S": "c2" } },
                "UpdateExpression": "SET ver = :v6",
                "ConditionExpression": "ver = :v4",
                "ExpressionAttributeValues": {
                    ":v6": { "N": "6" },
                    ":v4": { "N": "4" }
                },
                "ReturnValuesOnConditionCheckFailure": "ALL_OLD"
            }),
        )
        .await;
    assert_eq!(st_u, StatusCode::BAD_REQUEST, "update body: {body_u}");
    assert_eq!(body_u["Item"]["ver"]["N"], "5");

    let (st_d, body_d) = srv
        .json_rpc(
            "DynamoDB_20120810.DeleteItem",
            &json!({
                "TableName": table,
                "Key": { "pk": { "S": "c2" } },
                "ConditionExpression": "ver = :v1",
                "ExpressionAttributeValues": { ":v1": { "N": "1" } },
                "ReturnValuesOnConditionCheckFailure": "ALL_OLD"
            }),
        )
        .await;
    assert_eq!(st_d, StatusCode::BAD_REQUEST, "delete body: {body_d}");
    assert_eq!(body_d["Item"]["ver"]["N"], "5");
}

#[tokio::test]
async fn e2e_544_ddb_return_consumed_capacity_none_total_indexes() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-cap");
    create_simple_table(&ddb, &table).await;

    let put_none = ddb
        .put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("k1".into()))
        .return_consumed_capacity(ReturnConsumedCapacity::None)
        .send()
        .await
        .unwrap();
    assert!(put_none.consumed_capacity().is_none());

    let put_total = ddb
        .put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("k2".into()))
        .return_consumed_capacity(ReturnConsumedCapacity::Total)
        .send()
        .await
        .unwrap();
    let cap_t = put_total.consumed_capacity().expect("TOTAL capacity");
    assert_eq!(cap_t.table_name(), Some(table.as_str()));
    assert!(cap_t.capacity_units().unwrap_or(0.0) >= 1.0);

    let get_idx = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k2".into()))
        .consistent_read(true)
        .return_consumed_capacity(ReturnConsumedCapacity::Indexes)
        .send()
        .await
        .unwrap();
    let cap_i = get_idx.consumed_capacity().expect("INDEXES capacity");
    assert!(cap_i.capacity_units().unwrap_or(0.0) >= 1.0);
    assert!(cap_i.table().is_some());
}

#[tokio::test]
async fn e2e_545_ddb_update_overlapping_paths_validation_error() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-overlap");
    create_simple_table(&ddb, &table).await;

    let mut m = HashMap::new();
    m.insert("b".to_owned(), AttributeValue::N("1".into()));
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("ov1".into()))
        .item("a", AttributeValue::M(m))
        .send()
        .await
        .unwrap();

    // Overlapping parent & child in SET
    let err1 = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("ov1".into()))
        .update_expression("SET a = :m, a.b = :n")
        .expression_attribute_values(":m", AttributeValue::M(HashMap::new()))
        .expression_attribute_values(":n", AttributeValue::N("2".into()))
        .send()
        .await
        .expect_err("overlapping SET paths must fail");
    assert!(format!("{err1:?}").contains("ValidationException"));

    // Overlapping SET and REMOVE on same attribute
    let err2 = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("ov1".into()))
        .update_expression("SET a.b = :n REMOVE a")
        .expression_attribute_values(":n", AttributeValue::N("3".into()))
        .send()
        .await
        .expect_err("overlapping SET and REMOVE must fail");
    assert!(format!("{err2:?}").contains("ValidationException"));
}

#[tokio::test]
async fn e2e_546_ddb_update_nonexistent_parent_path_rejected() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("upd-noparent");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("np1".into()))
        .send()
        .await
        .unwrap();

    let err = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("np1".into()))
        .update_expression("SET missing_parent.child = :v")
        .expression_attribute_values(":v", AttributeValue::S("nope".into()))
        .send()
        .await
        .expect_err("setting child on missing parent must fail");
    assert!(
        format!("{err:?}").contains("ValidationException"),
        "expected ValidationException, got {err:?}"
    );
}
