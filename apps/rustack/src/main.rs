//! Rustack Server - High-performance AWS-compatible server.

#![forbid(unsafe_code)]

use std::time::Duration;

use anyhow::{Context, Result};

fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("create runtime")?;
    let result = runtime.block_on(rustack_cli::run_cli());
    // The supervisor has already joined normal work and reaped children. A blocked
    // filesystem spawn_blocking cannot be aborted; do not let Tokio's destructor
    // turn a reported shutdown timeout into an unbounded process hang.
    runtime.shutdown_timeout(Duration::ZERO);
    result
}
