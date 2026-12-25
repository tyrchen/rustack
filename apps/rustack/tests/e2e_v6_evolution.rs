//! Rustack V6 Architecture Evolution black-box runtime E2E verification suite:
//! - Suite 01 (V6-P0): Chaos Engineering 3.0 (Incident Waveforms, Cascading DependencyOutage, SQS
//!   PoisonPill & LeaseExpiryRace), full `SimClock` unification (SNS FIFO dedup, KMS
//!   PendingDeletion expiry), and `rustack gameday`.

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

mod e2e_v6_evolution {
    mod suite_01_v6_p0_chaos3_simclock_gameday;
    mod suite_02_v6_p1_apigw_s3_ddb_dlq;
    mod suite_03_v6_p2_bedrock_agent_guardrails;
}
