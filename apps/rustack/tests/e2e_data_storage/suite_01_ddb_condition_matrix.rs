//! Suite 01: DynamoDB Condition Expression Matrix (`e2e_505` – `e2e_525`, 21 tests).

use std::collections::HashMap;

use aws_sdk_dynamodb::{
    primitives::Blob,
    types::{
        AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
        ScalarAttributeType,
    },
};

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

fn assert_cond_failed<T: std::fmt::Debug, E: std::fmt::Debug>(res: Result<T, E>) {
    let err = res.expect_err("expected ConditionalCheckFailedException");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("ConditionalCheckFailed"),
        "expected ConditionalCheckFailed, got: {msg}"
    );
}

fn assert_validation_err<T: std::fmt::Debug, E: std::fmt::Debug>(res: Result<T, E>) {
    let err = res.expect_err("expected ValidationException");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("ValidationException"),
        "expected ValidationException, got: {msg}"
    );
}

#[tokio::test]
async fn e2e_505_ddb_cond_eq_and_ne_strings_and_numbers() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-eq");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("k1".into()))
        .item("s", AttributeValue::S("alpha".into()))
        .item("n", AttributeValue::N("42".into()))
        .item("flag", AttributeValue::Bool(true))
        .item("bin", AttributeValue::B(Blob::new(b"raw".as_slice())))
        .send()
        .await
        .unwrap();

    // Exact equality passes across S, N, BOOL, B
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k1".into()))
        .update_expression("SET touched = :t")
        .condition_expression("s = :s AND n = :n AND flag = :f AND bin = :b")
        .expression_attribute_values(":t", AttributeValue::Bool(true))
        .expression_attribute_values(":s", AttributeValue::S("alpha".into()))
        .expression_attribute_values(":n", AttributeValue::N("42.0".into()))
        .expression_attribute_values(":f", AttributeValue::Bool(true))
        .expression_attribute_values(":b", AttributeValue::B(Blob::new(b"raw".as_slice())))
        .send()
        .await
        .expect("eq condition passes");

    // Inequality passes when values differ
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k1".into()))
        .update_expression("SET step = :st")
        .condition_expression("s <> :s AND n <> :n AND flag <> :f")
        .expression_attribute_values(":st", AttributeValue::N("2".into()))
        .expression_attribute_values(":s", AttributeValue::S("beta".into()))
        .expression_attribute_values(":n", AttributeValue::N("43".into()))
        .expression_attribute_values(":f", AttributeValue::Bool(false))
        .send()
        .await
        .expect("ne condition passes");

    // Inequality fails when values match
    let res = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k1".into()))
        .update_expression("SET step = :st")
        .condition_expression("s <> :s")
        .expression_attribute_values(":st", AttributeValue::N("3".into()))
        .expression_attribute_values(":s", AttributeValue::S("alpha".into()))
        .send()
        .await;
    assert_cond_failed(res);
}

#[tokio::test]
async fn e2e_506_ddb_cond_lt_and_le_numeric_boundaries() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-lt");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("num".into()))
        .item("neg", AttributeValue::N("-10.5".into()))
        .item("zero", AttributeValue::N("0".into()))
        .item("dec", AttributeValue::N("3.14".into()))
        .send()
        .await
        .unwrap();

    // Strict `<` passes when strictly less, fails on equality
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("num".into()))
        .update_expression("SET ok = :y")
        .condition_expression("neg < :a AND zero < :b AND dec < :c")
        .expression_attribute_values(":y", AttributeValue::Bool(true))
        .expression_attribute_values(":a", AttributeValue::N("-10.4".into()))
        .expression_attribute_values(":b", AttributeValue::N("0.001".into()))
        .expression_attribute_values(":c", AttributeValue::N("3.15".into()))
        .send()
        .await
        .expect("strict lt passes");

    let eq_fail = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("num".into()))
        .update_expression("SET ok = :n")
        .condition_expression("dec < :c")
        .expression_attribute_values(":n", AttributeValue::Bool(false))
        .expression_attribute_values(":c", AttributeValue::N("3.14".into()))
        .send()
        .await;
    assert_cond_failed(eq_fail);

    // `<=` passes at exact equality and fails above
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("num".into()))
        .update_expression("SET le_ok = :y")
        .condition_expression("neg <= :a AND dec <= :c")
        .expression_attribute_values(":y", AttributeValue::Bool(true))
        .expression_attribute_values(":a", AttributeValue::N("-10.5".into()))
        .expression_attribute_values(":c", AttributeValue::N("3.14".into()))
        .send()
        .await
        .expect("le passes on boundary");

    let le_fail = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("num".into()))
        .update_expression("SET le_ok = :n")
        .condition_expression("neg <= :a")
        .expression_attribute_values(":n", AttributeValue::Bool(false))
        .expression_attribute_values(":a", AttributeValue::N("-10.6".into()))
        .send()
        .await;
    assert_cond_failed(le_fail);
}

#[tokio::test]
async fn e2e_507_ddb_cond_gt_and_ge_string_and_binary_order() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-gt");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("ord".into()))
        .item("word", AttributeValue::S("mango".into()))
        .item(
            "bytes",
            AttributeValue::B(Blob::new([0x10_u8, 0x20, 0x30].as_slice())),
        )
        .send()
        .await
        .unwrap();

    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("ord".into()))
        .update_expression("SET v = :v")
        .condition_expression("word > :w AND bytes > :b")
        .expression_attribute_values(":v", AttributeValue::N("1".into()))
        .expression_attribute_values(":w", AttributeValue::S("apple".into()))
        .expression_attribute_values(
            ":b",
            AttributeValue::B(Blob::new([0x10_u8, 0x20, 0x2f].as_slice())),
        )
        .send()
        .await
        .expect("gt passes");

    let gt_eq_fail = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("ord".into()))
        .update_expression("SET v = :v")
        .condition_expression("word > :w")
        .expression_attribute_values(":v", AttributeValue::N("2".into()))
        .expression_attribute_values(":w", AttributeValue::S("mango".into()))
        .send()
        .await;
    assert_cond_failed(gt_eq_fail);

    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("ord".into()))
        .update_expression("SET v = :v")
        .condition_expression("word >= :w AND bytes >= :b")
        .expression_attribute_values(":v", AttributeValue::N("3".into()))
        .expression_attribute_values(":w", AttributeValue::S("mango".into()))
        .expression_attribute_values(
            ":b",
            AttributeValue::B(Blob::new([0x10_u8, 0x20, 0x30].as_slice())),
        )
        .send()
        .await
        .expect("ge passes at exact boundary");
}

#[tokio::test]
async fn e2e_508_ddb_cond_between_inclusive_numeric_and_string() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-btw");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("b1".into()))
        .item("score", AttributeValue::N("50".into()))
        .item("code", AttributeValue::S("M".into()))
        .send()
        .await
        .unwrap();

    // Lower inclusive boundary, upper inclusive boundary, and interior
    for (lo, hi) in [("50", "100"), ("0", "50"), ("50", "50"), ("10", "90")] {
        ddb.update_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("b1".into()))
            .update_expression("SET hits = :h")
            .condition_expression("score BETWEEN :lo AND :hi AND code BETWEEN :c1 AND :c2")
            .expression_attribute_values(":h", AttributeValue::N("1".into()))
            .expression_attribute_values(":lo", AttributeValue::N(lo.into()))
            .expression_attribute_values(":hi", AttributeValue::N(hi.into()))
            .expression_attribute_values(":c1", AttributeValue::S("A".into()))
            .expression_attribute_values(":c2", AttributeValue::S("Z".into()))
            .send()
            .await
            .expect("between inclusive passes");
    }

    // Outside bounds fails
    let out_low = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("b1".into()))
        .update_expression("SET hits = :h")
        .condition_expression("score BETWEEN :lo AND :hi")
        .expression_attribute_values(":h", AttributeValue::N("2".into()))
        .expression_attribute_values(":lo", AttributeValue::N("51".into()))
        .expression_attribute_values(":hi", AttributeValue::N("100".into()))
        .send()
        .await;
    assert_cond_failed(out_low);

    let out_high = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("b1".into()))
        .update_expression("SET hits = :h")
        .condition_expression("code BETWEEN :lo AND :hi")
        .expression_attribute_values(":h", AttributeValue::N("3".into()))
        .expression_attribute_values(":lo", AttributeValue::S("A".into()))
        .expression_attribute_values(":hi", AttributeValue::S("L".into()))
        .send()
        .await;
    assert_cond_failed(out_high);
}

#[tokio::test]
async fn e2e_509_ddb_cond_in_single_multi_and_miss() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-in");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("i1".into()))
        .item("tier", AttributeValue::S("gold".into()))
        .item("rank", AttributeValue::N("3".into()))
        .send()
        .await
        .unwrap();

    // Single-element IN
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("i1".into()))
        .update_expression("SET checked = :c")
        .condition_expression("tier IN (:a)")
        .expression_attribute_values(":c", AttributeValue::N("1".into()))
        .expression_attribute_values(":a", AttributeValue::S("gold".into()))
        .send()
        .await
        .expect("single IN passes");

    // Multi-element IN across S and N
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("i1".into()))
        .update_expression("SET checked = :c")
        .condition_expression("tier IN (:a, :b, :d) AND #r IN (:n1, :n2, :n3)")
        .expression_attribute_names("#r", "rank")
        .expression_attribute_values(":c", AttributeValue::N("2".into()))
        .expression_attribute_values(":a", AttributeValue::S("bronze".into()))
        .expression_attribute_values(":b", AttributeValue::S("silver".into()))
        .expression_attribute_values(":d", AttributeValue::S("gold".into()))
        .expression_attribute_values(":n1", AttributeValue::N("1".into()))
        .expression_attribute_values(":n2", AttributeValue::N("3".into()))
        .expression_attribute_values(":n3", AttributeValue::N("5".into()))
        .send()
        .await
        .expect("multi IN passes");

    // Miss fails
    let miss = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("i1".into()))
        .update_expression("SET checked = :c")
        .condition_expression("tier IN (:a, :b)")
        .expression_attribute_values(":c", AttributeValue::N("3".into()))
        .expression_attribute_values(":a", AttributeValue::S("bronze".into()))
        .expression_attribute_values(":b", AttributeValue::S("platinum".into()))
        .send()
        .await;
    assert_cond_failed(miss);
}

#[tokio::test]
async fn e2e_510_ddb_cond_attribute_exists_and_not_exists_nested() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-exists");
    create_simple_table(&ddb, &table).await;

    let mut nested = HashMap::new();
    nested.insert("city".to_owned(), AttributeValue::S("Seattle".into()));
    let list = vec![
        AttributeValue::S("first".into()),
        AttributeValue::N("2".into()),
    ];

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("e1".into()))
        .item("addr", AttributeValue::M(nested))
        .item("arr", AttributeValue::L(list))
        .send()
        .await
        .unwrap();

    // Nested map key and list element exist; missing sibling and out-of-bounds index do not
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("e1".into()))
        .update_expression("SET verified = :v")
        .condition_expression(
            "attribute_exists(addr.city) AND attribute_not_exists(addr.zip) AND \
             attribute_exists(arr[1]) AND attribute_not_exists(arr[2]) AND \
             attribute_not_exists(ghost)",
        )
        .expression_attribute_values(":v", AttributeValue::Bool(true))
        .send()
        .await
        .expect("nested attribute_exists/not_exists passes");

    // Failing check when attribute actually exists
    let fail = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("e1".into()))
        .update_expression("SET verified = :v")
        .condition_expression("attribute_not_exists(addr.city)")
        .expression_attribute_values(":v", AttributeValue::Bool(false))
        .send()
        .await;
    assert_cond_failed(fail);
}

#[tokio::test]
async fn e2e_511_ddb_cond_attribute_type_scalar_s_n_b() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-type-snb");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("t1".into()))
        .item("a_s", AttributeValue::S("hello".into()))
        .item("a_n", AttributeValue::N("123".into()))
        .item("a_b", AttributeValue::B(Blob::new(b"\x01\x02".as_slice())))
        .send()
        .await
        .unwrap();

    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("t1".into()))
        .update_expression("SET ok = :y")
        .condition_expression(
            "attribute_type(a_s, :ts) AND attribute_type(a_n, :tn) AND attribute_type(a_b, :tb)",
        )
        .expression_attribute_values(":y", AttributeValue::Bool(true))
        .expression_attribute_values(":ts", AttributeValue::S("S".into()))
        .expression_attribute_values(":tn", AttributeValue::S("N".into()))
        .expression_attribute_values(":tb", AttributeValue::S("B".into()))
        .send()
        .await
        .expect("S/N/B attribute_type passes");

    // Wrong type code fails
    let bad = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("t1".into()))
        .update_expression("SET ok = :n")
        .condition_expression("attribute_type(a_s, :tn)")
        .expression_attribute_values(":n", AttributeValue::Bool(false))
        .expression_attribute_values(":tn", AttributeValue::S("N".into()))
        .send()
        .await;
    assert_cond_failed(bad);
}

#[tokio::test]
async fn e2e_512_ddb_cond_attribute_type_bool_null_m_l() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-type-doc");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("t2".into()))
        .item("a_bool", AttributeValue::Bool(false))
        .item("a_null", AttributeValue::Null(true))
        .item("a_m", AttributeValue::M(HashMap::new()))
        .item(
            "a_l",
            AttributeValue::L(vec![AttributeValue::N("1".into())]),
        )
        .send()
        .await
        .unwrap();

    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("t2".into()))
        .update_expression("SET ok = :y")
        .condition_expression(
            "attribute_type(a_bool, :tbool) AND attribute_type(a_null, :tnull) AND \
             attribute_type(a_m, :tm) AND attribute_type(a_l, :tl)",
        )
        .expression_attribute_values(":y", AttributeValue::Bool(true))
        .expression_attribute_values(":tbool", AttributeValue::S("BOOL".into()))
        .expression_attribute_values(":tnull", AttributeValue::S("NULL".into()))
        .expression_attribute_values(":tm", AttributeValue::S("M".into()))
        .expression_attribute_values(":tl", AttributeValue::S("L".into()))
        .send()
        .await
        .expect("BOOL/NULL/M/L attribute_type passes");

    let mismatch = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("t2".into()))
        .update_expression("SET ok = :n")
        .condition_expression("attribute_type(a_null, :tbool)")
        .expression_attribute_values(":n", AttributeValue::Bool(false))
        .expression_attribute_values(":tbool", AttributeValue::S("BOOL".into()))
        .send()
        .await;
    assert_cond_failed(mismatch);
}

#[tokio::test]
async fn e2e_513_ddb_cond_attribute_type_sets_ss_ns_bs() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-type-sets");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("t3".into()))
        .item("a_ss", AttributeValue::Ss(vec!["x".into()]))
        .item("a_ns", AttributeValue::Ns(vec!["7".into()]))
        .item("a_bs", AttributeValue::Bs(vec![Blob::new(b"k".as_slice())]))
        .send()
        .await
        .unwrap();

    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("t3".into()))
        .update_expression("SET ok = :y")
        .condition_expression(
            "attribute_type(a_ss, :tss) AND attribute_type(a_ns, :tns) AND attribute_type(a_bs, \
             :tbs)",
        )
        .expression_attribute_values(":y", AttributeValue::Bool(true))
        .expression_attribute_values(":tss", AttributeValue::S("SS".into()))
        .expression_attribute_values(":tns", AttributeValue::S("NS".into()))
        .expression_attribute_values(":tbs", AttributeValue::S("BS".into()))
        .send()
        .await
        .expect("SS/NS/BS attribute_type passes");

    let mismatch = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("t3".into()))
        .update_expression("SET ok = :n")
        .condition_expression("attribute_type(a_ss, :tl)")
        .expression_attribute_values(":n", AttributeValue::Bool(false))
        .expression_attribute_values(":tl", AttributeValue::S("L".into()))
        .send()
        .await;
    assert_cond_failed(mismatch);
}

#[tokio::test]
async fn e2e_514_ddb_cond_begins_with_string_exact_empty_and_miss() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-bw-s");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("bw1".into()))
        .item("path", AttributeValue::S("users/admin/profile".into()))
        .send()
        .await
        .unwrap();

    // Prefix match, full exact match, and empty prefix all pass
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("bw1".into()))
        .update_expression("SET matched = :y")
        .condition_expression(
            "begins_with(#p, :p1) AND begins_with(#p, :p2) AND begins_with(#p, :p3)",
        )
        .expression_attribute_names("#p", "path")
        .expression_attribute_values(":y", AttributeValue::Bool(true))
        .expression_attribute_values(":p1", AttributeValue::S("users/".into()))
        .expression_attribute_values(":p2", AttributeValue::S("users/admin/profile".into()))
        .expression_attribute_values(":p3", AttributeValue::S(String::new()))
        .send()
        .await
        .expect("begins_with string passes");

    // Case-sensitive mismatch fails
    let case_miss = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("bw1".into()))
        .update_expression("SET matched = :n")
        .condition_expression("begins_with(#p, :wrong)")
        .expression_attribute_names("#p", "path")
        .expression_attribute_values(":n", AttributeValue::Bool(false))
        .expression_attribute_values(":wrong", AttributeValue::S("Users/".into()))
        .send()
        .await;
    assert_cond_failed(case_miss);
}

#[tokio::test]
async fn e2e_515_ddb_cond_begins_with_binary_prefix_and_miss() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-bw-b");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("bw2".into()))
        .item(
            "hdr",
            AttributeValue::B(Blob::new([0x89_u8, b'P', b'N', b'G', 0x0d].as_slice())),
        )
        .send()
        .await
        .unwrap();

    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("bw2".into()))
        .update_expression("SET png = :y")
        .condition_expression("begins_with(hdr, :sig)")
        .expression_attribute_values(":y", AttributeValue::Bool(true))
        .expression_attribute_values(
            ":sig",
            AttributeValue::B(Blob::new([0x89_u8, b'P', b'N', b'G'].as_slice())),
        )
        .send()
        .await
        .expect("begins_with binary passes");

    let miss = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("bw2".into()))
        .update_expression("SET png = :n")
        .condition_expression("begins_with(hdr, :sig)")
        .expression_attribute_values(":n", AttributeValue::Bool(false))
        .expression_attribute_values(
            ":sig",
            AttributeValue::B(Blob::new([0xff_u8, 0xd8].as_slice())),
        )
        .send()
        .await;
    assert_cond_failed(miss);
}

#[tokio::test]
async fn e2e_516_ddb_cond_contains_string_and_list() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-cont-sl");
    create_simple_table(&ddb, &table).await;

    let mut elem_map = HashMap::new();
    elem_map.insert("id".to_owned(), AttributeValue::N("9".into()));

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("c1".into()))
        .item("bio", AttributeValue::S("distributed systems rust".into()))
        .item(
            "items",
            AttributeValue::L(vec![
                AttributeValue::S("alpha".into()),
                AttributeValue::N("42".into()),
                AttributeValue::M(elem_map.clone()),
            ]),
        )
        .send()
        .await
        .unwrap();

    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("c1".into()))
        .update_expression("SET found = :y")
        .condition_expression(
            "contains(bio, :sub) AND contains(#it, :s1) AND contains(#it, :n1) AND contains(#it, \
             :m1)",
        )
        .expression_attribute_names("#it", "items")
        .expression_attribute_values(":y", AttributeValue::Bool(true))
        .expression_attribute_values(":sub", AttributeValue::S("systems".into()))
        .expression_attribute_values(":s1", AttributeValue::S("alpha".into()))
        .expression_attribute_values(":n1", AttributeValue::N("42".into()))
        .expression_attribute_values(":m1", AttributeValue::M(elem_map))
        .send()
        .await
        .expect("contains on S and L passes");

    let miss = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("c1".into()))
        .update_expression("SET found = :n")
        .condition_expression("contains(#it, :absent)")
        .expression_attribute_names("#it", "items")
        .expression_attribute_values(":n", AttributeValue::Bool(false))
        .expression_attribute_values(":absent", AttributeValue::S("gamma".into()))
        .send()
        .await;
    assert_cond_failed(miss);
}

#[tokio::test]
async fn e2e_517_ddb_cond_contains_sets_ss_ns_bs() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-cont-set");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("c2".into()))
        .item(
            "tags",
            AttributeValue::Ss(vec!["red".into(), "blue".into()]),
        )
        .item("nums", AttributeValue::Ns(vec!["10".into(), "20".into()]))
        .item(
            "blobs",
            AttributeValue::Bs(vec![
                Blob::new(b"aa".as_slice()),
                Blob::new(b"bb".as_slice()),
            ]),
        )
        .send()
        .await
        .unwrap();

    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("c2".into()))
        .update_expression("SET ok = :y")
        .condition_expression("contains(tags, :t) AND contains(nums, :n) AND contains(blobs, :b)")
        .expression_attribute_values(":y", AttributeValue::Bool(true))
        .expression_attribute_values(":t", AttributeValue::S("blue".into()))
        .expression_attribute_values(":n", AttributeValue::N("20".into()))
        .expression_attribute_values(":b", AttributeValue::B(Blob::new(b"bb".as_slice())))
        .send()
        .await
        .expect("contains on SS/NS/BS passes");

    let miss = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("c2".into()))
        .update_expression("SET ok = :n")
        .condition_expression("contains(blobs, :b)")
        .expression_attribute_values(":n", AttributeValue::Bool(false))
        .expression_attribute_values(":b", AttributeValue::B(Blob::new(b"cc".as_slice())))
        .send()
        .await;
    assert_cond_failed(miss);
}

#[tokio::test]
async fn e2e_518_ddb_cond_size_scalar_string_and_binary() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-sz-sb");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("s1".into()))
        .item("msg", AttributeValue::S("hello".into()))
        .item("raw", AttributeValue::B(Blob::new(vec![0_u8; 8])))
        .send()
        .await
        .unwrap();

    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("s1".into()))
        .update_expression("SET checked = :y")
        .condition_expression(
            "size(msg) = :five AND size(raw) BETWEEN :lo AND :hi AND size(raw) > size(msg)",
        )
        .expression_attribute_values(":y", AttributeValue::Bool(true))
        .expression_attribute_values(":five", AttributeValue::N("5".into()))
        .expression_attribute_values(":lo", AttributeValue::N("7".into()))
        .expression_attribute_values(":hi", AttributeValue::N("9".into()))
        .send()
        .await
        .expect("size on S and B passes");

    let fail = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("s1".into()))
        .update_expression("SET checked = :n")
        .condition_expression("size(msg) = :six")
        .expression_attribute_values(":n", AttributeValue::Bool(false))
        .expression_attribute_values(":six", AttributeValue::N("6".into()))
        .send()
        .await;
    assert_cond_failed(fail);
}

#[tokio::test]
async fn e2e_519_ddb_cond_size_collections_l_m_ss_ns_bs() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-sz-col");
    create_simple_table(&ddb, &table).await;

    let mut m = HashMap::new();
    m.insert("k1".to_owned(), AttributeValue::S("v1".into()));
    m.insert("k2".to_owned(), AttributeValue::S("v2".into()));

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("s2".into()))
        .item(
            "l",
            AttributeValue::L(vec![
                AttributeValue::N("1".into()),
                AttributeValue::N("2".into()),
                AttributeValue::N("3".into()),
            ]),
        )
        .item("m", AttributeValue::M(m))
        .item("ss", AttributeValue::Ss(vec!["a".into(), "b".into()]))
        .item(
            "ns",
            AttributeValue::Ns(vec!["1".into(), "2".into(), "3".into(), "4".into()]),
        )
        .item("bs", AttributeValue::Bs(vec![Blob::new(b"z".as_slice())]))
        .send()
        .await
        .unwrap();

    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("s2".into()))
        .update_expression("SET ok = :y")
        .condition_expression(
            "size(l) = :n3 AND size(m) = :n2 AND size(ss) = :n2 AND size(ns) = :n4 AND size(bs) = \
             :n1",
        )
        .expression_attribute_values(":y", AttributeValue::Bool(true))
        .expression_attribute_values(":n1", AttributeValue::N("1".into()))
        .expression_attribute_values(":n2", AttributeValue::N("2".into()))
        .expression_attribute_values(":n3", AttributeValue::N("3".into()))
        .expression_attribute_values(":n4", AttributeValue::N("4".into()))
        .send()
        .await
        .expect("size on all collection types passes");
}

#[tokio::test]
async fn e2e_520_ddb_cond_precedence_not_and_or() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-prec");
    create_simple_table(&ddb, &table).await;

    // a = true, b = false, c = false
    // `a OR b AND c` => `a OR (b AND c)` => true
    // `(a OR b) AND c` => false
    // `NOT a OR b` => `(NOT a) OR b` => false
    // `NOT (a AND b)` => true
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("p1".into()))
        .item("a", AttributeValue::N("1".into()))
        .item("b", AttributeValue::N("0".into()))
        .item("c", AttributeValue::N("0".into()))
        .send()
        .await
        .unwrap();

    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("p1".into()))
        .update_expression("SET r1 = :y")
        .condition_expression("a = :one OR b = :one AND c = :one")
        .expression_attribute_values(":y", AttributeValue::Bool(true))
        .expression_attribute_values(":one", AttributeValue::N("1".into()))
        .send()
        .await
        .expect("AND binds tighter than OR");

    let paren_override = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("p1".into()))
        .update_expression("SET r2 = :y")
        .condition_expression("(a = :one OR b = :one) AND c = :one")
        .expression_attribute_values(":y", AttributeValue::Bool(true))
        .expression_attribute_values(":one", AttributeValue::N("1".into()))
        .send()
        .await;
    assert_cond_failed(paren_override);

    let not_binds_tighter = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("p1".into()))
        .update_expression("SET r3 = :y")
        .condition_expression("NOT a = :one OR b = :one")
        .expression_attribute_values(":y", AttributeValue::Bool(true))
        .expression_attribute_values(":one", AttributeValue::N("1".into()))
        .send()
        .await;
    assert_cond_failed(not_binds_tighter);

    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("p1".into()))
        .update_expression("SET r4 = :y")
        .condition_expression("NOT (a = :one AND b = :one)")
        .expression_attribute_values(":y", AttributeValue::Bool(true))
        .expression_attribute_values(":one", AttributeValue::N("1".into()))
        .send()
        .await
        .expect("NOT over parenthesized AND passes");
}

#[tokio::test]
async fn e2e_521_ddb_cond_deeply_nested_parentheses_boolean_algebra() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-nest");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("n1".into()))
        .item("x", AttributeValue::N("10".into()))
        .item("y", AttributeValue::N("20".into()))
        .item("z", AttributeValue::S("active".into()))
        .send()
        .await
        .unwrap();

    // ((x < 5 OR (y = 20 AND z = "active")) AND NOT (x > 50 OR (y < 0))) => true
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("n1".into()))
        .update_expression("SET passed = :t")
        .condition_expression(
            "((x < :five OR (y = :twenty AND z = :act)) AND NOT (x > :fifty OR (y < :zero)))",
        )
        .expression_attribute_values(":t", AttributeValue::Bool(true))
        .expression_attribute_values(":five", AttributeValue::N("5".into()))
        .expression_attribute_values(":twenty", AttributeValue::N("20".into()))
        .expression_attribute_values(":act", AttributeValue::S("active".into()))
        .expression_attribute_values(":fifty", AttributeValue::N("50".into()))
        .expression_attribute_values(":zero", AttributeValue::N("0".into()))
        .send()
        .await
        .expect("deeply nested boolean expression passes");

    // Flip NOT inner clause to make outer fail
    let fail = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("n1".into()))
        .update_expression("SET passed = :f")
        .condition_expression("((x = :ten) AND NOT (y = :twenty AND z = :act))")
        .expression_attribute_values(":f", AttributeValue::Bool(false))
        .expression_attribute_values(":ten", AttributeValue::N("10".into()))
        .expression_attribute_values(":twenty", AttributeValue::N("20".into()))
        .expression_attribute_values(":act", AttributeValue::S("active".into()))
        .send()
        .await;
    assert_cond_failed(fail);
}

#[tokio::test]
async fn e2e_522_ddb_cond_reserved_words_expression_attribute_names() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-resv");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("r1".into()))
        .item("status", AttributeValue::S("OPEN".into()))
        .item("name", AttributeValue::S("widget".into()))
        .item("size", AttributeValue::N("12".into()))
        .item("data", AttributeValue::S("payload".into()))
        .item("value", AttributeValue::N("99".into()))
        .item("type", AttributeValue::S("A".into()))
        .item("count", AttributeValue::N("3".into()))
        .item("order", AttributeValue::N("1".into()))
        .send()
        .await
        .unwrap();

    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("r1".into()))
        .update_expression("SET #st = :closed")
        .condition_expression(
            "#st = :open AND #nm = :w AND #sz = :s12 AND #dt = :pl AND #val = :v99 AND #tp = :ta \
             AND #cnt = :c3 AND #ord = :o1",
        )
        .expression_attribute_names("#st", "status")
        .expression_attribute_names("#nm", "name")
        .expression_attribute_names("#sz", "size")
        .expression_attribute_names("#dt", "data")
        .expression_attribute_names("#val", "value")
        .expression_attribute_names("#tp", "type")
        .expression_attribute_names("#cnt", "count")
        .expression_attribute_names("#ord", "order")
        .expression_attribute_values(":closed", AttributeValue::S("CLOSED".into()))
        .expression_attribute_values(":open", AttributeValue::S("OPEN".into()))
        .expression_attribute_values(":w", AttributeValue::S("widget".into()))
        .expression_attribute_values(":s12", AttributeValue::N("12".into()))
        .expression_attribute_values(":pl", AttributeValue::S("payload".into()))
        .expression_attribute_values(":v99", AttributeValue::N("99".into()))
        .expression_attribute_values(":ta", AttributeValue::S("A".into()))
        .expression_attribute_values(":c3", AttributeValue::N("3".into()))
        .expression_attribute_values(":o1", AttributeValue::N("1".into()))
        .send()
        .await
        .expect("all reserved words aliased cleanly");

    let got = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("r1".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(got.item().unwrap()["status"].as_s().unwrap(), "CLOSED");
}

#[tokio::test]
async fn e2e_523_ddb_cond_special_char_attr_names_dots_hyphens_spaces() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-spec");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("sp1".into()))
        .item("a.b", AttributeValue::S("dotted".into()))
        .item("kebab-key", AttributeValue::N("7".into()))
        .item("with space", AttributeValue::Bool(true))
        .send()
        .await
        .unwrap();

    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("sp1".into()))
        .update_expression("SET #k = :n8")
        .condition_expression("#dot = :d AND #k = :n7 AND #sp = :t")
        .expression_attribute_names("#dot", "a.b")
        .expression_attribute_names("#k", "kebab-key")
        .expression_attribute_names("#sp", "with space")
        .expression_attribute_values(":d", AttributeValue::S("dotted".into()))
        .expression_attribute_values(":n7", AttributeValue::N("7".into()))
        .expression_attribute_values(":n8", AttributeValue::N("8".into()))
        .expression_attribute_values(":t", AttributeValue::Bool(true))
        .send()
        .await
        .expect("special-char attribute names work via EAN");

    let got = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("sp1".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(got.item().unwrap()["kebab-key"].as_n().unwrap(), "8");
}

#[tokio::test]
async fn e2e_524_ddb_cond_unused_expression_names_and_values_rejected() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-unused");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("u1".into()))
        .item("v", AttributeValue::N("1".into()))
        .send()
        .await
        .unwrap();

    // Unused ExpressionAttributeNames
    let unused_name = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("u1".into()))
        .update_expression("SET v = :n")
        .expression_attribute_names("#extra", "unused_attr")
        .expression_attribute_values(":n", AttributeValue::N("2".into()))
        .send()
        .await;
    assert_validation_err(unused_name);

    // Unused ExpressionAttributeValues
    let unused_val = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("u1".into()))
        .update_expression("SET v = :n")
        .expression_attribute_values(":n", AttributeValue::N("2".into()))
        .expression_attribute_values(":orphan", AttributeValue::N("99".into()))
        .send()
        .await;
    assert_validation_err(unused_val);

    // Undefined placeholder
    let undef_val = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("u1".into()))
        .update_expression("SET v = :missing")
        .send()
        .await;
    assert_validation_err(undef_val);
}

#[tokio::test]
async fn e2e_525_ddb_cond_type_mismatch_comparison_evaluates_false() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("cond-typemis");
    create_simple_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("tm1".into()))
        .item("val", AttributeValue::S("100".into()))
        .send()
        .await
        .unwrap();

    // Comparing S attribute to N value with `=` or `<` evaluates to false -> ConditionalCheckFailed
    let eq_res = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("tm1".into()))
        .update_expression("SET x = :x")
        .condition_expression("val = :num")
        .expression_attribute_values(":x", AttributeValue::N("1".into()))
        .expression_attribute_values(":num", AttributeValue::N("100".into()))
        .send()
        .await;
    assert_cond_failed(eq_res);

    let lt_res = ddb
        .update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("tm1".into()))
        .update_expression("SET x = :x")
        .condition_expression("val < :num")
        .expression_attribute_values(":x", AttributeValue::N("1".into()))
        .expression_attribute_values(":num", AttributeValue::N("200".into()))
        .send()
        .await;
    assert_cond_failed(lt_res);

    // `<>` across mismatched types evaluates to true in DynamoDB
    ddb.update_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("tm1".into()))
        .update_expression("SET diff = :t")
        .condition_expression("val <> :num")
        .expression_attribute_values(":t", AttributeValue::Bool(true))
        .expression_attribute_values(":num", AttributeValue::N("100".into()))
        .send()
        .await
        .expect("S <> N evaluates true");
}
