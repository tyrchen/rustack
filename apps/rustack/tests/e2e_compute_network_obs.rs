//! Orthogonal black-box E2E test suite package 3/5 for Rustack:
//! Lambda + Kinesis + CloudWatch Metrics/Alarms/Dashboards + CloudWatch Logs +
//! API Gateway v2 (210 tests: `e2e_925`..`e2e_1134`).

#![forbid(unsafe_code)]
#![allow(
    clippy::too_many_lines,
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation,
    clippy::assert_is_empty,
    clippy::similar_names
)]

#[allow(
    missing_docs,
    missing_debug_implementations,
    clippy::must_use_candidate
)]
#[path = "e2e/harness.rs"]
pub mod harness;

mod e2e_compute_network_obs {
    mod suite_01_lambda_crud_versions_aliases;
    mod suite_02_lambda_urls_layers_permissions_esm;
    mod suite_03_kinesis_streams_shards_records;
    mod suite_04_kinesis_consumers_retention_policies;
    mod suite_05_cloudwatch_metrics_and_math;
    mod suite_06_cloudwatch_alarms_dashboards_extras;
    mod suite_07_logs_groups_streams_events;
    mod suite_08_logs_filters_insights_policies;
    mod suite_09_apigw_v2_http_apis_routing_cors;
    mod suite_10_apigw_v2_authorizers_proxy_websocket;
}
