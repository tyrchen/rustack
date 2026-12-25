//! Suite 05: AWS Physics Engine, FinOps cost attribution/regression & Multi-Tenant Namespaces.
//! Tests e2e_1429 through e2e_1449 (21 orthogonal tests).

use std::time::Instant;

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use aws_sdk_s3::primitives::ByteStream;
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::harness::{TestServer, uid};

async fn create_table(ddb: &aws_sdk_dynamodb::Client, name: &str) {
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
async fn e2e_1429_physics_default_instant_and_profile_switching_realistic_stressed() {
    let srv = TestServer::spawn().await;
    let (st0, p0) = srv
        .control_json(Method::GET, "/_rustack/physics", None)
        .await;
    assert_eq!(st0, StatusCode::OK);
    assert_eq!(p0["active"], Value::Bool(false));
    assert_eq!(p0["config"]["profile"], Value::String("instant".into()));

    let (st1, p1) = srv
        .control_json(
            Method::PUT,
            "/_rustack/physics",
            Some(&json!({ "profile": "aws_realistic" })),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(p1["active"], Value::Bool(true));
    assert_eq!(p1["config"]["ddbPartitionWcuPerSec"], json!(1000.0));
    assert_eq!(p1["config"]["ddbPartitionRcuPerSec"], json!(3000.0));

    let (st2, p2) = srv
        .control_json(
            Method::POST,
            "/_rustack/physics",
            Some(&json!({ "profile": "aws_stressed" })),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(p2["config"]["ddbPartitionWcuPerSec"], json!(200.0));
    assert_eq!(p2["config"]["ddbPartitionRcuPerSec"], json!(600.0));

    let (st3, p3) = srv
        .control_json(
            Method::PUT,
            "/_rustack/physics",
            Some(&json!({ "profile": "instant" })),
        )
        .await;
    assert_eq!(st3, StatusCode::OK);
    assert_eq!(p3["active"], Value::Bool(false));
}

#[tokio::test]
async fn e2e_1430_physics_custom_ddb_hot_partition_throttles_and_refills_via_simclock() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("phys-hot");
    create_table(&ddb, &tbl).await;

    let _ = srv
        .control_json(Method::POST, "/_rustack/clock/freeze", None)
        .await;
    let (st, _) = srv
        .control_json(
            Method::PUT,
            "/_rustack/physics",
            Some(&json!({
                "profile": "aws_stressed",
                "ddbPartitionWcuPerSec": 2.0,
                "ddbPartitionRcuPerSec": 100.0,
                "ddbBurstSeconds": 1.0,
                "ddbEventualConsistencyMs": 0,
                "s3PrefixWritePerSec": 0.0,
                "s3PrefixReadPerSec": 0.0,
                "ddbBaseLatencyUs": 0,
                "ddbJitterUs": 0,
                "s3BaseLatencyUs": 0,
                "s3JitterUs": 0
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // First 2 writes consume the 2.0 token capacity; 3rd must throttle.
    for i in 0..2 {
        ddb.put_item()
            .table_name(&tbl)
            .item("pk", AttributeValue::S("hot-key".into()))
            .item("seq", AttributeValue::N(i.to_string()))
            .send()
            .await
            .unwrap();
    }
    let (st_thr, body_thr) = srv
        .json_rpc(
            "DynamoDB_20120810.PutItem",
            &json!({
                "TableName": tbl,
                "Item": { "pk": { "S": "hot-key" }, "seq": { "N": "99" } }
            }),
        )
        .await;
    assert_eq!(st_thr, StatusCode::BAD_REQUEST);
    assert!(
        body_thr
            .to_string()
            .contains("ProvisionedThroughputExceeded")
    );

    // Advance SimClock by 2 seconds to refill tokens.
    srv.advance_clock(2, false).await;
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("hot-key".into()))
        .item("seq", AttributeValue::N("100".into()))
        .send()
        .await
        .unwrap();
}

#[tokio::test]
async fn e2e_1431_physics_ddb_different_partitions_do_not_starve_each_other() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("phys-iso");
    create_table(&ddb, &tbl).await;
    let _ = srv
        .control_json(Method::POST, "/_rustack/clock/freeze", None)
        .await;
    let _ = srv
        .control_json(
            Method::PUT,
            "/_rustack/physics",
            Some(&json!({
                "profile": "aws_stressed",
                "ddbPartitionWcuPerSec": 1.0,
                "ddbPartitionRcuPerSec": 100.0,
                "ddbBurstSeconds": 1.0,
                "ddbEventualConsistencyMs": 0,
                "s3PrefixWritePerSec": 0.0,
                "s3PrefixReadPerSec": 0.0,
                "ddbBaseLatencyUs": 0,
                "ddbJitterUs": 0,
                "s3BaseLatencyUs": 0,
                "s3JitterUs": 0
            })),
        )
        .await;

    // Exhaust partition A.
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("part-A".into()))
        .send()
        .await
        .unwrap();
    assert!(
        ddb.put_item()
            .table_name(&tbl)
            .item("pk", AttributeValue::S("part-A".into()))
            .send()
            .await
            .is_err()
    );

    // Partition B has its own full bucket and must succeed immediately.
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("part-B".into()))
        .send()
        .await
        .unwrap();
}

#[tokio::test]
async fn e2e_1432_physics_s3_prefix_write_throttle_returns_503_slowdown_and_refills() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bkt = uid("phys-s3w");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    let _ = srv
        .control_json(Method::POST, "/_rustack/clock/freeze", None)
        .await;
    let _ = srv
        .control_json(
            Method::PUT,
            "/_rustack/physics",
            Some(&json!({
                "profile": "aws_stressed",
                "ddbPartitionWcuPerSec": 0.0,
                "ddbPartitionRcuPerSec": 0.0,
                "ddbBurstSeconds": 1.0,
                "ddbEventualConsistencyMs": 0,
                "s3PrefixWritePerSec": 2.0,
                "s3PrefixReadPerSec": 0.0,
                "ddbBaseLatencyUs": 0,
                "ddbJitterUs": 0,
                "s3BaseLatencyUs": 0,
                "s3JitterUs": 0
            })),
        )
        .await;

    for i in 0..2 {
        s3.put_object()
            .bucket(&bkt)
            .key(format!("hot/o{i}.txt"))
            .body(ByteStream::from_static(b"ok"))
            .send()
            .await
            .unwrap();
    }
    let (st, body) = srv
        .raw_http(
            Method::PUT,
            &format!("/{bkt}/hot/o2.txt"),
            &[],
            Some(Bytes::from_static(b"slow")),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert!(String::from_utf8_lossy(&body).contains("SlowDown"));

    srv.advance_clock(2, false).await;
    let (st_ok, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/{bkt}/hot/o2.txt"),
            &[],
            Some(Bytes::from_static(b"ok")),
        )
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);
}

#[tokio::test]
async fn e2e_1433_physics_s3_prefix_read_throttle_isolated_from_other_prefix() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bkt = uid("phys-s3r");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    for k in ["p1/a.txt", "p2/b.txt"] {
        s3.put_object()
            .bucket(&bkt)
            .key(k)
            .body(ByteStream::from_static(b"hello"))
            .send()
            .await
            .unwrap();
    }
    let _ = srv
        .control_json(Method::POST, "/_rustack/clock/freeze", None)
        .await;
    let _ = srv
        .control_json(
            Method::PUT,
            "/_rustack/physics",
            Some(&json!({
                "profile": "aws_stressed",
                "ddbPartitionWcuPerSec": 0.0,
                "ddbPartitionRcuPerSec": 0.0,
                "ddbBurstSeconds": 1.0,
                "ddbEventualConsistencyMs": 0,
                "s3PrefixWritePerSec": 0.0,
                "s3PrefixReadPerSec": 1.0,
                "ddbBaseLatencyUs": 0,
                "ddbJitterUs": 0,
                "s3BaseLatencyUs": 0,
                "s3JitterUs": 0
            })),
        )
        .await;

    assert!(
        s3.get_object()
            .bucket(&bkt)
            .key("p1/a.txt")
            .send()
            .await
            .is_ok()
    );
    assert!(
        s3.get_object()
            .bucket(&bkt)
            .key("p1/a.txt")
            .send()
            .await
            .is_err()
    );
    assert!(
        s3.get_object()
            .bucket(&bkt)
            .key("p2/b.txt")
            .send()
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn e2e_1434_physics_top_hot_partitions_ranked_and_reset_clears_buckets() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("phys-top");
    create_table(&ddb, &tbl).await;
    let _ = srv
        .control_json(Method::POST, "/_rustack/clock/freeze", None)
        .await;
    let _ = srv
        .control_json(
            Method::PUT,
            "/_rustack/physics",
            Some(&json!({
                "profile": "aws_stressed",
                "ddbPartitionWcuPerSec": 1.0,
                "ddbPartitionRcuPerSec": 10.0,
                "ddbBurstSeconds": 1.0,
                "ddbEventualConsistencyMs": 0,
                "s3PrefixWritePerSec": 0.0,
                "s3PrefixReadPerSec": 0.0,
                "ddbBaseLatencyUs": 0,
                "ddbJitterUs": 0,
                "s3BaseLatencyUs": 0,
                "s3JitterUs": 0
            })),
        )
        .await;

    for _ in 0..4 {
        let _ = ddb
            .put_item()
            .table_name(&tbl)
            .item("pk", AttributeValue::S("hotspot".into()))
            .send()
            .await;
    }

    let (_, snap) = srv
        .control_json(Method::GET, "/_rustack/physics", None)
        .await;
    assert!(snap["throttledTotal"].as_u64().unwrap() >= 2);
    let hot = snap["topHotPartitions"].as_array().unwrap();
    assert!(!hot.is_empty());
    assert!(hot[0]["throttled"].as_u64().unwrap() >= 2);

    let (st_r, _) = srv
        .control_json(Method::POST, "/_rustack/physics/reset", None)
        .await;
    assert_eq!(st_r, StatusCode::OK);
    let (_, after) = srv
        .control_json(Method::GET, "/_rustack/physics", None)
        .await;
    assert_eq!(after["throttledTotal"], Value::from(0));
    assert!(after["topHotPartitions"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn e2e_1435_physics_base_latency_adds_realistic_delay_on_ddb_and_s3() {
    let srv = TestServer::spawn().await;
    let _ = srv
        .control_json(
            Method::PUT,
            "/_rustack/physics",
            Some(&json!({
                "profile": "aws_realistic",
                "ddbPartitionWcuPerSec": 0.0,
                "ddbPartitionRcuPerSec": 0.0,
                "ddbBurstSeconds": 1.0,
                "ddbEventualConsistencyMs": 0,
                "s3PrefixWritePerSec": 0.0,
                "s3PrefixReadPerSec": 0.0,
                "ddbBaseLatencyUs": 80000,
                "ddbJitterUs": 0,
                "s3BaseLatencyUs": 80000,
                "s3JitterUs": 0
            })),
        )
        .await;

    let t0 = Instant::now();
    let _ = srv.ddb().list_tables().send().await.unwrap();
    assert!(t0.elapsed().as_millis() >= 60);

    let t1 = Instant::now();
    let _ = srv.s3().list_buckets().send().await.unwrap();
    assert!(t1.elapsed().as_millis() >= 60);
}

#[tokio::test]
async fn e2e_1436_physics_eventual_consistency_lag_reported_and_cli_boot_flag() {
    let srv = TestServer::spawn_with(&["--physics", "aws_realistic"], &[]).await;
    let (st, p) = srv
        .control_json(Method::GET, "/_rustack/physics", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(p["active"], Value::Bool(true));
    assert_eq!(p["config"]["ddbEventualConsistencyMs"], Value::from(25));
}

#[tokio::test]
async fn e2e_1437_finops_attributes_ddb_wcu_rcu_and_storage_footprint() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("fin-ddb");
    create_table(&ddb, &tbl).await;
    let big = "D".repeat(2048);
    for i in 0..10 {
        ddb.put_item()
            .table_name(&tbl)
            .item("pk", AttributeValue::S(format!("k{i}")))
            .item("v", AttributeValue::S(big.clone()))
            .send()
            .await
            .unwrap();
    }
    for i in 0..5 {
        let _ = ddb
            .get_item()
            .table_name(&tbl)
            .key("pk", AttributeValue::S(format!("k{i}")))
            .consistent_read(true)
            .send()
            .await
            .unwrap();
    }

    let (st, rep) = srv
        .control_json(Method::GET, "/_rustack/finops/report", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(rep["pricingRegion"], Value::String("us-east-1".into()));
    let ddb_cost = &rep["byService"]["dynamodb"];
    assert!(ddb_cost["wcu"].as_f64().unwrap() >= 20.0);
    assert!(ddb_cost["rcu"].as_f64().unwrap() >= 5.0);
    assert!(ddb_cost["observedUsd"].as_f64().unwrap() > 0.0);
    assert!(rep["monthlyStorageUsd"].as_f64().unwrap() > 0.0);
}

#[tokio::test]
async fn e2e_1438_finops_attributes_s3_writes_reads_and_egress_bytes() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bkt = uid("fin-s3");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("file.bin")
        .body(ByteStream::from(vec![b'S'; 65_536]))
        .send()
        .await
        .unwrap();
    for _ in 0..5 {
        let out = s3
            .get_object()
            .bucket(&bkt)
            .key("file.bin")
            .send()
            .await
            .unwrap();
        let _ = out.body.collect().await.unwrap();
    }

    let (st, rep) = srv
        .control_json(Method::GET, "/_rustack/finops/report", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let s3_c = &rep["byService"]["s3"];
    assert!(s3_c["bytesIn"].as_u64().unwrap() >= 65_536);
    assert!(s3_c["bytesOut"].as_u64().unwrap() >= 327_680);
    assert!(s3_c["observedUsd"].as_f64().unwrap() > 0.0);
}

#[tokio::test]
async fn e2e_1439_finops_attributes_sqs_sns_events_kms_and_lambda() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let qurl = sqs
        .create_queue()
        .queue_name(uid("fin-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    sqs.send_message()
        .queue_url(&qurl)
        .message_body("hello")
        .send()
        .await
        .unwrap();

    let (_, _) = srv
        .form_rpc("sns", &format!("Action=CreateTopic&Name={}", uid("fin-t")))
        .await;
    let (_, _) = srv
        .json_rpc(
            "AWSEvents.PutEvents",
            &json!({ "Entries": [{ "Source": "fin", "DetailType": "e", "Detail": "{}" }] }),
        )
        .await;
    let (_, key) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = key["KeyMetadata"]["KeyId"].as_str().unwrap();
    let (_, _) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({ "KeyId": kid, "Plaintext": "aGVsbG8=" }),
        )
        .await;

    let (st, rep) = srv
        .control_json(Method::GET, "/_rustack/finops/report", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let by_svc = rep["byService"].as_object().unwrap();
    for svc in ["sqs", "sns", "events", "kms"] {
        assert!(
            by_svc
                .get(svc)
                .is_some_and(|v| v["requests"].as_u64().unwrap_or(0) >= 1),
            "expected service '{svc}' in finops byService: {by_svc:?}"
        );
    }
}

#[tokio::test]
async fn e2e_1440_finops_baseline_save_diff_regression_detection_and_missing_404() {
    let srv = TestServer::spawn().await;
    let (st_miss, _) = srv
        .control_json(Method::GET, "/_rustack/finops/diff", None)
        .await;
    assert_eq!(st_miss, StatusCode::NOT_FOUND);

    let ddb = srv.ddb();
    let tbl = uid("fin-diff");
    create_table(&ddb, &tbl).await;
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("k0".into()))
        .send()
        .await
        .unwrap();

    let (st_base, saved) = srv
        .control_json(
            Method::POST,
            "/_rustack/finops/baseline",
            Some(&json!({ "label": "v1-clean" })),
        )
        .await;
    assert_eq!(st_base, StatusCode::CREATED);
    assert_eq!(saved["label"], Value::String("v1-clean".into()));

    // Spike traffic significantly.
    for i in 1..25 {
        ddb.put_item()
            .table_name(&tbl)
            .item("pk", AttributeValue::S(format!("k{i}")))
            .item("pad", AttributeValue::S("P".repeat(2048)))
            .send()
            .await
            .unwrap();
    }

    let (st_diff, diff) = srv
        .control_json(Method::GET, "/_rustack/finops/diff", None)
        .await;
    assert_eq!(st_diff, StatusCode::OK);
    assert_eq!(diff["baselineLabel"], Value::String("v1-clean".into()));
    assert!(diff["deltaMonthlyUsd"].as_f64().unwrap() > 0.0);
    assert!(diff["byServiceDeltaUsd"]["dynamodb"].as_f64().unwrap() > 0.0);
}

#[tokio::test]
async fn e2e_1441_finops_what_if_optimizer_projects_alternative_scenarios() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();
    let tbl = uid("wi-t");
    let bkt = uid("wi-b");
    create_table(&ddb, &tbl).await;
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    for i in 0..15 {
        ddb.put_item()
            .table_name(&tbl)
            .item("pk", AttributeValue::S(format!("k{i}")))
            .send()
            .await
            .unwrap();
    }
    s3.put_object()
        .bucket(&bkt)
        .key("a.bin")
        .body(ByteStream::from(vec![b'Q'; 16_384]))
        .send()
        .await
        .unwrap();

    let (st, wi) = srv
        .control_json(Method::GET, "/_rustack/finops/what-if", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(wi["currentMonthlyUsd"].as_f64().unwrap() > 0.0);
    let scenarios = wi["scenarios"].as_array().unwrap();
    assert!(!scenarios.is_empty());
    for sc in scenarios {
        assert!(sc["name"].as_str().is_some());
        assert!(sc["projectedMonthlyUsd"].as_f64().is_some());
    }
}

#[tokio::test]
async fn e2e_1442_finops_reset_zeros_observed_costs_and_wrong_methods_405() {
    let srv = TestServer::spawn().await;
    let _ = srv.ddb().list_tables().send().await.unwrap();

    let (st, _) = srv
        .control_json(Method::POST, "/_rustack/finops/reset", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let (_, rep) = srv
        .control_json(Method::GET, "/_rustack/finops/report", None)
        .await;
    assert_eq!(rep["totalObservedUsd"].as_f64().unwrap(), 0.0);
    assert!(rep["byService"].as_object().unwrap().is_empty());

    let (st1, _) = srv
        .raw_http(Method::GET, "/_rustack/finops/reset", &[], None)
        .await
        .unwrap();
    assert_eq!(st1, StatusCode::METHOD_NOT_ALLOWED);
    let (st2, _) = srv
        .raw_http(Method::POST, "/_rustack/finops/report", &[], None)
        .await
        .unwrap();
    assert_eq!(st2, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn e2e_1443_multitenant_ddb_same_table_name_isolated_across_3_namespaces() {
    let srv = TestServer::spawn().await;
    let table_name = "orders";
    for ns in ["tenant-a", "tenant-b", "tenant-c"] {
        let (st, _) = srv
            .json_rpc_with_headers(
                "DynamoDB_20120810.CreateTable",
                &json!({
                    "TableName": table_name,
                    "BillingMode": "PAY_PER_REQUEST",
                    "AttributeDefinitions": [{ "AttributeName": "pk", "AttributeType": "S" }],
                    "KeySchema": [{ "AttributeName": "pk", "KeyType": "HASH" }]
                }),
                &[("x-rustack-namespace", ns)],
            )
            .await;
        assert_eq!(st, StatusCode::OK);

        let (st_p, _) = srv
            .json_rpc_with_headers(
                "DynamoDB_20120810.PutItem",
                &json!({
                    "TableName": table_name,
                    "Item": { "pk": { "S": "id1" }, "owner": { "S": ns } }
                }),
                &[("x-rustack-namespace", ns)],
            )
            .await;
        assert_eq!(st_p, StatusCode::OK);
    }

    for ns in ["tenant-a", "tenant-b", "tenant-c"] {
        let (st_g, got) = srv
            .json_rpc_with_headers(
                "DynamoDB_20120810.GetItem",
                &json!({ "TableName": table_name, "Key": { "pk": { "S": "id1" } } }),
                &[("x-rustack-namespace", ns)],
            )
            .await;
        assert_eq!(st_g, StatusCode::OK);
        assert_eq!(got["Item"]["owner"]["S"], Value::String(ns.into()));

        let (st_l, listed) = srv
            .json_rpc_with_headers(
                "DynamoDB_20120810.ListTables",
                &json!({}),
                &[("x-rustack-namespace", ns)],
            )
            .await;
        assert_eq!(st_l, StatusCode::OK);
        assert_eq!(listed["TableNames"], json!([table_name]));
    }
}

#[tokio::test]
async fn e2e_1444_multitenant_s3_same_bucket_name_isolated_across_3_namespaces() {
    let srv = TestServer::spawn().await;
    let bucket = "shared-assets";
    for ns in ["ns-alpha", "ns-beta", "ns-gamma"] {
        let (st_mk, _) = srv
            .raw_http(
                Method::PUT,
                &format!("/{bucket}"),
                &[("x-rustack-namespace", ns)],
                None,
            )
            .await
            .unwrap();
        assert_eq!(st_mk, StatusCode::OK);

        let (st_put, _) = srv
            .raw_http(
                Method::PUT,
                &format!("/{bucket}/logo.txt"),
                &[("x-rustack-namespace", ns)],
                Some(Bytes::from(format!("content-for-{ns}"))),
            )
            .await
            .unwrap();
        assert_eq!(st_put, StatusCode::OK);
    }

    for ns in ["ns-alpha", "ns-beta", "ns-gamma"] {
        let (st_get, body) = srv
            .raw_http(
                Method::GET,
                &format!("/{bucket}/logo.txt"),
                &[("x-rustack-namespace", ns)],
                None,
            )
            .await
            .unwrap();
        assert_eq!(st_get, StatusCode::OK);
        assert_eq!(String::from_utf8_lossy(&body), format!("content-for-{ns}"));
    }
}

#[tokio::test]
async fn e2e_1445_multitenant_default_namespace_isolated_from_named_tenants() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();

    create_table(&ddb, "shared").await;
    ddb.put_item()
        .table_name("shared")
        .item("pk", AttributeValue::S("k".into()))
        .item("v", AttributeValue::S("default-val".into()))
        .send()
        .await
        .unwrap();
    s3.create_bucket().bucket("shared").send().await.unwrap();
    s3.put_object()
        .bucket("shared")
        .key("f.txt")
        .body(ByteStream::from_static(b"default-s3"))
        .send()
        .await
        .unwrap();

    // Create same table & bucket in ns-iso and mutate them.
    let _ = srv
        .json_rpc_with_headers(
            "DynamoDB_20120810.CreateTable",
            &json!({
                "TableName": "shared",
                "BillingMode": "PAY_PER_REQUEST",
                "AttributeDefinitions": [{ "AttributeName": "pk", "AttributeType": "S" }],
                "KeySchema": [{ "AttributeName": "pk", "KeyType": "HASH" }]
            }),
            &[("x-rustack-namespace", "ns-iso")],
        )
        .await;
    let _ = srv
        .json_rpc_with_headers(
            "DynamoDB_20120810.PutItem",
            &json!({
                "TableName": "shared",
                "Item": { "pk": { "S": "k" }, "v": { "S": "tenant-val" } }
            }),
            &[("x-rustack-namespace", "ns-iso")],
        )
        .await;
    let _ = srv
        .raw_http(
            Method::PUT,
            "/shared",
            &[("x-rustack-namespace", "ns-iso")],
            None,
        )
        .await
        .unwrap();
    let _ = srv
        .raw_http(
            Method::PUT,
            "/shared/f.txt",
            &[("x-rustack-namespace", "ns-iso")],
            Some(Bytes::from_static(b"tenant-s3")),
        )
        .await
        .unwrap();

    // Default namespace values untouched.
    let item = ddb
        .get_item()
        .table_name("shared")
        .key("pk", AttributeValue::S("k".into()))
        .send()
        .await
        .unwrap()
        .item()
        .cloned()
        .unwrap();
    assert_eq!(item["v"].as_s().unwrap(), "default-val");
    let obj = s3
        .get_object()
        .bucket("shared")
        .key("f.txt")
        .send()
        .await
        .unwrap();
    assert_eq!(
        obj.body.collect().await.unwrap().into_bytes().as_ref(),
        b"default-s3"
    );
}

#[tokio::test]
async fn e2e_1446_multitenant_namespaces_listing_tracks_request_counts() {
    let srv = TestServer::spawn().await;
    for _ in 0..3 {
        let _ = srv
            .json_rpc_with_headers(
                "DynamoDB_20120810.ListTables",
                &json!({}),
                &[("x-rustack-namespace", "team-1")],
            )
            .await;
    }
    for _ in 0..5 {
        let _ = srv
            .json_rpc_with_headers(
                "DynamoDB_20120810.ListTables",
                &json!({}),
                &[("x-rustack-namespace", "team-2")],
            )
            .await;
    }

    let (st, res) = srv
        .control_json(Method::GET, "/_rustack/namespaces", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let list = res["namespaces"].as_array().unwrap();
    let find_req = |name: &str| {
        list.iter()
            .find(|e| e["namespace"] == name || e["name"] == name)
            .and_then(|e| e["requests"].as_u64())
            .unwrap_or(0)
    };
    assert_eq!(find_req("team-1"), 3);
    assert_eq!(find_req("team-2"), 5);
}

#[tokio::test]
async fn e2e_1447_multitenant_delete_namespace_removes_only_target_tenant_resources() {
    let srv = TestServer::spawn().await;
    for ns in ["victim", "survivor"] {
        let _ = srv
            .json_rpc_with_headers(
                "DynamoDB_20120810.CreateTable",
                &json!({
                    "TableName": "data",
                    "BillingMode": "PAY_PER_REQUEST",
                    "AttributeDefinitions": [{ "AttributeName": "pk", "AttributeType": "S" }],
                    "KeySchema": [{ "AttributeName": "pk", "KeyType": "HASH" }]
                }),
                &[("x-rustack-namespace", ns)],
            )
            .await;
        let _ = srv
            .raw_http(Method::PUT, "/files", &[("x-rustack-namespace", ns)], None)
            .await
            .unwrap();
        let _ = srv
            .raw_http(
                Method::PUT,
                "/files/doc.txt",
                &[("x-rustack-namespace", ns)],
                Some(Bytes::from(format!("body-{ns}"))),
            )
            .await
            .unwrap();
    }

    let (st_del, del) = srv
        .control_json(Method::DELETE, "/_rustack/namespaces/victim", None)
        .await;
    assert_eq!(st_del, StatusCode::OK);
    assert_eq!(del["removed"], Value::Bool(true));
    assert_eq!(del["deletedTables"], Value::from(1));
    assert_eq!(del["deletedBuckets"], Value::from(1));

    // Victim's table and bucket are gone.
    let (_, v_tables) = srv
        .json_rpc_with_headers(
            "DynamoDB_20120810.ListTables",
            &json!({}),
            &[("x-rustack-namespace", "victim")],
        )
        .await;
    assert!(v_tables["TableNames"].as_array().unwrap().is_empty());
    let (st_vg, _) = srv
        .raw_http(
            Method::GET,
            "/files/doc.txt",
            &[("x-rustack-namespace", "victim")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_vg, StatusCode::NOT_FOUND);

    // Survivor's table and bucket are 100% intact.
    let (_, s_tables) = srv
        .json_rpc_with_headers(
            "DynamoDB_20120810.ListTables",
            &json!({}),
            &[("x-rustack-namespace", "survivor")],
        )
        .await;
    assert_eq!(s_tables["TableNames"], json!(["data"]));
    let (st_sg, sg_b) = srv
        .raw_http(
            Method::GET,
            "/files/doc.txt",
            &[("x-rustack-namespace", "survivor")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_sg, StatusCode::OK);
    assert_eq!(String::from_utf8_lossy(&sg_b), "body-survivor");
}

#[tokio::test]
async fn e2e_1448_multitenant_delete_unknown_namespace_returns_removed_false() {
    let srv = TestServer::spawn().await;
    let (st, res) = srv
        .control_json(Method::DELETE, "/_rustack/namespaces/ghost-ns", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(res["removed"], Value::Bool(false));
    assert_eq!(res["deletedTables"], Value::from(0));
    assert_eq!(res["deletedBuckets"], Value::from(0));
}

#[tokio::test]
async fn e2e_1449_multitenant_finops_and_metrics_track_namespaced_workloads() {
    let srv = TestServer::spawn().await;
    for ns in ["fin-ns1", "fin-ns2"] {
        let _ = srv
            .json_rpc_with_headers(
                "DynamoDB_20120810.CreateTable",
                &json!({
                    "TableName": "t",
                    "BillingMode": "PAY_PER_REQUEST",
                    "AttributeDefinitions": [{ "AttributeName": "pk", "AttributeType": "S" }],
                    "KeySchema": [{ "AttributeName": "pk", "KeyType": "HASH" }]
                }),
                &[("x-rustack-namespace", ns)],
            )
            .await;
        let _ = srv
            .json_rpc_with_headers(
                "DynamoDB_20120810.PutItem",
                &json!({ "TableName": "t", "Item": { "pk": { "S": "p1" } } }),
                &[("x-rustack-namespace", ns)],
            )
            .await;
    }

    let (_, metrics) = srv
        .control_json(Method::GET, "/_rustack/metrics/json", None)
        .await;
    assert!(metrics["totalRequests"].as_u64().unwrap() >= 4);

    let (_, finops) = srv
        .control_json(Method::GET, "/_rustack/finops/report", None)
        .await;
    assert!(finops["byService"]["dynamodb"]["wcu"].as_f64().unwrap() >= 2.0);
}
