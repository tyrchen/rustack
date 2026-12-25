//! Suite 04: DynamoDB Transactions, Batch & PartiQL (`e2e_568` – `e2e_588`, 21 tests).

use std::collections::HashMap;

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BatchStatementRequest, BillingMode, ConditionCheck,
    Delete, DeleteRequest, KeySchemaElement, KeyType, KeysAndAttributes, Put, PutRequest,
    ScalarAttributeType, TransactGetItem, TransactWriteItem, Update, WriteRequest,
};
use http::StatusCode;
use serde_json::json;

use crate::harness::{TestServer, uid};

async fn create_pk_table(ddb: &aws_sdk_dynamodb::Client, name: &str) {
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
        .send()
        .await
        .expect("create_pk_sk_table");
}

#[tokio::test]
async fn e2e_568_ddb_transact_write_put_update_delete_condition_check() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("tx-combo");
    create_pk_table(&ddb, &table).await;

    for (k, v) in [("upd", "10"), ("del", "1"), ("guard", "1")] {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(k.into()))
            .item("n", AttributeValue::N(v.into()))
            .send()
            .await
            .unwrap();
    }

    ddb.transact_write_items()
        .transact_items(
            TransactWriteItem::builder()
                .put(
                    Put::builder()
                        .table_name(&table)
                        .item("pk", AttributeValue::S("ins".into()))
                        .item("n", AttributeValue::N("99".into()))
                        .condition_expression("attribute_not_exists(pk)")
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
                        .key("pk", AttributeValue::S("upd".into()))
                        .update_expression("SET n = n + :d")
                        .expression_attribute_values(":d", AttributeValue::N("5".into()))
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
                        .key("pk", AttributeValue::S("del".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .transact_items(
            TransactWriteItem::builder()
                .condition_check(
                    ConditionCheck::builder()
                        .table_name(&table)
                        .key("pk", AttributeValue::S("guard".into()))
                        .condition_expression("n = :one")
                        .expression_attribute_values(":one", AttributeValue::N("1".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .expect("4-action transaction");

    let ins = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("ins".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(ins.item().unwrap()["n"].as_n().unwrap(), "99");

    let upd = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("upd".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(upd.item().unwrap()["n"].as_n().unwrap(), "15");

    let del = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("del".into()))
        .send()
        .await
        .unwrap();
    assert!(del.item().is_none());
}

#[tokio::test]
async fn e2e_569_ddb_transact_write_client_request_token_idempotent_replay() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("tx-idem");
    create_pk_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("acct".into()))
        .item("bal", AttributeValue::N("100".into()))
        .send()
        .await
        .unwrap();

    let token = uid("tok");
    for _ in 0..3 {
        ddb.transact_write_items()
            .client_request_token(&token)
            .transact_items(
                TransactWriteItem::builder()
                    .update(
                        Update::builder()
                            .table_name(&table)
                            .key("pk", AttributeValue::S("acct".into()))
                            .update_expression("SET bal = bal + :inc")
                            .expression_attribute_values(":inc", AttributeValue::N("25".into()))
                            .build()
                            .unwrap(),
                    )
                    .build(),
            )
            .send()
            .await
            .expect("idempotent replay must succeed");
    }

    let got = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("acct".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(
        got.item().unwrap()["bal"].as_n().unwrap(),
        "125",
        "replayed token must apply mutation exactly once"
    );
}

#[tokio::test]
async fn e2e_570_ddb_transact_write_client_request_token_mismatch_rejected() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("tx-idem-mis");
    create_pk_table(&ddb, &table).await;

    let token = uid("tok-mis");
    ddb.transact_write_items()
        .client_request_token(&token)
        .transact_items(
            TransactWriteItem::builder()
                .put(
                    Put::builder()
                        .table_name(&table)
                        .item("pk", AttributeValue::S("k1".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .expect("initial tx");

    let err = ddb
        .transact_write_items()
        .client_request_token(&token)
        .transact_items(
            TransactWriteItem::builder()
                .put(
                    Put::builder()
                        .table_name(&table)
                        .item("pk", AttributeValue::S("k2".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .expect_err("reused token with different payload must fail");
    assert!(
        format!("{err:?}").contains("IdempotentParameterMismatch"),
        "expected IdempotentParameterMismatch, got {err:?}"
    );
}

#[tokio::test]
async fn e2e_571_ddb_transact_write_cancellation_reasons_order_and_codes() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("tx-cancel");
    create_pk_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("a".into()))
        .item("v", AttributeValue::N("1".into()))
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("c".into()))
        .item("v", AttributeValue::N("1".into()))
        .send()
        .await
        .unwrap();

    // Item 0 fails condition, item 1 would succeed, item 2 fails condition
    let (st, body) = srv
        .json_rpc(
            "DynamoDB_20120810.TransactWriteItems",
            &json!({
                "TransactItems": [
                    {
                        "Put": {
                            "TableName": table,
                            "Item": { "pk": { "S": "a" }, "v": { "N": "2" } },
                            "ConditionExpression": "attribute_not_exists(pk)"
                        }
                    },
                    {
                        "Put": {
                            "TableName": table,
                            "Item": { "pk": { "S": "b" }, "v": { "N": "9" } }
                        }
                    },
                    {
                        "ConditionCheck": {
                            "TableName": table,
                            "Key": { "pk": { "S": "c" } },
                            "ConditionExpression": "v = :wrong",
                            "ExpressionAttributeValues": { ":wrong": { "N": "999" } }
                        }
                    }
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "body: {body}");
    assert!(
        body["__type"]
            .as_str()
            .unwrap_or("")
            .contains("TransactionCanceledException")
    );
    let reasons = body["CancellationReasons"].as_array().unwrap();
    assert_eq!(reasons.len(), 3);
    assert_eq!(reasons[0]["Code"], "ConditionalCheckFailed");
    assert_eq!(reasons[1]["Code"], "None");
    assert_eq!(reasons[2]["Code"], "ConditionalCheckFailed");

    // Item "b" must NOT have been committed
    let b = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("b".into()))
        .send()
        .await
        .unwrap();
    assert!(b.item().is_none());
}

#[tokio::test]
async fn e2e_572_ddb_transact_write_cancellation_return_values_all_old() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("tx-rvccf");
    create_pk_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("x".into()))
        .item("ver", AttributeValue::N("7".into()))
        .send()
        .await
        .unwrap();

    let (st, body) = srv
        .json_rpc(
            "DynamoDB_20120810.TransactWriteItems",
            &json!({
                "TransactItems": [
                    {
                        "Update": {
                            "TableName": table,
                            "Key": { "pk": { "S": "x" } },
                            "UpdateExpression": "SET ver = :v8",
                            "ConditionExpression": "ver = :v6",
                            "ExpressionAttributeValues": {
                                ":v8": { "N": "8" },
                                ":v6": { "N": "6" }
                            },
                            "ReturnValuesOnConditionCheckFailure": "ALL_OLD"
                        }
                    }
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "body: {body}");
    let reasons = body["CancellationReasons"].as_array().unwrap();
    assert_eq!(reasons[0]["Code"], "ConditionalCheckFailed");
    assert_eq!(reasons[0]["Item"]["ver"]["N"], "7");
}

#[tokio::test]
async fn e2e_573_ddb_transact_write_duplicate_key_same_tx_rejected() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("tx-dup");
    create_pk_table(&ddb, &table).await;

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
                .delete(
                    Delete::builder()
                        .table_name(&table)
                        .key("pk", AttributeValue::S("same".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .expect_err("duplicate item key in single tx must fail");
    assert!(format!("{err:?}").contains("ValidationException"));
}

#[tokio::test]
async fn e2e_574_ddb_transact_write_over_100_items_rejected() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("tx-101");
    create_pk_table(&ddb, &table).await;

    let mut req = ddb.transact_write_items();
    for i in 0..101 {
        req = req.transact_items(
            TransactWriteItem::builder()
                .put(
                    Put::builder()
                        .table_name(&table)
                        .item("pk", AttributeValue::S(format!("k{i}")))
                        .build()
                        .unwrap(),
                )
                .build(),
        );
    }
    let err = req
        .send()
        .await
        .expect_err(">100 transact write items must fail");
    assert!(format!("{err:?}").contains("ValidationException"));
}

#[tokio::test]
async fn e2e_575_ddb_transact_get_existing_and_missing_preserves_order() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("txget-ord");
    create_pk_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("first".into()))
        .item("v", AttributeValue::S("v1".into()))
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("third".into()))
        .item("v", AttributeValue::S("v3".into()))
        .send()
        .await
        .unwrap();

    let out = ddb
        .transact_get_items()
        .transact_items(
            TransactGetItem::builder()
                .get(
                    aws_sdk_dynamodb::types::Get::builder()
                        .table_name(&table)
                        .key("pk", AttributeValue::S("first".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .transact_items(
            TransactGetItem::builder()
                .get(
                    aws_sdk_dynamodb::types::Get::builder()
                        .table_name(&table)
                        .key("pk", AttributeValue::S("missing".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .transact_items(
            TransactGetItem::builder()
                .get(
                    aws_sdk_dynamodb::types::Get::builder()
                        .table_name(&table)
                        .key("pk", AttributeValue::S("third".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .expect("transact_get_items");

    let resps = out.responses();
    assert_eq!(resps.len(), 3);
    assert_eq!(resps[0].item().unwrap()["v"].as_s().unwrap(), "v1");
    assert!(resps[1].item().is_none());
    assert_eq!(resps[2].item().unwrap()["v"].as_s().unwrap(), "v3");
}

#[tokio::test]
async fn e2e_576_ddb_transact_get_projection_and_over_100_items_error() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("txget-proj");
    create_pk_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("k1".into()))
        .item("keep", AttributeValue::S("yes".into()))
        .item("drop", AttributeValue::S("no".into()))
        .send()
        .await
        .unwrap();

    let out = ddb
        .transact_get_items()
        .transact_items(
            TransactGetItem::builder()
                .get(
                    aws_sdk_dynamodb::types::Get::builder()
                        .table_name(&table)
                        .key("pk", AttributeValue::S("k1".into()))
                        .projection_expression("keep")
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .unwrap();
    let it = out.responses()[0].item().unwrap();
    assert_eq!(it.len(), 1);
    assert_eq!(it["keep"].as_s().unwrap(), "yes");

    // >100 items rejected
    let mut big = ddb.transact_get_items();
    for i in 0..101 {
        big = big.transact_items(
            TransactGetItem::builder()
                .get(
                    aws_sdk_dynamodb::types::Get::builder()
                        .table_name(&table)
                        .key("pk", AttributeValue::S(format!("k{i}")))
                        .build()
                        .unwrap(),
                )
                .build(),
        );
    }
    let err = big.send().await.expect_err(">100 transact get must fail");
    assert!(format!("{err:?}").contains("ValidationException"));
}

#[tokio::test]
async fn e2e_577_ddb_batch_write_mixed_put_delete_multi_table() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let t1 = uid("bw-t1");
    let t2 = uid("bw-t2");
    create_pk_table(&ddb, &t1).await;
    create_pk_table(&ddb, &t2).await;

    ddb.put_item()
        .table_name(&t1)
        .item("pk", AttributeValue::S("old".into()))
        .send()
        .await
        .unwrap();

    let out = ddb
        .batch_write_item()
        .request_items(
            &t1,
            vec![
                WriteRequest::builder()
                    .put_request(
                        PutRequest::builder()
                            .item("pk", AttributeValue::S("new1".into()))
                            .build()
                            .unwrap(),
                    )
                    .build(),
                WriteRequest::builder()
                    .delete_request(
                        DeleteRequest::builder()
                            .key("pk", AttributeValue::S("old".into()))
                            .build()
                            .unwrap(),
                    )
                    .build(),
            ],
        )
        .request_items(
            &t2,
            vec![
                WriteRequest::builder()
                    .put_request(
                        PutRequest::builder()
                            .item("pk", AttributeValue::S("t2-item".into()))
                            .build()
                            .unwrap(),
                    )
                    .build(),
            ],
        )
        .send()
        .await
        .expect("multi-table batch_write_item");
    assert!(out.unprocessed_items().is_none_or(HashMap::is_empty));

    assert!(
        ddb.get_item()
            .table_name(&t1)
            .key("pk", AttributeValue::S("old".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );
    assert!(
        ddb.get_item()
            .table_name(&t1)
            .key("pk", AttributeValue::S("new1".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );
    assert!(
        ddb.get_item()
            .table_name(&t2)
            .key("pk", AttributeValue::S("t2-item".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );
}

#[tokio::test]
async fn e2e_578_ddb_batch_write_over_25_items_rejected() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("bw-26");
    create_pk_table(&ddb, &table).await;

    let reqs: Vec<WriteRequest> = (0..26)
        .map(|i| {
            WriteRequest::builder()
                .put_request(
                    PutRequest::builder()
                        .item("pk", AttributeValue::S(format!("k{i}")))
                        .build()
                        .unwrap(),
                )
                .build()
        })
        .collect();

    let err = ddb
        .batch_write_item()
        .request_items(&table, reqs)
        .send()
        .await
        .expect_err(">25 batch write items must fail");
    assert!(format!("{err:?}").contains("ValidationException"));
}

#[tokio::test]
async fn e2e_579_ddb_batch_write_duplicate_key_rejected() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("bw-dup");
    create_pk_table(&ddb, &table).await;

    let reqs = vec![
        WriteRequest::builder()
            .put_request(
                PutRequest::builder()
                    .item("pk", AttributeValue::S("dup".into()))
                    .build()
                    .unwrap(),
            )
            .build(),
        WriteRequest::builder()
            .delete_request(
                DeleteRequest::builder()
                    .key("pk", AttributeValue::S("dup".into()))
                    .build()
                    .unwrap(),
            )
            .build(),
    ];

    let err = ddb
        .batch_write_item()
        .request_items(&table, reqs)
        .send()
        .await
        .expect_err("duplicate key in BatchWriteItem must fail");
    assert!(format!("{err:?}").contains("ValidationException"));
}

#[tokio::test]
async fn e2e_580_ddb_batch_get_multi_table_projection_and_consistent_read() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let t1 = uid("bg-t1");
    let t2 = uid("bg-t2");
    create_pk_table(&ddb, &t1).await;
    create_pk_table(&ddb, &t2).await;

    ddb.put_item()
        .table_name(&t1)
        .item("pk", AttributeValue::S("a".into()))
        .item("status", AttributeValue::S("ok".into()))
        .item("secret", AttributeValue::S("hidden".into()))
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&t2)
        .item("pk", AttributeValue::S("b".into()))
        .item("val", AttributeValue::N("77".into()))
        .send()
        .await
        .unwrap();

    let mut k1 = HashMap::new();
    k1.insert("pk".to_owned(), AttributeValue::S("a".into()));
    let mut k2 = HashMap::new();
    k2.insert("pk".to_owned(), AttributeValue::S("b".into()));

    let out = ddb
        .batch_get_item()
        .request_items(
            &t1,
            KeysAndAttributes::builder()
                .keys(k1)
                .projection_expression("pk, #st")
                .expression_attribute_names("#st", "status")
                .consistent_read(true)
                .build()
                .unwrap(),
        )
        .request_items(
            &t2,
            KeysAndAttributes::builder()
                .keys(k2)
                .consistent_read(true)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("multi-table batch_get_item");

    let responses = out.responses().unwrap();
    let r1 = &responses[&t1][0];
    assert_eq!(r1["status"].as_s().unwrap(), "ok");
    assert!(!r1.contains_key("secret"));
    assert_eq!(responses[&t2][0]["val"].as_n().unwrap(), "77");
}

#[tokio::test]
async fn e2e_581_ddb_batch_get_duplicate_key_and_over_100_rejected() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("bg-err");
    create_pk_table(&ddb, &table).await;

    let mut k = HashMap::new();
    k.insert("pk".to_owned(), AttributeValue::S("dup".into()));
    let dup_err = ddb
        .batch_get_item()
        .request_items(
            &table,
            KeysAndAttributes::builder()
                .keys(k.clone())
                .keys(k)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect_err("duplicate key in BatchGetItem must fail");
    assert!(format!("{dup_err:?}").contains("ValidationException"));

    let mut many_keys = Vec::with_capacity(101);
    for i in 0..101 {
        let mut m = HashMap::new();
        m.insert("pk".to_owned(), AttributeValue::S(format!("k{i}")));
        many_keys.push(m);
    }
    let over_err = ddb
        .batch_get_item()
        .request_items(
            &table,
            KeysAndAttributes::builder()
                .set_keys(Some(many_keys))
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect_err(">100 keys in BatchGetItem must fail");
    assert!(format!("{over_err:?}").contains("ValidationException"));
}

#[tokio::test]
async fn e2e_582_ddb_partiql_insert_and_select_parameterized() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("pql-ins");
    create_pk_table(&ddb, &table).await;

    ddb.execute_statement()
        .statement(format!(
            "INSERT INTO \"{table}\" VALUE {{'pk': ?, 'name': ?, 'score': ?}}"
        ))
        .parameters(AttributeValue::S("u1".into()))
        .parameters(AttributeValue::S("alice".into()))
        .parameters(AttributeValue::N("95".into()))
        .send()
        .await
        .expect("PartiQL parameterized INSERT");

    let sel = ddb
        .execute_statement()
        .statement(format!(
            "SELECT pk, name, score FROM \"{table}\" WHERE pk = ?"
        ))
        .parameters(AttributeValue::S("u1".into()))
        .send()
        .await
        .expect("PartiQL parameterized SELECT");
    assert_eq!(sel.items().len(), 1);
    assert_eq!(sel.items()[0]["name"].as_s().unwrap(), "alice");
    assert_eq!(sel.items()[0]["score"].as_n().unwrap(), "95");
}

#[tokio::test]
async fn e2e_583_ddb_partiql_select_in_and_between() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("pql-in-btw");
    create_pk_sk_table(&ddb, &table).await;

    for (pk, sk) in [("a", 10), ("a", 20), ("a", 30), ("b", 20), ("c", 50)] {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(pk.into()))
            .item("sk", AttributeValue::N(sk.to_string()))
            .send()
            .await
            .unwrap();
    }

    let res = ddb
        .execute_statement()
        .statement(format!(
            "SELECT * FROM \"{table}\" WHERE pk IN ['a', 'b'] AND sk BETWEEN 15 AND 30"
        ))
        .send()
        .await
        .expect("PartiQL IN + BETWEEN");
    assert_eq!(res.items().len(), 3);
}

#[tokio::test]
async fn e2e_584_ddb_partiql_select_order_by_desc_and_asc() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("pql-ord");
    create_pk_sk_table(&ddb, &table).await;

    for sk in [3, 1, 4, 2] {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S("g".into()))
            .item("sk", AttributeValue::N(sk.to_string()))
            .send()
            .await
            .unwrap();
    }

    let desc = ddb
        .execute_statement()
        .statement(format!(
            "SELECT sk FROM \"{table}\" WHERE pk = 'g' ORDER BY sk DESC"
        ))
        .send()
        .await
        .expect("ORDER BY DESC");
    let desc_vals: Vec<&str> = desc
        .items()
        .iter()
        .map(|i| i["sk"].as_n().unwrap().as_str())
        .collect();
    assert_eq!(desc_vals, vec!["4", "3", "2", "1"]);

    let asc = ddb
        .execute_statement()
        .statement(format!(
            "SELECT sk FROM \"{table}\" WHERE pk = 'g' ORDER BY sk ASC"
        ))
        .send()
        .await
        .expect("ORDER BY ASC");
    let asc_vals: Vec<&str> = asc
        .items()
        .iter()
        .map(|i| i["sk"].as_n().unwrap().as_str())
        .collect();
    assert_eq!(asc_vals, vec!["1", "2", "3", "4"]);
}

#[tokio::test]
async fn e2e_585_ddb_partiql_select_begins_with_and_comparison_ops() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("pql-cmp");
    create_pk_table(&ddb, &table).await;

    for (pk, tag, n) in [
        ("p1", "pre-alpha", 10),
        ("p2", "pre-beta", 20),
        ("p3", "pre-gamma", 30),
        ("p4", "other", 20),
    ] {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(pk.into()))
            .item("tag", AttributeValue::S(tag.into()))
            .item("n", AttributeValue::N(n.to_string()))
            .send()
            .await
            .unwrap();
    }

    let out = ddb
        .execute_statement()
        .statement(format!(
            "SELECT pk FROM \"{table}\" WHERE begins_with(tag, 'pre-') AND n >= 10 AND n <> 30"
        ))
        .send()
        .await
        .expect("PartiQL begins_with + comparisons");
    assert_eq!(out.items().len(), 2);
}

#[tokio::test]
async fn e2e_586_ddb_partiql_update_set_and_remove() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("pql-upd");
    create_pk_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("u1".into()))
        .item("role", AttributeValue::S("guest".into()))
        .item("tmp", AttributeValue::S("bye".into()))
        .send()
        .await
        .unwrap();

    ddb.execute_statement()
        .statement(format!(
            "UPDATE \"{table}\" SET role = ? REMOVE tmp WHERE pk = ?"
        ))
        .parameters(AttributeValue::S("admin".into()))
        .parameters(AttributeValue::S("u1".into()))
        .send()
        .await
        .expect("PartiQL UPDATE SET + REMOVE");

    let got = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("u1".into()))
        .send()
        .await
        .unwrap();
    let item = got.item().unwrap();
    assert_eq!(item["role"].as_s().unwrap(), "admin");
    assert!(!item.contains_key("tmp"));
}

#[tokio::test]
async fn e2e_587_ddb_partiql_delete_and_invalid_statement_error() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("pql-del");
    create_pk_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("d1".into()))
        .send()
        .await
        .unwrap();

    ddb.execute_statement()
        .statement(format!("DELETE FROM \"{table}\" WHERE pk = ?"))
        .parameters(AttributeValue::S("d1".into()))
        .send()
        .await
        .expect("PartiQL DELETE");

    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("d1".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );

    let err = ddb
        .execute_statement()
        .statement("DROP TABLE foo")
        .send()
        .await
        .expect_err("invalid PartiQL must fail");
    assert!(format!("{err:?}").contains("ValidationException"));
}

#[tokio::test]
async fn e2e_588_ddb_partiql_batch_execute_statement_mixed_crud() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("pql-batch");
    create_pk_table(&ddb, &table).await;

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("u1".into()))
        .item("v", AttributeValue::S("old".into()))
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("d1".into()))
        .send()
        .await
        .unwrap();

    let out = ddb
        .batch_execute_statement()
        .statements(
            BatchStatementRequest::builder()
                .statement(format!(
                    "INSERT INTO \"{table}\" VALUE {{'pk': 'i1', 'v': 'ins'}}"
                ))
                .build()
                .unwrap(),
        )
        .statements(
            BatchStatementRequest::builder()
                .statement(format!("UPDATE \"{table}\" SET v = 'new' WHERE pk = 'u1'"))
                .build()
                .unwrap(),
        )
        .statements(
            BatchStatementRequest::builder()
                .statement(format!("DELETE FROM \"{table}\" WHERE pk = 'd1'"))
                .build()
                .unwrap(),
        )
        .statements(
            BatchStatementRequest::builder()
                .statement(format!("SELECT * FROM \"{table}\" WHERE pk = 'u1'"))
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("BatchExecuteStatement");

    let resps = out.responses();
    assert_eq!(resps.len(), 4);
    for r in resps {
        assert!(r.error().is_none(), "unexpected batch error: {r:?}");
    }
    assert_eq!(resps[3].item().unwrap()["v"].as_s().unwrap(), "new");

    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("i1".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );
    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("d1".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );
}
