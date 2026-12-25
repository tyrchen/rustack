//! Suite 07: CloudWatch Logs Groups, Retention, KMS Association, Streams,
//! PutLogEvents, GetLogEvents Pagination & FilterLogEvents
//! (21 tests: e2e_1051..e2e_1071).

use std::time::{SystemTime, UNIX_EPOCH};

use http::StatusCode;
use serde_json::{Value, json};

use crate::harness::{TestServer, uid};

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

async fn setup_group_stream(srv: &TestServer, prefix: &str) -> (String, String) {
    let group = format!("/test/{}", uid(prefix));
    let stream = uid("s");
    let (st1, _) = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    let (st2, _) = srv
        .json_rpc(
            "Logs_20140328.CreateLogStream",
            &json!({ "logGroupName": group, "logStreamName": stream }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    (group, stream)
}

#[tokio::test]
async fn e2e_1051_logs_create_describe_delete_log_group_and_duplicate_conflict() {
    let srv = TestServer::spawn().await;
    let group = format!("/app/{}", uid("grp"));
    let kms = "arn:aws:kms:us-east-1:000000000000:key/1234";

    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({
                "logGroupName": group,
                "kmsKeyId": kms,
                "tags": { "env": "prod" }
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st_dup, body_dup) = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st_dup, StatusCode::BAD_REQUEST);
    assert!(
        body_dup["__type"]
            .as_str()
            .unwrap_or("")
            .contains("ResourceAlreadyExistsException")
    );

    let (st_bad, _) = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": "bad name with spaces!" }),
        )
        .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);

    let (_, desc) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogGroups",
            &json!({ "logGroupNamePrefix": group }),
        )
        .await;
    let g = &desc["logGroups"][0];
    assert_eq!(g["logGroupName"], group);
    assert_eq!(g["kmsKeyId"], kms);
    assert!(g["arn"].as_str().unwrap().ends_with(":*"));
    assert_eq!(g["storedBytes"], 0);

    let (st_del, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st_del, StatusCode::OK);

    let (st_del2, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st_del2, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1052_logs_describe_log_groups_prefix_pattern_and_pagination() {
    let srv = TestServer::spawn().await;
    let pfx = format!("/pg-{}", uid("g"));
    for suffix in ["alpha-web", "beta-api", "gamma-web", "delta-db", "eps-web"] {
        let (st, _) = srv
            .json_rpc(
                "Logs_20140328.CreateLogGroup",
                &json!({ "logGroupName": format!("{pfx}/{suffix}") }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    // Substring pattern match.
    let (_, pat) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogGroups",
            &json!({ "logGroupNamePrefix": pfx, "logGroupNamePattern": "-web" }),
        )
        .await;
    assert_eq!(pat["logGroups"].as_array().unwrap().len(), 3);

    // Cursor pagination with limit=2 across all 5 groups.
    let mut names = Vec::new();
    let mut token: Option<String> = None;
    let mut pages = 0;
    loop {
        let mut req = json!({ "logGroupNamePrefix": pfx, "limit": 2 });
        if let Some(ref t) = token {
            req["nextToken"] = json!(t);
        }
        let (st, resp) = srv.json_rpc("Logs_20140328.DescribeLogGroups", &req).await;
        assert_eq!(st, StatusCode::OK);
        pages += 1;
        for g in resp["logGroups"].as_array().unwrap() {
            names.push(g["logGroupName"].as_str().unwrap().to_owned());
        }
        token = resp["nextToken"].as_str().map(str::to_owned);
        if token.is_none() {
            break;
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(names.len(), 5);
}

#[tokio::test]
async fn e2e_1053_logs_retention_policy_put_update_delete_and_missing_group() {
    let srv = TestServer::spawn().await;
    let group = format!("/ret/{}", uid("g"));
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;

    for days in [7, 30] {
        let (st, _) = srv
            .json_rpc(
                "Logs_20140328.PutRetentionPolicy",
                &json!({ "logGroupName": group, "retentionInDays": days }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);

        let (_, desc) = srv
            .json_rpc(
                "Logs_20140328.DescribeLogGroups",
                &json!({ "logGroupNamePrefix": group }),
            )
            .await;
        assert_eq!(desc["logGroups"][0]["retentionInDays"], days);
    }

    let (st_del, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteRetentionPolicy",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st_del, StatusCode::OK);

    let (_, desc) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogGroups",
            &json!({ "logGroupNamePrefix": group }),
        )
        .await;
    assert!(desc["logGroups"][0]["retentionInDays"].is_null());

    let (st_miss, _) = srv
        .json_rpc(
            "Logs_20140328.PutRetentionPolicy",
            &json!({ "logGroupName": "/no/such", "retentionInDays": 7 }),
        )
        .await;
    assert_eq!(st_miss, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1054_logs_associate_and_disassociate_kms_key() {
    let srv = TestServer::spawn().await;
    let group = format!("/kms/{}", uid("g"));
    let kms = "arn:aws:kms:us-east-1:000000000000:key/abcd-9999";
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;

    let (st1, _) = srv
        .json_rpc(
            "Logs_20140328.AssociateKmsKey",
            &json!({ "logGroupName": group, "kmsKeyId": kms }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    let (_, d1) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogGroups",
            &json!({ "logGroupNamePrefix": group }),
        )
        .await;
    assert_eq!(d1["logGroups"][0]["kmsKeyId"], kms);

    let (st2, _) = srv
        .json_rpc(
            "Logs_20140328.DisassociateKmsKey",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);

    let (_, d2) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogGroups",
            &json!({ "logGroupNamePrefix": group }),
        )
        .await;
    assert!(d2["logGroups"][0]["kmsKeyId"].is_null());

    let (st_miss, _) = srv
        .json_rpc(
            "Logs_20140328.AssociateKmsKey",
            &json!({ "logGroupName": "/missing", "kmsKeyId": kms }),
        )
        .await;
    assert_eq!(st_miss, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1055_logs_stream_crud_duplicate_and_invalid_name_rejection() {
    let srv = TestServer::spawn().await;
    let (group, stream) = setup_group_stream(&srv, "sc").await;

    // Duplicate stream fails.
    let (st_dup, body_dup) = srv
        .json_rpc(
            "Logs_20140328.CreateLogStream",
            &json!({ "logGroupName": group, "logStreamName": stream }),
        )
        .await;
    assert_eq!(st_dup, StatusCode::BAD_REQUEST);
    assert!(
        body_dup["__type"]
            .as_str()
            .unwrap_or("")
            .contains("ResourceAlreadyExistsException")
    );

    // Colon and asterisk are illegal in stream names.
    for bad in ["bad:name", "bad*name"] {
        let (st, _) = srv
            .json_rpc(
                "Logs_20140328.CreateLogStream",
                &json!({ "logGroupName": group, "logStreamName": bad }),
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }

    let (st_del, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteLogStream",
            &json!({ "logGroupName": group, "logStreamName": stream }),
        )
        .await;
    assert_eq!(st_del, StatusCode::OK);

    let (st_del2, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteLogStream",
            &json!({ "logGroupName": group, "logStreamName": stream }),
        )
        .await;
    assert_eq!(st_del2, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1056_logs_describe_log_streams_order_by_name_and_last_event_time() {
    let srv = TestServer::spawn().await;
    let group = format!("/ord/{}", uid("g"));
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;

    let base = now_ms();
    for (s, offset) in [("app-a", 3000), ("app-b", 1000), ("app-c", 2000)] {
        let _ = srv
            .json_rpc(
                "Logs_20140328.CreateLogStream",
                &json!({ "logGroupName": group, "logStreamName": s }),
            )
            .await;
        let _ = srv
            .json_rpc(
                "Logs_20140328.PutLogEvents",
                &json!({
                    "logGroupName": group,
                    "logStreamName": s,
                    "logEvents": [{ "timestamp": base - offset, "message": s }]
                }),
            )
            .await;
    }

    // OrderBy LogStreamName descending -> c, b, a.
    let (_, by_name_desc) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogStreams",
            &json!({
                "logGroupName": group,
                "orderBy": "LogStreamName",
                "descending": true
            }),
        )
        .await;
    let names_desc: Vec<&str> = by_name_desc["logStreams"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["logStreamName"].as_str().unwrap())
        .collect();
    assert_eq!(names_desc, vec!["app-c", "app-b", "app-a"]);

    // OrderBy LastEventTime descending -> app-b (-1s), app-c (-2s), app-a (-3s).
    let (_, by_time_desc) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogStreams",
            &json!({
                "logGroupName": group,
                "orderBy": "LastEventTime",
                "descending": true
            }),
        )
        .await;
    let time_desc: Vec<&str> = by_time_desc["logStreams"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["logStreamName"].as_str().unwrap())
        .collect();
    assert_eq!(time_desc, vec!["app-b", "app-c", "app-a"]);

    // Prefix filter + limit.
    let (_, pfx) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogStreams",
            &json!({
                "logGroupName": group,
                "logStreamNamePrefix": "app-b",
                "limit": 1
            }),
        )
        .await;
    assert_eq!(pfx["logStreams"].as_array().unwrap().len(), 1);
    assert_eq!(pfx["logStreams"][0]["logStreamName"], "app-b");
}

#[tokio::test]
async fn e2e_1057_logs_put_log_events_out_of_order_sorted_and_metadata_updated() {
    let srv = TestServer::spawn().await;
    let (group, stream) = setup_group_stream(&srv, "sort").await;
    let t0 = now_ms() - 5000;

    // Submit out-of-order timestamps in a single batch.
    let (st1, _) = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "logEvents": [
                    { "timestamp": t0 + 300, "message": "third" },
                    { "timestamp": t0 + 100, "message": "first" }
                ]
            }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    // Submit an intermediate timestamp in a second batch.
    let (st2, _) = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "logEvents": [
                    { "timestamp": t0 + 200, "message": "second" }
                ]
            }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);

    let (_, got) = srv
        .json_rpc(
            "Logs_20140328.GetLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "startFromHead": true
            }),
        )
        .await;
    let msgs: Vec<&str> = got["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["message"].as_str().unwrap())
        .collect();
    assert_eq!(msgs, vec!["first", "second", "third"]);

    let (_, desc) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogStreams",
            &json!({ "logGroupName": group }),
        )
        .await;
    let s = &desc["logStreams"][0];
    assert_eq!(s["firstEventTimestamp"], t0 + 100);
    assert!(s["lastIngestionTime"].is_i64());
    assert_eq!(
        s["storedBytes"],
        "first".len() + "second".len() + "third".len()
    );
}

#[tokio::test]
async fn e2e_1058_logs_put_log_events_timestamp_bounds_rejected() {
    let srv = TestServer::spawn().await;
    let (group, stream) = setup_group_stream(&srv, "tsb").await;
    let now = now_ms();

    // Older than 14 days rejected.
    let too_old = now - 15 * 24 * 60 * 60 * 1000;
    let (st_old, _) = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "logEvents": [{ "timestamp": too_old, "message": "ancient" }]
            }),
        )
        .await;
    assert_eq!(st_old, StatusCode::BAD_REQUEST);

    // More than 2 hours in the future rejected.
    let too_future = now + 3 * 60 * 60 * 1000;
    let (st_fut, _) = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "logEvents": [{ "timestamp": too_future, "message": "future" }]
            }),
        )
        .await;
    assert_eq!(st_fut, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1059_logs_put_log_events_large_batch_and_over_1mb_rejected() {
    let srv = TestServer::spawn().await;
    let (group, stream) = setup_group_stream(&srv, "lrg").await;
    let base = now_ms() - 10_000;

    let batch: Vec<Value> = (0..100)
        .map(|i| json!({ "timestamp": base + i, "message": format!("line-{i:03}") }))
        .collect();
    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "logEvents": batch
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (_, got) = srv
        .json_rpc(
            "Logs_20140328.GetLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "startFromHead": true
            }),
        )
        .await;
    assert_eq!(got["events"].as_array().unwrap().len(), 100);

    // Batch exceeding 1 MiB must fail.
    let big_msg = "x".repeat(600_000);
    let (st_big, _) = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "logEvents": [
                    { "timestamp": base + 200, "message": big_msg },
                    { "timestamp": base + 201, "message": big_msg }
                ]
            }),
        )
        .await;
    assert_eq!(st_big, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1060_logs_put_log_events_empty_and_unicode_messages() {
    let srv = TestServer::spawn().await;
    let (group, stream) = setup_group_stream(&srv, "uni").await;
    let base = now_ms() - 2000;

    let json_msg = r#"{"level":"INFO","msg":"你好世界"}"#;
    let events = vec![
        json!({ "timestamp": base, "message": "" }),
        json!({ "timestamp": base + 1, "message": json_msg }),
        json!({ "timestamp": base + 2, "message": "line1\nline2\t🚀" }),
    ];
    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "logEvents": events
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (_, got) = srv
        .json_rpc(
            "Logs_20140328.GetLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "startFromHead": true
            }),
        )
        .await;
    let arr = got["events"].as_array().unwrap();
    assert_eq!(arr[0]["message"], "");
    assert_eq!(
        arr[1]["message"],
        "{\"level\":\"INFO\",\"msg\":\"你好世界\"}"
    );
    assert_eq!(arr[2]["message"], "line1\nline2\t🚀");
}

#[tokio::test]
async fn e2e_1061_logs_get_log_events_start_from_head_true_vs_false() {
    let srv = TestServer::spawn().await;
    let (group, stream) = setup_group_stream(&srv, "head").await;
    let base = now_ms() - 10_000;

    let events: Vec<Value> = (0..6)
        .map(|i| json!({ "timestamp": base + i * 100, "message": format!("e{i}") }))
        .collect();
    let _ = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "logEvents": events
            }),
        )
        .await;

    let (_, head) = srv
        .json_rpc(
            "Logs_20140328.GetLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "startFromHead": true,
                "limit": 2
            }),
        )
        .await;
    let head_msgs: Vec<&str> = head["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["message"].as_str().unwrap())
        .collect();
    assert_eq!(head_msgs, vec!["e0", "e1"]);

    let (_, tail) = srv
        .json_rpc(
            "Logs_20140328.GetLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "startFromHead": false,
                "limit": 2
            }),
        )
        .await;
    let tail_msgs: Vec<&str> = tail["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["message"].as_str().unwrap())
        .collect();
    assert_eq!(tail_msgs, vec!["e4", "e5"]);
}

#[tokio::test]
async fn e2e_1062_logs_get_log_events_forward_and_backward_token_pagination() {
    let srv = TestServer::spawn().await;
    let (group, stream) = setup_group_stream(&srv, "tok").await;
    let base = now_ms() - 10_000;

    let events: Vec<Value> = (0..5)
        .map(|i| json!({ "timestamp": base + i * 100, "message": format!("p{i}") }))
        .collect();
    let _ = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "logEvents": events
            }),
        )
        .await;

    // Forward walk from head.
    let mut fwd_seen = Vec::new();
    let mut tok: Option<String> = None;
    loop {
        let mut req = json!({
            "logGroupName": group,
            "logStreamName": stream,
            "startFromHead": true,
            "limit": 2
        });
        if let Some(ref t) = tok {
            req["nextToken"] = json!(t);
        }
        let (_, resp) = srv.json_rpc("Logs_20140328.GetLogEvents", &req).await;
        for e in resp["events"].as_array().unwrap() {
            fwd_seen.push(e["message"].as_str().unwrap().to_owned());
        }
        tok = resp["nextForwardToken"].as_str().map(str::to_owned);
        if tok.is_none() {
            break;
        }
    }
    assert_eq!(fwd_seen, vec!["p0", "p1", "p2", "p3", "p4"]);

    // Backward walk from tail.
    let (_, last_page) = srv
        .json_rpc(
            "Logs_20140328.GetLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "startFromHead": false,
                "limit": 2
            }),
        )
        .await;
    let bwd_tok = last_page["nextBackwardToken"].as_str().unwrap();
    let (_, prev_page) = srv
        .json_rpc(
            "Logs_20140328.GetLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "startFromHead": false,
                "limit": 2,
                "nextToken": bwd_tok
            }),
        )
        .await;
    let prev_msgs: Vec<&str> = prev_page["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["message"].as_str().unwrap())
        .collect();
    assert_eq!(prev_msgs, vec!["p1", "p2"]);
}

#[tokio::test]
async fn e2e_1063_logs_get_log_events_start_time_and_end_time_bounds() {
    let srv = TestServer::spawn().await;
    let (group, stream) = setup_group_stream(&srv, "win").await;
    let t0 = now_ms() - 5000;

    let _ = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "logEvents": [
                    { "timestamp": t0, "message": "m0" },
                    { "timestamp": t0 + 100, "message": "m1" },
                    { "timestamp": t0 + 200, "message": "m2" },
                    { "timestamp": t0 + 300, "message": "m3" }
                ]
            }),
        )
        .await;

    let (_, got) = srv
        .json_rpc(
            "Logs_20140328.GetLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "startFromHead": true,
                "startTime": t0 + 100,
                "endTime": t0 + 300
            }),
        )
        .await;
    let msgs: Vec<&str> = got["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["message"].as_str().unwrap())
        .collect();
    assert_eq!(msgs, vec!["m1", "m2"]);
}

#[tokio::test]
async fn e2e_1064_logs_get_log_events_missing_group_or_stream_404() {
    let srv = TestServer::spawn().await;
    let (group, _) = setup_group_stream(&srv, "m404").await;

    let (st1, b1) = srv
        .json_rpc(
            "Logs_20140328.GetLogEvents",
            &json!({ "logGroupName": "/no/group", "logStreamName": "s" }),
        )
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);
    assert!(
        b1["__type"]
            .as_str()
            .unwrap_or("")
            .contains("ResourceNotFoundException")
    );

    let (st2, b2) = srv
        .json_rpc(
            "Logs_20140328.GetLogEvents",
            &json!({ "logGroupName": group, "logStreamName": "no-stream" }),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
    assert!(
        b2["__type"]
            .as_str()
            .unwrap_or("")
            .contains("ResourceNotFoundException")
    );
}

#[tokio::test]
async fn e2e_1065_logs_filter_log_events_empty_and_substring_patterns() {
    let srv = TestServer::spawn().await;
    let group = format!("/flt/{}", uid("g"));
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    let base = now_ms() - 4000;

    for (s, evs) in [
        (
            "s1",
            vec![
                json!({ "timestamp": base + 10, "message": "INFO started" }),
                json!({ "timestamp": base + 30, "message": "ERROR db timeout" }),
            ],
        ),
        (
            "s2",
            vec![
                json!({ "timestamp": base + 20, "message": "WARN slow query" }),
                json!({ "timestamp": base + 40, "message": "ERROR disk full" }),
            ],
        ),
    ] {
        let _ = srv
            .json_rpc(
                "Logs_20140328.CreateLogStream",
                &json!({ "logGroupName": group, "logStreamName": s }),
            )
            .await;
        let _ = srv
            .json_rpc(
                "Logs_20140328.PutLogEvents",
                &json!({ "logGroupName": group, "logStreamName": s, "logEvents": evs }),
            )
            .await;
    }

    // Empty filter returns all 4 events sorted globally by timestamp.
    let (_, all) = srv
        .json_rpc(
            "Logs_20140328.FilterLogEvents",
            &json!({ "logGroupName": group, "filterPattern": "" }),
        )
        .await;
    assert_eq!(all["events"].as_array().unwrap().len(), 4);

    // Substring "ERROR" returns only the 2 matching events with eventId + logStreamName.
    let (_, errs) = srv
        .json_rpc(
            "Logs_20140328.FilterLogEvents",
            &json!({ "logGroupName": group, "filterPattern": "ERROR" }),
        )
        .await;
    let arr = errs["events"].as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["logStreamName"], "s1");
    assert_eq!(arr[1]["logStreamName"], "s2");
    assert!(arr[0]["eventId"].is_string());
}

#[tokio::test]
async fn e2e_1066_logs_filter_log_events_stream_names_and_prefix_filters() {
    let srv = TestServer::spawn().await;
    let group = format!("/flts/{}", uid("g"));
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    let base = now_ms() - 3000;

    for (i, s) in ["app-1", "app-2", "worker-1"].iter().enumerate() {
        let _ = srv
            .json_rpc(
                "Logs_20140328.CreateLogStream",
                &json!({ "logGroupName": group, "logStreamName": s }),
            )
            .await;
        let ev = json!({
            "timestamp": base + i as i64 * 10,
            "message": format!("from-{s}")
        });
        let _ = srv
            .json_rpc(
                "Logs_20140328.PutLogEvents",
                &json!({
                    "logGroupName": group,
                    "logStreamName": s,
                    "logEvents": [ev]
                }),
            )
            .await;
    }

    let (_, by_names) = srv
        .json_rpc(
            "Logs_20140328.FilterLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamNames": ["app-1", "worker-1"]
            }),
        )
        .await;
    assert_eq!(by_names["events"].as_array().unwrap().len(), 2);
    assert_eq!(by_names["searchedLogStreams"].as_array().unwrap().len(), 2);

    let (_, by_pfx) = srv
        .json_rpc(
            "Logs_20140328.FilterLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamNamePrefix": "app-"
            }),
        )
        .await;
    assert_eq!(by_pfx["events"].as_array().unwrap().len(), 2);
    assert_eq!(by_pfx["searchedLogStreams"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn e2e_1067_logs_filter_log_events_time_range_and_limit_truncation() {
    let srv = TestServer::spawn().await;
    let (group, stream) = setup_group_stream(&srv, "fltl").await;
    let base = now_ms() - 10_000;

    let events: Vec<Value> = (0..10)
        .map(|i| json!({ "timestamp": base + i * 100, "message": format!("ev-{i}") }))
        .collect();
    let _ = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({ "logGroupName": group, "logStreamName": stream, "logEvents": events }),
        )
        .await;

    let (_, res) = srv
        .json_rpc(
            "Logs_20140328.FilterLogEvents",
            &json!({
                "logGroupName": group,
                "startTime": base + 200,
                "endTime": base + 800,
                "limit": 3
            }),
        )
        .await;
    let msgs: Vec<&str> = res["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["message"].as_str().unwrap())
        .collect();
    assert_eq!(msgs, vec!["ev-2", "ev-3", "ev-4"]);
    assert_eq!(res["searchedLogStreams"][0]["searchedCompletely"], false);
}

#[tokio::test]
async fn e2e_1068_logs_filter_log_events_by_log_group_identifier_and_404() {
    let srv = TestServer::spawn().await;
    let (group, stream) = setup_group_stream(&srv, "fltid").await;
    let _ = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "logEvents": [{ "timestamp": now_ms() - 1000, "message": "via-ident" }]
            }),
        )
        .await;

    let (st, res) = srv
        .json_rpc(
            "Logs_20140328.FilterLogEvents",
            &json!({ "logGroupIdentifier": group }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(res["events"][0]["message"], "via-ident");

    let (st_missing, _) = srv
        .json_rpc(
            "Logs_20140328.FilterLogEvents",
            &json!({ "logGroupName": "/missing/grp" }),
        )
        .await;
    assert_eq!(st_missing, StatusCode::BAD_REQUEST);

    let (st_neither, _) = srv
        .json_rpc("Logs_20140328.FilterLogEvents", &json!({}))
        .await;
    assert_eq!(st_neither, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1069_logs_get_log_events_by_log_group_identifier() {
    let srv = TestServer::spawn().await;
    let (group, stream) = setup_group_stream(&srv, "getid").await;
    let _ = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "logEvents": [{ "timestamp": now_ms() - 500, "message": "ident-ok" }]
            }),
        )
        .await;

    let (st1, streams) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogStreams",
            &json!({ "logGroupIdentifier": group }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(streams["logStreams"][0]["logStreamName"], stream);

    let (st2, got) = srv
        .json_rpc(
            "Logs_20140328.GetLogEvents",
            &json!({ "logGroupIdentifier": group, "logStreamName": stream }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(got["events"][0]["message"], "ident-ok");
}

#[tokio::test]
async fn e2e_1070_logs_put_log_events_sequence_token_progression() {
    let srv = TestServer::spawn().await;
    let (group, stream) = setup_group_stream(&srv, "seqt").await;
    let t = now_ms() - 2000;

    let (_, r1) = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "logEvents": [{ "timestamp": t, "message": "one" }]
            }),
        )
        .await;
    let tok1 = r1["nextSequenceToken"].as_str().unwrap().to_owned();

    let (_, r2) = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "sequenceToken": tok1,
                "logEvents": [{ "timestamp": t + 10, "message": "two" }]
            }),
        )
        .await;
    let tok2 = r2["nextSequenceToken"].as_str().unwrap().to_owned();
    assert_ne!(tok1, tok2);

    let (_, desc) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogStreams",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(desc["logStreams"][0]["uploadSequenceToken"], tok2);
}

#[tokio::test]
async fn e2e_1071_logs_delete_log_group_removes_streams_and_events() {
    let srv = TestServer::spawn().await;
    let (group, stream) = setup_group_stream(&srv, "wipe").await;
    let _ = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "logEvents": [{ "timestamp": now_ms() - 500, "message": "ephemeral" }]
            }),
        )
        .await;

    let _ = srv
        .json_rpc(
            "Logs_20140328.DeleteLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;

    let (_, streams) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogStreams",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert!(streams["logStreams"].as_array().is_none_or(Vec::is_empty));

    let (_, desc) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogGroups",
            &json!({ "logGroupNamePrefix": group }),
        )
        .await;
    assert_eq!(desc["logGroups"][0]["storedBytes"], 0);
}
