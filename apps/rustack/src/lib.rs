//! Composition adapters and test harness shared by the Rustack binary and
//! integration suites.
//!
//! Exporting an adapter does not register or advertise a gateway service.

#![forbid(unsafe_code)]

/// Ergonomic zero-boilerplate Rust integration test harness (`RustackTestServer`).
pub mod harness;

#[cfg(all(feature = "lambda", feature = "stepfunctions"))]
pub mod stepfunctions_bridge;

/// Real registry-backed Step Functions API and stable pagination ownership.
#[cfg(feature = "stepfunctions")]
pub mod stepfunctions_api;
