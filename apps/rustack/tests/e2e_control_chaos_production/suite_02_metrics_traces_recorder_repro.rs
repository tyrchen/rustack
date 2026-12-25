//! Suite 02: Prometheus metrics, metrics JSON, W3C/OTLP traces, recorder, repro & reports.
//! Tests e2e_1366 through e2e_1386 (21 orthogonal tests).

use std::collections::BTreeMap;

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
async fn e2e_1366_prometheus_metrics_contains_help_type_and_service_counters() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();
    let sqs = srv.sqs();

    let _ = ddb.list_tables().send().await.unwrap();
    let _ = s3.list_buckets().send().await.unwrap();
    let _ = sqs.list_queues().send().await.unwrap();

    let (st, hdrs, body) = srv
        .raw_http_with_headers(Method::GET, "/_rustack/metrics", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let ct = hdrs
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.contains("text/plain"));
    assert_eq!(
        hdrs.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let txt = String::from_utf8_lossy(&body);
    assert!(txt.contains("# HELP "));
    assert!(txt.contains("# TYPE "));
    assert!(txt.contains("dynamodb"));
    assert!(txt.contains("s3"));
    assert!(txt.contains("sqs"));
}

#[tokio::test]
async fn e2e_1367_prometheus_histogram_buckets_strictly_monotonic_cumulative() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    for _ in 0..8 {
        let _ = ddb.list_tables().send().await.unwrap();
    }

    let (st, body) = srv
        .raw_http(Method::GET, "/_rustack/metrics", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let text = String::from_utf8_lossy(&body);

    // Group histogram bucket samples by (service, operation).
    let mut series_buckets: BTreeMap<String, Vec<(String, u64)>> = BTreeMap::new();
    let mut series_counts: BTreeMap<String, u64> = BTreeMap::new();
    for line in text.lines() {
        if line.starts_with("rustack_request_duration_seconds_bucket{") {
            let Some((lhs, val_s)) = line.rsplit_once(' ') else {
                continue;
            };
            let val: u64 = val_s.trim().parse().unwrap_or(0);
            let Some(le_pos) = lhs.find("le=\"") else {
                continue;
            };
            let after_le = &lhs[le_pos + 4..];
            let Some(end_q) = after_le.find('"') else {
                continue;
            };
            let le = after_le[..end_q].to_owned();
            let base_key = lhs[..le_pos].to_owned();
            series_buckets.entry(base_key).or_default().push((le, val));
        } else if line.starts_with("rustack_request_duration_seconds_count{") {
            let Some((lhs, val_s)) = line.rsplit_once(' ') else {
                continue;
            };
            let val: u64 = val_s.trim().parse().unwrap_or(0);
            let inner = lhs
                .trim_start_matches("rustack_request_duration_seconds_count{")
                .trim_end_matches('}');
            series_counts.insert(inner.to_owned(), val);
        }
    }

    assert!(!series_buckets.is_empty(), "expected histogram buckets");
    for (series, buckets) in &series_buckets {
        assert!(buckets.len() >= 10, "too few buckets for {series}");
        let mut prev = 0u64;
        for (le, cnt) in buckets {
            assert!(
                *cnt >= prev,
                "non-monotonic bucket in {series} at le={le}: {cnt} < {prev}"
            );
            prev = *cnt;
        }
        let inf = buckets
            .iter()
            .find(|(le, _)| le == "+Inf")
            .map(|(_, c)| *c)
            .expect("+Inf bucket present");
        assert!(inf >= 1, "+Inf bucket must be >= 1 for {series}");
    }
    assert!(!series_counts.is_empty(), "expected histogram _count lines");
}

#[tokio::test]
async fn e2e_1368_prometheus_storage_and_health_guard_gauges_present() {
    let srv = TestServer::spawn().await;
    let tbl = uid("prom-t");
    create_table(&srv.ddb(), &tbl).await;
    let bkt = uid("prom-b");
    srv.s3().create_bucket().bucket(&bkt).send().await.unwrap();

    let (st, body) = srv
        .raw_http(Method::GET, "/_rustack/metrics", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let txt = String::from_utf8_lossy(&body);
    for gauge in [
        "rustack_dynamodb_tables 1",
        "rustack_s3_buckets 1",
        "rustack_scheduler_stall_us",
        "rustack_open_fds",
        "rustack_benchmark_distorted",
        "rustack_memory_used_bytes",
        "rustack_stale_reads_total",
    ] {
        assert!(txt.contains(gauge), "missing gauge '{gauge}' in metrics");
    }

    let (st_post, _) = srv
        .raw_http(Method::POST, "/_rustack/metrics", &[], None)
        .await
        .unwrap();
    assert_eq!(st_post, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn e2e_1369_metrics_json_tracks_ok_client_4xx_and_server_5xx_separately() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();

    // 2xx
    let _ = ddb.list_tables().send().await.unwrap();
    // 4xx (missing table)
    let _ = ddb.describe_table().table_name("missing-tbl").send().await;
    // 5xx via chaos fault
    let (st_f, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "dynamodb",
                "operation": "ListTables",
                "count": 1,
                "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
            })),
        )
        .await;
    assert_eq!(st_f, StatusCode::CREATED);
    assert!(ddb.list_tables().send().await.is_err());

    let (st, snap) = srv
        .control_json(Method::GET, "/_rustack/metrics/json", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(snap["totalRequests"].as_u64().unwrap() >= 3);
    let ops = snap["operations"].as_array().unwrap();
    let list_op = ops
        .iter()
        .find(|o| o["service"] == "dynamodb" && o["operation"] == "ListTables")
        .unwrap();
    assert_eq!(list_op["ok"], Value::from(1));
    assert_eq!(list_op["serverErrors"], Value::from(1));
    assert_eq!(list_op["faultInjected"], Value::from(1));
    assert!(list_op["p50Us"].as_u64().unwrap() <= list_op["p99Us"].as_u64().unwrap());

    let desc_op = ops
        .iter()
        .find(|o| o["service"] == "dynamodb" && o["operation"] == "DescribeTable")
        .unwrap();
    assert_eq!(desc_op["clientErrors"], Value::from(1));
}

#[tokio::test]
async fn e2e_1370_metrics_json_tracks_s3_ingress_and_egress_bytes() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bkt = uid("m-bytes");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    let payload = vec![b'X'; 8192];
    s3.put_object()
        .bucket(&bkt)
        .key("blob.bin")
        .body(ByteStream::from(payload))
        .send()
        .await
        .unwrap();
    for _ in 0..2 {
        let out = s3
            .get_object()
            .bucket(&bkt)
            .key("blob.bin")
            .send()
            .await
            .unwrap();
        let bytes = out.body.collect().await.unwrap().into_bytes();
        assert_eq!(bytes.len(), 8192);
    }

    let (st, snap) = srv
        .control_json(Method::GET, "/_rustack/metrics/json", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(snap["s3BytesInTotal"].as_u64().unwrap() >= 8192);
    assert!(snap["s3BytesOutTotal"].as_u64().unwrap() >= 16384);
}

#[tokio::test]
async fn e2e_1371_traces_preserves_w3c_traceparent_and_sets_xray_header() {
    let srv = TestServer::spawn().await;
    let trace_id = "0123456789abcdef0123456789abcdef";
    let parent_span = "fedcba9876543210";
    let tp_in = format!("00-{trace_id}-{parent_span}-01");

    let (st, hdrs, _) = srv
        .raw_http_with_headers(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.ListTables"),
                ("content-type", "application/x-amz-json-1.0"),
                ("traceparent", &tp_in),
            ],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let tp_out = hdrs
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .expect("response traceparent");
    assert!(tp_out.starts_with(&format!("00-{trace_id}-")));
    assert_ne!(tp_out, tp_in, "server must mint a child span_id");

    let xray = hdrs
        .get("x-amzn-trace-id")
        .and_then(|v| v.to_str().ok())
        .expect("x-amzn-trace-id header");
    assert!(xray.contains("Root=1-01234567-89abcdef0123456789abcdef"));

    let (st_t, traces) = srv
        .control_json(
            Method::GET,
            &format!("/_rustack/traces?traceId={trace_id}"),
            None,
        )
        .await;
    assert_eq!(st_t, StatusCode::OK);
    let spans = traces["spans"].as_array().unwrap();
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0]["traceId"], Value::String(trace_id.into()));
    assert_eq!(spans[0]["parentSpanId"], Value::String(parent_span.into()));
    assert_eq!(spans[0]["service"], Value::String("dynamodb".into()));
}

#[tokio::test]
async fn e2e_1372_traces_mints_fresh_traceparent_when_header_absent_or_malformed() {
    let srv = TestServer::spawn().await;
    // Enable recorder so gateway mints spans even when traceparent header is absent.
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/recorder",
            Some(&json!({ "enabled": true })),
        )
        .await;
    for extra in [vec![], vec![("traceparent", "not-a-valid-header")]] {
        let mut hdrs = vec![
            ("x-amz-target", "DynamoDB_20120810.ListTables"),
            ("content-type", "application/x-amz-json-1.0"),
        ];
        hdrs.extend(extra);
        let (st, resp_hdrs, _) = srv
            .raw_http_with_headers(Method::POST, "/", &hdrs, Some(Bytes::from_static(b"{}")))
            .await
            .unwrap();
        assert_eq!(st, StatusCode::OK);
        let tp = resp_hdrs
            .get("traceparent")
            .and_then(|v| v.to_str().ok())
            .expect("minted traceparent");
        let parts: Vec<&str> = tp.split('-').collect();
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0], "00");
        assert_eq!(parts[1].len(), 32);
        assert_eq!(parts[2].len(), 16);
    }
}

#[tokio::test]
async fn e2e_1373_traces_filter_by_service_and_limit_newest_first() {
    let srv = TestServer::spawn().await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/recorder",
            Some(&json!({ "enabled": true })),
        )
        .await;
    let _ = srv.ddb().list_tables().send().await.unwrap();
    let _ = srv.s3().list_buckets().send().await.unwrap();
    let _ = srv.s3().list_buckets().send().await.unwrap();
    let _ = srv.s3().list_buckets().send().await.unwrap();
    let _ = srv.sqs().list_queues().send().await.unwrap();

    let (st, res) = srv
        .control_json(Method::GET, "/_rustack/traces?service=s3&limit=2", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let spans = res["spans"].as_array().unwrap();
    assert_eq!(spans.len(), 2);
    for s in spans {
        assert_eq!(s["service"], Value::String("s3".into()));
    }
}

#[tokio::test]
async fn e2e_1374_traces_otlp_json_export_schema_validation() {
    let srv = TestServer::spawn().await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/recorder",
            Some(&json!({ "enabled": true })),
        )
        .await;
    let _ = srv.ddb().list_tables().send().await.unwrap();

    let (st, otlp) = srv
        .control_json(
            Method::GET,
            "/_rustack/traces?format=otlp&service=dynamodb&limit=5",
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let rs = otlp["resourceSpans"].as_array().unwrap();
    assert!(!rs.is_empty());
    let spans = rs[0]["scopeSpans"][0]["spans"].as_array().unwrap();
    assert!(!spans.is_empty());
    let s0 = &spans[0];
    assert_eq!(s0["traceId"].as_str().unwrap().len(), 32);
    assert_eq!(s0["spanId"].as_str().unwrap().len(), 16);
    assert!(s0["name"].as_str().unwrap().contains("dynamodb"));
    assert!(s0.get("startTimeUnixNano").is_some());
    assert!(s0.get("endTimeUnixNano").is_some());
}

#[tokio::test]
async fn e2e_1375_traces_delete_clears_buffer_and_wrong_method_405() {
    let srv = TestServer::spawn().await;
    let _ = srv.ddb().list_tables().send().await.unwrap();

    let (st_del, body) = srv
        .control_json(Method::DELETE, "/_rustack/traces", None)
        .await;
    assert_eq!(st_del, StatusCode::OK);
    assert_eq!(body["cleared"], Value::Bool(true));

    let (_, after) = srv
        .control_json(Method::GET, "/_rustack/traces", None)
        .await;
    assert_eq!(after["buffered"], Value::from(0));

    let (st_post, _) = srv
        .raw_http(Method::POST, "/_rustack/traces", &[], None)
        .await
        .unwrap();
    assert_eq!(st_post, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn e2e_1376_recorder_default_disabled_toggle_on_capture_toggle_off() {
    let srv = TestServer::spawn().await;
    let (_, init) = srv
        .control_json(Method::GET, "/_rustack/recorder", None)
        .await;
    assert_eq!(init["enabled"], Value::Bool(false));
    assert_eq!(init["buffered"], Value::from(0));

    let _ = srv.ddb().list_tables().send().await.unwrap();
    let (_, still_empty) = srv
        .control_json(Method::GET, "/_rustack/recorder", None)
        .await;
    assert_eq!(still_empty["buffered"], Value::from(0));

    let (st_on, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/recorder",
            Some(&json!({ "enabled": true })),
        )
        .await;
    assert_eq!(st_on, StatusCode::OK);
    let _ = srv.ddb().list_tables().send().await.unwrap();
    let _ = srv.s3().list_buckets().send().await.unwrap();

    let (st_off, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/recorder",
            Some(&json!({ "enabled": false })),
        )
        .await;
    assert_eq!(st_off, StatusCode::OK);
    let _ = srv.sqs().list_queues().send().await.unwrap();

    let (_, rec) = srv
        .control_json(Method::GET, "/_rustack/recorder", None)
        .await;
    assert_eq!(rec["enabled"], Value::Bool(false));
    assert_eq!(rec["buffered"], Value::from(2));
}

#[tokio::test]
async fn e2e_1377_recorder_filter_by_service_operation_and_min_status() {
    let srv = TestServer::spawn().await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/recorder",
            Some(&json!({ "enabled": true })),
        )
        .await;

    let _ = srv.ddb().list_tables().send().await.unwrap();
    let _ = srv
        .ddb()
        .describe_table()
        .table_name("missing")
        .send()
        .await;
    let _ = srv.s3().list_buckets().send().await.unwrap();

    let (_, errs) = srv
        .control_json(Method::GET, "/_rustack/recorder?min_status=400", None)
        .await;
    let err_entries = errs["entries"].as_array().unwrap();
    assert_eq!(err_entries.len(), 1);
    assert_eq!(
        err_entries[0]["operation"],
        Value::String("DescribeTable".into())
    );

    let (_, op_f) = srv
        .control_json(
            Method::GET,
            "/_rustack/recorder?service=dynamodb&operation=ListTables",
            None,
        )
        .await;
    assert_eq!(op_f["entries"].as_array().unwrap().len(), 1);

    let (_, lim) = srv
        .control_json(Method::GET, "/_rustack/recorder?limit=1", None)
        .await;
    assert_eq!(lim["entries"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn e2e_1378_recorder_delete_returns_cleared_count_and_wrong_method_405() {
    let srv = TestServer::spawn().await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/recorder",
            Some(&json!({ "enabled": true })),
        )
        .await;
    let _ = srv.ddb().list_tables().send().await.unwrap();
    let _ = srv.s3().list_buckets().send().await.unwrap();

    let (st, res) = srv
        .control_json(Method::DELETE, "/_rustack/recorder", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(res["cleared"], Value::from(2));

    let (st_put, _) = srv
        .raw_http(Method::PUT, "/_rustack/recorder", &[], None)
        .await
        .unwrap();
    assert_eq!(st_put, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn e2e_1379_repro_export_captures_seed_clock_physics_iam_faults_and_trace() {
    let srv = TestServer::spawn_with(
        &[
            "--enable-faults",
            "--chaos-seed",
            "7777",
            "--physics",
            "aws_realistic",
            "--iam-mode",
            "audit",
        ],
        &[],
    )
    .await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/recorder",
            Some(&json!({ "enabled": true })),
        )
        .await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "s3",
                "operation": "GetObject",
                "action": { "type": "delay", "delayMs": 25 }
            })),
        )
        .await;
    let _ = srv.ddb().list_tables().send().await.unwrap();

    let (st, bundle) = srv
        .control_json(Method::GET, "/_rustack/repro/export", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(bundle["format"], Value::String("rustack-repro-v1".into()));
    assert_eq!(bundle["seed"], Value::from(7777));
    assert_eq!(
        bundle["physics"]["profile"],
        Value::String("aws_realistic".into())
    );
    assert_eq!(bundle["iamMode"], Value::String("audit".into()));
    assert_eq!(bundle["faultRules"].as_array().unwrap().len(), 1);
    assert!(!bundle["recordedTrace"].as_array().unwrap().is_empty());
    assert!(bundle["clock"]["nowMs"].as_i64().is_some());
}

#[tokio::test]
async fn e2e_1380_repro_load_restores_faults_physics_iam_and_seed_on_fresh_server() {
    let srv_a = TestServer::spawn_with(
        &[
            "--enable-faults",
            "--chaos-seed",
            "2026",
            "--physics",
            "aws_stressed",
            "--iam-mode",
            "audit",
        ],
        &[],
    )
    .await;
    let _ = srv_a
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "dynamodb",
                "operation": "ListTables",
                "action": { "type": "error", "code": "ServiceUnavailable", "statusCode": 503 }
            })),
        )
        .await;
    let (st_exp, bundle) = srv_a
        .control_json(Method::GET, "/_rustack/repro/export", None)
        .await;
    assert_eq!(st_exp, StatusCode::OK);

    let srv_b = TestServer::spawn().await;
    assert!(srv_b.ddb().list_tables().send().await.is_ok());

    let (st_load, loaded) = srv_b
        .control_json(Method::POST, "/_rustack/repro/load", Some(&bundle))
        .await;
    assert_eq!(st_load, StatusCode::OK);
    assert_eq!(loaded["loaded"], Value::Bool(true));
    assert_eq!(loaded["seed"], Value::from(2026));
    assert_eq!(loaded["installedFaults"], Value::from(1));

    // Verify server B now exhibits the exact physics, IAM mode, and fault behavior.
    let (_, phys) = srv_b
        .control_json(Method::GET, "/_rustack/physics", None)
        .await;
    assert_eq!(
        phys["config"]["profile"],
        Value::String("aws_stressed".into())
    );
    let (_, iam) = srv_b
        .control_json(Method::GET, "/_rustack/iam/audit", None)
        .await;
    assert_eq!(iam["mode"], Value::String("audit".into()));
    assert!(srv_b.ddb().list_tables().send().await.is_err());
}

#[tokio::test]
async fn e2e_1381_repro_wrong_methods_return_405_and_bad_json_400() {
    let srv = TestServer::spawn().await;
    let (st1, _) = srv
        .raw_http(Method::POST, "/_rustack/repro/export", &[], None)
        .await
        .unwrap();
    assert_eq!(st1, StatusCode::METHOD_NOT_ALLOWED);

    let (st2, _) = srv
        .raw_http(Method::GET, "/_rustack/repro/load", &[], None)
        .await
        .unwrap();
    assert_eq!(st2, StatusCode::METHOD_NOT_ALLOWED);

    let (st3, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/repro/load",
            &[("content-type", "application/json")],
            Some(Bytes::from_static(b"{not-json")),
        )
        .await
        .unwrap();
    assert_eq!(st3, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1382_well_architected_clean_baseline_report_structure() {
    let srv = TestServer::spawn().await;
    let _ = srv.ddb().list_tables().send().await.unwrap();

    let (st, wa) = srv
        .control_json(Method::GET, "/_rustack/report/well-architected", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(wa["generatedAtMs"].as_i64().is_some());
    assert!(wa["benchmarkValidity"].is_object());
    assert!(wa["memoryGovernor"].is_object());
    assert!(wa["findings"].is_array());
    assert!(wa["finops"].is_object());
    assert!(wa["iamSummary"].is_object());
    assert!(wa["trafficSummary"]["totalRequests"].as_u64().unwrap() >= 1);

    let (st_post, _) = srv
        .raw_http(Method::POST, "/_rustack/report/well-architected", &[], None)
        .await
        .unwrap();
    assert_eq!(st_post, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn e2e_1383_well_architected_surfaces_iam_denial_and_hot_partition_findings() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    let ddb = srv.ddb();

    // Install narrow policy allowing PutItem & CreateTable but NOT DeleteTable.
    let (st_pol, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/iam/policies",
            Some(&json!({
                "name": "narrow",
                "document": {
                    "Version": "2012-10-17",
                    "Statement": [{
                        "Effect": "Allow",
                        "Action": ["dynamodb:CreateTable", "dynamodb:PutItem"],
                        "Resource": "*"
                    }]
                }
            })),
        )
        .await;
    assert_eq!(st_pol, StatusCode::CREATED);

    // Trigger IAM denial.
    assert!(ddb.list_tables().send().await.is_err());

    // Trigger hot partition throttling via strict physics.
    let tbl = uid("wa-hot");
    create_table(&ddb, &tbl).await;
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

    let mut saw_throttle = false;
    for _ in 0..5 {
        let res = ddb
            .put_item()
            .table_name(&tbl)
            .item("pk", AttributeValue::S("same-pk".into()))
            .send()
            .await;
        if res.is_err() {
            saw_throttle = true;
        }
    }
    assert!(saw_throttle, "expected hot partition throttle");

    let (st, wa) = srv
        .control_json(Method::GET, "/_rustack/report/well-architected", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let findings_txt = wa["findings"].to_string();
    assert!(
        findings_txt.contains("IAM policy violations"),
        "missing IAM finding: {findings_txt}"
    );
    assert!(
        findings_txt.contains("Hot partition"),
        "missing hot partition finding: {findings_txt}"
    );
    assert!(wa["iamSummary"]["denied"].as_u64().unwrap() >= 1);
}

#[tokio::test]
async fn e2e_1384_well_architected_surfaces_finops_scan_hotspot_hint() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("wa-scan");
    create_table(&ddb, &tbl).await;
    for i in 0..10 {
        ddb.put_item()
            .table_name(&tbl)
            .item("pk", AttributeValue::S(format!("k{i}")))
            .item("pad", AttributeValue::S("x".repeat(512)))
            .send()
            .await
            .unwrap();
    }
    for _ in 0..5 {
        let _ = ddb.scan().table_name(&tbl).send().await.unwrap();
    }

    let (st, wa) = srv
        .control_json(Method::GET, "/_rustack/report/well-architected", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let hotspots = wa["finops"]["topHotspots"].as_array().unwrap();
    assert!(
        hotspots.iter().any(|h| h["operation"] == "Scan"),
        "expected Scan in topHotspots: {hotspots:?}"
    );
}

#[tokio::test]
async fn e2e_1385_health_guard_reports_valid_fields_and_memory_governor() {
    let srv = TestServer::spawn().await;
    let (st, g) = srv
        .control_json(Method::GET, "/_rustack/health/guard", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(g["schedulerStallUs"].as_u64().is_some());
    assert!(g["maxSchedulerStallUs"].as_u64().is_some());
    assert!(g["openFds"].as_u64().is_some());
    assert!(g["spillActive"].as_bool().is_some());
    assert_eq!(g["internalOverloadTotal"], Value::from(0));
    assert!(g["benchmarkDistorted"].as_bool().is_some());
    assert!(g["reasons"].is_array());
    assert!(g["memoryGovernor"].is_object());

    let (st_post, _) = srv
        .raw_http(Method::POST, "/_rustack/health/guard", &[], None)
        .await
        .unwrap();
    assert_eq!(st_post, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn e2e_1386_traces_capture_fault_error_annotation_on_injected_500() {
    let srv = TestServer::spawn().await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/recorder",
            Some(&json!({ "enabled": true })),
        )
        .await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "dynamodb",
                "operation": "ListTables",
                "count": 1,
                "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
            })),
        )
        .await;
    assert!(srv.ddb().list_tables().send().await.is_err());

    let (st, tr) = srv
        .control_json(
            Method::GET,
            "/_rustack/traces?service=dynamodb&limit=5",
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let spans = tr["spans"].as_array().unwrap();
    let fault_span = spans
        .iter()
        .find(|s| s["status"] == 500)
        .expect("500 span must be recorded");
    assert!(
        fault_span["error"].as_str().is_some_and(|e| !e.is_empty()),
        "fault span missing error annotation: {fault_span}"
    );
}
