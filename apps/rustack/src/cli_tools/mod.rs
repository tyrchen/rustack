//! First-class CLI subcommands (`doctor`, `env`, `bench`, `chaos run`, `replay`, `tls trust`,
//! `deploy`).
//!
//! Keeps zero-arg server startup 100% backward compatible while turning the
//! single `rustack` binary into an all-in-one AWS simulation, anti-Coordinated-Omission
//! benchmark, golden chaos drill, trace replay, and declarative deploy platform.

mod bench;
mod chaos;
mod deploy;
mod http_client;
mod replay;
mod terraform;

use std::{
    net::TcpListener as StdTcpListener,
    path::{Path, PathBuf},
};

use anyhow::Result;
use bench::run_bench;
use chaos::{ChaosExploreOptions, run_chaos_explore, run_chaos_scenario};
use deploy::run_deploy;
use http::{Method, StatusCode};
use http_client::http_request;
use replay::run_replay;
use terraform::run_terraform_override;

const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:4566";

/// Subcommand arguments parsed from CLI argv.
#[derive(Debug, PartialEq)]
pub(crate) enum Subcommand {
    /// Inspect host readiness and print benchmark tuning recommendations.
    Doctor,
    /// Print shell `export` lines for AWS SDKs targeting Rustack.
    Env {
        endpoint: String,
        region: String,
        tls: bool,
    },
    /// Built-in high-concurrency AWS workload benchmark runner (closed-loop or
    /// open-loop constant arrival rate via `--rate <RPS>`).
    Bench {
        workload: String,
        endpoint: String,
        concurrency: usize,
        duration_secs: u64,
        target_rps: Option<u64>,
        save_baseline: Option<PathBuf>,
        compare_baseline: Option<PathBuf>,
        max_regression_pct: f64,
    },
    /// Execute a declarative YAML/JSON chaos scenario or built-in Golden Preset
    /// and verify invariants, optionally exporting JUnit XML / Markdown CI reports.
    ChaosRun {
        scenario_path: Option<PathBuf>,
        preset: Option<String>,
        endpoint: String,
        admin_token: Option<String>,
        junit_path: Option<PathBuf>,
        markdown_path: Option<PathBuf>,
    },
    /// Deterministic fault-cutpoint explorer (`rustack chaos explore`): snapshots
    /// baseline state, records a clean workload trace, and exhaustively injects
    /// post-execution/pre-execution faults at each AWS step to discover invariant
    /// violations and export minimal `.rustack-repro` bundles.
    ChaosExplore {
        workload: String,
        invariant: String,
        endpoint: String,
        admin_token: Option<String>,
        faults: Vec<String>,
        max_steps: usize,
        combo_size: usize,
        shrink: bool,
        output_repro: Option<PathBuf>,
    },
    /// Replay a recorded JSONL request trace (with `X-Amz-Target` and body)
    /// against a target Rustack endpoint, optionally saving or diffing a baseline.
    Replay {
        trace_path: PathBuf,
        endpoint: String,
        speed: f64,
        save_baseline: Option<PathBuf>,
        diff_baseline: Option<PathBuf>,
    },
    /// Generate a local TLS certificate + key and print OS/SDK trust instructions.
    TlsTrust { dir: PathBuf },
    /// Provision AWS resources from a declarative CloudFormation / SAM / Stack YAML/JSON template.
    Deploy {
        template_path: PathBuf,
        endpoint: String,
        snapshot: Option<String>,
        admin_token: Option<String>,
    },
    /// Generate a drop-in Terraform / OpenTofu `override.tf` pointing all AWS services at Rustack.
    TerraformOverride {
        endpoint: String,
        region: String,
        output: Option<PathBuf>,
    },
}

/// Dispatch one parsed [`Subcommand`].
#[allow(clippy::too_many_lines)]
pub(crate) async fn run_subcommand(cmd: Subcommand) -> Result<()> {
    match cmd {
        Subcommand::Doctor => run_doctor().await,
        Subcommand::Env {
            endpoint,
            region,
            tls,
        } => {
            run_env(&endpoint, &region, tls);
            Ok(())
        }
        Subcommand::Bench {
            workload,
            endpoint,
            concurrency,
            duration_secs,
            target_rps,
            save_baseline,
            compare_baseline,
            max_regression_pct,
        } => {
            run_bench(
                &workload,
                &endpoint,
                concurrency,
                duration_secs,
                target_rps,
                save_baseline.as_deref(),
                compare_baseline.as_deref(),
                max_regression_pct,
            )
            .await
        }
        Subcommand::ChaosRun {
            scenario_path,
            preset,
            endpoint,
            admin_token,
            junit_path,
            markdown_path,
        } => {
            run_chaos_scenario(
                scenario_path.as_deref(),
                preset.as_deref(),
                &endpoint,
                admin_token.as_deref(),
                junit_path.as_deref(),
                markdown_path.as_deref(),
            )
            .await
        }
        Subcommand::ChaosExplore {
            workload,
            invariant,
            endpoint,
            admin_token,
            faults,
            max_steps,
            combo_size,
            shrink,
            output_repro,
        } => {
            run_chaos_explore(&ChaosExploreOptions {
                workload,
                invariant,
                endpoint,
                admin_token,
                faults,
                max_steps,
                combo_size,
                shrink,
                output_repro,
            })
            .await
        }
        Subcommand::Replay {
            trace_path,
            endpoint,
            speed,
            save_baseline,
            diff_baseline,
        } => {
            run_replay(
                &trace_path,
                &endpoint,
                speed,
                save_baseline.as_deref(),
                diff_baseline.as_deref(),
            )
            .await
        }
        Subcommand::TlsTrust { dir } => run_tls_trust(&dir).await,
        Subcommand::Deploy {
            template_path,
            endpoint,
            snapshot,
            admin_token,
        } => {
            run_deploy(
                &template_path,
                &endpoint,
                snapshot.as_deref(),
                admin_token.as_deref(),
            )
            .await
        }
        Subcommand::TerraformOverride {
            endpoint,
            region,
            output,
        } => run_terraform_override(&endpoint, &region, output.as_deref()).await,
    }
}

async fn run_doctor() -> Result<()> {
    let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let port_4566_free = StdTcpListener::bind("127.0.0.1:4566").is_ok();
    let docker_socket_present = Path::new("/var/run/docker.sock").exists();
    let ready_running = if port_4566_free {
        false
    } else {
        http_request(DEFAULT_ENDPOINT, Method::GET, "/_health/ready", &[], None)
            .await
            .is_ok_and(|(st, _)| st == StatusCode::OK)
    };

    let report = serde_json::json!({
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "cpuCores": cpus,
        "port4566Free": port_4566_free,
        "rustackRunningOn4566": ready_running,
        "dockerSocketPresent": docker_socket_present,
        "recommendations": [
            "Use `rustack --profile benchmark --enable-faults` for high-concurrency load/chaos runs.",
            "Use `rustack bench --rate 5000 --workload ddb-batch` for open-loop anti-Coordinated-Omission tail-latency tests.",
            "Run `rustack chaos run --preset hot-partition` to execute built-in AWS chaos drills.",
            "Raise open file descriptors before >1024-connection tests: `ulimit -n 65536`.",
            "Use `eval \"$(rustack env)\"` to configure AWS CLI/SDK endpoints in one command."
        ]
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn run_env(endpoint: &str, region: &str, tls: bool) {
    let effective = if tls && endpoint.starts_with("http://") {
        endpoint.replacen("http://", "https://", 1)
    } else {
        endpoint.to_owned()
    };
    println!("export AWS_ENDPOINT_URL=\"{effective}\"");
    println!("export AWS_REGION=\"{region}\"");
    println!("export AWS_DEFAULT_REGION=\"{region}\"");
    println!("export AWS_ACCESS_KEY_ID=\"test\"");
    println!("export AWS_SECRET_ACCESS_KEY=\"test\"");
}

async fn run_tls_trust(dir: &Path) -> Result<()> {
    let (cert_path, key_path) = crate::tls::generate_local_cert_files(dir).await?;
    let abs_cert = cert_path
        .canonicalize()
        .unwrap_or_else(|_| cert_path.clone());
    let abs_key = key_path.canonicalize().unwrap_or_else(|_| key_path.clone());
    println!("# Generated Rustack local TLS certificate and private key:");
    println!("#   cert: {}", abs_cert.display());
    println!("#   key:  {}", abs_key.display());
    println!();
    println!("# 1. Start Rustack with HTTPS + HTTP/2:");
    println!(
        "RUSTACK_TLS_CERT=\"{}\" RUSTACK_TLS_KEY=\"{}\" rustack",
        abs_cert.display(),
        abs_key.display()
    );
    println!();
    println!("# 2. Trust in AWS CLI / Python / Node / Go SDKs (no sudo required):");
    println!("export AWS_CA_BUNDLE=\"{}\"", abs_cert.display());
    println!("export NODE_EXTRA_CA_CERTS=\"{}\"", abs_cert.display());
    println!("export SSL_CERT_FILE=\"{}\"", abs_cert.display());
    println!();
    println!("# 3. Optional OS-wide trust:");
    if std::env::consts::OS == "macos" {
        println!(
            "sudo security add-trusted-cert -d -r trustRoot -k /Library/Keychains/System.keychain \
             \"{}\"",
            abs_cert.display()
        );
    } else {
        println!(
            "sudo cp \"{}\" /usr/local/share/ca-certificates/rustack-local.crt && sudo \
             update-ca-certificates",
            abs_cert.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{chaos::golden_chaos_preset, deploy::parse_template_to_json};

    #[test]
    fn test_should_resolve_all_golden_chaos_presets() {
        for preset in [
            "hot-partition",
            "az-brownout",
            "eventual-consistency-race",
            "sqs-duplicate-storm",
            "s3-slowdown-cascade",
            "lambda-cold-start-storm",
            "kms-blast-radius",
            "ramp-up-circuit-breaker",
            "barrier-race",
            "credential-expiry-storm",
        ] {
            let sc = golden_chaos_preset(preset).expect("valid preset");
            assert!(sc.name.starts_with("preset:"));
        }
        assert!(golden_chaos_preset("nonexistent").is_err());
    }

    #[test]
    fn test_should_shrink_failing_fault_set_with_ddmin() {
        let rules = vec!["a", "b", "c", "d", "e", "f"];
        let minimal = super::chaos::ddmin_shrink_sync(&rules, |subset| {
            subset.contains(&"b") && subset.contains(&"e")
        });
        assert_eq!(minimal, vec!["b", "e"]);

        let cred_rule =
            super::chaos::build_explore_fault_rule("dynamodb", "PutItem", 0, "credential_expiry");
        assert_eq!(cred_rule["action"]["type"], "credentialExpiry");
        let barrier_rule =
            super::chaos::build_explore_fault_rule("dynamodb", "PutItem", 0, "barrier_race");
        assert_eq!(barrier_rule["action"]["type"], "barrierRace");
    }

    #[test]
    fn test_should_evaluate_bench_baseline_regression_gate() {
        let base = super::bench::BenchReport {
            workload: "ddb-batch".to_owned(),
            mode: "closed_loop_max_throughput".to_owned(),
            target_rps: None,
            endpoint: "http://127.0.0.1:4566".to_owned(),
            concurrency: 16,
            duration_secs: 5.0,
            total_requests: 150_000,
            ok_requests: 150_000,
            throttled_requests: 0,
            error_requests: 0,
            rps: 30_000.0,
            p50_us: 380,
            p95_us: 700,
            p99_us: 1_200,
            p999_us: 2_500,
            benchmark_distorted: Some(false),
        };
        let mut regressed = base.clone();
        regressed.rps = 24_000.0; // -20%
        let cmp = super::bench::evaluate_bench_regression(&base, &regressed, 10.0);
        assert_eq!(cmp["passed"], false);

        let mut ok_run = base.clone();
        ok_run.rps = 29_500.0;
        let cmp_ok = super::bench::evaluate_bench_regression(&base, &ok_run, 10.0);
        assert_eq!(cmp_ok["passed"], true);
    }

    #[test]
    fn test_should_parse_cloudformation_yaml_template_to_json() {
        let yaml = r"
AWSTemplateFormatVersion: '2010-09-09'
Resources:
  OrdersTable:
    Type: AWS::DynamoDB::Table
    Properties:
      TableName: orders
      BillingMode: PAY_PER_REQUEST
      AttributeDefinitions:
        - AttributeName: pk
          AttributeType: S
      KeySchema:
        - AttributeName: pk
          KeyType: HASH
  UploadsBucket:
    Type: AWS::S3::Bucket
    Properties:
      BucketName: uploads-dev
  OrderQueue:
    Type: AWS::SQS::Queue
    Properties:
      QueueName: orders-q
";
        let parsed = parse_template_to_json(yaml).expect("yaml should parse");
        let resources = parsed["Resources"].as_object().expect("Resources map");
        assert_eq!(resources.len(), 3);
        assert_eq!(resources["OrdersTable"]["Type"], "AWS::DynamoDB::Table");
        assert_eq!(
            resources["OrdersTable"]["Properties"]["TableName"],
            "orders"
        );
        assert_eq!(
            resources["UploadsBucket"]["Properties"]["BucketName"],
            "uploads-dev"
        );
    }
}
