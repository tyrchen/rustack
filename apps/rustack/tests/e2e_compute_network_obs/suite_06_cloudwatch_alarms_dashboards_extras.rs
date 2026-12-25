//! Suite 06: CloudWatch Alarms (Comparison Operators, EvaluationPeriods,
//! DatapointsToAlarm, TreatMissingData, History, Composite Alarms), Dashboards,
//! Insight Rules, Anomaly Detectors, Metric Streams & Tagging
//! (21 tests: e2e_1030..e2e_1050).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_sdk_sqs::types::QueueAttributeName;
use http::StatusCode;

use crate::harness::{TestServer, uid};

fn encode_form(pairs: &[(&str, &str)]) -> String {
    let mut ser = form_urlencoded::Serializer::new(String::new());
    ser.append_pair("Version", "2010-08-01");
    for (k, v) in pairs {
        ser.append_pair(k, v);
    }
    ser.finish()
}

fn xml_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    xml.split(&open).nth(1)?.split(&close).next()
}

fn xml_all_tags<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    xml.split(&open)
        .skip(1)
        .filter_map(|part| part.split(&close).next())
        .collect()
}

async fn alarm_state(srv: &TestServer, name: &str) -> String {
    let q = encode_form(&[("Action", "DescribeAlarms"), ("AlarmNames.member.1", name)]);
    let (st, xml) = srv.form_rpc("monitoring", &q).await;
    assert_eq!(st, StatusCode::OK, "DescribeAlarms: {xml}");
    xml_tag(&xml, "StateValue").unwrap_or("").to_owned()
}

#[tokio::test]
async fn e2e_1030_cw_alarm_operator_greater_than_vs_greater_than_or_equal() {
    let srv = TestServer::spawn().await;
    let ns = uid("OpGT");
    let a_gt = uid("al-gt");
    let a_gte = uid("al-gte");

    for (name, op) in [
        (&a_gt, "GreaterThanThreshold"),
        (&a_gte, "GreaterThanOrEqualToThreshold"),
    ] {
        let b = encode_form(&[
            ("Action", "PutMetricAlarm"),
            ("AlarmName", name),
            ("Namespace", &ns),
            ("MetricName", "Load"),
            ("Statistic", "Maximum"),
            ("Period", "60"),
            ("EvaluationPeriods", "1"),
            ("Threshold", "50"),
            ("ComparisonOperator", op),
        ]);
        let (st, _) = srv.form_rpc("monitoring", &b).await;
        assert_eq!(st, StatusCode::OK);
    }

    // Put value == 50: GT stays OK, GTE triggers ALARM.
    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricData"),
                ("Namespace", &ns),
                ("MetricData.member.1.MetricName", "Load"),
                ("MetricData.member.1.Value", "50"),
            ]),
        )
        .await;
    assert_eq!(alarm_state(&srv, &a_gt).await, "OK");
    assert_eq!(alarm_state(&srv, &a_gte).await, "ALARM");

    // Put value == 51: both become ALARM.
    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricData"),
                ("Namespace", &ns),
                ("MetricData.member.1.MetricName", "Load"),
                ("MetricData.member.1.Value", "51"),
            ]),
        )
        .await;
    assert_eq!(alarm_state(&srv, &a_gt).await, "ALARM");
    assert_eq!(alarm_state(&srv, &a_gte).await, "ALARM");
}

#[tokio::test]
async fn e2e_1031_cw_alarm_operator_less_than_vs_less_than_or_equal() {
    let srv = TestServer::spawn().await;
    let ns = uid("OpLT");
    let a_lt = uid("al-lt");
    let a_lte = uid("al-lte");

    for (name, op) in [
        (&a_lt, "LessThanThreshold"),
        (&a_lte, "LessThanOrEqualToThreshold"),
    ] {
        let b = encode_form(&[
            ("Action", "PutMetricAlarm"),
            ("AlarmName", name),
            ("Namespace", &ns),
            ("MetricName", "FreeMem"),
            ("Statistic", "Minimum"),
            ("Period", "60"),
            ("EvaluationPeriods", "1"),
            ("Threshold", "10"),
            ("ComparisonOperator", op),
        ]);
        let (st, _) = srv.form_rpc("monitoring", &b).await;
        assert_eq!(st, StatusCode::OK);
    }

    // Value == 10: LT stays OK, LTE triggers ALARM.
    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricData"),
                ("Namespace", &ns),
                ("MetricData.member.1.MetricName", "FreeMem"),
                ("MetricData.member.1.Value", "10"),
            ]),
        )
        .await;
    assert_eq!(alarm_state(&srv, &a_lt).await, "OK");
    assert_eq!(alarm_state(&srv, &a_lte).await, "ALARM");

    // Value == 9: both ALARM.
    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricData"),
                ("Namespace", &ns),
                ("MetricData.member.1.MetricName", "FreeMem"),
                ("MetricData.member.1.Value", "9"),
            ]),
        )
        .await;
    assert_eq!(alarm_state(&srv, &a_lt).await, "ALARM");
    assert_eq!(alarm_state(&srv, &a_lte).await, "ALARM");
}

#[tokio::test]
async fn e2e_1032_cw_alarm_evaluation_periods_and_datapoints_to_alarm() {
    let srv = TestServer::spawn().await;
    let ns = uid("EvalMofN");
    let alarm = uid("al-mofn");

    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricAlarm"),
                ("AlarmName", &alarm),
                ("Namespace", &ns),
                ("MetricName", "Errors"),
                ("Statistic", "Sum"),
                ("Period", "60"),
                ("EvaluationPeriods", "3"),
                ("DatapointsToAlarm", "2"),
                ("Threshold", "5"),
                ("ComparisonOperator", "GreaterThanThreshold"),
            ]),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let ts1 = (now - 120).to_string();
    let ts2 = (now - 60).to_string();

    // First breaching bucket -> 1 of 2 datapoints -> stays OK.
    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricData"),
                ("Namespace", &ns),
                ("MetricData.member.1.MetricName", "Errors"),
                ("MetricData.member.1.Value", "10"),
                ("MetricData.member.1.Timestamp", &ts1),
            ]),
        )
        .await;
    assert_eq!(alarm_state(&srv, &alarm).await, "OK");

    // Second breaching bucket -> 2 of 2 datapoints -> transitions to ALARM.
    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricData"),
                ("Namespace", &ns),
                ("MetricData.member.1.MetricName", "Errors"),
                ("MetricData.member.1.Value", "12"),
                ("MetricData.member.1.Timestamp", &ts2),
            ]),
        )
        .await;
    assert_eq!(alarm_state(&srv, &alarm).await, "ALARM");
}

#[tokio::test]
async fn e2e_1033_cw_alarm_treat_missing_data_modes_persisted() {
    let srv = TestServer::spawn().await;
    for mode in ["breaching", "notBreaching", "ignore", "missing"] {
        let name = uid(&format!("tmd-{mode}"));
        let (st, _) = srv
            .form_rpc(
                "monitoring",
                &encode_form(&[
                    ("Action", "PutMetricAlarm"),
                    ("AlarmName", &name),
                    ("Namespace", "TMD"),
                    ("MetricName", "M"),
                    ("Statistic", "Sum"),
                    ("Period", "60"),
                    ("EvaluationPeriods", "1"),
                    ("Threshold", "1"),
                    ("ComparisonOperator", "GreaterThanThreshold"),
                    ("TreatMissingData", mode),
                ]),
            )
            .await;
        assert_eq!(st, StatusCode::OK);

        let (_, xml) = srv
            .form_rpc(
                "monitoring",
                &encode_form(&[("Action", "DescribeAlarms"), ("AlarmNames.member.1", &name)]),
            )
            .await;
        assert_eq!(xml_tag(&xml, "TreatMissingData"), Some(mode));
    }
}

#[tokio::test]
async fn e2e_1034_cw_alarm_update_in_place_records_config_update_history() {
    let srv = TestServer::spawn().await;
    let alarm = uid("upd-hist");

    for (thresh, desc) in [("10", "v1"), ("99", "v2")] {
        let (st, _) = srv
            .form_rpc(
                "monitoring",
                &encode_form(&[
                    ("Action", "PutMetricAlarm"),
                    ("AlarmName", &alarm),
                    ("AlarmDescription", desc),
                    ("Namespace", "UpdNs"),
                    ("MetricName", "M"),
                    ("Statistic", "Average"),
                    ("Period", "60"),
                    ("EvaluationPeriods", "1"),
                    ("Threshold", thresh),
                    ("ComparisonOperator", "GreaterThanThreshold"),
                ]),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    let (_, desc) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "DescribeAlarms"),
                ("AlarmNames.member.1", &alarm),
            ]),
        )
        .await;
    assert_eq!(xml_tag(&desc, "Threshold"), Some("99"));
    assert_eq!(xml_tag(&desc, "AlarmDescription"), Some("v2"));

    let (_, hist) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "DescribeAlarmHistory"),
                ("AlarmName", &alarm),
                ("HistoryItemType", "ConfigurationUpdate"),
            ]),
        )
        .await;
    assert_eq!(xml_all_tags(&hist, "HistoryItemType").len(), 2);
}

#[tokio::test]
async fn e2e_1035_cw_describe_alarms_filters_prefix_state_and_action_prefix() {
    let srv = TestServer::spawn().await;
    let pfx = uid("flt");
    let a1 = format!("{pfx}-alpha");
    let a2 = format!("{pfx}-beta");
    let a3 = uid("other");

    for (name, action) in [
        (&a1, "arn:aws:sns:us-east-1:000000000000:pager-high"),
        (&a2, "arn:aws:sns:us-east-1:000000000000:slack-low"),
        (&a3, "arn:aws:sns:us-east-1:000000000000:pager-other"),
    ] {
        let (st, _) = srv
            .form_rpc(
                "monitoring",
                &encode_form(&[
                    ("Action", "PutMetricAlarm"),
                    ("AlarmName", name),
                    ("Namespace", "F"),
                    ("MetricName", "M"),
                    ("Statistic", "Sum"),
                    ("Period", "60"),
                    ("EvaluationPeriods", "1"),
                    ("Threshold", "1"),
                    ("ComparisonOperator", "GreaterThanThreshold"),
                    ("AlarmActions.member.1", action),
                ]),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "SetAlarmState"),
                ("AlarmName", &a1),
                ("StateValue", "ALARM"),
                ("StateReason", "tripped"),
            ]),
        )
        .await;

    let (_, by_pfx) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "DescribeAlarms"), ("AlarmNamePrefix", &pfx)]),
        )
        .await;
    assert_eq!(xml_all_tags(&by_pfx, "AlarmName").len(), 2);

    let (_, by_state) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "DescribeAlarms"), ("StateValue", "ALARM")]),
        )
        .await;
    assert_eq!(xml_all_tags(&by_state, "AlarmName"), vec![a1.as_str()]);

    let (_, by_act) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "DescribeAlarms"),
                ("ActionPrefix", "arn:aws:sns:us-east-1:000000000000:pager-"),
            ]),
        )
        .await;
    assert_eq!(xml_all_tags(&by_act, "AlarmName").len(), 2);

    let (_, limited) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "DescribeAlarms"), ("MaxRecords", "1")]),
        )
        .await;
    assert_eq!(xml_all_tags(&limited, "AlarmName").len(), 1);
}

#[tokio::test]
async fn e2e_1036_cw_describe_alarms_for_metric_with_dimensions_period_stat() {
    let srv = TestServer::spawn().await;
    let ns = uid("ForMetric");
    let a1 = uid("fm-1");
    let a2 = uid("fm-2");

    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricAlarm"),
                ("AlarmName", &a1),
                ("Namespace", &ns),
                ("MetricName", "Lat"),
                ("Statistic", "Average"),
                ("Period", "60"),
                ("EvaluationPeriods", "1"),
                ("Threshold", "100"),
                ("ComparisonOperator", "GreaterThanThreshold"),
                ("Dimensions.member.1.Name", "svc"),
                ("Dimensions.member.1.Value", "checkout"),
            ]),
        )
        .await;
    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricAlarm"),
                ("AlarmName", &a2),
                ("Namespace", &ns),
                ("MetricName", "Lat"),
                ("Statistic", "Maximum"),
                ("Period", "300"),
                ("EvaluationPeriods", "1"),
                ("Threshold", "200"),
                ("ComparisonOperator", "GreaterThanThreshold"),
                ("Dimensions.member.1.Name", "svc"),
                ("Dimensions.member.1.Value", "search"),
            ]),
        )
        .await;

    let (st, xml) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "DescribeAlarmsForMetric"),
                ("Namespace", &ns),
                ("MetricName", "Lat"),
                ("Period", "60"),
                ("Statistic", "Average"),
                ("Dimensions.member.1.Name", "svc"),
                ("Dimensions.member.1.Value", "checkout"),
            ]),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(xml_all_tags(&xml, "AlarmName"), vec![a1.as_str()]);
}

#[tokio::test]
async fn e2e_1037_cw_set_alarm_state_all_three_states_and_missing_alarm_404() {
    let srv = TestServer::spawn().await;
    let alarm = uid("states");

    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricAlarm"),
                ("AlarmName", &alarm),
                ("Namespace", "S"),
                ("MetricName", "M"),
                ("Statistic", "Sum"),
                ("Period", "60"),
                ("EvaluationPeriods", "1"),
                ("Threshold", "1"),
                ("ComparisonOperator", "GreaterThanThreshold"),
            ]),
        )
        .await;

    for (state, reason, data) in [
        ("ALARM", "manual-trip", r#"{"src":"e2e"}"#),
        ("OK", "manual-recover", r#"{"src":"e2e"}"#),
        ("INSUFFICIENT_DATA", "manual-reset", r#"{"src":"e2e"}"#),
    ] {
        let (st, _) = srv
            .form_rpc(
                "monitoring",
                &encode_form(&[
                    ("Action", "SetAlarmState"),
                    ("AlarmName", &alarm),
                    ("StateValue", state),
                    ("StateReason", reason),
                    ("StateReasonData", data),
                ]),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(alarm_state(&srv, &alarm).await, state);
    }

    let (st_miss, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "SetAlarmState"),
                ("AlarmName", "nonexistent-alarm"),
                ("StateValue", "OK"),
                ("StateReason", "nope"),
            ]),
        )
        .await;
    assert_eq!(st_miss, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1038_cw_describe_alarm_history_filter_by_item_type_and_max_records() {
    let srv = TestServer::spawn().await;
    let alarm = uid("hist-flt");

    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricAlarm"),
                ("AlarmName", &alarm),
                ("Namespace", "H"),
                ("MetricName", "M"),
                ("Statistic", "Sum"),
                ("Period", "60"),
                ("EvaluationPeriods", "1"),
                ("Threshold", "1"),
                ("ComparisonOperator", "GreaterThanThreshold"),
            ]),
        )
        .await;
    for s in ["ALARM", "OK"] {
        let _ = srv
            .form_rpc(
                "monitoring",
                &encode_form(&[
                    ("Action", "SetAlarmState"),
                    ("AlarmName", &alarm),
                    ("StateValue", s),
                    ("StateReason", "transition"),
                ]),
            )
            .await;
    }

    let (_, cfg_hist) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "DescribeAlarmHistory"),
                ("AlarmName", &alarm),
                ("HistoryItemType", "ConfigurationUpdate"),
            ]),
        )
        .await;
    assert_eq!(xml_all_tags(&cfg_hist, "HistoryItemType").len(), 1);

    let (_, st_hist) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "DescribeAlarmHistory"),
                ("AlarmName", &alarm),
                ("HistoryItemType", "StateUpdate"),
            ]),
        )
        .await;
    assert_eq!(xml_all_tags(&st_hist, "HistoryItemType").len(), 2);

    let (_, lim_hist) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "DescribeAlarmHistory"),
                ("AlarmName", &alarm),
                ("MaxRecords", "1"),
            ]),
        )
        .await;
    assert_eq!(xml_all_tags(&lim_hist, "HistoryItemType").len(), 1);
}

#[tokio::test]
async fn e2e_1039_cw_composite_alarm_rules_and_or_not_and_set_state() {
    let srv = TestServer::spawn().await;
    let c_and = uid("comp-and");
    let c_or = uid("comp-or");
    let c_not = uid("comp-not");

    for (name, rule) in [
        (&c_and, r#"ALARM("a") AND ALARM("b")"#),
        (&c_or, r#"ALARM("a") OR ALARM("b")"#),
        (&c_not, r#"NOT ALARM("a")"#),
    ] {
        let (st, xml) = srv
            .form_rpc(
                "monitoring",
                &encode_form(&[
                    ("Action", "PutCompositeAlarm"),
                    ("AlarmName", name),
                    ("AlarmRule", rule),
                    ("AlarmDescription", "composite test"),
                ]),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "PutCompositeAlarm: {xml}");
    }

    let (st_set, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "SetAlarmState"),
                ("AlarmName", &c_and),
                ("StateValue", "ALARM"),
                ("StateReason", "both firing"),
            ]),
        )
        .await;
    assert_eq!(st_set, StatusCode::OK);

    let (st_desc, xml) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "DescribeAlarms"),
                ("AlarmTypes.member.1", "CompositeAlarm"),
            ]),
        )
        .await;
    assert_eq!(st_desc, StatusCode::OK);
    assert_eq!(xml_all_tags(&xml, "AlarmName").len(), 3);
    assert!(xml.contains("ALARM(&quot;a&quot;) AND ALARM(&quot;b&quot;)") || xml.contains("AND"));
}

#[tokio::test]
async fn e2e_1040_cw_delete_alarms_metric_composite_and_missing_error() {
    let srv = TestServer::spawn().await;
    let m_alarm = uid("del-m");
    let c_alarm = uid("del-c");

    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricAlarm"),
                ("AlarmName", &m_alarm),
                ("Namespace", "D"),
                ("MetricName", "M"),
                ("Statistic", "Sum"),
                ("Period", "60"),
                ("EvaluationPeriods", "1"),
                ("Threshold", "1"),
                ("ComparisonOperator", "GreaterThanThreshold"),
            ]),
        )
        .await;
    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutCompositeAlarm"),
                ("AlarmName", &c_alarm),
                ("AlarmRule", r#"ALARM("x")"#),
            ]),
        )
        .await;

    let (st_del, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "DeleteAlarms"),
                ("AlarmNames.member.1", &m_alarm),
                ("AlarmNames.member.2", &c_alarm),
            ]),
        )
        .await;
    assert_eq!(st_del, StatusCode::OK);

    let (st_again, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "DeleteAlarms"),
                ("AlarmNames.member.1", &m_alarm),
            ]),
        )
        .await;
    assert_eq!(st_again, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1041_cw_dashboard_put_update_get_list_prefix_and_delete() {
    let srv = TestServer::spawn().await;
    let pfx = uid("dsh");
    let d1 = format!("{pfx}-prod-api");
    let d2 = format!("{pfx}-prod-db");
    let d3 = format!("{pfx}-dev-api");

    for name in [&d1, &d2, &d3] {
        let (st, _) = srv
            .form_rpc(
                "monitoring",
                &encode_form(&[
                    ("Action", "PutDashboard"),
                    ("DashboardName", name),
                    ("DashboardBody", r#"{"widgets":[]}"#),
                ]),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    // Update d1 body in-place.
    let updated_body = r#"{"widgets":[{"type":"metric"}]}"#;
    let (st_u, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutDashboard"),
                ("DashboardName", &d1),
                ("DashboardBody", updated_body),
            ]),
        )
        .await;
    assert_eq!(st_u, StatusCode::OK);

    let (st_g, got) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "GetDashboard"), ("DashboardName", &d1)]),
        )
        .await;
    assert_eq!(st_g, StatusCode::OK);
    assert!(got.contains("metric"), "got: {got}");
    assert!(got.contains("dashboard/"));

    let (_, listed) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "ListDashboards"),
                ("DashboardNamePrefix", &format!("{pfx}-prod-")),
            ]),
        )
        .await;
    assert_eq!(xml_all_tags(&listed, "DashboardName").len(), 2);

    let (st_del, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "DeleteDashboards"),
                ("DashboardNames.member.1", &d1),
                ("DashboardNames.member.2", &d2),
            ]),
        )
        .await;
    assert_eq!(st_del, StatusCode::OK);

    let (_, listed_after) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "ListDashboards"), ("DashboardNamePrefix", &pfx)]),
        )
        .await;
    assert_eq!(
        xml_all_tags(&listed_after, "DashboardName"),
        vec![d3.as_str()]
    );
}

#[tokio::test]
async fn e2e_1042_cw_dashboard_invalid_json_body_and_missing_get_delete_errors() {
    let srv = TestServer::spawn().await;

    let (st_bad, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutDashboard"),
                ("DashboardName", "bad-json"),
                ("DashboardBody", "not-valid-json{"),
            ]),
        )
        .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);

    let (st_get, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "GetDashboard"), ("DashboardName", "no-dash")]),
        )
        .await;
    assert_eq!(st_get, StatusCode::NOT_FOUND);

    let (st_del_miss, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "DeleteDashboards"),
                ("DashboardNames.member.1", "no-dash"),
            ]),
        )
        .await;
    assert_eq!(st_del_miss, StatusCode::NOT_FOUND);

    let (st_del_empty, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "DeleteDashboards")]),
        )
        .await;
    assert_eq!(st_del_empty, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1043_cw_insight_rule_put_describe_delete_lifecycle() {
    let srv = TestServer::spawn().await;
    let r1 = uid("ir-en");
    let r2 = uid("ir-dis");
    let def = r#"{"Schema":{"Name":"CloudWatchLogRule","Version":1}}"#;

    for (name, state) in [(&r1, "ENABLED"), (&r2, "DISABLED")] {
        let (st, xml) = srv
            .form_rpc(
                "monitoring",
                &encode_form(&[
                    ("Action", "PutInsightRule"),
                    ("RuleName", name),
                    ("RuleDefinition", def),
                    ("RuleState", state),
                ]),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "PutInsightRule: {xml}");
    }

    let (st_desc, desc) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "DescribeInsightRules")]),
        )
        .await;
    assert_eq!(st_desc, StatusCode::OK);
    assert!(desc.contains(&r1));
    assert!(desc.contains(&r2));
    assert!(desc.contains("ENABLED"));
    assert!(desc.contains("DISABLED"));

    let (_, lim) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "DescribeInsightRules"), ("MaxResults", "1")]),
        )
        .await;
    assert_eq!(xml_all_tags(&lim, "Name").len(), 1);

    let (st_del, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "DeleteInsightRules"),
                ("RuleNames.member.1", &r1),
                ("RuleNames.member.2", &r2),
            ]),
        )
        .await;
    assert_eq!(st_del, StatusCode::OK);

    let (_, after) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "DescribeInsightRules")]),
        )
        .await;
    assert!(xml_all_tags(&after, "Name").is_empty());
}

#[tokio::test]
async fn e2e_1044_cw_managed_insight_rules_put_and_describe() {
    let srv = TestServer::spawn().await;
    let tpl = uid("VendedLogRule");
    let (st, xml) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutManagedInsightRules"),
                ("ManagedRules.member.1.TemplateName", &tpl),
                (
                    "ManagedRules.member.1.ResourceARN",
                    "arn:aws:dynamodb:us-east-1:000000000000:table/orders",
                ),
                ("ManagedRules.member.1.Tags.member.1.Key", "tier"),
                ("ManagedRules.member.1.Tags.member.1.Value", "gold"),
            ]),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{xml}");

    let (_, desc) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "DescribeInsightRules")]),
        )
        .await;
    assert!(desc.contains(&tpl));
    assert!(desc.contains("<ManagedRule>true</ManagedRule>"));

    let arn = format!("arn:aws:cloudwatch:us-east-1:000000000000:insight-rule/{tpl}");
    let (_, tags) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "ListTagsForResource"), ("ResourceARN", &arn)]),
        )
        .await;
    assert!(tags.contains("gold"));
}

#[tokio::test]
async fn e2e_1045_cw_anomaly_detector_put_describe_filter_and_delete() {
    let srv = TestServer::spawn().await;
    let ns1 = uid("AD1");
    let ns2 = uid("AD2");

    let (st1, xml1) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutAnomalyDetector"),
                ("Namespace", &ns1),
                ("MetricName", "Latency"),
                ("Stat", "Average"),
            ]),
        )
        .await;
    assert_eq!(st1, StatusCode::OK, "{xml1}");

    let (st2, xml2) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutAnomalyDetector"),
                ("SingleMetricAnomalyDetector.Namespace", &ns2),
                ("SingleMetricAnomalyDetector.MetricName", "Errors"),
                ("SingleMetricAnomalyDetector.Stat", "Sum"),
            ]),
        )
        .await;
    assert_eq!(st2, StatusCode::OK, "{xml2}");

    let (st_d, desc) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "DescribeAnomalyDetectors"),
                ("Namespace", &ns1),
                ("MetricName", "Latency"),
            ]),
        )
        .await;
    assert_eq!(st_d, StatusCode::OK);
    assert!(desc.contains(&ns1));
    assert!(!desc.contains(&ns2));

    let (st_del, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "DeleteAnomalyDetector"),
                ("Namespace", &ns1),
                ("MetricName", "Latency"),
                ("Stat", "Average"),
            ]),
        )
        .await;
    assert_eq!(st_del, StatusCode::OK);

    // Deleting an already-deleted detector returns 404.
    let (st_del2, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "DeleteAnomalyDetector"),
                ("Namespace", &ns1),
                ("MetricName", "Latency"),
                ("Stat", "Average"),
            ]),
        )
        .await;
    assert_eq!(st_del2, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1046_cw_metric_stream_put_get_list_update_delete() {
    let srv = TestServer::spawn().await;
    let ms_name = uid("ms");
    let fh_arn = "arn:aws:firehose:us-east-1:000000000000:deliverystream/metrics";
    let role_arn = "arn:aws:iam::000000000000:role/cw-stream";

    let (st, put_xml) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricStream"),
                ("Name", &ms_name),
                ("FirehoseArn", fh_arn),
                ("RoleArn", role_arn),
                ("OutputFormat", "json"),
                ("IncludeLinkedAccountsMetrics", "true"),
                ("IncludeFilters.member.1.Namespace", "AWS/EC2"),
                (
                    "IncludeFilters.member.1.MetricNames.member.1",
                    "CPUUtilization",
                ),
            ]),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{put_xml}");
    assert!(put_xml.contains("metric-stream/"));

    let (st_g, got) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "GetMetricStream"), ("Name", &ms_name)]),
        )
        .await;
    assert_eq!(st_g, StatusCode::OK);
    assert_eq!(xml_tag(&got, "State"), Some("running"));
    assert_eq!(xml_tag(&got, "OutputFormat"), Some("json"));
    assert!(got.contains("CPUUtilization"));

    // Update stream to opentelemetry0.7 with ExcludeFilters.
    let (st_u, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricStream"),
                ("Name", &ms_name),
                ("FirehoseArn", fh_arn),
                ("RoleArn", role_arn),
                ("OutputFormat", "opentelemetry0.7"),
                ("ExcludeFilters.member.1.Namespace", "AWS/S3"),
            ]),
        )
        .await;
    assert_eq!(st_u, StatusCode::OK);

    let (_, listed) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "ListMetricStreams")]),
        )
        .await;
    assert!(listed.contains(&ms_name));
    assert!(listed.contains("opentelemetry0.7"));

    let (st_del, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "DeleteMetricStream"), ("Name", &ms_name)]),
        )
        .await;
    assert_eq!(st_del, StatusCode::OK);

    // Get after delete returns 404; re-delete is idempotent.
    let (st_g2, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "GetMetricStream"), ("Name", &ms_name)]),
        )
        .await;
    assert_eq!(st_g2, StatusCode::NOT_FOUND);
    let (st_del2, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "DeleteMetricStream"), ("Name", &ms_name)]),
        )
        .await;
    assert_eq!(st_del2, StatusCode::OK);
}

#[tokio::test]
async fn e2e_1047_cw_tags_on_alarm_inline_and_tag_untag_overwrite() {
    let srv = TestServer::spawn().await;
    let alarm = uid("tag-inline");

    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricAlarm"),
                ("AlarmName", &alarm),
                ("Namespace", "T"),
                ("MetricName", "M"),
                ("Statistic", "Sum"),
                ("Period", "60"),
                ("EvaluationPeriods", "1"),
                ("Threshold", "1"),
                ("ComparisonOperator", "GreaterThanThreshold"),
                ("Tags.member.1.Key", "env"),
                ("Tags.member.1.Value", "dev"),
                ("Tags.member.2.Key", "team"),
                ("Tags.member.2.Value", "core"),
            ]),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let arn = format!("arn:aws:cloudwatch:us-east-1:000000000000:alarm:{alarm}");

    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "TagResource"),
                ("ResourceARN", &arn),
                ("Tags.member.1.Key", "env"),
                ("Tags.member.1.Value", "prod"),
                ("Tags.member.2.Key", "sev"),
                ("Tags.member.2.Value", "p0"),
            ]),
        )
        .await;
    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "UntagResource"),
                ("ResourceARN", &arn),
                ("TagKeys.member.1", "team"),
            ]),
        )
        .await;

    let (_, xml) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "ListTagsForResource"), ("ResourceARN", &arn)]),
        )
        .await;
    assert!(xml.contains("prod"));
    assert!(xml.contains("p0"));
    assert!(!xml.contains("core"));
}

#[tokio::test]
async fn e2e_1048_cw_tags_on_composite_alarm_and_metric_stream() {
    let srv = TestServer::spawn().await;
    let comp = uid("tag-comp");
    let ms = uid("tag-ms");

    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutCompositeAlarm"),
                ("AlarmName", &comp),
                ("AlarmRule", r#"ALARM("a")"#),
                ("Tags.member.1.Key", "kind"),
                ("Tags.member.1.Value", "composite"),
            ]),
        )
        .await;
    let (_, ms_xml) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricStream"),
                ("Name", &ms),
                (
                    "FirehoseArn",
                    "arn:aws:firehose:us-east-1:000000000000:deliverystream/s",
                ),
                ("RoleArn", "arn:aws:iam::000000000000:role/r"),
                ("OutputFormat", "json"),
                ("Tags.member.1.Key", "kind"),
                ("Tags.member.1.Value", "stream"),
            ]),
        )
        .await;
    let ms_arn = xml_tag(&ms_xml, "Arn").unwrap().to_owned();
    let comp_arn = format!("arn:aws:cloudwatch:us-east-1:000000000000:alarm:{comp}");

    let (_, t1) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "ListTagsForResource"),
                ("ResourceARN", &comp_arn),
            ]),
        )
        .await;
    assert!(t1.contains("composite"));
    assert!(!t1.contains("stream"));

    let (_, t2) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "ListTagsForResource"), ("ResourceARN", &ms_arn)]),
        )
        .await;
    assert!(t2.contains("stream"));
    assert!(!t2.contains("composite"));
}

#[tokio::test]
async fn e2e_1049_cw_alarm_dimension_scoped_evaluation_isolation() {
    let srv = TestServer::spawn().await;
    let ns = uid("DimAlarm");
    let alarm = uid("al-prod-only");

    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricAlarm"),
                ("AlarmName", &alarm),
                ("Namespace", &ns),
                ("MetricName", "Latency"),
                ("Statistic", "Average"),
                ("Period", "60"),
                ("EvaluationPeriods", "1"),
                ("Threshold", "100"),
                ("ComparisonOperator", "GreaterThanThreshold"),
                ("Dimensions.member.1.Name", "env"),
                ("Dimensions.member.1.Value", "prod"),
            ]),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Breaching value on env=staging must NOT trip the env=prod alarm.
    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricData"),
                ("Namespace", &ns),
                ("MetricData.member.1.MetricName", "Latency"),
                ("MetricData.member.1.Value", "500"),
                ("MetricData.member.1.Dimensions.member.1.Name", "env"),
                ("MetricData.member.1.Dimensions.member.1.Value", "staging"),
            ]),
        )
        .await;
    assert_eq!(alarm_state(&srv, &alarm).await, "INSUFFICIENT_DATA");

    // Breaching value on env=prod trips it to ALARM.
    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricData"),
                ("Namespace", &ns),
                ("MetricData.member.1.MetricName", "Latency"),
                ("MetricData.member.1.Value", "500"),
                ("MetricData.member.1.Dimensions.member.1.Name", "env"),
                ("MetricData.member.1.Dimensions.member.1.Value", "prod"),
            ]),
        )
        .await;
    assert_eq!(alarm_state(&srv, &alarm).await, "ALARM");
}

#[tokio::test]
async fn e2e_1050_cw_alarm_ok_and_insufficient_data_actions_via_sns_sqs() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    let q_url = sqs
        .create_queue()
        .queue_name(uid("insuff-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let q_arn = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone();

    let (_, top_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreateTopic&Version=2010-03-31&Name={}",
                uid("insuff-top")
            ),
        )
        .await;
    let topic_arn = xml_tag(&top_xml, "TopicArn").unwrap().to_owned();
    let _ = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&Version=2010-03-31&TopicArn={topic_arn}&Protocol=sqs&\
                 Endpoint={q_arn}"
            ),
        )
        .await;

    let alarm = uid("insuff-al");
    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "PutMetricAlarm"),
                ("AlarmName", &alarm),
                ("Namespace", "Notify"),
                ("MetricName", "M"),
                ("Statistic", "Sum"),
                ("Period", "60"),
                ("EvaluationPeriods", "1"),
                ("Threshold", "1"),
                ("ComparisonOperator", "GreaterThanThreshold"),
                ("InsufficientDataActions.member.1", &topic_arn),
                ("OKActions.member.1", &topic_arn),
            ]),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "SetAlarmState"),
                ("AlarmName", &alarm),
                ("StateValue", "INSUFFICIENT_DATA"),
                ("StateReason", "no-data"),
            ]),
        )
        .await;
    let _ = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "SetAlarmState"),
                ("AlarmName", &alarm),
                ("StateValue", "OK"),
                ("StateReason", "recovered"),
            ]),
        )
        .await;

    let mut bodies = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while bodies.len() < 2 && tokio::time::Instant::now() < deadline {
        let rx = sqs
            .receive_message()
            .queue_url(&q_url)
            .max_number_of_messages(10)
            .send()
            .await
            .unwrap();
        for m in rx.messages() {
            if let Some(b) = m.body() {
                bodies.push(b.to_owned());
            }
            if let Some(rh) = m.receipt_handle() {
                let _ = sqs
                    .delete_message()
                    .queue_url(&q_url)
                    .receipt_handle(rh)
                    .send()
                    .await;
            }
        }
        if bodies.len() < 2 {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }
    let joined = bodies.join("\n");
    assert!(joined.contains("INSUFFICIENT_DATA"), "bodies: {joined}");
    assert!(joined.contains("OK"), "bodies: {joined}");
}
