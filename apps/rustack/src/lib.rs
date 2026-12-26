//! Rustack library: full pure-Rust AWS gateway runtime, zero-subprocess
//! in-process embedded test server (`embedded::InProcessRustack`), subprocess
//! harness (`harness::RustackTestServer`), and Step Functions composition APIs.

#![forbid(unsafe_code)]

pub(crate) mod cli_args;
pub(crate) mod cli_tools;
pub(crate) mod control_plane;
/// Zero-subprocess, `< 2ms` in-process embedded Rustack gateway for Rust tests.
pub mod embedded;
#[cfg(feature = "lambda")]
pub(crate) mod esm_supervisor;
#[cfg(feature = "events")]
pub(crate) mod events_bridge;
pub(crate) mod gateway;
#[cfg(feature = "s3")]
pub(crate) mod handler;
/// Ergonomic subprocess integration test harness (`RustackTestServer`).
pub mod harness;
pub(crate) mod http_configs;
pub(crate) mod iam_bridge;
pub(crate) mod inspector;
pub(crate) mod kms_bridge;
#[cfg(all(feature = "lambda", unix))]
pub(crate) mod lambda_docker;
#[cfg(feature = "lambda")]
pub(crate) mod lambda_fn_url;
#[cfg(all(feature = "lambda", feature = "s3"))]
pub(crate) mod lambda_s3_bridge;
pub(crate) mod runtime;
#[cfg(feature = "s3")]
pub(crate) mod s3_event_bridge;
pub(crate) mod s3_extensions;
pub(crate) mod server;
pub(crate) mod service;
pub(crate) mod services;
pub(crate) mod snapshot;
#[cfg(feature = "sns")]
pub(crate) mod sns_bridge;
/// Real registry-backed Step Functions API and stable pagination ownership.
#[cfg(feature = "stepfunctions")]
pub mod stepfunctions_api;
#[cfg(all(feature = "lambda", feature = "stepfunctions"))]
pub mod stepfunctions_bridge;
pub(crate) mod stepfunctions_sdk_bridge;
pub(crate) mod tls;
#[cfg(feature = "stepfunctions")]
pub(crate) mod workflows;

pub use server::run_cli;
