//! Orthogonal black-box E2E test suite package 1/5:
//! **DynamoDB + DynamoDB Streams + S3 + CloudFront** (210 tests: `e2e_505` – `e2e_714`).
//!
//! Spawns isolated `rustack` server processes on ephemeral ports and exercises
//! deep DynamoDB expression/index/transaction/PartiQL/Streams semantics, S3
//! conditional headers/ranges/multipart/checksums/versioning/Object Lock/bucket
//! configs, and CloudFront control & data plane behaviors.

#![forbid(unsafe_code)]
#![allow(
    clippy::too_many_lines,
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation,
    clippy::assert_is_empty,
    clippy::similar_names
)]

#[path = "e2e/harness.rs"]
#[allow(
    missing_docs,
    missing_debug_implementations,
    clippy::must_use_candidate
)]
pub mod harness;

mod e2e_data_storage {
    mod suite_01_ddb_condition_matrix;
    mod suite_02_ddb_update_expression_matrix;
    mod suite_03_ddb_query_scan_indexes;
    mod suite_04_ddb_transactions_batch_partiql;
    mod suite_05_ddb_streams_and_lifecycle;
    mod suite_06_s3_conditional_headers_ranges;
    mod suite_07_s3_multipart_checksums_metadata;
    mod suite_08_s3_listing_versioning_lock;
    mod suite_09_s3_bucket_configs_and_lifecycle;
    mod suite_10_cloudfront_control_and_dataplane;
}
