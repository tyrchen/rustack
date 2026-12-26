//! Rustack V7 Architecture Evolution black-box runtime E2E verification suite:
//! - Suite 01 (V7-P0): Chaos Engineering 4.0 (`MetastableOverload` hysteresis collapse,
//!   `StaleConnectionReset` Keep-Alive pool poisoning, `RegionReadOnly`/`RegionBlackout`, and
//!   `rustack chaos explore` deterministic cutpoint explorer).

#![forbid(unsafe_code)]
#![allow(
    clippy::too_many_lines,
    clippy::similar_names,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::assert_is_empty,
    clippy::manual_assert
)]

#[path = "e2e/harness.rs"]
mod harness;

mod e2e_v7_evolution {
    mod suite_01_v7_p0_chaos4_explore;
    mod suite_02_v7_p1_firehose_pipes_appconfig;
    mod suite_03_v7_p2_s3_ddb_lambda_deep;
    mod suite_04_v7_p3_chaos_studio4_telemetry;
}
