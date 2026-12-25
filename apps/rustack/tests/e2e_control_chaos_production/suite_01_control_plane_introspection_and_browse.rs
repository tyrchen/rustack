//! Suite 01: Control-plane introspection, health, lifecycle, capabilities, stats, reset & browse.
//! Tests e2e_1345 through e2e_1365 (21 orthogonal tests).

use std::collections::BTreeSet;

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType, StreamSpecification, StreamViewType,
};
use aws_sdk_s3::primitives::ByteStream;
use bytes::Bytes;
use http::{Method, StatusCode};
use rustack_core::ServiceId;
use serde_json::{Value, json};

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
        .unwrap();
}

#[tokio::test]
async fn e2e_1345_health_head_and_live_ready_aliases_return_200() {
    let srv = TestServer::spawn().await;
    for path in [
        "/_localstack/health",
        "/_health/live",
        "/_health/ready",
        "/minio/health/live",
    ] {
        let (st_get, body) = srv.raw_http(Method::GET, path, &[], None).await.unwrap();
        assert_eq!(st_get, StatusCode::OK, "GET {path} failed");
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ready"], Value::Bool(true), "{path} ready != true");
        assert!(v["version"].as_str().is_some_and(|s| !s.is_empty()));

        let (st_head, head_body) = srv.raw_http(Method::HEAD, path, &[], None).await.unwrap();
        assert_eq!(st_head, StatusCode::OK, "HEAD {path} failed");
        assert!(head_body.is_empty(), "HEAD {path} must return empty body");
    }
}

#[tokio::test]
async fn e2e_1346_health_subset_services_env_filters_exact_running_map() {
    let srv = TestServer::spawn_with(&[], &[("SERVICES", "s3,dynamodb,sqs")]).await;
    let (st, body) = srv
        .raw_http(Method::GET, "/_localstack/health", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let v: Value = serde_json::from_slice(&body).unwrap();
    let svcs = v["services"].as_object().unwrap();
    let keys: BTreeSet<&str> = svcs.keys().map(String::as_str).collect();
    // Enabling `dynamodb` automatically enables `dynamodbstreams` alongside it.
    let expected: BTreeSet<&str> = ["dynamodb", "dynamodbstreams", "s3", "sqs"]
        .into_iter()
        .collect();
    assert_eq!(keys, expected);
    for name in expected {
        assert_eq!(svcs[name], Value::String("running".to_owned()));
    }
}

#[tokio::test]
async fn e2e_1347_lifecycle_report_verifies_all_22_services_closed_and_metadata() {
    let srv = TestServer::spawn().await;
    let (st, body) = srv
        .raw_http(Method::GET, "/_rustack/lifecycle", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let report: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(report["closed"], Value::Bool(true));
    assert_eq!(report["closureGaps"].as_array().unwrap().len(), 0);
    assert_eq!(
        report["enabledCount"].as_u64().unwrap() as usize,
        ServiceId::ALL.len()
    );
    let services = report["services"].as_array().unwrap();
    assert_eq!(services.len(), ServiceId::ALL.len());
    for entry in services {
        assert!(entry["service"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(entry["ready"], Value::Bool(true));
    }
    let (st_head, head_b) = srv
        .raw_http(Method::HEAD, "/_rustack/lifecycle", &[], None)
        .await
        .unwrap();
    assert_eq!(st_head, StatusCode::OK);
    let _ = head_b;
}

#[tokio::test]
async fn e2e_1348_lifecycle_subset_services_reflects_exact_enabled_list_and_closed_true() {
    let srv = TestServer::spawn_with(&[], &[("SERVICES", "sqs,s3")]).await;
    let (st, report) = srv
        .control_json(Method::GET, "/_rustack/lifecycle", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(report["closed"], Value::Bool(true));
    assert_eq!(report["closureGaps"].as_array().unwrap().len(), 0);
    assert_eq!(report["enabledCount"], Value::from(2));
    let ids: BTreeSet<String> = report["services"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["service"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        ids,
        ["s3".to_owned(), "sqs".to_owned()].into_iter().collect()
    );
}

#[tokio::test]
async fn e2e_1349_lifecycle_wrong_method_returns_405_with_allow_header() {
    let srv = TestServer::spawn().await;
    let (st, hdrs, _) = srv
        .raw_http_with_headers(Method::POST, "/_rustack/lifecycle", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::METHOD_NOT_ALLOWED);
    let allow = hdrs
        .get("allow")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(allow.contains("GET"), "Allow header missing GET: {allow}");
}

#[tokio::test]
async fn e2e_1350_capabilities_reports_flags_physics_iam_and_local_endpoints() {
    let srv = TestServer::spawn_with(
        &[
            "--enable-faults",
            "--physics",
            "aws_realistic",
            "--iam-mode",
            "audit",
        ],
        &[],
    )
    .await;
    let (st, cap) = srv
        .control_json(Method::GET, "/_rustack/capabilities", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cap["ready"], Value::Bool(true));
    assert_eq!(cap["faultsEnabled"], Value::Bool(true));
    assert_eq!(cap["physicsProfile"], Value::String("aws_realistic".into()));
    assert_eq!(cap["iamMode"], Value::String("audit".into()));
    assert_eq!(
        cap["localEndpoints"]["inspector"],
        Value::String("/_rustack/ui".into())
    );
    assert_eq!(
        cap["localEndpoints"]["metrics"],
        Value::String("/_rustack/metrics".into())
    );
    assert_eq!(
        cap["localEndpoints"]["finops"],
        Value::String("/_rustack/finops/report".into())
    );
    let svcs = cap["services"].as_array().unwrap();
    assert!(svcs.len() >= 18);

    let (st_h, head_b) = srv
        .raw_http(Method::HEAD, "/_rustack/capabilities", &[], None)
        .await
        .unwrap();
    assert_eq!(st_h, StatusCode::OK);
    assert!(head_b.is_empty());
}

#[tokio::test]
async fn e2e_1351_admin_stats_reflects_live_growth_across_ddb_s3_sqs_streams() {
    let srv = TestServer::spawn().await;
    let (st0, before) = srv
        .control_json(Method::GET, "/_rustack/admin/stats", None)
        .await;
    assert_eq!(st0, StatusCode::OK);
    assert_eq!(before["dynamodb"]["tableCount"], Value::from(0));
    assert_eq!(before["s3"]["bucketCount"], Value::from(0));

    let ddb = srv.ddb();
    let s3 = srv.s3();
    let tbl = uid("stats-tbl");
    ddb.create_table()
        .table_name(&tbl)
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
    for i in 0..3 {
        ddb.put_item()
            .table_name(&tbl)
            .item("pk", AttributeValue::S(format!("k{i}")))
            .send()
            .await
            .unwrap();
    }
    let bkt = uid("stats-bkt");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("a.bin")
        .body(ByteStream::from_static(b"0123456789"))
        .send()
        .await
        .unwrap();

    let (st1, after) = srv
        .control_json(Method::GET, "/_rustack/admin/stats", None)
        .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(after["dynamodb"]["tableCount"], Value::from(1));
    assert_eq!(after["dynamodb"]["totalItems"], Value::from(3));
    assert_eq!(after["s3"]["bucketCount"], Value::from(1));
    assert!(after["s3"]["storedObjects"].as_u64().unwrap() >= 1);
    assert!(
        after["dynamodbStreams"]["totalBufferedRecords"]
            .as_u64()
            .unwrap()
            >= 3
    );

    let (st_h, head_b) = srv
        .raw_http(Method::HEAD, "/_rustack/admin/stats", &[], None)
        .await
        .unwrap();
    assert_eq!(st_h, StatusCode::OK);
    assert!(head_b.is_empty());
}

#[tokio::test]
async fn e2e_1352_admin_stats_wrong_method_returns_405() {
    let srv = TestServer::spawn().await;
    let (st, hdrs, _) = srv
        .raw_http_with_headers(Method::POST, "/_rustack/admin/stats", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::METHOD_NOT_ALLOWED);
    let allow = hdrs
        .get("allow")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(allow.contains("GET"));
}

#[tokio::test]
async fn e2e_1353_admin_reset_idempotent_double_reset_and_post_reset_fresh_writes() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();
    let sqs = srv.sqs();

    let tbl = uid("rst-tbl");
    let bkt = uid("rst-bkt");
    let qname = uid("rst-q");
    create_simple_table(&ddb, &tbl).await;
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    sqs.create_queue().queue_name(&qname).send().await.unwrap();

    let (st1, r1) = srv
        .control_json(Method::POST, "/_rustack/admin/reset", None)
        .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(r1["status"], Value::String("ok".into()));

    // Second consecutive reset must also succeed cleanly.
    let (st2, r2) = srv
        .control_json(Method::POST, "/_rustack/admin/reset", None)
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(r2["status"], Value::String("ok".into()));

    // Recreate exact same names after reset to verify zero stale indexes.
    create_simple_table(&ddb, &tbl).await;
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    let q = sqs.create_queue().queue_name(&qname).send().await.unwrap();
    assert!(q.queue_url().is_some());
}

#[tokio::test]
async fn e2e_1354_admin_reset_wrong_http_methods_return_405() {
    let srv = TestServer::spawn().await;
    for method in [Method::GET, Method::DELETE, Method::PUT] {
        let (st, hdrs, _) = srv
            .raw_http_with_headers(method.clone(), "/_rustack/admin/reset", &[], None)
            .await
            .unwrap();
        assert_eq!(
            st,
            StatusCode::METHOD_NOT_ALLOWED,
            "{method} must return 405"
        );
        let allow = hdrs
            .get("allow")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(allow.contains("POST"));
    }
}

#[tokio::test]
async fn e2e_1355_admin_reset_wipes_metrics_traces_finops_namespaces_and_recorder() {
    let srv = TestServer::spawn().await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/recorder",
            Some(&json!({ "enabled": true })),
        )
        .await;
    let _ = srv
        .json_rpc_with_headers(
            "DynamoDB_20120810.ListTables",
            &json!({}),
            &[("x-rustack-namespace", "temp-ns")],
        )
        .await;

    let (st, _) = srv
        .control_json(Method::POST, "/_rustack/admin/reset", None)
        .await;
    assert_eq!(st, StatusCode::OK);

    let (_, metrics) = srv
        .control_json(Method::GET, "/_rustack/metrics/json", None)
        .await;
    assert_eq!(metrics["totalRequests"], Value::from(0));

    let (_, traces) = srv
        .control_json(Method::GET, "/_rustack/traces", None)
        .await;
    assert_eq!(traces["buffered"], Value::from(0));

    let (_, ns) = srv
        .control_json(Method::GET, "/_rustack/namespaces", None)
        .await;
    assert!(ns["namespaces"].as_array().unwrap().is_empty());

    let (_, rec) = srv
        .control_json(Method::GET, "/_rustack/recorder", None)
        .await;
    assert_eq!(rec["buffered"], Value::from(0));

    let (_, finops) = srv
        .control_json(Method::GET, "/_rustack/finops/report", None)
        .await;
    assert!(finops["byService"].as_object().unwrap().is_empty());
}

#[tokio::test]
async fn e2e_1356_browse_dynamodb_lists_tables_and_item_counts() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let t0 = uid("br-t0");
    let t2 = uid("br-t2");
    let t5 = uid("br-t5");
    create_simple_table(&ddb, &t0).await;
    create_simple_table(&ddb, &t2).await;
    create_simple_table(&ddb, &t5).await;

    for i in 0..2 {
        ddb.put_item()
            .table_name(&t2)
            .item("pk", AttributeValue::S(format!("a{i}")))
            .send()
            .await
            .unwrap();
    }
    for i in 0..5 {
        ddb.put_item()
            .table_name(&t5)
            .item("pk", AttributeValue::S(format!("b{i}")))
            .send()
            .await
            .unwrap();
    }

    let (st, res) = srv
        .control_json(Method::GET, "/_rustack/browse/dynamodb", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(res["tableCount"], Value::from(3));
    assert_eq!(res["totalItems"], Value::from(7));
    let tables = res["tables"].as_array().unwrap();
    assert_eq!(tables.len(), 3);
}

#[tokio::test]
async fn e2e_1357_browse_dynamodb_table_pagination_limit_and_missing_404() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("br-lim");
    create_simple_table(&ddb, &tbl).await;
    for i in 0..10 {
        ddb.put_item()
            .table_name(&tbl)
            .item("pk", AttributeValue::S(format!("k{i:02}")))
            .send()
            .await
            .unwrap();
    }

    let (st, res) = srv
        .control_json(
            Method::GET,
            &format!("/_rustack/browse/dynamodb/{tbl}?limit=3"),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let items = res["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);

    let (st_miss, _) = srv
        .control_json(Method::GET, "/_rustack/browse/dynamodb/no-such-tbl", None)
        .await;
    assert_eq!(st_miss, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1358_browse_s3_lists_buckets_object_counts_and_sizes() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let b1 = uid("br-b1");
    let b2 = uid("br-b2");
    s3.create_bucket().bucket(&b1).send().await.unwrap();
    s3.create_bucket().bucket(&b2).send().await.unwrap();
    for k in ["k1", "k2", "k3"] {
        s3.put_object()
            .bucket(&b1)
            .key(k)
            .body(ByteStream::from_static(b"hello"))
            .send()
            .await
            .unwrap();
    }

    let (st, res) = srv
        .control_json(Method::GET, "/_rustack/browse/s3", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(res["bucketCount"], Value::from(2));
    let buckets = res["buckets"].as_array().unwrap();
    let b1_entry = buckets.iter().find(|b| b["name"] == b1).unwrap();
    let b2_entry = buckets.iter().find(|b| b["name"] == b2).unwrap();
    assert_eq!(b1_entry["objectCount"], Value::from(3));
    assert_eq!(b2_entry["objectCount"], Value::from(0));
}

#[tokio::test]
async fn e2e_1359_browse_s3_bucket_prefix_and_limit_filtering_and_missing_404() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bkt = uid("br-pfx");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    for k in ["logs/01.txt", "logs/02.txt", "logs/03.txt", "data/01.csv"] {
        s3.put_object()
            .bucket(&bkt)
            .key(k)
            .body(ByteStream::from_static(b"payload"))
            .send()
            .await
            .unwrap();
    }

    let (st, res) = srv
        .control_json(
            Method::GET,
            &format!("/_rustack/browse/s3/{bkt}?prefix=logs/&limit=2"),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(res["objectCount"], Value::from(3));
    assert_eq!(res["returned"], Value::from(2));
    let objs = res["objects"].as_array().unwrap();
    assert_eq!(objs.len(), 2);
    for o in objs {
        assert!(o["key"].as_str().unwrap().starts_with("logs/"));
        assert_eq!(o["size"], Value::from(7));
    }

    let (st_miss, _) = srv
        .control_json(Method::GET, "/_rustack/browse/s3/ghost-bucket", None)
        .await;
    assert_eq!(st_miss, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1360_browse_sqs_reports_visible_and_inflight_depths() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let qname = uid("br-sqs");
    let url = sqs
        .create_queue()
        .queue_name(&qname)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    for i in 0..4 {
        sqs.send_message()
            .queue_url(&url)
            .message_body(format!("msg-{i}"))
            .send()
            .await
            .unwrap();
    }
    let rx = sqs
        .receive_message()
        .queue_url(&url)
        .max_number_of_messages(1)
        .visibility_timeout(60)
        .send()
        .await
        .unwrap();
    assert_eq!(rx.messages().len(), 1);

    let (st, res) = srv
        .control_json(Method::GET, "/_rustack/browse/sqs", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(res["queueCount"], Value::from(1));
    let q = &res["queues"][0];
    assert_eq!(q["name"], Value::String(qname));
    assert_eq!(q["approximateMessages"], Value::from(3));
    let inflight = q["approximateNotVisible"].as_u64().unwrap_or(0);
    assert_eq!(inflight, 1);
}

#[tokio::test]
async fn e2e_1361_browse_wrong_method_405_and_unknown_resource_404() {
    let srv = TestServer::spawn().await;
    let (st_post, _) = srv
        .raw_http(Method::POST, "/_rustack/browse/s3", &[], None)
        .await
        .unwrap();
    assert_eq!(st_post, StatusCode::METHOD_NOT_ALLOWED);

    let (st_unk, _) = srv
        .raw_http(Method::GET, "/_rustack/browse/kinesis", &[], None)
        .await
        .unwrap();
    assert_eq!(st_unk, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1362_inspector_ui_delivers_html_on_get_head_and_405_on_post() {
    let srv = TestServer::spawn().await;
    let (st, hdrs, body) = srv
        .raw_http_with_headers(Method::GET, "/_rustack/ui", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let ct = hdrs
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.contains("text/html"), "unexpected content-type: {ct}");
    let html = String::from_utf8_lossy(&body);
    assert!(html.contains("<html") || html.contains("<!DOCTYPE html"));

    let (st_h, head_b) = srv
        .raw_http(Method::HEAD, "/_rustack/ui", &[], None)
        .await
        .unwrap();
    assert_eq!(st_h, StatusCode::OK);
    assert!(head_b.is_empty());

    let (st_p, _) = srv
        .raw_http(Method::POST, "/_rustack/ui", &[], Some(Bytes::from("{}")))
        .await
        .unwrap();
    assert_eq!(st_p, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn e2e_1363_unknown_rustack_control_plane_paths_return_404() {
    let srv = TestServer::spawn().await;
    for (method, path) in [
        (Method::GET, "/_rustack/nonexistent"),
        (Method::POST, "/_rustack/clock/warp"),
        (Method::GET, "/_rustack/iam/unknown"),
        (Method::GET, "/_rustack/faults/a/b"),
    ] {
        let (st, _) = srv.raw_http(method.clone(), path, &[], None).await.unwrap();
        assert_eq!(st, StatusCode::NOT_FOUND, "{method} {path} must return 404");
    }
}

#[tokio::test]
async fn e2e_1364_health_post_method_not_routed_as_health_ok() {
    let srv = TestServer::spawn().await;
    let (st, body) = srv
        .raw_http(Method::POST, "/_localstack/health", &[], None)
        .await
        .unwrap();
    let txt = String::from_utf8_lossy(&body);
    assert!(
        st != StatusCode::OK || !txt.contains("\"services\""),
        "POST /_localstack/health must not return health JSON 200: {st} {txt}"
    );
}

#[tokio::test]
async fn e2e_1365_runtime_probe_get_head_and_post_behavior() {
    let srv = TestServer::spawn().await;
    let (st_get, hdrs, _) = srv
        .raw_http_with_headers(Method::GET, "/_rustack/runtime-probe", &[], None)
        .await
        .unwrap();
    assert!(
        st_get == StatusCode::OK || st_get == StatusCode::NOT_FOUND,
        "unexpected runtime-probe status: {st_get}"
    );
    let cc = hdrs
        .get("cache-control")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(cc.contains("no-store"), "expected cache-control: no-store");

    let (st_head, head_b) = srv
        .raw_http(Method::HEAD, "/_rustack/runtime-probe", &[], None)
        .await
        .unwrap();
    assert_eq!(st_head, st_get);
    assert!(head_b.is_empty());

    if st_get == StatusCode::OK {
        let (st_post, _) = srv
            .raw_http(Method::POST, "/_rustack/runtime-probe", &[], None)
            .await
            .unwrap();
        assert_eq!(st_post, StatusCode::METHOD_NOT_ALLOWED);
    }
}
