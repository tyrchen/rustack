//! Comprehensive, orthogonal black-box end-to-end test suite for Rustack.
//!
//! Spawns real isolated `rustack` server binaries on ephemeral ports and
//! exercises all core AWS services, cross-service event meshes, deterministic
//! `SimClock` & chaos controls, cryptographic auth/KMS boundaries, PartiQL,
//! Step Functions optimized integrations, and CLI tooling (252 orthogonal tests).

#![forbid(unsafe_code)]
#![allow(
    clippy::too_many_lines,
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation,
    clippy::assert_is_empty,
    clippy::similar_names
)]

mod e2e {
    pub mod harness;
    mod suite_01_dynamodb;
    mod suite_02_s3;
    mod suite_03_messaging;
    mod suite_04_compute_obs;
    mod suite_05_workflows;
    mod suite_06_identity_crypto;
    mod suite_07_control_cli;
    mod suite_08_dynamodb_deep;
    mod suite_09_s3_cloudfront_deep;
    mod suite_10_messaging_deep;
    mod suite_11_compute_workflows_deep;
    mod suite_12_identity_gateway_crypto_deep;
    mod suite_13_chaos_physics_control_deep;
    mod suite_14_dynamodb_advanced_edges;
    mod suite_15_s3_advanced_edges;
    mod suite_16_sqs_sns_eb_ses_deep;
    mod suite_17_lambda_kinesis_obs_deep;
    mod suite_18_stepfunctions_deep;
    mod suite_19_cognito_apigw_deep;
    mod suite_20_kms_ssm_secrets_iam_sts_deep;
    mod suite_21_control_plane_cross_service_mesh;
}
