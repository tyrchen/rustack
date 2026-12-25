//! Suite 08: CloudWatch Logs Metric Filters, TestMetricFilter, Subscription
//! Filters, Destinations, Query Definitions, Logs Insights Queries, Resource
//! Policies & Legacy/ARN Tagging (21 tests: e2e_1072..e2e_1092).

use http::StatusCode;
use serde_json::json;

use crate::harness::{TestServer, uid};

async fn create_group(srv: &TestServer, prefix: &str) -> (String, String) {
    let group = format!("/obs/{}", uid(prefix));
    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (_, desc) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogGroups",
            &json!({ "logGroupNamePrefix": group }),
        )
        .await;
    let arn = desc["logGroups"][0]["arn"].as_str().unwrap().to_owned();
    (group, arn)
}

#[tokio::test]
async fn e2e_1072_logs_metric_filter_put_overwrite_describe_prefix_and_delete() {
    let srv = TestServer::spawn().await;
    let (group, _) = create_group(&srv, "mf").await;

    for (fname, pat, metric) in [
        ("err-5xx", "500", "Errors5xx"),
        ("latency-p99", "SLOW", "SlowReq"),
    ] {
        let (st, _) = srv
            .json_rpc(
                "Logs_20140328.PutMetricFilter",
                &json!({
                    "logGroupName": group,
                    "filterName": fname,
                    "filterPattern": pat,
                    "metricTransformations": [{
                        "metricName": metric,
                        "metricNamespace": "App",
                        "metricValue": "1"
                    }]
                }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    // Overwrite err-5xx pattern.
    let (st_ow, _) = srv
        .json_rpc(
            "Logs_20140328.PutMetricFilter",
            &json!({
                "logGroupName": group,
                "filterName": "err-5xx",
                "filterPattern": "503",
                "metricTransformations": [{
                    "metricName": "Errors503",
                    "metricNamespace": "App",
                    "metricValue": "1"
                }]
            }),
        )
        .await;
    assert_eq!(st_ow, StatusCode::OK);

    let (_, grp_desc) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogGroups",
            &json!({ "logGroupNamePrefix": group }),
        )
        .await;
    assert_eq!(grp_desc["logGroups"][0]["metricFilterCount"], 2);

    let (_, filtered) = srv
        .json_rpc(
            "Logs_20140328.DescribeMetricFilters",
            &json!({ "logGroupName": group, "filterNamePrefix": "err-" }),
        )
        .await;
    let mfs = filtered["metricFilters"].as_array().unwrap();
    assert_eq!(mfs.len(), 1);
    assert_eq!(mfs[0]["filterPattern"], "503");

    let (st_del, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteMetricFilter",
            &json!({ "logGroupName": group, "filterName": "err-5xx" }),
        )
        .await;
    assert_eq!(st_del, StatusCode::OK);

    let (_, grp_after) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogGroups",
            &json!({ "logGroupNamePrefix": group }),
        )
        .await;
    assert_eq!(grp_after["logGroups"][0]["metricFilterCount"], 1);
}

#[tokio::test]
async fn e2e_1073_logs_metric_filter_missing_group_and_missing_filter_404() {
    let srv = TestServer::spawn().await;
    let (group, _) = create_group(&srv, "mf404").await;

    let (st_put, _) = srv
        .json_rpc(
            "Logs_20140328.PutMetricFilter",
            &json!({
                "logGroupName": "/no/grp",
                "filterName": "f",
                "filterPattern": "ERR",
                "metricTransformations": [{
                    "metricName": "M",
                    "metricNamespace": "N",
                    "metricValue": "1"
                }]
            }),
        )
        .await;
    assert_eq!(st_put, StatusCode::BAD_REQUEST);

    let (st_desc, _) = srv
        .json_rpc(
            "Logs_20140328.DescribeMetricFilters",
            &json!({ "logGroupName": "/no/grp" }),
        )
        .await;
    assert_eq!(st_desc, StatusCode::BAD_REQUEST);

    let (st_del, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteMetricFilter",
            &json!({ "logGroupName": group, "filterName": "no-such-filter" }),
        )
        .await;
    assert_eq!(st_del, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1074_logs_test_metric_filter_substring_and_empty_pattern() {
    let srv = TestServer::spawn().await;

    let (st, res) = srv
        .json_rpc(
            "Logs_20140328.TestMetricFilter",
            &json!({
                "filterPattern": "ERROR",
                "logEventMessages": [
                    "INFO boot complete",
                    "ERROR failed to connect",
                    "WARN retrying",
                    "ERROR permanent failure"
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let matches = res["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0]["eventNumber"], 2);
    assert_eq!(matches[0]["eventMessage"], "ERROR failed to connect");
    assert_eq!(matches[1]["eventNumber"], 4);

    let (st2, all) = srv
        .json_rpc(
            "Logs_20140328.TestMetricFilter",
            &json!({
                "filterPattern": "",
                "logEventMessages": ["a", "b", "c"]
            }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(all["matches"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn e2e_1075_logs_test_metric_filter_no_matches_returns_empty() {
    let srv = TestServer::spawn().await;
    let (st, res) = srv
        .json_rpc(
            "Logs_20140328.TestMetricFilter",
            &json!({
                "filterPattern": "CRITICAL",
                "logEventMessages": ["INFO ok", "DEBUG trace"]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(res["matches"].as_array().is_none_or(Vec::is_empty));
}

#[tokio::test]
async fn e2e_1076_logs_subscription_filter_put_describe_prefix_overwrite_delete() {
    let srv = TestServer::spawn().await;
    let (group, _) = create_group(&srv, "sf").await;
    let dest1 = "arn:aws:kinesis:us-east-1:000000000000:stream/logs-s1";
    let dest2 = "arn:aws:lambda:us-east-1:000000000000:function:log-shipper";

    for (name, pat, dest) in [("sub-a", "ERROR", dest1), ("sub-b", "AUDIT", dest2)] {
        let (st, _) = srv
            .json_rpc(
                "Logs_20140328.PutSubscriptionFilter",
                &json!({
                    "logGroupName": group,
                    "filterName": name,
                    "filterPattern": pat,
                    "destinationArn": dest,
                    "roleArn": "arn:aws:iam::000000000000:role/cwl",
                    "distribution": "ByLogStream"
                }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    // Overwrite sub-a pattern.
    let _ = srv
        .json_rpc(
            "Logs_20140328.PutSubscriptionFilter",
            &json!({
                "logGroupName": group,
                "filterName": "sub-a",
                "filterPattern": "FATAL",
                "destinationArn": dest1
            }),
        )
        .await;

    let (_, by_pfx) = srv
        .json_rpc(
            "Logs_20140328.DescribeSubscriptionFilters",
            &json!({ "logGroupName": group, "filterNamePrefix": "sub-a" }),
        )
        .await;
    let arr = by_pfx["subscriptionFilters"].as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["filterPattern"], "FATAL");

    let (st_del, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteSubscriptionFilter",
            &json!({ "logGroupName": group, "filterName": "sub-a" }),
        )
        .await;
    assert_eq!(st_del, StatusCode::OK);

    let (_, rem) = srv
        .json_rpc(
            "Logs_20140328.DescribeSubscriptionFilters",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(rem["subscriptionFilters"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn e2e_1077_logs_subscription_filter_missing_group_and_filter_404() {
    let srv = TestServer::spawn().await;
    let (group, _) = create_group(&srv, "sf404").await;

    let (st1, _) = srv
        .json_rpc(
            "Logs_20140328.PutSubscriptionFilter",
            &json!({
                "logGroupName": "/missing",
                "filterName": "s",
                "filterPattern": "",
                "destinationArn": "arn:aws:lambda:us-east-1:000000000000:function:f"
            }),
        )
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);

    let (st2, _) = srv
        .json_rpc(
            "Logs_20140328.DescribeSubscriptionFilters",
            &json!({ "logGroupName": "/missing" }),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);

    let (st3, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteSubscriptionFilter",
            &json!({ "logGroupName": group, "filterName": "absent" }),
        )
        .await;
    assert_eq!(st3, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1078_logs_destination_put_policy_describe_prefix_delete() {
    let srv = TestServer::spawn().await;
    let d1 = uid("dest-a");
    let d2 = uid("dest-b");
    let target = "arn:aws:kinesis:us-east-1:000000000000:stream/central";
    let role = "arn:aws:iam::000000000000:role/cwl-dest";

    for d in [&d1, &d2] {
        let (st, resp) = srv
            .json_rpc(
                "Logs_20140328.PutDestination",
                &json!({
                    "destinationName": d,
                    "targetArn": target,
                    "roleArn": role
                }),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "PutDestination: {resp}");
        assert!(
            resp["destination"]["arn"]
                .as_str()
                .unwrap()
                .contains(&format!(":destination:{d}"))
        );
    }

    let policy = json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Principal": "*",
            "Action": "logs:PutSubscriptionFilter"
        }]
    })
    .to_string();
    let (st_pol, _) = srv
        .json_rpc(
            "Logs_20140328.PutDestinationPolicy",
            &json!({ "destinationName": d1, "accessPolicy": policy }),
        )
        .await;
    assert_eq!(st_pol, StatusCode::OK);

    let (_, desc) = srv
        .json_rpc(
            "Logs_20140328.DescribeDestinations",
            &json!({ "DestinationNamePrefix": d1 }),
        )
        .await;
    let arr = desc["destinations"].as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["accessPolicy"], policy);

    let (st_del, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteDestination",
            &json!({ "destinationName": d1 }),
        )
        .await;
    assert_eq!(st_del, StatusCode::OK);

    let (st_del2, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteDestination",
            &json!({ "destinationName": d1 }),
        )
        .await;
    assert_eq!(st_del2, StatusCode::BAD_REQUEST);

    let (st_pol_miss, _) = srv
        .json_rpc(
            "Logs_20140328.PutDestinationPolicy",
            &json!({ "destinationName": "ghost-dest", "accessPolicy": "{}" }),
        )
        .await;
    assert_eq!(st_pol_miss, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1079_logs_query_definition_put_update_describe_prefix_delete() {
    let srv = TestServer::spawn().await;
    let qname = uid("errors-q");

    let (st, created) = srv
        .json_rpc(
            "Logs_20140328.PutQueryDefinition",
            &json!({
                "name": qname,
                "queryString": "fields @timestamp, @message | filter @message like /ERROR/",
                "logGroupNames": ["/app/api"]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let qid = created["queryDefinitionId"].as_str().unwrap().to_owned();

    // Update existing definition by ID.
    let (st_u, upd) = srv
        .json_rpc(
            "Logs_20140328.PutQueryDefinition",
            &json!({
                "queryDefinitionId": qid,
                "name": qname,
                "queryString": "fields @message | stats count() by bin(5m) | limit 10",
                "logGroupNames": ["/app/api", "/app/worker"]
            }),
        )
        .await;
    assert_eq!(st_u, StatusCode::OK);
    assert_eq!(upd["queryDefinitionId"], qid);

    let (_, desc) = srv
        .json_rpc(
            "Logs_20140328.DescribeQueryDefinitions",
            &json!({ "queryDefinitionNamePrefix": qname }),
        )
        .await;
    let defs = desc["queryDefinitions"].as_array().unwrap();
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0]["logGroupNames"].as_array().unwrap().len(), 2);
    assert!(
        defs[0]["queryString"]
            .as_str()
            .unwrap()
            .contains("stats count()")
    );

    let (st_d1, d1) = srv
        .json_rpc(
            "Logs_20140328.DeleteQueryDefinition",
            &json!({ "queryDefinitionId": qid }),
        )
        .await;
    assert_eq!(st_d1, StatusCode::OK);
    assert_eq!(d1["success"], true);

    let (st_d2, d2) = srv
        .json_rpc(
            "Logs_20140328.DeleteQueryDefinition",
            &json!({ "queryDefinitionId": qid }),
        )
        .await;
    assert_eq!(st_d2, StatusCode::OK);
    assert_eq!(d2["success"], false);
}

#[tokio::test]
async fn e2e_1080_logs_insights_start_get_results_describe_stop_query() {
    let srv = TestServer::spawn().await;
    let (group, _) = create_group(&srv, "ins").await;

    let (st_start, started) = srv
        .json_rpc(
            "Logs_20140328.StartQuery",
            &json!({
                "logGroupName": group,
                "startTime": 1_700_000_000,
                "endTime": 1_800_000_000,
                "queryString": "fields @timestamp, @message | filter @message like /ERR/ | \
                                stats count() | sort @timestamp desc | limit 20"
            }),
        )
        .await;
    assert_eq!(st_start, StatusCode::OK, "StartQuery: {started}");
    let qid = started["queryId"].as_str().unwrap().to_owned();
    assert!(!qid.is_empty());

    let (st_res, results) = srv
        .json_rpc("Logs_20140328.GetQueryResults", &json!({ "queryId": qid }))
        .await;
    assert_eq!(st_res, StatusCode::OK);
    assert_eq!(results["status"], "Complete");
    assert!(results["statistics"].is_object());

    let (st_desc, desc) = srv
        .json_rpc(
            "Logs_20140328.DescribeQueries",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st_desc, StatusCode::OK);
    assert!(desc["queries"].as_array().is_none_or(Vec::is_empty));

    let (st_stop, stopped) = srv
        .json_rpc("Logs_20140328.StopQuery", &json!({ "queryId": qid }))
        .await;
    assert_eq!(st_stop, StatusCode::OK);
    assert_eq!(stopped["success"], true);
}

#[tokio::test]
async fn e2e_1081_logs_export_task_operations_return_not_implemented() {
    let srv = TestServer::spawn().await;
    let (group, _) = create_group(&srv, "exp").await;

    let (st1, _) = srv
        .json_rpc(
            "Logs_20140328.CreateExportTask",
            &json!({
                "logGroupName": group,
                "from": 1_700_000_000_000i64,
                "to": 1_700_000_100_000i64,
                "destination": "my-export-bucket"
            }),
        )
        .await;
    assert!(!st1.is_success());

    let (st2, _) = srv
        .json_rpc("Logs_20140328.DescribeExportTasks", &json!({}))
        .await;
    assert!(!st2.is_success());

    let (st3, _) = srv
        .json_rpc(
            "Logs_20140328.CancelExportTask",
            &json!({ "taskId": "task-1" }),
        )
        .await;
    assert!(!st3.is_success());
}

#[tokio::test]
async fn e2e_1082_logs_resource_policy_put_overwrite_describe_delete_404() {
    let srv = TestServer::spawn().await;
    let p1 = uid("rp-a");
    let p2 = uid("rp-b");

    let doc1 = r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow"}]}"#;
    let doc1_v2 = r#"{"Version":"2012-10-17","Statement":[{"Effect":"Deny"}]}"#;

    let (st1, r1) = srv
        .json_rpc(
            "Logs_20140328.PutResourcePolicy",
            &json!({ "policyName": p1, "policyDocument": doc1 }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(r1["resourcePolicy"]["policyName"], p1);
    assert!(r1["resourcePolicy"]["lastUpdatedTime"].is_i64());

    let _ = srv
        .json_rpc(
            "Logs_20140328.PutResourcePolicy",
            &json!({ "policyName": p2, "policyDocument": doc1 }),
        )
        .await;
    // Overwrite p1.
    let _ = srv
        .json_rpc(
            "Logs_20140328.PutResourcePolicy",
            &json!({ "policyName": p1, "policyDocument": doc1_v2 }),
        )
        .await;

    let (_, desc) = srv
        .json_rpc("Logs_20140328.DescribeResourcePolicies", &json!({}))
        .await;
    let list = desc["resourcePolicies"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    let found_p1 = list.iter().find(|p| p["policyName"] == p1).unwrap();
    assert_eq!(found_p1["policyDocument"], doc1_v2);

    let (st_del, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteResourcePolicy",
            &json!({ "policyName": p1 }),
        )
        .await;
    assert_eq!(st_del, StatusCode::OK);

    let (st_del2, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteResourcePolicy",
            &json!({ "policyName": p1 }),
        )
        .await;
    assert_eq!(st_del2, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1083_logs_legacy_tag_untag_list_tags_log_group() {
    let srv = TestServer::spawn().await;
    let (group, _) = create_group(&srv, "ltag").await;

    let (st1, _) = srv
        .json_rpc(
            "Logs_20140328.TagLogGroup",
            &json!({
                "logGroupName": group,
                "tags": { "env": "dev", "owner": "bob", "tier": "2" }
            }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    // Overwrite env.
    let _ = srv
        .json_rpc(
            "Logs_20140328.TagLogGroup",
            &json!({ "logGroupName": group, "tags": { "env": "prod" } }),
        )
        .await;
    let (st_u, _) = srv
        .json_rpc(
            "Logs_20140328.UntagLogGroup",
            &json!({ "logGroupName": group, "tags": ["owner"] }),
        )
        .await;
    assert_eq!(st_u, StatusCode::OK);

    let (_, listed) = srv
        .json_rpc(
            "Logs_20140328.ListTagsLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    let tags = listed["tags"].as_object().unwrap();
    assert_eq!(tags.len(), 2);
    assert_eq!(tags["env"], "prod");
    assert_eq!(tags["tier"], "2");

    let (st_miss, _) = srv
        .json_rpc(
            "Logs_20140328.ListTagsLogGroup",
            &json!({ "logGroupName": "/missing" }),
        )
        .await;
    assert_eq!(st_miss, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1084_logs_arn_tag_untag_list_tags_for_resource() {
    let srv = TestServer::spawn().await;
    let (group, arn_with_star) = create_group(&srv, "atag").await;
    let arn_no_star = arn_with_star.trim_end_matches(":*");

    let (st1, _) = srv
        .json_rpc(
            "Logs_20140328.TagResource",
            &json!({
                "resourceArn": arn_with_star,
                "tags": { "k1": "v1", "k2": "v2" }
            }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    let (st2, listed) = srv
        .json_rpc(
            "Logs_20140328.ListTagsForResource",
            &json!({ "resourceArn": arn_no_star }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(listed["tags"]["k1"], "v1");
    assert_eq!(listed["tags"]["k2"], "v2");

    let (st3, _) = srv
        .json_rpc(
            "Logs_20140328.UntagResource",
            &json!({ "resourceArn": arn_no_star, "tagKeys": ["k1"] }),
        )
        .await;
    assert_eq!(st3, StatusCode::OK);

    // Visible in legacy API too.
    let (_, legacy) = srv
        .json_rpc(
            "Logs_20140328.ListTagsLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    let map = legacy["tags"].as_object().unwrap();
    assert_eq!(map.len(), 1);
    assert_eq!(map["k2"], "v2");
}

#[tokio::test]
async fn e2e_1085_logs_arn_tag_invalid_arn_and_missing_group_errors() {
    let srv = TestServer::spawn().await;

    let (st_bad, _) = srv
        .json_rpc(
            "Logs_20140328.TagResource",
            &json!({ "resourceArn": "not-an-arn", "tags": { "a": "b" } }),
        )
        .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);

    let ghost_arn = "arn:aws:logs:us-east-1:000000000000:log-group:/no/such/group";
    let (st_miss, body) = srv
        .json_rpc(
            "Logs_20140328.ListTagsForResource",
            &json!({ "resourceArn": ghost_arn }),
        )
        .await;
    assert_eq!(st_miss, StatusCode::BAD_REQUEST);
    assert!(
        body["__type"]
            .as_str()
            .unwrap_or("")
            .contains("ResourceNotFoundException")
    );
}

#[tokio::test]
async fn e2e_1086_logs_create_group_with_initial_tags_visible_via_both_apis() {
    let srv = TestServer::spawn().await;
    let group = format!("/init-tags/{}", uid("g"));
    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({
                "logGroupName": group,
                "tags": { "env": "prod", "team": "obs" }
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (_, desc) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogGroups",
            &json!({ "logGroupNamePrefix": group }),
        )
        .await;
    let arn = desc["logGroups"][0]["arn"].as_str().unwrap();

    let (_, t_legacy) = srv
        .json_rpc(
            "Logs_20140328.ListTagsLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    let (_, t_arn) = srv
        .json_rpc(
            "Logs_20140328.ListTagsForResource",
            &json!({ "resourceArn": arn }),
        )
        .await;
    assert_eq!(t_legacy["tags"], t_arn["tags"]);
    assert_eq!(t_arn["tags"]["team"], "obs");
}

#[tokio::test]
async fn e2e_1087_logs_metric_filter_multiple_transformations_roundtrip() {
    let srv = TestServer::spawn().await;
    let (group, _) = create_group(&srv, "mft").await;

    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.PutMetricFilter",
            &json!({
                "logGroupName": group,
                "filterName": "rich-mf",
                "filterPattern": "HTTP_500",
                "metricTransformations": [{
                    "metricName": "Http500Count",
                    "metricNamespace": "Web/Prod",
                    "metricValue": "1",
                    "defaultValue": 0.0,
                    "unit": "Count",
                    "dimensions": { "service": "gateway" }
                }]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (_, desc) = srv
        .json_rpc(
            "Logs_20140328.DescribeMetricFilters",
            &json!({ "logGroupName": group }),
        )
        .await;
    let tf = &desc["metricFilters"][0]["metricTransformations"][0];
    assert_eq!(tf["metricName"], "Http500Count");
    assert_eq!(tf["metricNamespace"], "Web/Prod");
    assert_eq!(tf["defaultValue"], 0.0);
    assert_eq!(tf["unit"], "Count");
    assert_eq!(tf["dimensions"]["service"], "gateway");
}

#[tokio::test]
async fn e2e_1088_logs_subscription_filter_random_vs_by_log_stream_distribution() {
    let srv = TestServer::spawn().await;
    let (group, _) = create_group(&srv, "sfdist").await;

    for (name, dist) in [("f-rand", "Random"), ("f-stream", "ByLogStream")] {
        let (st, _) = srv
            .json_rpc(
                "Logs_20140328.PutSubscriptionFilter",
                &json!({
                    "logGroupName": group,
                    "filterName": name,
                    "filterPattern": "",
                    "destinationArn": "arn:aws:kinesis:us-east-1:000000000000:stream/s",
                    "distribution": dist
                }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    let (_, desc) = srv
        .json_rpc(
            "Logs_20140328.DescribeSubscriptionFilters",
            &json!({ "logGroupName": group }),
        )
        .await;
    let arr = desc["subscriptionFilters"].as_array().unwrap();
    let f_rand = arr.iter().find(|f| f["filterName"] == "f-rand").unwrap();
    let f_stream = arr.iter().find(|f| f["filterName"] == "f-stream").unwrap();
    assert_eq!(f_rand["distribution"], "Random");
    assert_eq!(f_stream["distribution"], "ByLogStream");
}

#[tokio::test]
async fn e2e_1089_logs_destination_overwrite_resets_access_policy_and_updates_target() {
    let srv = TestServer::spawn().await;
    let dname = uid("dest-ow");

    let _ = srv
        .json_rpc(
            "Logs_20140328.PutDestination",
            &json!({
                "destinationName": dname,
                "targetArn": "arn:aws:kinesis:us-east-1:000000000000:stream/old",
                "roleArn": "arn:aws:iam::000000000000:role/r1"
            }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "Logs_20140328.PutDestinationPolicy",
            &json!({ "destinationName": dname, "accessPolicy": "{\"Statement\":[]}" }),
        )
        .await;

    let (st, upd) = srv
        .json_rpc(
            "Logs_20140328.PutDestination",
            &json!({
                "destinationName": dname,
                "targetArn": "arn:aws:kinesis:us-east-1:000000000000:stream/new",
                "roleArn": "arn:aws:iam::000000000000:role/r2"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        upd["destination"]["targetArn"]
            .as_str()
            .unwrap()
            .ends_with("/new")
    );
    assert!(upd["destination"]["accessPolicy"].is_null());
}

#[tokio::test]
async fn e2e_1090_logs_query_definition_multiple_groups_isolated_from_other_defs() {
    let srv = TestServer::spawn().await;
    let pfx = uid("qd");

    let (_, q1) = srv
        .json_rpc(
            "Logs_20140328.PutQueryDefinition",
            &json!({
                "name": format!("{pfx}-sec-1"),
                "queryString": "fields @message",
                "logGroupNames": ["/sec/auth"]
            }),
        )
        .await;
    let (_, _q2) = srv
        .json_rpc(
            "Logs_20140328.PutQueryDefinition",
            &json!({
                "name": format!("{pfx}-sec-2"),
                "queryString": "stats count()",
                "logGroupNames": ["/sec/waf"]
            }),
        )
        .await;
    let (_, _q3) = srv
        .json_rpc(
            "Logs_20140328.PutQueryDefinition",
            &json!({
                "name": format!("{pfx}-ops-1"),
                "queryString": "limit 5",
                "logGroupNames": ["/ops/cpu"]
            }),
        )
        .await;

    let (_, sec_only) = srv
        .json_rpc(
            "Logs_20140328.DescribeQueryDefinitions",
            &json!({ "queryDefinitionNamePrefix": format!("{pfx}-sec-") }),
        )
        .await;
    assert_eq!(sec_only["queryDefinitions"].as_array().unwrap().len(), 2);

    let _ = srv
        .json_rpc(
            "Logs_20140328.DeleteQueryDefinition",
            &json!({ "queryDefinitionId": q1["queryDefinitionId"] }),
        )
        .await;

    let (_, remaining) = srv
        .json_rpc(
            "Logs_20140328.DescribeQueryDefinitions",
            &json!({ "queryDefinitionNamePrefix": pfx }),
        )
        .await;
    assert_eq!(remaining["queryDefinitions"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn e2e_1091_logs_delete_group_cascades_filters_and_tags() {
    let srv = TestServer::spawn().await;
    let (group, _) = create_group(&srv, "casc").await;

    let _ = srv
        .json_rpc(
            "Logs_20140328.PutMetricFilter",
            &json!({
                "logGroupName": group,
                "filterName": "mf1",
                "filterPattern": "ERR",
                "metricTransformations": [{
                    "metricName": "E",
                    "metricNamespace": "N",
                    "metricValue": "1"
                }]
            }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "Logs_20140328.PutSubscriptionFilter",
            &json!({
                "logGroupName": group,
                "filterName": "sf1",
                "filterPattern": "",
                "destinationArn": "arn:aws:lambda:us-east-1:000000000000:function:f"
            }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "Logs_20140328.TagLogGroup",
            &json!({ "logGroupName": group, "tags": { "k": "v" } }),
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

    let (_, mfs) = srv
        .json_rpc(
            "Logs_20140328.DescribeMetricFilters",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert!(mfs["metricFilters"].as_array().is_none_or(Vec::is_empty));

    let (_, sfs) = srv
        .json_rpc(
            "Logs_20140328.DescribeSubscriptionFilters",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert!(
        sfs["subscriptionFilters"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );

    let (_, tags) = srv
        .json_rpc(
            "Logs_20140328.ListTagsLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert!(
        tags["tags"]
            .as_object()
            .is_none_or(serde_json::Map::is_empty)
    );
}

#[tokio::test]
async fn e2e_1092_logs_resource_policy_large_iam_document_preserved_verbatim() {
    let srv = TestServer::spawn().await;
    let pname = uid("rp-doc");
    let doc = json!({
        "Version": "2012-10-17",
        "Statement": [
            {
                "Sid": "Route53Logs",
                "Effect": "Allow",
                "Principal": { "Service": "route53.amazonaws.com" },
                "Action": ["logs:CreateLogStream", "logs:PutLogEvents"],
                "Resource": "arn:aws:logs:us-east-1:000000000000:log-group:/aws/route53/*",
                "Condition": { "StringEquals": { "aws:SourceAccount": "000000000000" } }
            }
        ]
    })
    .to_string();

    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.PutResourcePolicy",
            &json!({ "policyName": pname, "policyDocument": doc }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (_, desc) = srv
        .json_rpc("Logs_20140328.DescribeResourcePolicies", &json!({}))
        .await;
    let found = desc["resourcePolicies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["policyName"] == pname)
        .unwrap();
    assert_eq!(found["policyDocument"].as_str(), Some(doc.as_str()));
}
