//! Rustack V6 Architecture Evolution black-box runtime E2E verification suite:
//! - Suite 01 (V6-P0): Chaos Engineering 3.0 (Incident Waveforms, Cascading DependencyOutage, SQS
//!   PoisonPill & LeaseExpiryRace), full `SimClock` unification (SNS FIFO dedup, KMS
//!   PendingDeletion expiry), and `rustack gameday`.
//! - Suite 02 (V6-P1): API Gateway REST API v1 control/data plane & lifecycle closure, S3
//!   `GetObject`/`HeadObject(partNumber)` slicing, DynamoDB Backup/Restore & PITR.
//! - Suite 03 (V6-P2): Bedrock 2.0 Tool Calling, Agent Chaos, and `ApplyGuardrail`.
//! - Suite 04 (V6-P3): DynamoDB hot-partition physics & `/_rustack/physics/hot-partitions`, SQS
//!   PoisonPill -> DLQ -> `StartMessageMoveTask` redrive, and Chaos Studio Inspector UI.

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
    mod suite_04_v6_p3_hot_partitions_chaos_studio;
}
