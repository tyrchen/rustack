//! Ergonomic Rust integration-test harness for spawning isolated ephemeral
//! `rustack` instances with zero boilerplate.
//!
//! # Example
//!
//! ```no_run
//! # async fn demo() -> anyhow::Result<()> {
//! use rustack_cli::harness::RustackTestServer;
//!
//! let server = RustackTestServer::builder()
//!     .binary(env!("CARGO_BIN_EXE_rustack"))
//!     .enable_faults(true)
//!     .spawn()
//!     .await?;
//!
//! let endpoint = server.endpoint();
//! // Point AWS SDK clients at `endpoint`...
//! server.reset().await?;
//! # Ok(())
//! # }
//! ```

use std::{
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::{Child, Command},
    time::Instant,
};

/// Builder for configuring an isolated ephemeral [`RustackTestServer`].
#[derive(Debug, Clone)]
pub struct RustackTestServerBuilder {
    binary: PathBuf,
    services: Option<String>,
    enable_faults: bool,
    strict_aws: bool,
    iam_mode: Option<String>,
    physics: Option<String>,
    chaos_seed: Option<u64>,
    startup_timeout: Duration,
    extra_env: Vec<(String, String)>,
}

impl Default for RustackTestServerBuilder {
    fn default() -> Self {
        Self {
            binary: PathBuf::from("rustack"),
            services: None,
            enable_faults: false,
            strict_aws: false,
            iam_mode: None,
            physics: None,
            chaos_seed: None,
            startup_timeout: Duration::from_secs(15),
            extra_env: Vec::new(),
        }
    }
}

impl RustackTestServerBuilder {
    /// Set the path to the `rustack` binary (e.g. `env!("CARGO_BIN_EXE_rustack")`).
    #[must_use]
    pub fn binary(mut self, path: impl AsRef<Path>) -> Self {
        self.binary = path.as_ref().to_path_buf();
        self
    }

    /// Restrict enabled AWS services via `SERVICES`.
    #[must_use]
    pub fn services(mut self, services: impl Into<String>) -> Self {
        self.services = Some(services.into());
        self
    }

    /// Enable the `/_rustack/faults` chaos control plane.
    #[must_use]
    pub const fn enable_faults(mut self, enable: bool) -> Self {
        self.enable_faults = enable;
        self
    }

    /// Enable `--strict-aws` production alignment mode.
    #[must_use]
    pub const fn strict_aws(mut self, strict: bool) -> Self {
        self.strict_aws = strict;
        self
    }

    /// Override `--iam-mode` (`off`, `audit`, `enforce`).
    #[must_use]
    pub fn iam_mode(mut self, mode: impl Into<String>) -> Self {
        self.iam_mode = Some(mode.into());
        self
    }

    /// Override `--physics` (`instant`, `aws_realistic`, `aws_stressed`).
    #[must_use]
    pub fn physics(mut self, profile: impl Into<String>) -> Self {
        self.physics = Some(profile.into());
        self
    }

    /// Set deterministic `--chaos-seed`.
    #[must_use]
    pub const fn chaos_seed(mut self, seed: u64) -> Self {
        self.chaos_seed = Some(seed);
        self
    }

    /// Add an extra environment variable to the spawned `rustack` process.
    #[must_use]
    pub fn env(mut self, key: impl Into<String>, val: impl Into<String>) -> Self {
        self.extra_env.push((key.into(), val.into()));
        self
    }

    /// Spawn the server on an ephemeral loopback port and wait until `/_health/ready` returns 200.
    ///
    /// # Errors
    ///
    /// Returns an error if no loopback port can be allocated, spawning fails, or
    /// the server does not become ready within the configured timeout.
    pub async fn spawn(self) -> Result<RustackTestServer> {
        let listener =
            TcpListener::bind("127.0.0.1:0").context("allocate ephemeral loopback port")?;
        let addr = listener.local_addr().context("read bound local addr")?;
        drop(listener);

        let mut cmd = Command::new(&self.binary);
        cmd.kill_on_drop(true)
            .env("GATEWAY_LISTEN", addr.to_string())
            .env("LOG_LEVEL", "warn")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(ref svcs) = self.services {
            cmd.env("SERVICES", svcs);
        }
        if self.enable_faults {
            cmd.arg("--enable-faults");
        }
        if self.strict_aws {
            cmd.arg("--strict-aws");
        }
        if let Some(ref mode) = self.iam_mode {
            cmd.arg("--iam-mode").arg(mode);
        }
        if let Some(ref profile) = self.physics {
            cmd.arg("--physics").arg(profile);
        }
        if let Some(seed) = self.chaos_seed {
            cmd.arg("--chaos-seed").arg(seed.to_string());
        }
        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }

        let child = cmd
            .spawn()
            .with_context(|| format!("spawn rustack binary at {}", self.binary.display()))?;
        let server = RustackTestServer {
            addr,
            endpoint: format!("http://{addr}"),
            child: Some(child),
        };

        let deadline = Instant::now() + self.startup_timeout;
        loop {
            if let Ok((200, _)) = server.raw_http("GET", "/_health/ready", None).await {
                return Ok(server);
            }
            if Instant::now() >= deadline {
                anyhow::bail!(
                    "rustack test server at {} did not become ready within {:?}",
                    server.endpoint,
                    self.startup_timeout
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// Running ephemeral Rustack instance that automatically terminates on [`Drop`].
#[derive(Debug)]
pub struct RustackTestServer {
    addr: SocketAddr,
    endpoint: String,
    child: Option<Child>,
}

impl RustackTestServer {
    /// Create a new [`RustackTestServerBuilder`].
    #[must_use]
    pub fn builder() -> RustackTestServerBuilder {
        RustackTestServerBuilder::default()
    }

    /// Return the base HTTP URL (e.g. `http://127.0.0.1:54321`).
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Return the bound loopback [`SocketAddr`].
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Wipe all stateful service stores via `POST /_rustack/admin/reset`.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or does not return 200 OK.
    pub async fn reset(&self) -> Result<()> {
        let (status, body) = self.raw_http("POST", "/_rustack/admin/reset", None).await?;
        anyhow::ensure!(status == 200, "reset failed with HTTP {status}: {body}");
        Ok(())
    }

    /// Capture an in-memory named hot snapshot via `POST /_rustack/snapshots/hot`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or returns a non-200 status.
    pub async fn take_hot_snapshot(&self, name: &str) -> Result<Value> {
        let payload = serde_json::json!({ "name": name }).to_string();
        let (status, body) = self
            .raw_http("POST", "/_rustack/snapshots/hot", Some(&payload))
            .await?;
        anyhow::ensure!(
            status == 200,
            "take_hot_snapshot failed with HTTP {status}: {body}"
        );
        serde_json::from_str(&body).context("parse hot snapshot response JSON")
    }

    /// Restore a previously captured named hot snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or returns a non-200 status.
    pub async fn restore_hot_snapshot(&self, name: &str) -> Result<()> {
        let path = format!("/_rustack/snapshots/hot/{name}/restore");
        let (status, body) = self.raw_http("POST", &path, None).await?;
        anyhow::ensure!(
            status == 200,
            "restore_hot_snapshot failed with HTTP {status}: {body}"
        );
        Ok(())
    }

    /// Fetch the live 9-dimension lifecycle report from `GET /_rustack/lifecycle`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or returns invalid JSON.
    pub async fn lifecycle_json(&self) -> Result<Value> {
        let (status, body) = self.raw_http("GET", "/_rustack/lifecycle", None).await?;
        anyhow::ensure!(
            status == 200,
            "lifecycle query failed with HTTP {status}: {body}"
        );
        serde_json::from_str(&body).context("parse lifecycle JSON")
    }

    /// Stop the server process explicitly.
    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
        }
    }

    async fn raw_http(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> Result<(u16, String)> {
        let mut stream =
            tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(self.addr))
                .await
                .context("connect timeout")?
                .context("tcp connect")?;
        let payload = body.unwrap_or("");
        let req = if body.is_some() {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: \
                 application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                self.addr,
                payload.len()
            )
        } else {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {}\r\nContent-Length: 0\r\nConnection: \
                 close\r\n\r\n",
                self.addr
            )
        };
        stream
            .write_all(req.as_bytes())
            .await
            .context("write HTTP request")?;
        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut buf))
            .await
            .context("read timeout")?
            .context("read HTTP response")?;
        let text = String::from_utf8_lossy(&buf);
        let status = text
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);
        let resp_body = text
            .split_once("\r\n\r\n")
            .map_or_else(String::new, |(_, b)| b.to_owned());
        Ok((status, resp_body))
    }
}

impl Drop for RustackTestServer {
    fn drop(&mut self) {
        self.stop();
    }
}
