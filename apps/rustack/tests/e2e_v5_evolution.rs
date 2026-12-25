//! V5 Architecture Evolution orthogonal black-box end-to-end tests.
//!
//! Verifies semantic Chaos 2.0 (`PostExecution`, `StaleRead`, `ClockSkew`,
//! `SqsReorder`, Resilience Scorecard), deep security & parity fixes (V5-P1),
//! AWS FIS / EventBridge Scheduler / Lambda Function URL data plane (V5-P2),
//! and DynamoDB expression compilation cache + Bedrock Runtime (V5-P3).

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

mod e2e_v5_evolution {
    mod suite_01_chaos_v2_semantic;
    mod suite_02_v5_p1_security_parity;
    mod suite_03_v5_p2_fis_scheduler_fnurl;
    mod suite_04_v5_p3_perf_cache_bedrock;
}
