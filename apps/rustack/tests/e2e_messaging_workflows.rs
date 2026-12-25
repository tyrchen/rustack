//! Orthogonal black-box E2E test suite package 2/5 for Rustack:
//! SQS + SNS + EventBridge + SES + Step Functions (210 tests: e2e_715..e2e_924).

#![forbid(unsafe_code)]
#![allow(
    clippy::too_many_lines,
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation,
    clippy::assert_is_empty,
    clippy::similar_names
)]

#[path = "e2e/harness.rs"]
mod harness;

#[path = "e2e_messaging_workflows/suite_01_sqs_standard_protocol_edges.rs"]
mod suite_01_sqs_standard_protocol_edges;
#[path = "e2e_messaging_workflows/suite_02_sqs_batch_fifo_dlq_permissions.rs"]
mod suite_02_sqs_batch_fifo_dlq_permissions;
#[path = "e2e_messaging_workflows/suite_03_sns_topics_subscriptions_delivery.rs"]
mod suite_03_sns_topics_subscriptions_delivery;
#[path = "e2e_messaging_workflows/suite_04_sns_filter_policy_matrix.rs"]
mod suite_04_sns_filter_policy_matrix;
#[path = "e2e_messaging_workflows/suite_05_eventbridge_rules_patterns_matrix.rs"]
mod suite_05_eventbridge_rules_patterns_matrix;
#[path = "e2e_messaging_workflows/suite_06_eventbridge_targets_archives_connections.rs"]
mod suite_06_eventbridge_targets_archives_connections;
#[path = "e2e_messaging_workflows/suite_07_ses_identities_templates_sending.rs"]
mod suite_07_ses_identities_templates_sending;
#[path = "e2e_messaging_workflows/suite_08_ses_config_sets_and_receipt_rules.rs"]
mod suite_08_ses_config_sets_and_receipt_rules;
#[path = "e2e_messaging_workflows/suite_09_sfn_asl_states_and_choices.rs"]
mod suite_09_sfn_asl_states_and_choices;
#[path = "e2e_messaging_workflows/suite_10_sfn_intrinsics_activities_lifecycle.rs"]
mod suite_10_sfn_intrinsics_activities_lifecycle;
