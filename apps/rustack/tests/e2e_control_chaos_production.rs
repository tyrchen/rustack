//! Orthogonal black-box E2E test suite package 5/5 for Rustack:
//! Control Plane, Chaos, Physics, FinOps, Snapshots, Multi-Tenant, Lifecycle,
//! Concurrency, SimClock, CLI & Production Architectures (210 tests: e2e_1345..=e2e_1554).

#![forbid(unsafe_code)]
#![allow(
    clippy::too_many_lines,
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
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

#[path = "e2e_control_chaos_production/suite_01_control_plane_introspection_and_browse.rs"]
mod suite_01_control_plane_introspection_and_browse;
#[path = "e2e_control_chaos_production/suite_02_metrics_traces_recorder_repro.rs"]
mod suite_02_metrics_traces_recorder_repro;
#[path = "e2e_control_chaos_production/suite_03_auth_tokens_security_and_tls.rs"]
mod suite_03_auth_tokens_security_and_tls;
#[path = "e2e_control_chaos_production/suite_04_chaos_fault_matrix_exhaustive.rs"]
mod suite_04_chaos_fault_matrix_exhaustive;
#[path = "e2e_control_chaos_production/suite_05_physics_finops_and_multitenant.rs"]
mod suite_05_physics_finops_and_multitenant;
#[path = "e2e_control_chaos_production/suite_06_hot_cold_snapshots_and_diff.rs"]
mod suite_06_hot_cold_snapshots_and_diff;
#[path = "e2e_control_chaos_production/suite_07_simclock_cross_service_time_travel.rs"]
mod suite_07_simclock_cross_service_time_travel;
#[path = "e2e_control_chaos_production/suite_08_concurrency_and_race_stress.rs"]
mod suite_08_concurrency_and_race_stress;
#[path = "e2e_control_chaos_production/suite_09_cli_subcommands_and_iac_deploy.rs"]
mod suite_09_cli_subcommands_and_iac_deploy;
#[path = "e2e_control_chaos_production/suite_10_production_architectures_mesh.rs"]
mod suite_10_production_architectures_mesh;
