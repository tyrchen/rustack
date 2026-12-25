//! Suite 05: CloudWatch Metrics, Units, StorageResolution, Weighted Values,
//! StatisticValues, Dimensions, ListMetrics, GetMetricStatistics & GetMetricData
//! (21 tests: e2e_1009..e2e_1029).

use std::time::{SystemTime, UNIX_EPOCH};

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

fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

#[tokio::test]
async fn e2e_1009_cw_put_metric_data_across_standard_units() {
    let srv = TestServer::spawn().await;
    let ns = uid("Units");

    for unit in [
        "Count",
        "Seconds",
        "Milliseconds",
        "Bytes",
        "Percent",
        "None",
    ] {
        let metric = format!("M_{unit}");
        let body = encode_form(&[
            ("Action", "PutMetricData"),
            ("Namespace", &ns),
            ("MetricData.member.1.MetricName", &metric),
            ("MetricData.member.1.Value", "42"),
            ("MetricData.member.1.Unit", unit),
        ]);
        let (st, xml) = srv.form_rpc("monitoring", &body).await;
        assert_eq!(st, StatusCode::OK, "unit {unit}: {xml}");

        let q = encode_form(&[
            ("Action", "GetMetricStatistics"),
            ("Namespace", &ns),
            ("MetricName", &metric),
            ("StartTime", "2020-01-01T00:00:00Z"),
            ("EndTime", "2035-01-01T00:00:00Z"),
            ("Period", "3600"),
            ("Statistics.member.1", "Sum"),
        ]);
        let (st2, resp) = srv.form_rpc("monitoring", &q).await;
        assert_eq!(st2, StatusCode::OK);
        assert_eq!(xml_tag(&resp, "Unit"), Some(unit), "resp: {resp}");
        assert_eq!(xml_tag(&resp, "Sum"), Some("42"));
    }
}

#[tokio::test]
async fn e2e_1010_cw_put_metric_data_storage_resolution_1s_vs_60s() {
    let srv = TestServer::spawn().await;
    let ns = uid("Res");

    for (metric, res, ts) in [
        ("HighRes", "1", "2026-06-01T12:00:01Z"),
        ("HighRes", "1", "2026-06-01T12:00:02Z"),
        ("StdRes", "60", "2026-06-01T12:00:05Z"),
        ("StdRes", "60", "2026-06-01T12:00:45Z"),
    ] {
        let body = encode_form(&[
            ("Action", "PutMetricData"),
            ("Namespace", &ns),
            ("MetricData.member.1.MetricName", metric),
            ("MetricData.member.1.Value", "10"),
            ("MetricData.member.1.StorageResolution", res),
            ("MetricData.member.1.Timestamp", ts),
        ]);
        let (st, xml) = srv.form_rpc("monitoring", &body).await;
        assert_eq!(st, StatusCode::OK, "{xml}");
    }

    let q_hi = encode_form(&[
        ("Action", "GetMetricStatistics"),
        ("Namespace", &ns),
        ("MetricName", "HighRes"),
        ("StartTime", "2026-06-01T12:00:00Z"),
        ("EndTime", "2026-06-01T12:01:00Z"),
        ("Period", "1"),
        ("Statistics.member.1", "Sum"),
    ]);
    let (st1, xml1) = srv.form_rpc("monitoring", &q_hi).await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(xml_all_tags(&xml1, "Sum").len(), 2);

    let q_std = encode_form(&[
        ("Action", "GetMetricStatistics"),
        ("Namespace", &ns),
        ("MetricName", "StdRes"),
        ("StartTime", "2026-06-01T12:00:00Z"),
        ("EndTime", "2026-06-01T12:01:00Z"),
        ("Period", "60"),
        ("Statistics.member.1", "Sum"),
    ]);
    let (st2, xml2) = srv.form_rpc("monitoring", &q_std).await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(xml_tag(&xml2, "Sum"), Some("20"));
}

#[tokio::test]
async fn e2e_1011_cw_put_metric_data_values_and_counts_weighted_set() {
    let srv = TestServer::spawn().await;
    let ns = uid("Weighted");
    let body = encode_form(&[
        ("Action", "PutMetricData"),
        ("Namespace", &ns),
        ("MetricData.member.1.MetricName", "Latency"),
        ("MetricData.member.1.Values.member.1", "10"),
        ("MetricData.member.1.Values.member.2", "20"),
        ("MetricData.member.1.Values.member.3", "50"),
        ("MetricData.member.1.Counts.member.1", "2"),
        ("MetricData.member.1.Counts.member.2", "3"),
        ("MetricData.member.1.Counts.member.3", "5"),
    ]);
    let (st, xml) = srv.form_rpc("monitoring", &body).await;
    assert_eq!(st, StatusCode::OK, "{xml}");

    let q = encode_form(&[
        ("Action", "GetMetricStatistics"),
        ("Namespace", &ns),
        ("MetricName", "Latency"),
        ("StartTime", "2020-01-01T00:00:00Z"),
        ("EndTime", "2035-01-01T00:00:00Z"),
        ("Period", "3600"),
        ("Statistics.member.1", "SampleCount"),
        ("Statistics.member.2", "Sum"),
        ("Statistics.member.3", "Average"),
        ("Statistics.member.4", "Minimum"),
        ("Statistics.member.5", "Maximum"),
    ]);
    let (st2, resp) = srv.form_rpc("monitoring", &q).await;
    assert_eq!(st2, StatusCode::OK);
    // 10*2 + 20*3 + 50*5 = 330, count = 10, avg = 33
    assert_eq!(xml_tag(&resp, "SampleCount"), Some("10"));
    assert_eq!(xml_tag(&resp, "Sum"), Some("330"));
    assert_eq!(xml_tag(&resp, "Average"), Some("33"));
    assert_eq!(xml_tag(&resp, "Minimum"), Some("10"));
    assert_eq!(xml_tag(&resp, "Maximum"), Some("50"));
}

#[tokio::test]
async fn e2e_1012_cw_put_metric_data_statistic_values_multi_merge() {
    let srv = TestServer::spawn().await;
    let ns = uid("StatMerge");

    for (ts, cnt, sum, min, max) in [
        ("2026-06-01T10:00:10Z", "5", "100", "4", "40"),
        ("2026-06-01T10:00:20Z", "15", "300", "2", "80"),
    ] {
        let body = encode_form(&[
            ("Action", "PutMetricData"),
            ("Namespace", &ns),
            ("MetricData.member.1.MetricName", "ReqDur"),
            ("MetricData.member.1.Timestamp", ts),
            ("MetricData.member.1.StatisticValues.SampleCount", cnt),
            ("MetricData.member.1.StatisticValues.Sum", sum),
            ("MetricData.member.1.StatisticValues.Minimum", min),
            ("MetricData.member.1.StatisticValues.Maximum", max),
        ]);
        let (st, xml) = srv.form_rpc("monitoring", &body).await;
        assert_eq!(st, StatusCode::OK, "{xml}");
    }

    let q = encode_form(&[
        ("Action", "GetMetricStatistics"),
        ("Namespace", &ns),
        ("MetricName", "ReqDur"),
        ("StartTime", "2026-06-01T10:00:00Z"),
        ("EndTime", "2026-06-01T10:05:00Z"),
        ("Period", "300"),
        ("Statistics.member.1", "SampleCount"),
        ("Statistics.member.2", "Sum"),
        ("Statistics.member.3", "Average"),
        ("Statistics.member.4", "Minimum"),
        ("Statistics.member.5", "Maximum"),
    ]);
    let (st, resp) = srv.form_rpc("monitoring", &q).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(xml_tag(&resp, "SampleCount"), Some("20"));
    assert_eq!(xml_tag(&resp, "Sum"), Some("400"));
    assert_eq!(xml_tag(&resp, "Average"), Some("20"));
    assert_eq!(xml_tag(&resp, "Minimum"), Some("2"));
    assert_eq!(xml_tag(&resp, "Maximum"), Some("80"));
}

#[tokio::test]
async fn e2e_1013_cw_put_metric_data_incomplete_statistic_values_rejected() {
    let srv = TestServer::spawn().await;
    let body = encode_form(&[
        ("Action", "PutMetricData"),
        ("Namespace", "BadStat"),
        ("MetricData.member.1.MetricName", "Broken"),
        ("MetricData.member.1.StatisticValues.SampleCount", "5"),
        ("MetricData.member.1.StatisticValues.Sum", "10"),
        ("MetricData.member.1.StatisticValues.Minimum", "1"),
    ]);
    let (st, xml) = srv.form_rpc("monitoring", &body).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "expected 400: {xml}");
}

#[tokio::test]
async fn e2e_1014_cw_multi_dimension_order_independence_and_isolation() {
    let srv = TestServer::spawn().await;
    let ns = uid("Dims");

    // Put with (env=prod, svc=api) then reversed (svc=api, env=prod).
    let b1 = encode_form(&[
        ("Action", "PutMetricData"),
        ("Namespace", &ns),
        ("MetricData.member.1.MetricName", "Hits"),
        ("MetricData.member.1.Value", "7"),
        ("MetricData.member.1.Dimensions.member.1.Name", "env"),
        ("MetricData.member.1.Dimensions.member.1.Value", "prod"),
        ("MetricData.member.1.Dimensions.member.2.Name", "svc"),
        ("MetricData.member.1.Dimensions.member.2.Value", "api"),
    ]);
    let b2 = encode_form(&[
        ("Action", "PutMetricData"),
        ("Namespace", &ns),
        ("MetricData.member.1.MetricName", "Hits"),
        ("MetricData.member.1.Value", "13"),
        ("MetricData.member.1.Dimensions.member.1.Name", "svc"),
        ("MetricData.member.1.Dimensions.member.1.Value", "api"),
        ("MetricData.member.1.Dimensions.member.2.Name", "env"),
        ("MetricData.member.1.Dimensions.member.2.Value", "prod"),
    ]);
    // Different dimension value must stay isolated.
    let b3 = encode_form(&[
        ("Action", "PutMetricData"),
        ("Namespace", &ns),
        ("MetricData.member.1.MetricName", "Hits"),
        ("MetricData.member.1.Value", "999"),
        ("MetricData.member.1.Dimensions.member.1.Name", "env"),
        ("MetricData.member.1.Dimensions.member.1.Value", "staging"),
        ("MetricData.member.1.Dimensions.member.2.Name", "svc"),
        ("MetricData.member.1.Dimensions.member.2.Value", "api"),
    ]);
    for b in [&b1, &b2, &b3] {
        let (st, _) = srv.form_rpc("monitoring", b).await;
        assert_eq!(st, StatusCode::OK);
    }

    let q = encode_form(&[
        ("Action", "GetMetricStatistics"),
        ("Namespace", &ns),
        ("MetricName", "Hits"),
        ("Dimensions.member.1.Name", "env"),
        ("Dimensions.member.1.Value", "prod"),
        ("Dimensions.member.2.Name", "svc"),
        ("Dimensions.member.2.Value", "api"),
        ("StartTime", "2020-01-01T00:00:00Z"),
        ("EndTime", "2035-01-01T00:00:00Z"),
        ("Period", "3600"),
        ("Statistics.member.1", "Sum"),
    ]);
    let (st, resp) = srv.form_rpc("monitoring", &q).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(xml_tag(&resp, "Sum"), Some("20"));
}

#[tokio::test]
async fn e2e_1015_cw_list_metrics_filter_namespace_name_and_dimensions() {
    let srv = TestServer::spawn().await;
    let ns1 = uid("LM1");
    let ns2 = uid("LM2");

    for (ns, mn, dk, dv) in [
        (&ns1, "CPU", "host", "h1"),
        (&ns1, "CPU", "host", "h2"),
        (&ns1, "Mem", "host", "h1"),
        (&ns2, "CPU", "host", "h1"),
    ] {
        let b = encode_form(&[
            ("Action", "PutMetricData"),
            ("Namespace", ns),
            ("MetricData.member.1.MetricName", mn),
            ("MetricData.member.1.Value", "1"),
            ("MetricData.member.1.Dimensions.member.1.Name", dk),
            ("MetricData.member.1.Dimensions.member.1.Value", dv),
        ]);
        let (st, _) = srv.form_rpc("monitoring", &b).await;
        assert_eq!(st, StatusCode::OK);
    }

    // Filter by namespace only -> 3 metrics.
    let (_, r_ns) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "ListMetrics"), ("Namespace", &ns1)]),
        )
        .await;
    assert_eq!(xml_all_tags(&r_ns, "MetricName").len(), 3);

    // Filter by namespace + metric name -> 2 metrics.
    let (_, r_mn) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "ListMetrics"),
                ("Namespace", &ns1),
                ("MetricName", "CPU"),
            ]),
        )
        .await;
    assert_eq!(xml_all_tags(&r_mn, "MetricName").len(), 2);

    // Filter by namespace + dimension name & value -> 2 metrics (CPU + Mem on h1).
    let (_, r_dim) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "ListMetrics"),
                ("Namespace", &ns1),
                ("Dimensions.member.1.Name", "host"),
                ("Dimensions.member.1.Value", "h1"),
            ]),
        )
        .await;
    assert_eq!(xml_all_tags(&r_dim, "MetricName").len(), 2);
}

#[tokio::test]
async fn e2e_1016_cw_list_metrics_recently_active_pt3h_filter() {
    let srv = TestServer::spawn().await;
    let ns = uid("Recent");
    let now = now_epoch_secs();
    let old_ts = (now - 5 * 3600).to_string();
    let fresh_ts = now.to_string();

    for (name, ts) in [
        ("StaleMetric", old_ts.as_str()),
        ("FreshMetric", fresh_ts.as_str()),
    ] {
        let b = encode_form(&[
            ("Action", "PutMetricData"),
            ("Namespace", &ns),
            ("MetricData.member.1.MetricName", name),
            ("MetricData.member.1.Value", "1"),
            ("MetricData.member.1.Timestamp", ts),
        ]);
        let (st, _) = srv.form_rpc("monitoring", &b).await;
        assert_eq!(st, StatusCode::OK);
    }

    let (st, resp) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[
                ("Action", "ListMetrics"),
                ("Namespace", &ns),
                ("RecentlyActive", "PT3H"),
            ]),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(resp.contains("FreshMetric"), "resp: {resp}");
    assert!(!resp.contains("StaleMetric"), "resp: {resp}");
}

#[tokio::test]
async fn e2e_1017_cw_get_metric_statistics_all_five_statistics() {
    let srv = TestServer::spawn().await;
    let ns = uid("AllStats");

    for v in ["5", "15", "25", "35"] {
        let b = encode_form(&[
            ("Action", "PutMetricData"),
            ("Namespace", &ns),
            ("MetricData.member.1.MetricName", "Batch"),
            ("MetricData.member.1.Value", v),
            ("MetricData.member.1.Timestamp", "2026-06-01T08:00:30Z"),
        ]);
        let (st, _) = srv.form_rpc("monitoring", &b).await;
        assert_eq!(st, StatusCode::OK);
    }

    let q_all = encode_form(&[
        ("Action", "GetMetricStatistics"),
        ("Namespace", &ns),
        ("MetricName", "Batch"),
        ("StartTime", "2026-06-01T08:00:00Z"),
        ("EndTime", "2026-06-01T08:05:00Z"),
        ("Period", "300"),
        ("Statistics.member.1", "Sum"),
        ("Statistics.member.2", "Average"),
        ("Statistics.member.3", "Minimum"),
        ("Statistics.member.4", "Maximum"),
        ("Statistics.member.5", "SampleCount"),
    ]);
    let (st, resp) = srv.form_rpc("monitoring", &q_all).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(xml_tag(&resp, "Sum"), Some("80"));
    assert_eq!(xml_tag(&resp, "Average"), Some("20"));
    assert_eq!(xml_tag(&resp, "Minimum"), Some("5"));
    assert_eq!(xml_tag(&resp, "Maximum"), Some("35"));
    assert_eq!(xml_tag(&resp, "SampleCount"), Some("4"));

    // Requesting only Maximum must omit Sum/Average/Minimum/SampleCount.
    let q_one = encode_form(&[
        ("Action", "GetMetricStatistics"),
        ("Namespace", &ns),
        ("MetricName", "Batch"),
        ("StartTime", "2026-06-01T08:00:00Z"),
        ("EndTime", "2026-06-01T08:05:00Z"),
        ("Period", "300"),
        ("Statistics.member.1", "Maximum"),
    ]);
    let (_, resp1) = srv.form_rpc("monitoring", &q_one).await;
    assert_eq!(xml_tag(&resp1, "Maximum"), Some("35"));
    assert_eq!(xml_tag(&resp1, "Sum"), None);
    assert_eq!(xml_tag(&resp1, "Minimum"), None);
}

#[tokio::test]
async fn e2e_1018_cw_get_metric_statistics_period_bucketing_multi_buckets() {
    let srv = TestServer::spawn().await;
    let ns = uid("Buckets");

    for (ts, v) in [
        ("2026-06-01T00:01:00Z", "10"),
        ("2026-06-01T00:06:00Z", "20"),
        ("2026-06-01T00:11:00Z", "30"),
    ] {
        let b = encode_form(&[
            ("Action", "PutMetricData"),
            ("Namespace", &ns),
            ("MetricData.member.1.MetricName", "Flow"),
            ("MetricData.member.1.Value", v),
            ("MetricData.member.1.Timestamp", ts),
        ]);
        let (st, _) = srv.form_rpc("monitoring", &b).await;
        assert_eq!(st, StatusCode::OK);
    }

    let q_300 = encode_form(&[
        ("Action", "GetMetricStatistics"),
        ("Namespace", &ns),
        ("MetricName", "Flow"),
        ("StartTime", "2026-06-01T00:00:00Z"),
        ("EndTime", "2026-06-01T00:15:00Z"),
        ("Period", "300"),
        ("Statistics.member.1", "Sum"),
    ]);
    let (_, r300) = srv.form_rpc("monitoring", &q_300).await;
    assert_eq!(xml_all_tags(&r300, "Sum"), vec!["10", "20", "30"]);

    let q_900 = encode_form(&[
        ("Action", "GetMetricStatistics"),
        ("Namespace", &ns),
        ("MetricName", "Flow"),
        ("StartTime", "2026-06-01T00:00:00Z"),
        ("EndTime", "2026-06-01T00:15:00Z"),
        ("Period", "900"),
        ("Statistics.member.1", "Sum"),
    ]);
    let (_, r900) = srv.form_rpc("monitoring", &q_900).await;
    assert_eq!(xml_all_tags(&r900, "Sum"), vec!["60"]);
}

#[tokio::test]
async fn e2e_1019_cw_get_metric_statistics_time_window_start_inclusive_end_exclusive() {
    let srv = TestServer::spawn().await;
    let ns = uid("Window");

    for (ts, v) in [
        ("2026-06-01T01:00:00Z", "1"),
        ("2026-06-01T01:01:00Z", "2"),
        ("2026-06-01T01:02:00Z", "4"),
    ] {
        let b = encode_form(&[
            ("Action", "PutMetricData"),
            ("Namespace", &ns),
            ("MetricData.member.1.MetricName", "Win"),
            ("MetricData.member.1.Value", v),
            ("MetricData.member.1.Timestamp", ts),
        ]);
        let (st, _) = srv.form_rpc("monitoring", &b).await;
        assert_eq!(st, StatusCode::OK);
    }

    // [01:00, 01:02) includes t0 (1) and t1 (2), excludes t2 (4).
    let q = encode_form(&[
        ("Action", "GetMetricStatistics"),
        ("Namespace", &ns),
        ("MetricName", "Win"),
        ("StartTime", "2026-06-01T01:00:00Z"),
        ("EndTime", "2026-06-01T01:02:00Z"),
        ("Period", "300"),
        ("Statistics.member.1", "Sum"),
    ]);
    let (_, resp) = srv.form_rpc("monitoring", &q).await;
    assert_eq!(xml_tag(&resp, "Sum"), Some("3"));

    // Disjoint window returns empty datapoints.
    let q_empty = encode_form(&[
        ("Action", "GetMetricStatistics"),
        ("Namespace", &ns),
        ("MetricName", "Win"),
        ("StartTime", "2026-06-02T00:00:00Z"),
        ("EndTime", "2026-06-02T01:00:00Z"),
        ("Period", "300"),
        ("Statistics.member.1", "Sum"),
    ]);
    let (st_e, resp_e) = srv.form_rpc("monitoring", &q_empty).await;
    assert_eq!(st_e, StatusCode::OK);
    assert!(xml_all_tags(&resp_e, "Sum").is_empty());
}

#[tokio::test]
async fn e2e_1020_cw_get_metric_statistics_empty_statistics_and_invalid_namespace() {
    let srv = TestServer::spawn().await;

    let q_no_stat = encode_form(&[
        ("Action", "GetMetricStatistics"),
        ("Namespace", "MyNs"),
        ("MetricName", "M"),
        ("StartTime", "2026-06-01T00:00:00Z"),
        ("EndTime", "2026-06-01T01:00:00Z"),
        ("Period", "60"),
    ]);
    let (st1, _) = srv.form_rpc("monitoring", &q_no_stat).await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);

    let q_bad_ns = encode_form(&[
        ("Action", "PutMetricData"),
        ("Namespace", ":bad"),
        ("MetricData.member.1.MetricName", "M"),
        ("MetricData.member.1.Value", "1"),
    ]);
    let (st2, _) = srv.form_rpc("monitoring", &q_bad_ns).await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1021_cw_get_metric_data_multi_query_different_stats() {
    let srv = TestServer::spawn().await;
    let ns = uid("GMDMulti");

    for v in ["4", "8", "12"] {
        let b = encode_form(&[
            ("Action", "PutMetricData"),
            ("Namespace", &ns),
            ("MetricData.member.1.MetricName", "Score"),
            ("MetricData.member.1.Value", v),
            ("MetricData.member.1.Timestamp", "2026-06-01T04:00:10Z"),
        ]);
        let (st, _) = srv.form_rpc("monitoring", &b).await;
        assert_eq!(st, StatusCode::OK);
    }

    let q = encode_form(&[
        ("Action", "GetMetricData"),
        ("StartTime", "2026-06-01T04:00:00Z"),
        ("EndTime", "2026-06-01T04:05:00Z"),
        ("MetricDataQueries.member.1.Id", "q_sum"),
        (
            "MetricDataQueries.member.1.MetricStat.Metric.Namespace",
            &ns,
        ),
        (
            "MetricDataQueries.member.1.MetricStat.Metric.MetricName",
            "Score",
        ),
        ("MetricDataQueries.member.1.MetricStat.Period", "300"),
        ("MetricDataQueries.member.1.MetricStat.Stat", "Sum"),
        ("MetricDataQueries.member.2.Id", "q_avg"),
        (
            "MetricDataQueries.member.2.MetricStat.Metric.Namespace",
            &ns,
        ),
        (
            "MetricDataQueries.member.2.MetricStat.Metric.MetricName",
            "Score",
        ),
        ("MetricDataQueries.member.2.MetricStat.Period", "300"),
        ("MetricDataQueries.member.2.MetricStat.Stat", "Average"),
        ("MetricDataQueries.member.3.Id", "q_min"),
        (
            "MetricDataQueries.member.3.MetricStat.Metric.Namespace",
            &ns,
        ),
        (
            "MetricDataQueries.member.3.MetricStat.Metric.MetricName",
            "Score",
        ),
        ("MetricDataQueries.member.3.MetricStat.Period", "300"),
        ("MetricDataQueries.member.3.MetricStat.Stat", "Minimum"),
        ("MetricDataQueries.member.4.Id", "q_max"),
        (
            "MetricDataQueries.member.4.MetricStat.Metric.Namespace",
            &ns,
        ),
        (
            "MetricDataQueries.member.4.MetricStat.Metric.MetricName",
            "Score",
        ),
        ("MetricDataQueries.member.4.MetricStat.Period", "300"),
        ("MetricDataQueries.member.4.MetricStat.Stat", "Maximum"),
    ]);
    let (st, resp) = srv.form_rpc("monitoring", &q).await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(
        xml_all_tags(&resp, "Id"),
        vec!["q_sum", "q_avg", "q_min", "q_max"]
    );
    assert!(resp.contains("<Values><member>24</member></Values>"));
    assert!(resp.contains("<Values><member>8</member></Values>"));
    assert!(resp.contains("<Values><member>4</member></Values>"));
    assert!(resp.contains("<Values><member>12</member></Values>"));
}

#[tokio::test]
async fn e2e_1022_cw_get_metric_data_custom_label_and_return_data_false() {
    let srv = TestServer::spawn().await;
    let ns = uid("GMDLbl");
    let b = encode_form(&[
        ("Action", "PutMetricData"),
        ("Namespace", &ns),
        ("MetricData.member.1.MetricName", "Req"),
        ("MetricData.member.1.Value", "77"),
        ("MetricData.member.1.Timestamp", "2026-06-01T05:00:00Z"),
    ]);
    let (st, _) = srv.form_rpc("monitoring", &b).await;
    assert_eq!(st, StatusCode::OK);

    let q = encode_form(&[
        ("Action", "GetMetricData"),
        ("StartTime", "2026-06-01T05:00:00Z"),
        ("EndTime", "2026-06-01T05:05:00Z"),
        ("MetricDataQueries.member.1.Id", "hidden"),
        ("MetricDataQueries.member.1.ReturnData", "false"),
        (
            "MetricDataQueries.member.1.MetricStat.Metric.Namespace",
            &ns,
        ),
        (
            "MetricDataQueries.member.1.MetricStat.Metric.MetricName",
            "Req",
        ),
        ("MetricDataQueries.member.1.MetricStat.Period", "300"),
        ("MetricDataQueries.member.1.MetricStat.Stat", "Sum"),
        ("MetricDataQueries.member.2.Id", "visible"),
        ("MetricDataQueries.member.2.Label", "Total Requests"),
        ("MetricDataQueries.member.2.ReturnData", "true"),
        (
            "MetricDataQueries.member.2.MetricStat.Metric.Namespace",
            &ns,
        ),
        (
            "MetricDataQueries.member.2.MetricStat.Metric.MetricName",
            "Req",
        ),
        ("MetricDataQueries.member.2.MetricStat.Period", "300"),
        ("MetricDataQueries.member.2.MetricStat.Stat", "Sum"),
    ]);
    let (st2, resp) = srv.form_rpc("monitoring", &q).await;
    assert_eq!(st2, StatusCode::OK, "{resp}");
    assert_eq!(xml_all_tags(&resp, "Id"), vec!["visible"]);
    assert_eq!(xml_tag(&resp, "Label"), Some("Total Requests"));
    assert!(resp.contains("77"));
}

#[tokio::test]
async fn e2e_1023_cw_get_metric_data_dimension_filtered_metric_stat() {
    let srv = TestServer::spawn().await;
    let ns = uid("GMDDim");

    for (region, val) in [("us", "11"), ("eu", "22")] {
        let b = encode_form(&[
            ("Action", "PutMetricData"),
            ("Namespace", &ns),
            ("MetricData.member.1.MetricName", "Traffic"),
            ("MetricData.member.1.Value", val),
            ("MetricData.member.1.Timestamp", "2026-06-01T06:00:00Z"),
            ("MetricData.member.1.Dimensions.member.1.Name", "region"),
            ("MetricData.member.1.Dimensions.member.1.Value", region),
        ]);
        let (st, _) = srv.form_rpc("monitoring", &b).await;
        assert_eq!(st, StatusCode::OK);
    }

    let q = encode_form(&[
        ("Action", "GetMetricData"),
        ("StartTime", "2026-06-01T06:00:00Z"),
        ("EndTime", "2026-06-01T06:05:00Z"),
        ("MetricDataQueries.member.1.Id", "us_q"),
        (
            "MetricDataQueries.member.1.MetricStat.Metric.Namespace",
            &ns,
        ),
        (
            "MetricDataQueries.member.1.MetricStat.Metric.MetricName",
            "Traffic",
        ),
        (
            "MetricDataQueries.member.1.MetricStat.Metric.Dimensions.member.1.Name",
            "region",
        ),
        (
            "MetricDataQueries.member.1.MetricStat.Metric.Dimensions.member.1.Value",
            "us",
        ),
        ("MetricDataQueries.member.1.MetricStat.Period", "300"),
        ("MetricDataQueries.member.1.MetricStat.Stat", "Sum"),
        ("MetricDataQueries.member.2.Id", "eu_q"),
        (
            "MetricDataQueries.member.2.MetricStat.Metric.Namespace",
            &ns,
        ),
        (
            "MetricDataQueries.member.2.MetricStat.Metric.MetricName",
            "Traffic",
        ),
        (
            "MetricDataQueries.member.2.MetricStat.Metric.Dimensions.member.1.Name",
            "region",
        ),
        (
            "MetricDataQueries.member.2.MetricStat.Metric.Dimensions.member.1.Value",
            "eu",
        ),
        ("MetricDataQueries.member.2.MetricStat.Period", "300"),
        ("MetricDataQueries.member.2.MetricStat.Stat", "Sum"),
    ]);
    let (st, resp) = srv.form_rpc("monitoring", &q).await;
    assert_eq!(st, StatusCode::OK);
    assert!(resp.contains("<Values><member>11</member></Values>"));
    assert!(resp.contains("<Values><member>22</member></Values>"));
}

#[tokio::test]
async fn e2e_1024_cw_get_metric_data_missing_metric_returns_empty_complete() {
    let srv = TestServer::spawn().await;
    let q = encode_form(&[
        ("Action", "GetMetricData"),
        ("StartTime", "2026-06-01T00:00:00Z"),
        ("EndTime", "2026-06-01T01:00:00Z"),
        ("MetricDataQueries.member.1.Id", "ghost"),
        (
            "MetricDataQueries.member.1.MetricStat.Metric.Namespace",
            "NoSuchNs",
        ),
        (
            "MetricDataQueries.member.1.MetricStat.Metric.MetricName",
            "NoSuchMetric",
        ),
        ("MetricDataQueries.member.1.MetricStat.Period", "60"),
        ("MetricDataQueries.member.1.MetricStat.Stat", "Average"),
    ]);
    let (st, resp) = srv.form_rpc("monitoring", &q).await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(xml_tag(&resp, "Id"), Some("ghost"));
    assert_eq!(xml_tag(&resp, "StatusCode"), Some("Complete"));
    assert!(!resp.contains("<Values>"));
}

#[tokio::test]
async fn e2e_1025_cw_get_metric_data_expression_rejected_with_clear_error() {
    let srv = TestServer::spawn().await;
    let q = encode_form(&[
        ("Action", "GetMetricData"),
        ("StartTime", "2026-06-01T00:00:00Z"),
        ("EndTime", "2026-06-01T01:00:00Z"),
        ("MetricDataQueries.member.1.Id", "e1"),
        ("MetricDataQueries.member.1.Expression", "m1 + m2"),
    ]);
    let (st, resp) = srv.form_rpc("monitoring", &q).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "expected 400: {resp}");
    assert!(resp.contains("InvalidParameterValue"));
}

#[tokio::test]
async fn e2e_1026_cw_get_metric_data_multi_bucket_timestamps_and_values() {
    let srv = TestServer::spawn().await;
    let ns = uid("GMDSeries");

    for (ts, v) in [
        ("2026-06-01T09:00:10Z", "3"),
        ("2026-06-01T09:01:10Z", "6"),
        ("2026-06-01T09:02:10Z", "9"),
    ] {
        let b = encode_form(&[
            ("Action", "PutMetricData"),
            ("Namespace", &ns),
            ("MetricData.member.1.MetricName", "Series"),
            ("MetricData.member.1.Value", v),
            ("MetricData.member.1.Timestamp", ts),
        ]);
        let (st, _) = srv.form_rpc("monitoring", &b).await;
        assert_eq!(st, StatusCode::OK);
    }

    let q = encode_form(&[
        ("Action", "GetMetricData"),
        ("StartTime", "2026-06-01T09:00:00Z"),
        ("EndTime", "2026-06-01T09:03:00Z"),
        ("MetricDataQueries.member.1.Id", "s1"),
        (
            "MetricDataQueries.member.1.MetricStat.Metric.Namespace",
            &ns,
        ),
        (
            "MetricDataQueries.member.1.MetricStat.Metric.MetricName",
            "Series",
        ),
        ("MetricDataQueries.member.1.MetricStat.Period", "60"),
        ("MetricDataQueries.member.1.MetricStat.Stat", "Sum"),
    ]);
    let (st, resp) = srv.form_rpc("monitoring", &q).await;
    assert_eq!(st, StatusCode::OK);
    let ts_block = xml_tag(&resp, "Timestamps").unwrap();
    assert_eq!(xml_all_tags(ts_block, "member").len(), 3);
    let val_block = xml_tag(&resp, "Values").unwrap();
    assert_eq!(xml_all_tags(val_block, "member"), vec!["3", "6", "9"]);
}

#[tokio::test]
async fn e2e_1027_cw_put_metric_data_batch_multiple_datums_single_request() {
    let srv = TestServer::spawn().await;
    let ns = uid("Batch5");
    let body = encode_form(&[
        ("Action", "PutMetricData"),
        ("Namespace", &ns),
        ("MetricData.member.1.MetricName", "M1"),
        ("MetricData.member.1.Value", "1"),
        ("MetricData.member.2.MetricName", "M2"),
        ("MetricData.member.2.Value", "2"),
        ("MetricData.member.3.MetricName", "M3"),
        ("MetricData.member.3.Value", "3"),
        ("MetricData.member.4.MetricName", "M4"),
        ("MetricData.member.4.Value", "4"),
        ("MetricData.member.5.MetricName", "M5"),
        ("MetricData.member.5.Value", "5"),
    ]);
    let (st, _) = srv.form_rpc("monitoring", &body).await;
    assert_eq!(st, StatusCode::OK);

    let (_, list) = srv
        .form_rpc(
            "monitoring",
            &encode_form(&[("Action", "ListMetrics"), ("Namespace", &ns)]),
        )
        .await;
    assert_eq!(xml_all_tags(&list, "MetricName").len(), 5);
}

#[tokio::test]
async fn e2e_1028_cw_negative_and_fractional_floating_point_values() {
    let srv = TestServer::spawn().await;
    let ns = uid("Float");

    for v in ["-12.5", "0.0", "37.5"] {
        let b = encode_form(&[
            ("Action", "PutMetricData"),
            ("Namespace", &ns),
            ("MetricData.member.1.MetricName", "TempDelta"),
            ("MetricData.member.1.Value", v),
            ("MetricData.member.1.Timestamp", "2026-06-01T11:00:05Z"),
        ]);
        let (st, _) = srv.form_rpc("monitoring", &b).await;
        assert_eq!(st, StatusCode::OK);
    }

    let q = encode_form(&[
        ("Action", "GetMetricStatistics"),
        ("Namespace", &ns),
        ("MetricName", "TempDelta"),
        ("StartTime", "2026-06-01T11:00:00Z"),
        ("EndTime", "2026-06-01T11:05:00Z"),
        ("Period", "300"),
        ("Statistics.member.1", "Sum"),
        ("Statistics.member.2", "Minimum"),
        ("Statistics.member.3", "Maximum"),
        ("Statistics.member.4", "SampleCount"),
    ]);
    let (st, resp) = srv.form_rpc("monitoring", &q).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(xml_tag(&resp, "Sum"), Some("25"));
    assert_eq!(xml_tag(&resp, "Minimum"), Some("-12.5"));
    assert_eq!(xml_tag(&resp, "Maximum"), Some("37.5"));
    assert_eq!(xml_tag(&resp, "SampleCount"), Some("3"));
}

#[tokio::test]
async fn e2e_1029_cw_put_metric_data_mixed_value_and_values_counts_same_bucket() {
    let srv = TestServer::spawn().await;
    let ns = uid("Mixed");

    // Scalar value: 5 (count 1, sum 5)
    let b1 = encode_form(&[
        ("Action", "PutMetricData"),
        ("Namespace", &ns),
        ("MetricData.member.1.MetricName", "Comb"),
        ("MetricData.member.1.Value", "5"),
        ("MetricData.member.1.Timestamp", "2026-06-01T13:00:05Z"),
    ]);
    // Weighted values: 10*2 + 20*1 = 40 (count 3, sum 40)
    let b2 = encode_form(&[
        ("Action", "PutMetricData"),
        ("Namespace", &ns),
        ("MetricData.member.1.MetricName", "Comb"),
        ("MetricData.member.1.Values.member.1", "10"),
        ("MetricData.member.1.Values.member.2", "20"),
        ("MetricData.member.1.Counts.member.1", "2"),
        ("MetricData.member.1.Counts.member.2", "1"),
        ("MetricData.member.1.Timestamp", "2026-06-01T13:00:10Z"),
    ]);
    // StatisticValues: count 6, sum 155, min 1, max 50
    let b3 = encode_form(&[
        ("Action", "PutMetricData"),
        ("Namespace", &ns),
        ("MetricData.member.1.MetricName", "Comb"),
        ("MetricData.member.1.StatisticValues.SampleCount", "6"),
        ("MetricData.member.1.StatisticValues.Sum", "155"),
        ("MetricData.member.1.StatisticValues.Minimum", "1"),
        ("MetricData.member.1.StatisticValues.Maximum", "50"),
        ("MetricData.member.1.Timestamp", "2026-06-01T13:00:15Z"),
    ]);
    for b in [&b1, &b2, &b3] {
        let (st, _) = srv.form_rpc("monitoring", b).await;
        assert_eq!(st, StatusCode::OK);
    }

    let q = encode_form(&[
        ("Action", "GetMetricStatistics"),
        ("Namespace", &ns),
        ("MetricName", "Comb"),
        ("StartTime", "2026-06-01T13:00:00Z"),
        ("EndTime", "2026-06-01T13:05:00Z"),
        ("Period", "300"),
        ("Statistics.member.1", "SampleCount"),
        ("Statistics.member.2", "Sum"),
        ("Statistics.member.3", "Average"),
        ("Statistics.member.4", "Minimum"),
        ("Statistics.member.5", "Maximum"),
    ]);
    let (st, resp) = srv.form_rpc("monitoring", &q).await;
    assert_eq!(st, StatusCode::OK);
    // Total count = 1 + 3 + 6 = 10, sum = 5 + 40 + 155 = 200, avg = 20, min = 1, max = 50
    assert_eq!(xml_tag(&resp, "SampleCount"), Some("10"));
    assert_eq!(xml_tag(&resp, "Sum"), Some("200"));
    assert_eq!(xml_tag(&resp, "Average"), Some("20"));
    assert_eq!(xml_tag(&resp, "Minimum"), Some("1"));
    assert_eq!(xml_tag(&resp, "Maximum"), Some("50"));
}
