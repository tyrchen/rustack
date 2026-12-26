//! Rustack Server - High-performance AWS-compatible server.
//!
//! This binary provides a LocalStack-compatible server that can host one or
//! more AWS services. A gateway layer routes requests to the appropriate
//! service based on request headers.
//!
//! # Usage
//!
//! ```text
//! GATEWAY_LISTEN=0.0.0.0:4566 rustack
//! ```
//!
//! # Flags
//!
//! | Flag | Description |
//! |------|-------------|
//! | `-h`, `--help` | Print help and exit |
//! | `-v`, `--version` | Print version and exit |
//! | `--health-check` | Probe the gateway health endpoint (exit 0 if healthy) |
//! | `--snapshot <name>` | Load/save a named runtime snapshot |
//!
//! # Environment Variables
//!
//! | Variable | Default | Description |
//! |----------|---------|-------------|
//! | `GATEWAY_LISTEN` | `127.0.0.1:4566` | Bind address |
//! | `SERVICES` | *(empty = all)* | Comma-separated list of services to enable |
//! | `<SERVICE>_SKIP_SIGNATURE_VALIDATION` | `true` | Skip SigV4 verification for `<SERVICE>` |
//! | `S3_DOMAIN` | `s3.localhost.localstack.cloud` | Virtual hosting domain |
//! | `LOG_LEVEL` | `info` | Log level filter |
//! | `RUST_LOG` | *(unset)* | Fine-grained tracing filter (overrides `LOG_LEVEL`) |
//! | `RUSTACK_SNAPSHOT_DIR` | `.rustack/snapshots` | Snapshot storage root |

mod apigateway_v1;
mod appconfig;
mod bedrock;
mod bedrock_agent;
mod cli_tools;
mod cognito;
mod cognito_identity;
mod control_plane;
#[cfg(feature = "lambda")]
mod esm_supervisor;
#[cfg(feature = "events")]
mod events_bridge;
mod firehose;
mod fis;
mod gateway;
#[cfg(feature = "s3")]
mod handler;
mod http_configs;
mod iam_bridge;
mod inspector;
mod kms_bridge;
#[cfg(all(feature = "lambda", unix))]
mod lambda_docker;
#[cfg(feature = "lambda")]
mod lambda_fn_url;
#[cfg(all(feature = "lambda", feature = "s3"))]
mod lambda_s3_bridge;
mod pipes;
mod route53;
mod runtime;
#[cfg(feature = "s3")]
mod s3_event_bridge;
mod s3_extensions;
mod scheduler;
mod service;
mod snapshot;
#[cfg(feature = "sns")]
mod sns_bridge;
mod stepfunctions_sdk_bridge;
mod tls;
#[cfg(feature = "stepfunctions")]
mod workflows;
mod xray;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::conn::auto::Builder as HttpConnBuilder,
};
#[cfg(feature = "apigatewayv2")]
use rustack_apigatewayv2_core::config::ApiGatewayV2Config;
#[cfg(feature = "apigatewayv2")]
use rustack_apigatewayv2_core::handler::RustackApiGatewayV2Handler;
#[cfg(feature = "apigatewayv2")]
use rustack_apigatewayv2_core::provider::RustackApiGatewayV2;
#[cfg(feature = "apigatewayv2")]
use rustack_apigatewayv2_http::service::ApiGatewayV2HttpService;
#[cfg(feature = "cloudfront")]
use rustack_cloudfront_core::{CloudFrontConfig, RustackCloudFront};
#[cfg(feature = "cloudfront-dataplane")]
use rustack_cloudfront_dataplane::{DataPlane, DataPlaneConfig};
#[cfg(feature = "cloudfront")]
use rustack_cloudfront_http::service::CloudFrontHttpService;
#[cfg(feature = "cloudwatch")]
use rustack_cloudwatch_core::config::CloudWatchConfig;
#[cfg(feature = "cloudwatch")]
use rustack_cloudwatch_core::handler::RustackCloudWatchHandler;
#[cfg(feature = "cloudwatch")]
use rustack_cloudwatch_core::provider::RustackCloudWatch;
#[cfg(feature = "cloudwatch")]
use rustack_cloudwatch_http::service::CloudWatchHttpService;
use rustack_core::{
    faults::FaultRegistry,
    finops::FinOpsTracker,
    health_guard::BenchmarkHealthGuard,
    iam_eval::{IamEvaluator, IamMode},
    metrics::GatewayMetrics,
    physics::{PhysicsConfig, PhysicsEngine, PhysicsProfile},
    recorder::{DEFAULT_RECORDER_CAPACITY, RequestRecorder},
    settings::{self, RuntimeBudgets, RuntimeProfile},
    tenant::NamespaceRegistry,
    trace_ctx::TraceStore,
};
#[cfg(feature = "dynamodb")]
use rustack_dynamodb_core::config::DynamoDBConfig;
#[cfg(feature = "dynamodb")]
use rustack_dynamodb_core::handler::RustackDynamoDBHandler;
#[cfg(feature = "dynamodb")]
use rustack_dynamodb_core::provider::RustackDynamoDB;
#[cfg(feature = "dynamodb")]
use rustack_dynamodb_http::service::DynamoDBHttpService;
#[cfg(feature = "dynamodbstreams")]
use rustack_dynamodbstreams_core::config::DynamoDBStreamsConfig;
#[cfg(feature = "dynamodbstreams")]
use rustack_dynamodbstreams_core::emitter::{
    DynamoDBStreamEmitter, DynamoDBStreamLifecycleManager,
};
#[cfg(feature = "dynamodbstreams")]
use rustack_dynamodbstreams_core::handler::RustackDynamoDBStreamsHandler;
#[cfg(feature = "dynamodbstreams")]
use rustack_dynamodbstreams_core::provider::RustackDynamoDBStreams;
#[cfg(feature = "dynamodbstreams")]
use rustack_dynamodbstreams_core::storage::StreamStore;
#[cfg(feature = "dynamodbstreams")]
use rustack_dynamodbstreams_http::service::DynamoDBStreamsHttpService;
#[cfg(feature = "events")]
use rustack_events_core::config::EventsConfig;
#[cfg(feature = "events")]
use rustack_events_core::handler::RustackEventsHandler;
#[cfg(feature = "events")]
use rustack_events_core::provider::RustackEvents;
#[cfg(feature = "events")]
use rustack_events_http::service::EventsHttpService;
#[cfg(feature = "iam")]
use rustack_iam_core::config::IamConfig;
#[cfg(feature = "iam")]
use rustack_iam_core::handler::RustackIamHandler;
#[cfg(feature = "iam")]
use rustack_iam_core::provider::RustackIam;
#[cfg(feature = "iam")]
use rustack_iam_core::store::IamStore;
#[cfg(feature = "iam")]
use rustack_iam_http::service::IamHttpService;
#[cfg(feature = "kinesis")]
use rustack_kinesis_core::config::KinesisConfig;
#[cfg(feature = "kinesis")]
use rustack_kinesis_core::handler::RustackKinesisHandler;
#[cfg(feature = "kinesis")]
use rustack_kinesis_core::provider::RustackKinesis;
#[cfg(feature = "kinesis")]
use rustack_kinesis_http::service::KinesisHttpService;
#[cfg(feature = "kms")]
use rustack_kms_core::config::KmsConfig;
#[cfg(feature = "kms")]
use rustack_kms_core::handler::RustackKmsHandler;
#[cfg(feature = "kms")]
use rustack_kms_core::provider::RustackKms;
#[cfg(feature = "kms")]
use rustack_kms_http::service::KmsHttpService;
#[cfg(feature = "lambda")]
use rustack_lambda_core::code::{S3CodeFetcher, UnavailableS3CodeFetcher};
#[cfg(feature = "lambda")]
use rustack_lambda_core::config::LambdaConfig;
#[cfg(feature = "lambda")]
use rustack_lambda_core::docker::GatewayInstanceId;
#[cfg(feature = "lambda")]
use rustack_lambda_core::handler::RustackLambdaHandler;
#[cfg(feature = "lambda")]
use rustack_lambda_core::provider::RustackLambda;
#[cfg(all(feature = "lambda", unix))]
use rustack_lambda_core::{
    docker::{DockerInstallation, DockerRuntime, DockerRuntimeSettings, DockerStartupConfig},
    executor::ExecutorBackend,
    storage::FunctionStore,
};
#[cfg(feature = "lambda")]
use rustack_lambda_http::service::LambdaHttpService;
#[cfg(feature = "logs")]
use rustack_logs_core::config::LogsConfig;
#[cfg(feature = "logs")]
use rustack_logs_core::handler::RustackLogsHandler;
#[cfg(feature = "logs")]
use rustack_logs_core::provider::RustackLogs;
#[cfg(feature = "logs")]
use rustack_logs_http::service::LogsHttpService;
#[cfg(feature = "s3")]
use rustack_s3_core::{RustackS3, S3Config};
#[cfg(feature = "s3")]
use rustack_s3_http::service::S3HttpService;
#[cfg(feature = "secretsmanager")]
use rustack_secretsmanager_core::config::SecretsManagerConfig;
#[cfg(feature = "secretsmanager")]
use rustack_secretsmanager_core::handler::RustackSecretsManagerHandler;
#[cfg(feature = "secretsmanager")]
use rustack_secretsmanager_core::provider::RustackSecretsManager;
#[cfg(feature = "secretsmanager")]
use rustack_secretsmanager_http::service::SecretsManagerHttpService;
#[cfg(feature = "ses")]
use rustack_ses_core::config::SesConfig;
#[cfg(feature = "ses")]
use rustack_ses_core::handler::RustackSesHandler;
#[cfg(feature = "ses")]
use rustack_ses_core::provider::RustackSes;
#[cfg(feature = "ses")]
use rustack_ses_http::service::SesHttpService;
#[cfg(feature = "ses")]
use rustack_ses_http::v2::SesV2HttpService;
#[cfg(feature = "sns")]
use rustack_sns_core::config::SnsConfig;
#[cfg(feature = "sns")]
use rustack_sns_core::handler::RustackSnsHandler;
#[cfg(feature = "sns")]
use rustack_sns_core::provider::RustackSns;
#[cfg(feature = "sns")]
use rustack_sns_http::service::SnsHttpService;
#[cfg(feature = "sqs")]
use rustack_sqs_core::config::SqsConfig;
#[cfg(feature = "sqs")]
use rustack_sqs_core::handler::RustackSqsHandler;
#[cfg(feature = "sqs")]
use rustack_sqs_core::provider::RustackSqs;
#[cfg(feature = "sqs")]
use rustack_sqs_http::service::SqsHttpService;
#[cfg(feature = "ssm")]
use rustack_ssm_core::config::SsmConfig;
#[cfg(feature = "ssm")]
use rustack_ssm_core::handler::RustackSsmHandler;
#[cfg(feature = "ssm")]
use rustack_ssm_core::provider::RustackSsm;
#[cfg(feature = "ssm")]
use rustack_ssm_http::service::SsmHttpService;
#[cfg(feature = "stepfunctions")]
use rustack_stepfunctions_core::TenantScope;
#[cfg(feature = "stepfunctions")]
use rustack_stepfunctions_http::{RequestScope, StepFunctionsHttpConfig, StepFunctionsHttpService};
#[cfg(feature = "sts")]
use rustack_sts_core::config::StsConfig;
#[cfg(feature = "sts")]
use rustack_sts_core::handler::RustackStsHandler;
#[cfg(feature = "sts")]
use rustack_sts_core::provider::RustackSts;
#[cfg(feature = "sts")]
use rustack_sts_http::service::StsHttpService;
use secrecy::SecretString;
use tokio::{net::TcpListener, sync::Semaphore, task::JoinSet, time::Instant};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[cfg(feature = "events")]
use crate::events_bridge::LocalTargetDelivery;
#[cfg(feature = "sns")]
use crate::sns_bridge::RustackSqsPublisher;
#[cfg(feature = "stepfunctions")]
use crate::workflows::{WorkflowRuntime, WorkflowSupervisor};
use crate::{
    control_plane::{AdminSecurity, ControlPlane},
    gateway::GatewayService,
    runtime::RuntimeWorkers,
    service::ServiceRouter,
    snapshot::{RuntimeProviders, SnapshotConfig, SnapshotSession},
};

/// Server version reported in health check responses.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Binary name reported in `--help` / `--version` output.
const BIN_NAME: &str = "rustack";

/// Short product description used by `--help`.
const DESCRIPTION: &str = env!("CARGO_PKG_DESCRIPTION");

/// Runtime flags parsed for [`CliAction::Run`].
#[derive(Debug, Default, PartialEq, Eq)]
struct RunFlags {
    snapshot: Option<String>,
    enable_faults: bool,
    profile: Option<RuntimeProfile>,
    admin_listen: Option<String>,
    physics: Option<PhysicsProfile>,
    iam_mode: Option<IamMode>,
    chaos_seed: Option<u64>,
    tls_self_signed: bool,
    strict_aws: bool,
}

/// Classification of command-line invocation.
///
/// Parsed once up front by [`classify_args`] so `main` can dispatch without
/// scanning argv repeatedly.
#[derive(Debug, PartialEq)]
enum CliAction {
    /// Start the gateway server (the default).
    Run(RunFlags),
    /// Execute a built-in CLI subcommand (`doctor`, `env`, `bench`, `chaos run`, `replay`).
    Subcommand(cli_tools::Subcommand),
    /// Print help text to stdout and exit 0.
    Help,
    /// Print version to stdout and exit 0.
    Version,
    /// Probe the gateway health endpoint (used by Docker `HEALTHCHECK`).
    HealthCheck,
    /// An unrecognised flag was supplied.
    UnknownFlag(String),
    /// A flag that requires a value was supplied without one.
    MissingFlagValue(String),
}

#[allow(clippy::too_many_lines)]
fn parse_subcommand(tokens: &[String]) -> Option<CliAction> {
    let first = tokens.first()?.as_str();
    let rest = &tokens[1..];
    match first {
        "doctor" => Some(CliAction::Subcommand(cli_tools::Subcommand::Doctor)),
        "terraform-override" => {
            let mut endpoint = "http://127.0.0.1:4566".to_owned();
            let mut region = "us-east-1".to_owned();
            let mut output = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--endpoint" if i + 1 < rest.len() => {
                        endpoint.clone_from(&rest[i + 1]);
                        i += 2;
                    }
                    "--region" if i + 1 < rest.len() => {
                        region.clone_from(&rest[i + 1]);
                        i += 2;
                    }
                    "--output" | "-o" if i + 1 < rest.len() => {
                        output = Some(std::path::PathBuf::from(&rest[i + 1]));
                        i += 2;
                    }
                    other => return Some(CliAction::UnknownFlag(other.to_owned())),
                }
            }
            Some(CliAction::Subcommand(
                cli_tools::Subcommand::TerraformOverride {
                    endpoint,
                    region,
                    output,
                },
            ))
        }
        "deploy" => {
            let mut template_path = None;
            let mut endpoint = "http://127.0.0.1:4566".to_owned();
            let mut snapshot = None;
            let mut admin_token = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--endpoint" if i + 1 < rest.len() => {
                        endpoint.clone_from(&rest[i + 1]);
                        i += 2;
                    }
                    "--snapshot" if i + 1 < rest.len() => {
                        snapshot = Some(rest[i + 1].clone());
                        i += 2;
                    }
                    "--admin-token" if i + 1 < rest.len() => {
                        admin_token = Some(rest[i + 1].clone());
                        i += 2;
                    }
                    other if !other.starts_with('-') && template_path.is_none() => {
                        template_path = Some(std::path::PathBuf::from(other));
                        i += 1;
                    }
                    other => return Some(CliAction::UnknownFlag(other.to_owned())),
                }
            }
            let Some(template_path) = template_path else {
                return Some(CliAction::MissingFlagValue(
                    "deploy requires <template.yaml|json>".to_owned(),
                ));
            };
            Some(CliAction::Subcommand(cli_tools::Subcommand::Deploy {
                template_path,
                endpoint,
                snapshot,
                admin_token,
            }))
        }
        "env" => {
            let mut endpoint = "http://127.0.0.1:4566".to_owned();
            let mut region = "us-east-1".to_owned();
            let mut tls = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--endpoint" if i + 1 < rest.len() => {
                        endpoint.clone_from(&rest[i + 1]);
                        i += 2;
                    }
                    "--region" if i + 1 < rest.len() => {
                        region.clone_from(&rest[i + 1]);
                        i += 2;
                    }
                    "--tls" => {
                        tls = true;
                        i += 1;
                    }
                    other => return Some(CliAction::UnknownFlag(other.to_owned())),
                }
            }
            Some(CliAction::Subcommand(cli_tools::Subcommand::Env {
                endpoint,
                region,
                tls,
            }))
        }
        "bench" => {
            let mut workload = "ddb-batch".to_owned();
            let mut endpoint = "http://127.0.0.1:4566".to_owned();
            let mut concurrency = 16usize;
            let mut duration_secs = 10u64;
            let mut target_rps = None;
            let mut save_baseline = None;
            let mut compare_baseline = None;
            let mut max_regression_pct = 10.0f64;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--workload" if i + 1 < rest.len() => {
                        workload.clone_from(&rest[i + 1]);
                        i += 2;
                    }
                    "--endpoint" if i + 1 < rest.len() => {
                        endpoint.clone_from(&rest[i + 1]);
                        i += 2;
                    }
                    "--concurrency" if i + 1 < rest.len() => {
                        concurrency = rest[i + 1].parse().unwrap_or(16);
                        i += 2;
                    }
                    "--duration" if i + 1 < rest.len() => {
                        duration_secs = rest[i + 1].parse().unwrap_or(10);
                        i += 2;
                    }
                    "--rate" if i + 1 < rest.len() => {
                        target_rps = rest[i + 1].parse::<u64>().ok().filter(|&r| r > 0);
                        i += 2;
                    }
                    "--save-baseline" if i + 1 < rest.len() => {
                        save_baseline = Some(std::path::PathBuf::from(&rest[i + 1]));
                        i += 2;
                    }
                    "--compare-baseline" if i + 1 < rest.len() => {
                        compare_baseline = Some(std::path::PathBuf::from(&rest[i + 1]));
                        i += 2;
                    }
                    "--max-regression-pct" if i + 1 < rest.len() => {
                        max_regression_pct = rest[i + 1].parse().unwrap_or(10.0);
                        i += 2;
                    }
                    other => return Some(CliAction::UnknownFlag(other.to_owned())),
                }
            }
            Some(CliAction::Subcommand(cli_tools::Subcommand::Bench {
                workload,
                endpoint,
                concurrency,
                duration_secs,
                target_rps,
                save_baseline,
                compare_baseline,
                max_regression_pct,
            }))
        }
        "chaos" | "gameday" => match rest.first().map(String::as_str) {
            Some("run") => {
                let mut scenario_path = None;
                let mut preset = None;
                let mut endpoint = "http://127.0.0.1:4566".to_owned();
                let mut admin_token = None;
                let mut junit_path = None;
                let mut markdown_path = None;
                let mut i = 1;
                while i < rest.len() {
                    match rest[i].as_str() {
                        "--preset" if i + 1 < rest.len() => {
                            preset = Some(rest[i + 1].clone());
                            i += 2;
                        }
                        "--endpoint" if i + 1 < rest.len() => {
                            endpoint.clone_from(&rest[i + 1]);
                            i += 2;
                        }
                        "--admin-token" if i + 1 < rest.len() => {
                            admin_token = Some(rest[i + 1].clone());
                            i += 2;
                        }
                        "--junit" if i + 1 < rest.len() => {
                            junit_path = Some(std::path::PathBuf::from(&rest[i + 1]));
                            i += 2;
                        }
                        "--markdown" if i + 1 < rest.len() => {
                            markdown_path = Some(std::path::PathBuf::from(&rest[i + 1]));
                            i += 2;
                        }
                        other if !other.starts_with('-') && scenario_path.is_none() => {
                            scenario_path = Some(std::path::PathBuf::from(other));
                            i += 1;
                        }
                        other => return Some(CliAction::UnknownFlag(other.to_owned())),
                    }
                }
                if scenario_path.is_none() && preset.is_none() {
                    return Some(CliAction::MissingFlagValue(
                        "chaos run requires <scenario.yaml> or --preset <name>".to_owned(),
                    ));
                }
                Some(CliAction::Subcommand(cli_tools::Subcommand::ChaosRun {
                    scenario_path,
                    preset,
                    endpoint,
                    admin_token,
                    junit_path,
                    markdown_path,
                }))
            }
            Some("explore") => {
                let mut workload = None;
                let mut invariant = None;
                let mut endpoint = "http://127.0.0.1:4566".to_owned();
                let mut admin_token = None;
                let mut faults = Vec::new();
                let mut max_steps = 24usize;
                let mut output_repro = None;
                let mut combo_size = 1usize;
                let mut shrink = true;
                let mut i = 1;
                while i < rest.len() {
                    match rest[i].as_str() {
                        "--workload" if i + 1 < rest.len() => {
                            workload = Some(rest[i + 1].clone());
                            i += 2;
                        }
                        "--invariant" if i + 1 < rest.len() => {
                            invariant = Some(rest[i + 1].clone());
                            i += 2;
                        }
                        "--endpoint" if i + 1 < rest.len() => {
                            endpoint.clone_from(&rest[i + 1]);
                            i += 2;
                        }
                        "--admin-token" if i + 1 < rest.len() => {
                            admin_token = Some(rest[i + 1].clone());
                            i += 2;
                        }
                        "--faults" if i + 1 < rest.len() => {
                            faults = rest[i + 1]
                                .split(',')
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                                .collect();
                            i += 2;
                        }
                        "--max-steps" if i + 1 < rest.len() => {
                            max_steps = rest[i + 1].parse().unwrap_or(24);
                            i += 2;
                        }
                        "--combo-size" if i + 1 < rest.len() => {
                            combo_size = rest[i + 1].parse().unwrap_or(1);
                            i += 2;
                        }
                        "--no-shrink" => {
                            shrink = false;
                            i += 1;
                        }
                        "--shrink" => {
                            shrink = true;
                            i += 1;
                        }
                        "--output-repro" if i + 1 < rest.len() => {
                            output_repro = Some(std::path::PathBuf::from(&rest[i + 1]));
                            i += 2;
                        }
                        other => return Some(CliAction::UnknownFlag(other.to_owned())),
                    }
                }
                let Some(workload) = workload else {
                    return Some(CliAction::MissingFlagValue(
                        "chaos explore requires --workload <cmd>".to_owned(),
                    ));
                };
                let Some(invariant) = invariant else {
                    return Some(CliAction::MissingFlagValue(
                        "chaos explore requires --invariant <cmd>".to_owned(),
                    ));
                };
                Some(CliAction::Subcommand(cli_tools::Subcommand::ChaosExplore {
                    workload,
                    invariant,
                    endpoint,
                    admin_token,
                    faults,
                    max_steps,
                    combo_size,
                    shrink,
                    output_repro,
                }))
            }
            _ => Some(CliAction::UnknownFlag(
                "chaos requires `run <scenario.yaml>` / `run --preset <name>` or `explore \
                 --workload <cmd> --invariant <cmd>`"
                    .to_owned(),
            )),
        },
        "tls" => {
            if rest.first().map(String::as_str) != Some("trust") {
                return Some(CliAction::UnknownFlag(
                    "tls requires `trust [--dir <path>]`".to_owned(),
                ));
            }
            let mut dir = std::path::PathBuf::from(".rustack/tls");
            let mut i = 1;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--dir" if i + 1 < rest.len() => {
                        dir = std::path::PathBuf::from(&rest[i + 1]);
                        i += 2;
                    }
                    other => return Some(CliAction::UnknownFlag(other.to_owned())),
                }
            }
            Some(CliAction::Subcommand(cli_tools::Subcommand::TlsTrust {
                dir,
            }))
        }
        "replay" => {
            let Some(trace) = rest.first() else {
                return Some(CliAction::MissingFlagValue(
                    "replay <trace.jsonl>".to_owned(),
                ));
            };
            let mut endpoint = "http://127.0.0.1:4566".to_owned();
            let mut speed = 1.0f64;
            let mut i = 1;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--endpoint" if i + 1 < rest.len() => {
                        endpoint.clone_from(&rest[i + 1]);
                        i += 2;
                    }
                    "--speed" if i + 1 < rest.len() => {
                        speed = rest[i + 1].parse().unwrap_or(1.0);
                        i += 2;
                    }
                    other => return Some(CliAction::UnknownFlag(other.to_owned())),
                }
            }
            Some(CliAction::Subcommand(cli_tools::Subcommand::Replay {
                trace_path: std::path::PathBuf::from(trace),
                endpoint,
                speed,
            }))
        }
        _ => None,
    }
}

#[allow(clippy::result_large_err)]
fn next_flag_value(
    flag: &str,
    inline: Option<&str>,
    iter: &mut std::vec::IntoIter<String>,
) -> Result<String, CliAction> {
    if let Some(val) = inline {
        if val.is_empty() {
            return Err(CliAction::MissingFlagValue(flag.to_owned()));
        }
        return Ok(val.to_owned());
    }
    match iter.next() {
        Some(v) if !v.starts_with('-') => Ok(v),
        _ => Err(CliAction::MissingFlagValue(flag.to_owned())),
    }
}

/// Classify a sequence of CLI arguments (including argv\[0\]) into a [`CliAction`].
///
/// Precedence: `--help` > `--version` > `--health-check`. The binary takes no
/// positional arguments: any unexpected token (including unknown flags) is
/// rejected as an unknown flag.
#[allow(clippy::too_many_lines)]
fn classify_args<I, S>(args: I) -> CliAction
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let tokens: Vec<String> = args
        .into_iter()
        .skip(1)
        .map(|arg| arg.as_ref().to_owned())
        .collect();

    if tokens.iter().any(|arg| arg == "-h" || arg == "--help") {
        return CliAction::Help;
    }
    if tokens.iter().any(|arg| arg == "-v" || arg == "--version") {
        return CliAction::Version;
    }

    if let Some(sub) = parse_subcommand(&tokens) {
        return sub;
    }

    let mut action = CliAction::Run(RunFlags::default());
    let mut iter = tokens.into_iter();
    while let Some(arg) = iter.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (arg.as_str(), None),
        };
        match flag {
            "-h" | "--help" => return CliAction::Help,
            "-v" | "--version" => return CliAction::Version,
            "--health-check" => {
                if !matches!(action, CliAction::Run(ref f) if *f == RunFlags::default()) {
                    return CliAction::UnknownFlag(
                        "conflicting --health-check and runtime flags".to_owned(),
                    );
                }
                action = CliAction::HealthCheck;
            }
            "--enable-faults" => match &mut action {
                CliAction::Run(flags) => flags.enable_faults = true,
                _ => return CliAction::UnknownFlag("conflicting --enable-faults".to_owned()),
            },
            "--tls-self-signed" => match &mut action {
                CliAction::Run(flags) => flags.tls_self_signed = true,
                _ => return CliAction::UnknownFlag("conflicting --tls-self-signed".to_owned()),
            },
            "--strict-aws" => match &mut action {
                CliAction::Run(flags) => flags.strict_aws = true,
                _ => return CliAction::UnknownFlag("conflicting --strict-aws".to_owned()),
            },
            "--snapshot" => {
                let name = match next_flag_value("--snapshot", inline, &mut iter) {
                    Ok(v) => v,
                    Err(err) => return err,
                };
                match &mut action {
                    CliAction::Run(flags) if flags.snapshot.is_none() => {
                        flags.snapshot = Some(name);
                    }
                    _ => {
                        return CliAction::UnknownFlag(
                            "duplicate or conflicting --snapshot option".to_owned(),
                        );
                    }
                }
            }
            "--profile" => {
                let raw = match next_flag_value("--profile", inline, &mut iter) {
                    Ok(v) => v,
                    Err(err) => return err,
                };
                let Some(parsed) = RuntimeProfile::from_str_opt(&raw) else {
                    return CliAction::UnknownFlag(format!("invalid --profile '{raw}'"));
                };
                match &mut action {
                    CliAction::Run(flags) => flags.profile = Some(parsed),
                    _ => return CliAction::UnknownFlag("conflicting --profile".to_owned()),
                }
            }
            "--admin-listen" => {
                let raw = match next_flag_value("--admin-listen", inline, &mut iter) {
                    Ok(v) => v,
                    Err(err) => return err,
                };
                match &mut action {
                    CliAction::Run(flags) => flags.admin_listen = Some(raw),
                    _ => return CliAction::UnknownFlag("conflicting --admin-listen".to_owned()),
                }
            }
            "--physics" => {
                let raw = match next_flag_value("--physics", inline, &mut iter) {
                    Ok(v) => v,
                    Err(err) => return err,
                };
                match &mut action {
                    CliAction::Run(flags) => {
                        flags.physics = Some(PhysicsProfile::from_env_str(&raw));
                    }
                    _ => return CliAction::UnknownFlag("conflicting --physics".to_owned()),
                }
            }
            "--iam-mode" => {
                let raw = match next_flag_value("--iam-mode", inline, &mut iter) {
                    Ok(v) => v,
                    Err(err) => return err,
                };
                match &mut action {
                    CliAction::Run(flags) => flags.iam_mode = Some(IamMode::from_env_str(&raw)),
                    _ => return CliAction::UnknownFlag("conflicting --iam-mode".to_owned()),
                }
            }
            "--chaos-seed" => {
                let raw = match next_flag_value("--chaos-seed", inline, &mut iter) {
                    Ok(v) => v,
                    Err(err) => return err,
                };
                let Ok(seed) = raw.parse::<u64>() else {
                    return CliAction::UnknownFlag(format!("invalid --chaos-seed '{raw}'"));
                };
                match &mut action {
                    CliAction::Run(flags) => flags.chaos_seed = Some(seed),
                    _ => return CliAction::UnknownFlag("conflicting --chaos-seed".to_owned()),
                }
            }
            other => return CliAction::UnknownFlag(other.to_string()),
        }
    }
    action
}

/// Render the `--help` text. Kept pure so it can be snapshot-tested.
fn help_text() -> String {
    let services = parse_services_value("").join(", ");
    format!(
        "{BIN_NAME} {VERSION}\n\
         {DESCRIPTION}\n\
         \n\
         USAGE:\n    \
         {BIN_NAME} [FLAGS]\n\
         \n\
         FLAGS:\n    \
         -h, --help            Print this help message and exit\n    \
         -v, --version         Print version information and exit\n        \
         --health-check        Probe the gateway health endpoint, exit 0 if healthy\n        \
         --snapshot <name>     Load snapshot before serving and save it on shutdown\n        \
         --profile <mode>      Admission profile: dev, benchmark, soak (default: dev)\n        \
         --admin-listen <addr> Dedicated control-plane bind address (e.g. 127.0.0.1:4567)\n        \
         --physics <profile>   AWS physics simulation: instant, aws_realistic, aws_stressed\n        \
         --iam-mode <mode>     IAM evaluation mode: off, audit, enforce (default: off)\n        \
         --enable-faults       Enable /_rustack/faults chaos fault injection control plane\n        \
         --chaos-seed <u64>    Deterministic PRNG seed for chaos & physics simulation\n        \
         --tls-self-signed     Enable native rustls HTTPS with an ephemeral self-signed cert\n        \
         --strict-aws          Enforce strict AWS production limits, IAM enforce & realistic physics\n\
         \n\
         SUBCOMMANDS:\n    \
         doctor                Inspect host readiness and print benchmark tuning recommendations\n    \
         env                   Print shell export statements for AWS CLI/SDKs\n    \
         bench                 Run built-in high-concurrency AWS workload benchmarks\n    \
         chaos run|explore     Execute declarative chaos scenarios or fault-cutpoint explorer\n    \
         replay <trace.jsonl>  Replay recorded AWS request traces against Rustack\n    \
         tls trust             Generate local TLS certs and print OS/SDK trust commands\n    \
         deploy <template>     Deploy CloudFormation/SAM YAML/JSON resources into Rustack\n    \
         terraform-override    Generate drop-in Terraform/OpenTofu override.tf for all 33 services\n\
         \n\
         ENVIRONMENT:\n    \
         GATEWAY_LISTEN        Bind address (default: 127.0.0.1:4566)\n    \
         SERVICES              Comma-separated list of services to enable (default: all compiled-in)\n    \
         LOG_LEVEL             Log level filter (default: info)\n    \
         RUST_LOG              Fine-grained tracing filter (overrides LOG_LEVEL)\n    \
         RUSTACK_PROFILE       Admission profile: dev, benchmark, soak\n    \
         RUSTACK_ADMIN_LISTEN  Dedicated control-plane listener address\n    \
         RUSTACK_ADMIN_TOKEN   Token required by mutating /_rustack/* control endpoints\n    \
         RUSTACK_PHYSICS       Physics simulation profile: instant, aws_realistic, aws_stressed\n    \
         RUSTACK_IAM_MODE      IAM evaluation mode: off, audit, enforce\n    \
         RUSTACK_SNAPSHOT_DIR  Snapshot storage root (default: .rustack/snapshots)\n    \
         RUSTACK_ENABLE_FAULTS Enable /_rustack/faults chaos fault injection (true/1)\n    \
         RUSTACK_CHAOS_SEED    Deterministic PRNG seed (u64)\n    \
         RUSTACK_TLS_CERT/KEY  PEM certificate & private key paths for HTTPS\n    \
         RUSTACK_STRICT_AWS    Enable --strict-aws AWS production alignment mode (true/1)\n    \
         ACCESS_KEY,SECRET_KEY Static credentials (also accepts AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY)\n\
         \n\
         COMPILED-IN SERVICES:\n    \
         {services}\n\
         \n\
         See https://github.com/tyrchen/rustack for full documentation.\n"
    )
}

/// Render the `--version` text.
fn version_text() -> String {
    format!("{BIN_NAME} {VERSION}\n")
}

/// Initialize the tracing subscriber.
///
/// Uses the validated `RUST_LOG` setting if present, otherwise falls back to the
/// `LOG_LEVEL` config value. The facade value is authoritative so YAML-set
/// filters work without exporting them into the real process environment.
fn init_tracing(log_level: &str) -> Result<()> {
    let filter = match settings::var("RUST_LOG") {
        Ok(filter) => EnvFilter::try_new(filter).with_context(|| "invalid RUST_LOG filter")?,
        Err(_) => EnvFilter::try_new(log_level)
            .with_context(|| format!("invalid log level filter: {log_level}"))?,
    };

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(true)
        .init();

    Ok(())
}

/// Build the [`S3HttpConfig`] from the application [`S3Config`].
#[cfg(all(feature = "cloudwatch", feature = "sns"))]
use http_configs::LocalCloudWatchAlarmNotifier;
#[cfg(feature = "apigatewayv2")]
use http_configs::build_apigatewayv2_http_config;
#[cfg(feature = "cloudfront")]
use http_configs::build_cloudfront_http_config;
#[cfg(feature = "cloudwatch")]
use http_configs::build_cloudwatch_http_config;
#[cfg(feature = "stepfunctions")]
use http_configs::build_credential_provider;
#[cfg(feature = "dynamodb")]
use http_configs::build_dynamodb_http_config;
#[cfg(feature = "dynamodbstreams")]
use http_configs::build_dynamodbstreams_http_config;
#[cfg(feature = "events")]
use http_configs::build_events_http_config;
#[cfg(feature = "iam")]
use http_configs::build_iam_http_config;
#[cfg(feature = "kinesis")]
use http_configs::build_kinesis_http_config;
#[cfg(feature = "kms")]
use http_configs::build_kms_http_config;
#[cfg(feature = "lambda")]
use http_configs::build_lambda_http_config;
#[cfg(feature = "logs")]
use http_configs::build_logs_http_config;
#[cfg(feature = "s3")]
use http_configs::build_s3_http_config;
#[cfg(feature = "secretsmanager")]
use http_configs::build_secretsmanager_http_config;
#[cfg(feature = "ses")]
use http_configs::build_ses_http_config;
#[cfg(feature = "sns")]
use http_configs::build_sns_http_config;
#[cfg(feature = "sqs")]
use http_configs::build_sqs_http_config;
#[cfg(feature = "ssm")]
use http_configs::build_ssm_http_config;
#[cfg(feature = "sts")]
use http_configs::build_sts_http_config;

/// Accept bounded connections (optional TLS + optional dedicated admin port),
/// then return the shared shutdown deadline and drain result.
#[allow(clippy::too_many_lines)]
async fn serve(
    listener: Arc<TcpListener>,
    admin_listener: Option<Arc<TcpListener>>,
    tls_acceptor: Option<tokio_rustls::TlsAcceptor>,
    service: GatewayService,
    budgets: RuntimeBudgets,
    cleanup_reserve: Duration,
) -> Result<(Instant, Result<()>)> {
    let graceful = hyper_util::server::graceful::GracefulShutdown::new();
    let mut http = HttpConnBuilder::new(TokioExecutor::new());
    http.http1()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(budgets.header_seconds));
    http.http2().max_concurrent_streams(
        u32::try_from(budgets.requests).context("HTTP/2 request budget exceeds u32")?,
    );
    let connections = Arc::new(Semaphore::new(budgets.connections));
    // Eight reserved diagnostic-only sockets remain available under business saturation.
    let diagnostics = Arc::new(Semaphore::new(8));
    let mut tasks = JoinSet::new();
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("register SIGTERM handler")?;
    let shutdown = async {
        #[cfg(unix)]
        tokio::select! {
            result = tokio::signal::ctrl_c() => result.context("wait for SIGINT"),
            _ = terminate.recv() => Ok(()),
        }
        #[cfg(not(unix))]
        tokio::signal::ctrl_c().await.context("wait for shutdown")
    };
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            biased;
            result = &mut shutdown => { result?; break; }
            result = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Err(error)) = result { warn!(error = %error, "connection task failed"); }
            }
            result = async {
                match admin_listener.as_ref() {
                    Some(al) => al.accept().await,
                    None => std::future::pending().await,
                }
            } => {
                let (stream, peer_addr) = result.context("accept admin connection")?;
                let svc = service.clone().admin_only();
                let conn = graceful.watch(http.serve_connection(TokioIo::new(stream), svc).into_owned());
                tasks.spawn(async move {
                    if let Err(error) = conn.await {
                        warn!(%peer_addr, error = %error, "admin connection error");
                    }
                });
            }
            result = listener.accept() => {
                let (stream, peer_addr) = result.context("accept gateway connection")?;
                // L4 AcceptReset chaos (never applies to --admin-listen and never
                // consumes hit counters on wildcard HTTP fault rules).
                if service.faults().evaluate_accept_reset() {
                    drop(stream);
                    continue;
                }
                let (permit, svc) = if let Ok(permit) = Arc::clone(&connections).try_acquire_owned() {
                    (permit, service.for_new_connection())
                } else if let Ok(permit) = Arc::clone(&diagnostics).try_acquire_owned() {
                    (permit, service.for_new_connection().health_only())
                } else {
                    warn!(peer = %peer_addr, "gateway rejected connection: business and diagnostic capacity both exhausted");
                    drop(stream);
                    continue;
                };
                if let Some(acceptor) = tls_acceptor.clone() {
                    let http_clone = http.clone();
                    tasks.spawn(async move {
                        let _permit = permit;
                        match acceptor.accept(stream).await {
                            Ok(tls_stream) => {
                                if let Err(error) = http_clone
                                    .serve_connection(TokioIo::new(tls_stream), svc)
                                    .await
                                {
                                    warn!(%peer_addr, error = %error, "TLS connection error");
                                }
                            }
                            Err(error) => warn!(%peer_addr, error = %error, "TLS handshake failed"),
                        }
                    });
                } else {
                    let conn = graceful.watch(http.serve_connection(TokioIo::new(stream), svc).into_owned());
                    tasks.spawn(async move {
                        let _permit = permit;
                        if let Err(error) = conn.await { warn!(%peer_addr, error = %error, "connection error"); }
                    });
                }
            }
        }
    }
    service.state().drain();
    drop(listener);
    drop(admin_listener);
    let deadline = Instant::now() + Duration::from_secs(budgets.shutdown_seconds);
    info!("stopped ingress; draining connections");
    let drain_deadline = deadline - cleanup_reserve;
    let drained = tokio::time::timeout_at(drain_deadline, graceful.shutdown())
        .await
        .context("HTTP drain deadline exceeded");
    if drained.is_err() {
        tasks.abort_all();
    }
    while let Some(result) = tasks.join_next().await {
        if let Err(error) = result {
            if !error.is_cancelled() {
                warn!(error = %error, "connection task failed during drain");
            }
        }
    }
    Ok((deadline, drained))
}

/// Spawn a non-blocking background worker that batches spans from `TraceStore`
/// and POSTs OTLP/HTTP JSON payloads to `RUSTACK_OTLP_ENDPOINT`.
fn spawn_otlp_pusher(
    endpoint: String,
    mut rx: tokio::sync::mpsc::Receiver<rustack_core::trace_ctx::TraceSpan>,
) {
    tokio::spawn(async move {
        let stripped = endpoint
            .strip_prefix("http://")
            .unwrap_or(endpoint.as_str());
        let (host_port, raw_path) = match stripped.split_once('/') {
            Some((hp, p)) => (hp.to_owned(), format!("/{p}")),
            None => (stripped.to_owned(), "/v1/traces".to_owned()),
        };
        let path = if raw_path == "/" {
            "/v1/traces".to_owned()
        } else {
            raw_path
        };
        let mut batch = Vec::with_capacity(64);
        let mut flush = tokio::time::interval(Duration::from_millis(500));
        flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                maybe = rx.recv() => {
                    let Some(span) = maybe else {
                        if !batch.is_empty() {
                            push_otlp_batch(&host_port, &path, &batch).await;
                        }
                        break;
                    };
                    batch.push(span);
                    if batch.len() >= 64 {
                        push_otlp_batch(&host_port, &path, &batch).await;
                        batch.clear();
                    }
                }
                _ = flush.tick(), if !batch.is_empty() => {
                    push_otlp_batch(&host_port, &path, &batch).await;
                    batch.clear();
                }
            }
        }
    });
}

async fn push_otlp_batch(
    host_port: &str,
    path: &str,
    batch: &[rustack_core::trace_ctx::TraceSpan],
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let payload = rustack_core::trace_ctx::spans_to_otlp_json(batch);
    let Ok(body) = serde_json::to_vec(&payload) else {
        return;
    };
    let req_bytes = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: \
         application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        if let Ok(mut stream) = tokio::net::TcpStream::connect(host_port).await {
            let _ = stream.write_all(req_bytes.as_bytes()).await;
            let _ = stream.write_all(&body).await;
            let mut drain = [0u8; 256];
            let _ = stream.read(&mut drain).await;
        }
    })
    .await;
}

/// Exhaustive compile-time check of whether a canonical [`rustack_core::ServiceId`]
/// was compiled into this binary.
const fn is_service_compiled_in(id: rustack_core::ServiceId) -> bool {
    use rustack_core::ServiceId;
    match id {
        ServiceId::S3 => cfg!(feature = "s3"),
        ServiceId::DynamoDb => cfg!(feature = "dynamodb"),
        ServiceId::DynamoDbStreams => cfg!(feature = "dynamodbstreams"),
        ServiceId::Sqs => cfg!(feature = "sqs"),
        ServiceId::Ssm => cfg!(feature = "ssm"),
        ServiceId::Sns => cfg!(feature = "sns"),
        ServiceId::Lambda => cfg!(feature = "lambda"),
        ServiceId::StepFunctions => cfg!(feature = "stepfunctions"),
        ServiceId::Events => cfg!(feature = "events"),
        ServiceId::Logs => cfg!(feature = "logs"),
        ServiceId::Kms => cfg!(feature = "kms"),
        ServiceId::Kinesis => cfg!(feature = "kinesis"),
        ServiceId::SecretsManager => cfg!(feature = "secretsmanager"),
        ServiceId::Ses => cfg!(feature = "ses"),
        ServiceId::ApiGatewayV2 | ServiceId::ApiGatewayV2Execution => {
            cfg!(feature = "apigatewayv2")
        }
        ServiceId::CloudWatch => cfg!(feature = "cloudwatch"),
        ServiceId::Iam => cfg!(feature = "iam"),
        ServiceId::Sts => cfg!(feature = "sts"),
        ServiceId::CloudFront => cfg!(feature = "cloudfront"),
        ServiceId::CloudFrontDataPlane => cfg!(feature = "cloudfront-dataplane"),
        ServiceId::CognitoIdp
        | ServiceId::Fis
        | ServiceId::Scheduler
        | ServiceId::BedrockRuntime
        | ServiceId::ApiGateway
        | ServiceId::Firehose
        | ServiceId::Pipes
        | ServiceId::AppConfig
        | ServiceId::XRay
        | ServiceId::Route53
        | ServiceId::CognitoIdentity
        | ServiceId::BedrockAgentRuntime => true,
    }
}

/// Check whether a service name was compiled into this binary.
fn is_compiled_in(name: &str) -> bool {
    name.parse::<rustack_core::ServiceId>()
        .is_ok_and(is_service_compiled_in)
}

/// Parse the `SERVICES` environment variable into a list of service names.
///
/// If `SERVICES` is unset or empty, returns all compiled-in services.
fn parse_enabled_services() -> Vec<String> {
    let raw = settings::var("SERVICES").unwrap_or_default();
    parse_services_value(&raw)
}

/// Parse a comma-separated services string into a list of service names.
///
/// If the input is empty, returns all compiled-in top-level services derived
/// exhaustively from [`rustack_core::ServiceId::ALL`].
fn parse_services_value(raw: &str) -> Vec<String> {
    use rustack_core::ServiceId;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        ServiceId::ALL
            .iter()
            .copied()
            .filter(|id| {
                !matches!(
                    id,
                    ServiceId::ApiGatewayV2Execution | ServiceId::CloudFrontDataPlane
                ) && is_service_compiled_in(*id)
            })
            .map(|id| id.as_str().to_owned())
            .collect()
    } else {
        trimmed
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    }
}

/// Structured `/health/ready` payload the probe requires.
#[derive(serde::Deserialize)]
struct ProbeStatus {
    ready: bool,
    services: std::collections::BTreeMap<String, String>,
}

/// Probe real HTTP status and structured readiness with one absolute deadline.
async fn run_health_check(addr: &str) -> Result<()> {
    let probe = async {
        let stream = tokio::net::TcpStream::connect(addr)
            .await
            .with_context(|| format!("connect health endpoint {addr}"))?;
        let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
            .max_buf_size(65_536)
            .handshake::<_, http_body_util::Empty<bytes::Bytes>>(TokioIo::new(stream))
            .await
            .context("initialize health HTTP connection")?;
        let mut tasks = JoinSet::new();
        tasks.spawn(connection);
        let mut request = http::Request::new(http_body_util::Empty::new());
        *request.uri_mut() = http::Uri::from_static("/_health/ready");
        request.headers_mut().insert(
            http::header::HOST,
            http::HeaderValue::from_str(addr).context("invalid health host")?,
        );
        let response = sender
            .send_request(request)
            .await
            .context("request health status")?;
        if response.status() != http::StatusCode::OK {
            anyhow::bail!("health endpoint returned {}", response.status());
        }
        let budget = rustack_core::http::BodyBudget::new(
            65_536,
            Duration::from_secs(3),
            Duration::from_secs(3),
        )?;
        let bytes = rustack_core::http::collect_body(response.into_body(), budget)
            .await
            .context("read bounded health response")?;
        let status: ProbeStatus =
            serde_json::from_slice(&bytes).context("parse health response JSON")?;
        if !status.ready
            || status.services.is_empty()
            || status
                .services
                .values()
                .any(|state| !matches!(state.as_str(), "running" | "disabled"))
        {
            anyhow::bail!("runtime is not ready");
        }
        drop(sender);
        tasks.abort_all();
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result {
                if !error.is_cancelled() {
                    return Err(error).context("health connection task failed");
                }
            }
        }
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(3), probe)
        .await
        .context("health probe deadline exceeded")?
}

/// Read the gateway listen address from the environment.
///
/// Checks `GATEWAY_LISTEN` (the canonical var) and falls back to the
/// `S3Config` default when S3 is compiled in.
fn gateway_listen_addr() -> String {
    settings::var("GATEWAY_LISTEN").unwrap_or_else(|_| "127.0.0.1:4566".to_string())
}

/// Read the log level from the environment.
fn log_level() -> String {
    settings::var("LOG_LEVEL").unwrap_or_else(|_| "info".to_string())
}

fn enforce_startup_deadline(deadline: Instant) -> Result<()> {
    if Instant::now() >= deadline {
        anyhow::bail!("runtime startup observation deadline exceeded");
    }
    Ok(())
}

async fn bind_before_deadline(address: SocketAddr, deadline: Instant) -> Result<TcpListener> {
    enforce_startup_deadline(deadline)?;
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("failed to bind to {address}"))?;
    enforce_startup_deadline(deadline)?;
    Ok(listener)
}

/// Built runtime services and provider handles.
struct Runtime {
    services: Vec<Box<dyn ServiceRouter>>,
    providers: RuntimeProviders,
    workers: RuntimeWorkers,
    #[cfg(feature = "stepfunctions")]
    workflows: Option<WorkflowSupervisor>,
}

impl Runtime {
    /// Join constructed owners even when startup never opens the public listener.
    async fn abort_startup(&mut self, deadline: Instant) -> Result<()> {
        #[cfg(feature = "stepfunctions")]
        let workflow = match &mut self.workflows {
            Some(workflows) => workflows.shutdown(deadline).await,
            None => Ok(()),
        };
        let workers = tokio::time::timeout_at(deadline, self.workers.shutdown(deadline))
            .await
            .context("startup provider cleanup observation expired")?;
        #[cfg(feature = "stepfunctions")]
        workflow?;
        workers
    }
}

#[cfg(all(test, feature = "stepfunctions"))]
fn build_services(is_enabled: impl Fn(&str) -> bool) -> Result<Runtime> {
    build_services_with_runtime(
        is_enabled,
        &Arc::new(FaultRegistry::default()),
        &Arc::new(PhysicsEngine::default()),
        &Arc::new(TraceStore::default()),
        #[cfg(all(feature = "lambda", unix))]
        None,
    )
}

/// Build all enabled service routers based on environment configuration.
#[allow(clippy::too_many_lines)]
fn build_services_with_runtime(
    is_enabled: impl Fn(&str) -> bool,
    faults: &Arc<FaultRegistry>,
    physics: &Arc<PhysicsEngine>,
    traces: &Arc<TraceStore>,
    #[cfg(all(feature = "lambda", unix))] installation: Option<DockerInstallation>,
) -> Result<Runtime> {
    #[cfg(not(feature = "dynamodb"))]
    let _ = (faults, physics);
    let mut services: Vec<Box<dyn ServiceRouter>> = Vec::new();
    let providers = RuntimeProviders::default();
    #[cfg(any(
        feature = "stepfunctions",
        feature = "s3",
        feature = "dynamodb",
        feature = "dynamodbstreams",
        feature = "sqs",
        feature = "ssm",
        feature = "iam",
        feature = "lambda",
        feature = "apigatewayv2",
        feature = "cloudfront",
        feature = "cloudfront-dataplane"
    ))]
    let mut providers = providers;
    let mut workers = RuntimeWorkers::default();

    // ----- DynamoDB + DynamoDB Streams (register before S3: S3 is the catch-all) -----
    #[cfg(all(feature = "dynamodb", feature = "s3"))]
    let ddb_s3_bridge = Arc::new(s3_extensions::LocalDdbS3ExportBridge::new());
    #[cfg(feature = "dynamodb")]
    if is_enabled("dynamodb") {
        let dynamodb_config = DynamoDBConfig::from_env();
        info!(
            dynamodb_skip_signature_validation = dynamodb_config.skip_signature_validation,
            "initializing DynamoDB service",
        );
        let mut dynamodb_provider = RustackDynamoDB::new(dynamodb_config.clone());
        #[cfg(feature = "s3")]
        dynamodb_provider.set_s3_export_bridge(Arc::clone(&ddb_s3_bridge)
            as Arc<dyn rustack_dynamodb_core::provider::DdbS3ExportBridge>);
        dynamodb_provider.set_faults(Arc::clone(faults));
        dynamodb_provider.set_physics(Arc::clone(physics));

        // Wire in DynamoDB Streams emitter and lifecycle manager whenever
        // DynamoDB is enabled (unless explicitly disabled via env), so
        // `SERVICES=dynamodb,s3` supports Streams out of the box just like AWS.
        #[cfg(feature = "dynamodbstreams")]
        let streams_disabled = settings::var("DYNAMODB_DISABLE_STREAMS")
            .is_ok_and(|v| matches!(v.as_str(), "1" | "true" | "yes" | "TRUE" | "YES"));
        #[cfg(feature = "dynamodbstreams")]
        let stream_store = if is_enabled("dynamodbstreams") || !streams_disabled {
            let streams_config = DynamoDBStreamsConfig::from_env();
            let store = Arc::new(StreamStore::with_limits(
                streams_config.max_records_per_shard,
                streams_config.max_record_age_seconds,
            ));
            let emitter = Arc::new(DynamoDBStreamEmitter::new(
                Arc::clone(&store),
                dynamodb_config.default_region.clone(),
            ));
            let lifecycle = Arc::new(DynamoDBStreamLifecycleManager::new(
                Arc::clone(&store),
                streams_config.default_region.clone(),
                streams_config.default_account_id.clone(),
            ));
            dynamodb_provider.set_emitter(emitter);
            dynamodb_provider.set_lifecycle(lifecycle);
            Some((store, streams_config))
        } else {
            None
        };

        let dynamodb_provider = Arc::new(dynamodb_provider);
        #[cfg(feature = "dynamodbstreams")]
        if let Some((store, _)) = stream_store.as_ref() {
            providers.register_dynamodb_streams(Arc::clone(store));
            workers.register_resettable(
                rustack_core::ServiceId::DynamoDbStreams,
                Arc::clone(store),
                StreamStore::reset,
            );
            workers.dynamodb_streams = Some(Arc::clone(store));
        }
        providers.register_dynamodb(Arc::clone(&dynamodb_provider));
        workers.register_resettable(
            rustack_core::ServiceId::DynamoDb,
            Arc::clone(&dynamodb_provider),
            RustackDynamoDB::reset,
        );
        workers.dynamodb_ttl_reaper =
            crate::runtime::TtlReaperHandle::start(Arc::clone(&dynamodb_provider));
        workers.dynamodb = Some(Arc::clone(&dynamodb_provider));
        let dynamodb_handler = RustackDynamoDBHandler::new(Arc::clone(&dynamodb_provider));
        let dynamodb_http_config = build_dynamodb_http_config(&dynamodb_config);
        let dynamodb_service =
            DynamoDBHttpService::new(Arc::new(dynamodb_handler), dynamodb_http_config);
        services.push(Box::new(service::DynamoDBServiceRouter::new(
            dynamodb_service,
        )));

        // Register DynamoDB Streams router.
        #[cfg(feature = "dynamodbstreams")]
        if let Some((store, streams_config)) = stream_store {
            info!("initializing DynamoDB Streams service");
            let streams_provider = RustackDynamoDBStreams::new(store, streams_config.clone());
            let streams_handler = RustackDynamoDBStreamsHandler::new(Arc::new(streams_provider));
            let streams_http_config = build_dynamodbstreams_http_config(&streams_config);
            let streams_service =
                DynamoDBStreamsHttpService::new(Arc::new(streams_handler), streams_http_config);
            services.push(Box::new(service::DynamoDBStreamsServiceRouter::new(
                streams_service,
            )));
        }
    }

    // ----- SQS (register before S3: S3 is the catch-all) -----
    #[cfg(feature = "sqs")]
    let sqs_provider_arc: Option<Arc<RustackSqs>> = if is_enabled("sqs") {
        let sqs_config = SqsConfig::from_env();
        info!(
            sqs_skip_signature_validation = sqs_config.skip_signature_validation,
            "initializing SQS service",
        );
        let mut sqs_raw = RustackSqs::new(sqs_config.clone());
        sqs_raw.set_faults(Arc::clone(faults));
        let sqs_provider = Arc::new(sqs_raw);
        providers.register_sqs(Arc::clone(&sqs_provider));
        workers.register_resettable(
            rustack_core::ServiceId::Sqs,
            Arc::clone(&sqs_provider),
            RustackSqs::reset,
        );
        workers.sqs = Some(Arc::clone(&sqs_provider));
        let sqs_handler = RustackSqsHandler::new(Arc::clone(&sqs_provider));
        let sqs_http_config = build_sqs_http_config(&sqs_config);
        let sqs_service = SqsHttpService::new(Arc::new(sqs_handler), sqs_http_config);
        services.push(Box::new(service::SqsServiceRouter::new(sqs_service)));
        Some(sqs_provider)
    } else {
        None
    };

    // ----- Cognito User Pools (lightweight pure-Rust RS256 IDP + JWKS) -----
    #[cfg_attr(not(feature = "apigatewayv2"), allow(unused_variables))]
    let cognito_provider: Option<Arc<cognito::RustackCognito>> = if is_enabled("cognito-idp") {
        let region = settings::var("DEFAULT_REGION").unwrap_or_else(|_| "us-east-1".to_owned());
        let account =
            settings::var("DEFAULT_ACCOUNT_ID").unwrap_or_else(|_| "000000000000".to_owned());
        let listen =
            settings::var("GATEWAY_LISTEN").unwrap_or_else(|_| "127.0.0.1:4566".to_owned());
        let issuer_base = format!("http://{listen}");
        let provider = Arc::new(
            cognito::RustackCognito::new(region, account, issuer_base)
                .with_faults(Arc::clone(faults)),
        );
        workers.register_resettable(
            rustack_core::ServiceId::CognitoIdp,
            Arc::clone(&provider),
            cognito::RustackCognito::reset,
        );
        workers.cognito = Some(Arc::clone(&provider));
        services.push(Box::new(cognito::CognitoServiceRouter::new(Arc::clone(
            &provider,
        ))));
        Some(provider)
    } else {
        None
    };

    // Pre-initialize KMS provider so SSM SecureString and Secrets Manager can
    // use real envelope encryption right from construction.
    #[cfg(feature = "kms")]
    let kms_provider_arc: Option<(KmsConfig, Arc<RustackKms>)> = if is_enabled("kms") {
        let kms_config = KmsConfig::from_env();
        let kms_provider = Arc::new(RustackKms::new(kms_config.clone()));
        Some((kms_config, kms_provider))
    } else {
        None
    };

    // ----- SSM (register before S3: S3 is the catch-all) -----
    #[cfg(feature = "ssm")]
    if is_enabled("ssm") {
        let ssm_config = SsmConfig::from_env();
        info!(
            ssm_skip_signature_validation = ssm_config.skip_signature_validation,
            "initializing SSM service",
        );
        let mut ssm = RustackSsm::new(ssm_config.clone());
        #[cfg(feature = "kms")]
        if let Some((_, ref kms)) = kms_provider_arc {
            let iam_enforce =
                settings::var("RUSTACK_IAM_MODE").is_ok_and(|v| v.eq_ignore_ascii_case("enforce"));
            ssm = ssm.with_kms_crypto(Arc::new(
                kms_bridge::LocalKmsCryptoBridge::new(
                    Arc::clone(kms),
                    "alias/aws/ssm",
                    #[cfg(feature = "iam")]
                    workers.iam.clone(),
                    iam_enforce,
                )
                .with_faults(Arc::clone(faults)),
            ));
        }
        let ssm_provider = Arc::new(ssm);
        providers.register_ssm(Arc::clone(&ssm_provider));
        workers.register_resettable(
            rustack_core::ServiceId::Ssm,
            Arc::clone(&ssm_provider),
            RustackSsm::reset,
        );
        workers.ssm = Some(Arc::clone(&ssm_provider));
        let ssm_handler = RustackSsmHandler::new(Arc::clone(&ssm_provider));
        let ssm_http_config = build_ssm_http_config(&ssm_config);
        let ssm_service = SsmHttpService::new(Arc::new(ssm_handler), ssm_http_config);
        services.push(Box::new(service::SsmServiceRouter::new(ssm_service)));
    }

    // ----- IAM (register BEFORE CloudWatch/SES/SNS: all use form-urlencoded POST) -----
    // IAM matches on SigV4 service=iam.
    #[cfg(feature = "iam")]
    if is_enabled("iam") {
        let iam_config = IamConfig::from_env();
        info!(
            iam_skip_signature_validation = iam_config.skip_signature_validation,
            "initializing IAM service",
        );
        let iam_store = Arc::new(IamStore::new());
        let iam_provider = Arc::new(RustackIam::new(iam_store, Arc::new(iam_config.clone())));
        providers.register_iam(Arc::clone(&iam_provider));
        workers.register_resettable(
            rustack_core::ServiceId::Iam,
            Arc::clone(&iam_provider),
            RustackIam::reset,
        );
        workers.iam = Some(Arc::clone(&iam_provider));
        let iam_handler = RustackIamHandler::new(Arc::clone(&iam_provider));
        let iam_http_config = build_iam_http_config(&iam_config);
        let iam_service = IamHttpService::new(Arc::new(iam_handler), iam_http_config);
        services.push(Box::new(service::IamServiceRouter::new(iam_service)));
    }

    // ----- CloudWatch Metrics (register BEFORE SES/SNS: all use form-urlencoded POST) -----
    // CloudWatch matches on SigV4 service=monitoring.
    #[cfg(all(feature = "cloudwatch", feature = "sns"))]
    let cw_alarm_sns: Option<Arc<std::sync::OnceLock<Arc<RustackSns>>>> =
        if is_enabled("cloudwatch") && is_enabled("sns") {
            Some(Arc::new(std::sync::OnceLock::new()))
        } else {
            None
        };
    #[cfg(feature = "cloudwatch")]
    let mut cw_provider_arc: Option<Arc<RustackCloudWatch>> = None;
    #[cfg(feature = "cloudwatch")]
    if is_enabled("cloudwatch") {
        let cw_config = CloudWatchConfig::from_env();
        info!(
            cloudwatch_skip_signature_validation = cw_config.skip_signature_validation,
            "initializing CloudWatch Metrics service",
        );
        #[allow(unused_mut)]
        let mut cw_provider = RustackCloudWatch::new(Arc::new(cw_config.clone()));
        #[cfg(feature = "sns")]
        if let Some(ref sns_slot) = cw_alarm_sns {
            cw_provider.set_alarm_notifier(Arc::new(LocalCloudWatchAlarmNotifier {
                sns: Arc::clone(sns_slot),
            }));
        }
        let cw_provider = Arc::new(cw_provider);
        cw_provider_arc = Some(Arc::clone(&cw_provider));
        workers.register_resettable(
            rustack_core::ServiceId::CloudWatch,
            Arc::clone(&cw_provider),
            RustackCloudWatch::reset,
        );
        let cw_handler = RustackCloudWatchHandler::new(cw_provider);
        let cw_http_config = build_cloudwatch_http_config(&cw_config);
        let cw_service = CloudWatchHttpService::new(Arc::new(cw_handler), cw_http_config);
        services.push(Box::new(service::CloudWatchServiceRouter::new(cw_service)));
    }

    // ----- SES (register BEFORE SNS: both use form-urlencoded POST) -----
    #[cfg(feature = "ses")]
    if is_enabled("ses") {
        let ses_config = SesConfig::from_env();
        info!(
            ses_skip_signature_validation = ses_config.skip_signature_validation,
            ses_require_verified_identity = ses_config.require_verified_identity,
            "initializing SES service",
        );
        let ses_provider = Arc::new(RustackSes::new(ses_config.clone()));
        workers.register_resettable(
            rustack_core::ServiceId::Ses,
            Arc::clone(&ses_provider),
            RustackSes::reset,
        );
        let ses_handler = Arc::new(RustackSesHandler::new(ses_provider));
        let ses_http_config = build_ses_http_config(&ses_config);
        let ses_v1_service = SesHttpService::new(Arc::clone(&ses_handler), ses_http_config);
        let ses_v2_service = SesV2HttpService::new(Arc::clone(&ses_handler));
        services.push(Box::new(service::SesServiceRouter::new(
            ses_v1_service,
            ses_v2_service,
        )));
    }

    // ----- STS (register BEFORE SNS: both use form-urlencoded POST) -----
    // STS matches on SigV4 service=sts.
    #[cfg(feature = "sts")]
    if is_enabled("sts") {
        let sts_config = StsConfig::from_env();
        info!(
            sts_skip_signature_validation = sts_config.skip_signature_validation,
            "initializing STS service",
        );
        let sts_provider = Arc::new(RustackSts::new(sts_config.clone()));
        if let Some(ref cog) = cognito_provider {
            let cog_ref = Arc::clone(cog);
            sts_provider.set_jwt_verifier(move |token| cog_ref.verify_rs256_jwt(token));
        }
        workers.register_resettable(
            rustack_core::ServiceId::Sts,
            Arc::clone(&sts_provider),
            RustackSts::reset,
        );
        workers.sts = Some(Arc::clone(&sts_provider));
        let sts_handler = RustackStsHandler::new(sts_provider);
        let sts_http_config = build_sts_http_config(&sts_config);
        let sts_service = StsHttpService::new(Arc::new(sts_handler), sts_http_config);
        services.push(Box::new(service::StsServiceRouter::new(sts_service)));
    }

    // ----- SNS (register before S3: S3 is the catch-all) -----
    #[cfg(feature = "sns")]
    let mut sns_publisher_handle: Option<Arc<RustackSqsPublisher>> = None;
    #[cfg(feature = "sns")]
    if is_enabled("sns") {
        let sns_config = SnsConfig::from_env();
        info!(
            sns_skip_signature_validation = sns_config.skip_signature_validation,
            "initializing SNS service",
        );
        let sqs_publisher: Arc<dyn rustack_sns_core::publisher::SqsPublisher> =
            if let Some(ref sqs) = sqs_provider_arc {
                let publisher = Arc::new(RustackSqsPublisher::new(Arc::clone(sqs)));
                sns_publisher_handle = Some(Arc::clone(&publisher));
                publisher
            } else {
                Arc::new(rustack_sns_core::publisher::UnavailableSqsPublisher)
            };
        let sns_provider = Arc::new(RustackSns::new(sns_config.clone(), sqs_publisher));
        workers.register_resettable(
            rustack_core::ServiceId::Sns,
            Arc::clone(&sns_provider),
            RustackSns::reset,
        );
        workers.sns = Some(Arc::clone(&sns_provider));
        #[cfg(feature = "cloudwatch")]
        if let Some(ref sns_slot) = cw_alarm_sns {
            let _ = sns_slot.set(Arc::clone(&sns_provider));
        }
        let sns_handler = RustackSnsHandler::new(sns_provider);
        let sns_http_config = build_sns_http_config(&sns_config);
        let sns_service = SnsHttpService::new(Arc::new(sns_handler), sns_http_config);
        services.push(Box::new(service::SnsServiceRouter::new(sns_service)));
    }

    // ----- EventBridge (register before S3: S3 is the catch-all) -----
    #[cfg(feature = "events")]
    let mut events_delivery_handle: Option<Arc<LocalTargetDelivery>> = None;
    #[cfg(feature = "events")]
    if is_enabled("events") {
        let events_config = EventsConfig::from_env();
        info!(
            events_skip_signature_validation = events_config.skip_signature_validation,
            "initializing EventBridge service",
        );
        let delivery: Arc<dyn rustack_events_core::delivery::TargetDelivery> =
            if let Some(ref sqs) = sqs_provider_arc {
                let local = Arc::new(
                    LocalTargetDelivery::new(Arc::clone(sqs)).with_faults(Arc::clone(faults)),
                );
                #[cfg(feature = "sns")]
                if let Some(ref sns) = workers.sns {
                    local.attach_sns(Arc::clone(sns));
                }
                events_delivery_handle = Some(Arc::clone(&local));
                local
            } else {
                Arc::new(rustack_events_core::delivery::UnavailableTargetDelivery)
            };
        let events_provider = Arc::new(RustackEvents::new(events_config.clone(), delivery));
        workers.register_resettable(
            rustack_core::ServiceId::Events,
            Arc::clone(&events_provider),
            RustackEvents::reset,
        );
        workers.events_scheduler =
            runtime::EventSchedulerHandle::start(Arc::clone(&events_provider));
        workers.events = Some(Arc::clone(&events_provider));
        let events_handler = RustackEventsHandler::new(events_provider);
        let events_http_config = build_events_http_config(&events_config);
        let events_service = EventsHttpService::new(Arc::new(events_handler), events_http_config);
        services.push(Box::new(service::EventsServiceRouter::new(events_service)));
    }

    // ----- AWS FIS (Fault Injection Service, bridges onto FaultRegistry) -----
    if is_enabled("fis") {
        let region = settings::var("DEFAULT_REGION").unwrap_or_else(|_| "us-east-1".to_owned());
        let account =
            settings::var("DEFAULT_ACCOUNT_ID").unwrap_or_else(|_| "000000000000".to_owned());
        let fis_provider = Arc::new(fis::RustackFis::new(region, account, Arc::clone(faults)));
        workers.register_resettable(
            rustack_core::ServiceId::Fis,
            Arc::clone(&fis_provider),
            fis::RustackFis::reset,
        );
        services.push(Box::new(fis::FisServiceRouter::new(fis_provider)));
    }

    // ----- Amazon EventBridge Scheduler (SimClock-driven deterministic schedules) -----
    if is_enabled("scheduler") {
        let region = settings::var("DEFAULT_REGION").unwrap_or_else(|_| "us-east-1".to_owned());
        let account =
            settings::var("DEFAULT_ACCOUNT_ID").unwrap_or_else(|_| "000000000000".to_owned());
        let scheduler_provider = Arc::new(scheduler::RustackScheduler::new(region, account));
        #[cfg(feature = "sqs")]
        if let Some(ref sqs) = sqs_provider_arc {
            scheduler_provider.attach_sqs(Arc::clone(sqs));
        }
        #[cfg(feature = "sns")]
        if let Some(ref sns) = workers.sns {
            scheduler_provider.attach_sns(Arc::clone(sns));
        }
        #[cfg(feature = "events")]
        if let Some(ref events) = workers.events {
            scheduler_provider.attach_events(Arc::clone(events));
        }
        workers.register_resettable(
            rustack_core::ServiceId::Scheduler,
            Arc::clone(&scheduler_provider),
            scheduler::RustackScheduler::reset,
        );
        workers.scheduler = Some(Arc::clone(&scheduler_provider));
        services.push(Box::new(scheduler::SchedulerServiceRouter::new(
            scheduler_provider,
        )));
    }

    // ----- Amazon API Gateway REST API v1 (register before S3 catch-all) -----
    #[cfg_attr(not(feature = "lambda"), allow(unused_variables))]
    let apigw_v1_provider: Option<Arc<apigateway_v1::RustackApiGatewayV1>> =
        if is_enabled("apigateway") {
            let provider = Arc::new(apigateway_v1::RustackApiGatewayV1::new());
            workers.register_resettable(
                rustack_core::ServiceId::ApiGateway,
                Arc::clone(&provider),
                apigateway_v1::RustackApiGatewayV1::reset,
            );
            services.push(Box::new(apigateway_v1::ApiGatewayV1ServiceRouter::new(
                Arc::clone(&provider),
            )));
            Some(provider)
        } else {
            None
        };

    // ----- Amazon Bedrock Runtime (deterministic GenAI mock + chaos runtime) -----
    if is_enabled("bedrock-runtime") {
        let bedrock_provider = Arc::new(bedrock::RustackBedrock::new());
        workers.register_resettable(
            rustack_core::ServiceId::BedrockRuntime,
            Arc::clone(&bedrock_provider),
            bedrock::RustackBedrock::reset,
        );
        workers.bedrock = Some(Arc::clone(&bedrock_provider));
        services.push(Box::new(bedrock::BedrockServiceRouter::new(
            bedrock_provider,
        )));
    }

    // ----- Amazon Data Firehose (SimClock-buffered S3 delivery + GZIP) -----
    let firehose_provider: Option<Arc<firehose::RustackFirehose>> = if is_enabled("firehose") {
        let region = settings::var("DEFAULT_REGION").unwrap_or_else(|_| "us-east-1".to_owned());
        let account =
            settings::var("DEFAULT_ACCOUNT_ID").unwrap_or_else(|_| "000000000000".to_owned());
        let provider = Arc::new(firehose::RustackFirehose::new(region, account));
        workers.register_resettable(
            rustack_core::ServiceId::Firehose,
            Arc::clone(&provider),
            firehose::RustackFirehose::reset,
        );
        workers.firehose = Some(Arc::clone(&provider));
        services.push(Box::new(firehose::FirehoseServiceRouter::new(Arc::clone(
            &provider,
        ))));
        Some(provider)
    } else {
        None
    };

    // ----- Amazon EventBridge Pipes (SQS -> Filter -> Lambda Enrich -> Target) -----
    #[cfg_attr(not(feature = "lambda"), allow(unused_variables))]
    let pipes_provider: Option<Arc<pipes::RustackPipes>> = if is_enabled("pipes") {
        let region = settings::var("DEFAULT_REGION").unwrap_or_else(|_| "us-east-1".to_owned());
        let account =
            settings::var("DEFAULT_ACCOUNT_ID").unwrap_or_else(|_| "000000000000".to_owned());
        let provider = Arc::new(pipes::RustackPipes::new(region, account));
        #[cfg(feature = "sqs")]
        if let Some(ref sqs) = sqs_provider_arc {
            provider.attach_sqs(Arc::clone(sqs));
        }
        #[cfg(feature = "sns")]
        if let Some(ref sns) = workers.sns {
            provider.attach_sns(Arc::clone(sns));
        }
        #[cfg(feature = "events")]
        if let Some(ref events) = workers.events {
            provider.attach_events(Arc::clone(events));
        }
        if let Some(ref fh) = firehose_provider {
            provider.attach_firehose(Arc::clone(fh));
        }
        workers.register_resettable(
            rustack_core::ServiceId::Pipes,
            Arc::clone(&provider),
            pipes::RustackPipes::reset,
        );
        workers.pipes = Some(Arc::clone(&provider));
        services.push(Box::new(pipes::PipesServiceRouter::new(Arc::clone(
            &provider,
        ))));
        Some(provider)
    } else {
        None
    };

    // ----- AWS AppConfig & AppConfigData (SimClock progressive rollout + CW Alarm rollback) -----
    if is_enabled("appconfig") {
        let provider = Arc::new(appconfig::RustackAppConfig::new());
        #[cfg(feature = "cloudwatch")]
        if let Some(ref cw) = cw_provider_arc {
            provider.attach_cloudwatch(Arc::clone(cw));
        }
        workers.register_resettable(
            rustack_core::ServiceId::AppConfig,
            Arc::clone(&provider),
            appconfig::RustackAppConfig::reset,
        );
        workers.appconfig = Some(Arc::clone(&provider));
        services.push(Box::new(appconfig::AppConfigServiceRouter::new(provider)));
    }

    // ----- AWS X-Ray (distributed tracing + live ServiceGraph fused with TraceStore) -----
    if is_enabled("xray") {
        let region = settings::var("DEFAULT_REGION").unwrap_or_else(|_| "us-east-1".to_owned());
        let account =
            settings::var("DEFAULT_ACCOUNT_ID").unwrap_or_else(|_| "000000000000".to_owned());
        let provider = Arc::new(xray::RustackXRay::new(region, account, Arc::clone(traces)));
        workers.register_resettable(
            rustack_core::ServiceId::XRay,
            Arc::clone(&provider),
            xray::RustackXRay::reset,
        );
        workers.xray = Some(Arc::clone(&provider));
        services.push(Box::new(xray::XRayServiceRouter::new(provider)));
    }

    // ----- Amazon Route 53 (DNS, health checks & live RegionBlackout failover) -----
    if is_enabled("route53") {
        let provider = Arc::new(route53::RustackRoute53::new(Arc::clone(faults)));
        workers.register_resettable(
            rustack_core::ServiceId::Route53,
            Arc::clone(&provider),
            route53::RustackRoute53::reset,
        );
        workers.route53 = Some(Arc::clone(&provider));
        services.push(Box::new(route53::Route53ServiceRouter::new(provider)));
    }

    // ----- Amazon Cognito Identity Pools (JWT -> temporary STS credentials) -----
    if is_enabled("cognito-identity") {
        let region = settings::var("DEFAULT_REGION").unwrap_or_else(|_| "us-east-1".to_owned());
        let provider = Arc::new(cognito_identity::RustackCognitoIdentity::new(
            region,
            cognito_provider.clone(),
        ));
        workers.register_resettable(
            rustack_core::ServiceId::CognitoIdentity,
            Arc::clone(&provider),
            cognito_identity::RustackCognitoIdentity::reset,
        );
        workers.cognito_identity = Some(Arc::clone(&provider));
        services.push(Box::new(
            cognito_identity::CognitoIdentityServiceRouter::new(provider),
        ));
    }

    // ----- Amazon Bedrock Agent Runtime (local KB retrieval + citations + RAG chaos) -----
    if is_enabled("bedrock-agent-runtime") {
        let provider = Arc::new(bedrock_agent::RustackBedrockAgent::new());
        workers.register_resettable(
            rustack_core::ServiceId::BedrockAgentRuntime,
            Arc::clone(&provider),
            bedrock_agent::RustackBedrockAgent::reset,
        );
        workers.bedrock_agent = Some(Arc::clone(&provider));
        services.push(Box::new(bedrock_agent::BedrockAgentServiceRouter::new(
            provider,
        )));
    }

    // ----- CloudWatch Logs (register before S3: S3 is the catch-all) -----
    #[cfg(feature = "logs")]
    let mut logs_provider_arc: Option<Arc<RustackLogs>> = None;
    #[cfg(feature = "logs")]
    if is_enabled("logs") {
        let logs_config = LogsConfig::from_env();
        info!(
            logs_skip_signature_validation = logs_config.skip_signature_validation,
            "initializing CloudWatch Logs service",
        );
        let logs_provider = Arc::new(RustackLogs::new(logs_config.clone()));
        workers.register_resettable(
            rustack_core::ServiceId::Logs,
            Arc::clone(&logs_provider),
            RustackLogs::reset,
        );
        logs_provider_arc = Some(Arc::clone(&logs_provider));
        let logs_handler = RustackLogsHandler::new(logs_provider);
        let logs_http_config = build_logs_http_config(&logs_config);
        let logs_service = LogsHttpService::new(Arc::new(logs_handler), logs_http_config);
        services.push(Box::new(service::LogsServiceRouter::new(logs_service)));
    }

    // ----- KMS (register before S3: S3 is the catch-all) -----
    #[cfg(feature = "kms")]
    if let Some((kms_config, kms_provider)) = kms_provider_arc.clone() {
        info!(
            kms_skip_signature_validation = kms_config.skip_signature_validation,
            "initializing KMS service",
        );
        workers.register_resettable(
            rustack_core::ServiceId::Kms,
            Arc::clone(&kms_provider),
            RustackKms::reset,
        );
        let kms_handler = RustackKmsHandler::new(kms_provider);
        let kms_http_config = build_kms_http_config(&kms_config);
        let kms_service = KmsHttpService::new(Arc::new(kms_handler), kms_http_config);
        services.push(Box::new(service::KmsServiceRouter::new(kms_service)));
    }

    // ----- Kinesis (register before S3: S3 is the catch-all) -----
    #[cfg(feature = "kinesis")]
    let mut kinesis_provider_arc: Option<Arc<RustackKinesis>> = None;
    #[cfg(feature = "kinesis")]
    if is_enabled("kinesis") {
        let kinesis_config = KinesisConfig::from_env();
        info!(
            kinesis_skip_signature_validation = kinesis_config.skip_signature_validation,
            "initializing Kinesis service",
        );
        let kinesis_provider = Arc::new(RustackKinesis::new(kinesis_config.clone()));
        workers.register_resettable(
            rustack_core::ServiceId::Kinesis,
            Arc::clone(&kinesis_provider),
            RustackKinesis::reset,
        );
        kinesis_provider_arc = Some(Arc::clone(&kinesis_provider));
        #[cfg(feature = "events")]
        if let Some(ref delivery) = events_delivery_handle {
            delivery.attach_kinesis(Arc::clone(&kinesis_provider));
        }
        let kinesis_handler = RustackKinesisHandler::new(kinesis_provider);
        let kinesis_http_config = build_kinesis_http_config(&kinesis_config);
        let kinesis_service =
            KinesisHttpService::new(Arc::new(kinesis_handler), kinesis_http_config);
        services.push(Box::new(service::KinesisServiceRouter::new(
            kinesis_service,
        )));
    }

    // ----- Secrets Manager (register before S3: S3 is the catch-all) -----
    #[cfg(feature = "secretsmanager")]
    if is_enabled("secretsmanager") {
        let sm_config = SecretsManagerConfig::from_env();
        info!(
            secretsmanager_skip_signature_validation = sm_config.skip_signature_validation,
            "initializing Secrets Manager service",
        );
        let mut sm = RustackSecretsManager::new(sm_config.clone());
        #[cfg(feature = "kms")]
        if let Some((_, ref kms)) = kms_provider_arc {
            let iam_enforce =
                settings::var("RUSTACK_IAM_MODE").is_ok_and(|v| v.eq_ignore_ascii_case("enforce"));
            sm = sm.with_kms_crypto(Arc::new(
                kms_bridge::LocalKmsCryptoBridge::new(
                    Arc::clone(kms),
                    "alias/aws/secretsmanager",
                    #[cfg(feature = "iam")]
                    workers.iam.clone(),
                    iam_enforce,
                )
                .with_faults(Arc::clone(faults)),
            ));
        }
        let sm_provider = Arc::new(sm);
        workers.register_resettable(
            rustack_core::ServiceId::SecretsManager,
            Arc::clone(&sm_provider),
            RustackSecretsManager::reset,
        );
        workers.secretsmanager = Some(Arc::clone(&sm_provider));
        let sm_handler = RustackSecretsManagerHandler::new(sm_provider);
        let sm_http_config = build_secretsmanager_http_config(&sm_config);
        let sm_service = SecretsManagerHttpService::new(Arc::new(sm_handler), sm_http_config);
        services.push(Box::new(service::SecretsManagerServiceRouter::new(
            sm_service,
        )));
    }

    // ----- API Gateway v2 (register before Lambda and S3: S3 is the catch-all) -----
    #[cfg(feature = "apigatewayv2")]
    if is_enabled("apigatewayv2") {
        let apigw_config = ApiGatewayV2Config::from_env();
        info!(
            apigatewayv2_skip_signature_validation = apigw_config.skip_signature_validation,
            "initializing API Gateway v2 service",
        );
        let mut apigw = RustackApiGatewayV2::new(apigw_config.clone())?;
        if let Some(ref cog) = cognito_provider {
            apigw =
                apigw
                    .with_jwt_verifier(Arc::clone(cog)
                        as Arc<dyn rustack_apigatewayv2_core::provider::JwtVerifier>);
        }
        let apigw_provider = Arc::new(apigw);
        providers.register_apigatewayv2(Arc::clone(&apigw_provider));
        workers.register_resettable(
            rustack_core::ServiceId::ApiGatewayV2,
            Arc::clone(&apigw_provider),
            RustackApiGatewayV2::reset,
        );
        let apigw_handler = RustackApiGatewayV2Handler::new(Arc::clone(&apigw_provider));
        let apigw_http_config = build_apigatewayv2_http_config(&apigw_config);
        let apigw_service =
            ApiGatewayV2HttpService::new(Arc::new(apigw_handler), apigw_http_config);
        services.push(Box::new(service::ApiGatewayV2ManagementRouter::new(
            apigw_service,
        )));
        services.push(Box::new(service::ApiGatewayV2ExecutionRouter::new(
            Arc::clone(&apigw_provider),
        )));
    }

    // ----- S3 provider (built early so Lambda code fetches and the
    // CloudFront data plane can share it; S3 registration stays last) -----
    #[cfg(feature = "s3")]
    let s3_event_sink: Option<Arc<crate::s3_event_bridge::LocalS3EventSink>> = if is_enabled("s3") {
        Some(Arc::new(crate::s3_event_bridge::LocalS3EventSink {
            #[cfg(feature = "sqs")]
            sqs: sqs_provider_arc.clone(),
            #[cfg(feature = "sns")]
            sns: workers.sns.clone(),
            #[cfg(feature = "events")]
            events: workers.events.clone(),
            #[cfg(feature = "lambda")]
            lambda: std::sync::OnceLock::new(),
            faults: Some(Arc::clone(faults)),
        }))
    } else {
        None
    };
    #[cfg(feature = "s3")]
    let s3_provider_arc: Option<Arc<RustackS3>> = if is_enabled("s3") {
        let s3_config = S3Config::from_env();
        info!(
            s3_domain = %s3_config.s3_domain,
            s3_virtual_hosting = s3_config.s3_virtual_hosting,
            s3_skip_signature_validation = s3_config.s3_skip_signature_validation,
            "initializing S3 service",
        );
        let mut s3_provider = RustackS3::new(s3_config);
        if let Some(ref sink) = s3_event_sink {
            s3_provider.set_event_sink(
                Arc::clone(sink) as Arc<dyn rustack_s3_core::notification::S3EventSink>
            );
        }
        Some(Arc::new(s3_provider))
    } else {
        None
    };
    #[cfg(feature = "s3")]
    if let Some(s3_provider) = s3_provider_arc.as_ref() {
        #[cfg(feature = "dynamodb")]
        let _ = ddb_s3_bridge.s3.set(Arc::clone(s3_provider));
        if let Some(ref fh) = firehose_provider {
            fh.attach_s3(Arc::clone(s3_provider));
        }
        services.push(Box::new(s3_extensions::S3ExtensionRouter::new(Arc::clone(
            s3_provider,
        ))));
        providers.register_s3(Arc::clone(s3_provider));
        workers.register_resettable(
            rustack_core::ServiceId::S3,
            Arc::clone(s3_provider),
            RustackS3::reset,
        );
        workers.s3 = Some(Arc::clone(s3_provider));
    }

    // ----- Lambda (register before S3: S3 is the catch-all) -----
    #[cfg(feature = "lambda")]
    if is_enabled("lambda") {
        let lambda_config = LambdaConfig::from_env()?;
        info!(
            lambda_skip_signature_validation = lambda_config.skip_signature_validation,
            lambda_docker_enabled = lambda_config.docker_enabled,
            lambda_executor = ?lambda_config.executor,
            "initializing Lambda service",
        );
        // Wire the in-process S3 code fetcher when S3 is available. When it is
        // not, S3 code packages are rejected at creation time with a clear
        // error instead of failing later at invoke.
        #[cfg(feature = "s3")]
        let code_fetcher: Arc<dyn S3CodeFetcher> = match s3_provider_arc.as_ref() {
            Some(s3) => Arc::new(crate::lambda_s3_bridge::LambdaS3CodeFetcher::new(
                Arc::clone(s3),
            )),
            None => Arc::new(UnavailableS3CodeFetcher),
        };
        #[cfg(not(feature = "s3"))]
        let code_fetcher: Arc<dyn S3CodeFetcher> = Arc::new(UnavailableS3CodeFetcher);
        #[cfg(all(feature = "lambda", unix))]
        let lambda_provider = match installation {
            Some(installation) => installation.provider(FunctionStore::new(
                lambda_data_directory().join("lambda-code"),
            ))?,
            None => RustackLambda::new(lambda_config.clone()),
        };
        #[cfg(not(unix))]
        let lambda_provider = RustackLambda::new(lambda_config.clone());
        let lambda_dest_sink = Arc::new(stepfunctions_sdk_bridge::LocalLambdaAsyncDestSink {
            #[cfg(feature = "sqs")]
            sqs: sqs_provider_arc.clone(),
            #[cfg(feature = "sns")]
            sns: workers.sns.clone(),
            #[cfg(feature = "events")]
            events: workers.events.clone(),
            lambda: std::sync::OnceLock::new(),
        });
        let mut lambda_provider = lambda_provider
            .with_code_fetcher(code_fetcher)
            .with_async_dest_sink(Arc::clone(&lambda_dest_sink)
                as Arc<dyn rustack_lambda_core::provider::AsyncDestinationSink>);
        #[cfg(feature = "logs")]
        if let Some(ref logs_provider) = logs_provider_arc {
            lambda_provider = lambda_provider.with_log_sink(Arc::new(
                stepfunctions_sdk_bridge::LocalLambdaLogSink {
                    logs: Arc::clone(logs_provider),
                },
            ));
        }
        let lambda_provider = Arc::new(lambda_provider);
        let _ = lambda_dest_sink.lambda.set(Arc::clone(&lambda_provider));
        #[cfg(feature = "sns")]
        if let Some(ref publisher) = sns_publisher_handle {
            publisher.attach_lambda(Arc::clone(&lambda_provider));
        }
        #[cfg(feature = "events")]
        if let Some(ref delivery) = events_delivery_handle {
            delivery.attach_lambda(Arc::clone(&lambda_provider));
        }
        #[cfg(feature = "s3")]
        if let Some(ref sink) = s3_event_sink {
            let _ = sink.lambda.set(Arc::clone(&lambda_provider));
        }
        if let Some(ref apigw_v1) = apigw_v1_provider {
            apigw_v1.attach_lambda(Arc::clone(&lambda_provider));
        }
        if let Some(ref pipes) = pipes_provider {
            pipes.attach_lambda(Arc::clone(&lambda_provider));
        }
        providers.register_lambda(Arc::clone(&lambda_provider));
        workers.register_resettable(
            rustack_core::ServiceId::Lambda,
            Arc::clone(&lambda_provider),
            RustackLambda::reset,
        );
        workers.esm_supervisor = crate::esm_supervisor::EsmSupervisorHandle::start(
            Arc::clone(&lambda_provider),
            Arc::clone(faults),
            #[cfg(feature = "sqs")]
            sqs_provider_arc.clone(),
            #[cfg(feature = "dynamodbstreams")]
            workers.dynamodb_streams.clone(),
            #[cfg(feature = "kinesis")]
            kinesis_provider_arc.clone(),
        );
        workers.lambda = Some(Arc::clone(&lambda_provider));
        let lambda_handler = RustackLambdaHandler::new(Arc::clone(&lambda_provider));
        services.push(Box::new(s3_extensions::LambdaResponseStreamRouter::new(
            Arc::clone(&lambda_provider),
        )));
        let lambda_http_config = build_lambda_http_config(&lambda_config);
        let lambda_service = LambdaHttpService::new(Arc::new(lambda_handler), lambda_http_config);
        services.push(Box::new(service::LambdaServiceRouter::new(
            lambda_service,
            Arc::clone(&lambda_provider),
        )));
    }

    #[cfg(feature = "stepfunctions")]
    let workflows = if is_enabled("stepfunctions") {
        let region = settings::var("DEFAULT_REGION").unwrap_or_else(|_| "us-east-1".to_owned());
        let account =
            settings::var("DEFAULT_ACCOUNT_ID").unwrap_or_else(|_| "000000000000".to_owned());
        let scope = TenantScope::new("aws", &region, &account)?;
        let skip = settings::var("STEPFUNCTIONS_SKIP_SIGNATURE_VALIDATION")
            .map_or(true, |value| value == "true");
        let config = StepFunctionsHttpConfig::new(
            RequestScope::new("aws".to_owned(), region, account)?,
            skip,
            build_credential_provider(),
        )?;
        #[cfg(feature = "lambda")]
        let aws_sdk_exec: Option<
            Arc<dyn rustack_cli::stepfunctions_bridge::AwsSdkTaskExecutor>,
        > = Some(Arc::new(
            stepfunctions_sdk_bridge::LocalAwsSdkTaskExecutor {
                #[cfg(feature = "dynamodb")]
                dynamodb: workers.dynamodb.clone(),
                #[cfg(feature = "sqs")]
                sqs: workers.sqs.clone(),
                #[cfg(feature = "sns")]
                sns: workers.sns.clone(),
                #[cfg(feature = "events")]
                events: workers.events.clone(),
                #[cfg(feature = "s3")]
                s3: workers.s3.clone(),
            },
        ));
        let workflow = WorkflowRuntime::new_with_aws_sdk(
            scope,
            settings::budgets(),
            #[cfg(feature = "lambda")]
            workers.lambda.clone(),
            #[cfg(feature = "lambda")]
            aws_sdk_exec,
        )?;
        #[cfg(feature = "events")]
        if let Some(ref delivery) = events_delivery_handle {
            delivery.attach_stepfunctions(Arc::clone(&workflow.api));
        }
        providers.register_workflows(workflow.archive);
        workers.workflows = Some(workflow.status);
        workers.register_resettable(
            rustack_core::ServiceId::StepFunctions,
            Arc::clone(&workflow.api),
            rustack_cli::stepfunctions_api::StepFunctionsApi::reset_state,
        );
        let http = StepFunctionsHttpService::new(workflow.api, config);
        services.insert(0, Box::new(service::StepFunctionsServiceRouter::new(http)));
        Some(workflow.owner)
    } else {
        None
    };

    // ----- CloudFront (management + data plane, register before S3 catch-all) -----
    #[cfg(feature = "cloudfront")]
    if is_enabled("cloudfront") {
        let cf_config = CloudFrontConfig::from_env();
        info!(
            cloudfront_skip_signature_validation = cf_config.skip_signature_validation,
            cloudfront_domain_suffix = %cf_config.domain_suffix,
            "initializing CloudFront service",
        );
        let cf_provider = Arc::new(RustackCloudFront::new(cf_config.clone()));
        providers.register_cloudfront(Arc::clone(&cf_provider));
        workers.register_resettable(
            rustack_core::ServiceId::CloudFront,
            Arc::clone(&cf_provider),
            RustackCloudFront::reset,
        );
        let cf_http_config = build_cloudfront_http_config(&cf_config);
        let cf_service =
            CloudFrontHttpService::new(Arc::new(Arc::clone(&cf_provider)), cf_http_config);

        // Data plane (register first — it matches a narrower path prefix).
        #[cfg(feature = "cloudfront-dataplane")]
        {
            let mut builder = DataPlane::builder()
                .cloudfront(Arc::clone(&cf_provider))
                .config(DataPlaneConfig::from_env());
            if let Some(s3) = s3_provider_arc.as_ref() {
                builder = builder.s3(Arc::clone(s3));
            }
            let plane = builder
                .build()
                .map_err(|error| anyhow::anyhow!("initialize CloudFront data plane: {error}"))?;
            providers.register_cloudfront_cache(plane.clone());
            services.push(Box::new(service::CloudFrontDataPlaneRouter::new(plane)));
        }

        services.push(Box::new(service::CloudFrontServiceRouter::new(cf_service)));
    }

    // Register S3 last if enabled.
    #[cfg(feature = "s3")]
    if let Some(s3_provider) = s3_provider_arc {
        let s3_config = S3Config::from_env();
        let s3_handler = handler::RustackHandler((*s3_provider).clone());
        let s3_http_config = build_s3_http_config(&s3_config);
        let s3_service = S3HttpService::new(s3_handler, s3_http_config);
        services.push(Box::new(service::S3ServiceRouter::new(s3_service)));
    }

    workers.enabled_services = services.iter().map(|svc| svc.service_id()).collect();

    Ok(Runtime {
        services,
        providers,
        workers,
        #[cfg(feature = "stepfunctions")]
        workflows,
    })
}

#[cfg(all(feature = "lambda", unix))]
fn lambda_data_directory() -> std::path::PathBuf {
    settings::var("DATA_DIR").map_or_else(
        |_| rustack_core::RustackConfig::default().data_dir.into(),
        Into::into,
    )
}

async fn resolve_tls_acceptor(cli_self_signed: bool) -> Result<Option<tokio_rustls::TlsAcceptor>> {
    let cert_path = settings::var("RUSTACK_TLS_CERT")
        .ok()
        .filter(|v| !v.is_empty());
    let key_path = settings::var("RUSTACK_TLS_KEY")
        .ok()
        .filter(|v| !v.is_empty());
    if let (Some(cert), Some(key)) = (cert_path.as_deref(), key_path.as_deref()) {
        return Ok(Some(
            tls::acceptor_from_pem_files(std::path::Path::new(cert), std::path::Path::new(key))
                .await?,
        ));
    }
    if cert_path.is_some() ^ key_path.is_some() {
        anyhow::bail!("both RUSTACK_TLS_CERT and RUSTACK_TLS_KEY must be set together");
    }
    let env_self_signed = settings::var("RUSTACK_TLS_SELF_SIGNED")
        .is_ok_and(|v| matches!(v.as_str(), "1" | "true" | "yes" | "TRUE" | "YES"));
    if cli_self_signed || env_self_signed {
        return Ok(Some(tls::self_signed_acceptor()?));
    }
    Ok(None)
}

fn shutdown_cleanup_reserve(shutdown: Duration, docker_cleanup: Option<Duration>) -> Duration {
    let floor = (shutdown / 10).min(Duration::from_secs(1));
    docker_cleanup.map_or(floor, |cleanup| cleanup.min(shutdown / 2).max(floor))
}

fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("create runtime")?;
    let result = runtime.block_on(run());
    // The supervisor has already joined normal work and reaped children. A blocked
    // filesystem spawn_blocking cannot be aborted; do not let Tokio's destructor
    // turn a reported shutdown timeout into an unbounded process hang.
    runtime.shutdown_timeout(Duration::ZERO);
    result
}

// Sequential supervisor steps stay explicit rather than being folded into helpers.
#[allow(clippy::too_many_lines)]
async fn run() -> Result<()> {
    // Parse CLI flags once and dispatch. Help / version are handled before
    // any tracing or config work so they're cheap and side-effect free.
    let run_flags = match classify_args(std::env::args()) {
        CliAction::Help => {
            print!("{}", help_text());
            return Ok(());
        }
        CliAction::Version => {
            print!("{}", version_text());
            return Ok(());
        }
        CliAction::UnknownFlag(flag) => {
            eprintln!("error: unrecognised flag '{flag}'\n");
            eprint!("{}", help_text());
            std::process::exit(2);
        }
        CliAction::MissingFlagValue(flag) => {
            eprintln!("error: flag '{flag}' requires a value\n");
            eprint!("{}", help_text());
            std::process::exit(2);
        }
        CliAction::HealthCheck => {
            let config = settings::initialize().await?;
            let mut addr = config.listen();
            if addr.ip().is_unspecified() {
                addr.set_ip(if addr.is_ipv6() {
                    std::net::Ipv6Addr::LOCALHOST.into()
                } else {
                    std::net::Ipv4Addr::LOCALHOST.into()
                });
            }
            if let Err(error) = run_health_check(&addr.to_string()).await {
                eprintln!("health check failed: {error:#}");
                std::process::exit(1);
            }
            return Ok(());
        }
        CliAction::Subcommand(cmd) => {
            return cli_tools::run_subcommand(cmd).await;
        }
        CliAction::Run(flags) => flags,
    };

    let config = settings::initialize().await?;
    let listen_addr = gateway_listen_addr();
    let log = log_level();
    init_tracing(&log)?;

    let env_strict_aws = settings::var("RUSTACK_STRICT_AWS")
        .is_ok_and(|v| matches!(v.as_str(), "1" | "true" | "yes" | "TRUE" | "YES"));
    let strict_aws = run_flags.strict_aws || env_strict_aws;
    settings::set_strict_aws(strict_aws);

    let env_enable_faults = settings::var("RUSTACK_ENABLE_FAULTS")
        .is_ok_and(|v| matches!(v.as_str(), "1" | "true" | "yes" | "TRUE" | "YES"));
    let chaos_seed = run_flags.chaos_seed.or_else(|| {
        settings::var("RUSTACK_CHAOS_SEED")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
    });
    let faults = Arc::new(match chaos_seed {
        Some(seed) => FaultRegistry::with_seed(run_flags.enable_faults || env_enable_faults, seed),
        None => FaultRegistry::new(run_flags.enable_faults || env_enable_faults),
    });

    let profile = run_flags
        .profile
        .or_else(|| {
            settings::var("RUSTACK_PROFILE")
                .ok()
                .and_then(|v| RuntimeProfile::from_str_opt(&v))
        })
        .unwrap_or_default();
    let budgets = profile.apply_to(settings::budgets());

    let physics_profile = run_flags
        .physics
        .or_else(|| {
            settings::var("RUSTACK_PHYSICS")
                .ok()
                .map(|v| PhysicsProfile::from_env_str(&v))
        })
        .unwrap_or(if strict_aws {
            PhysicsProfile::AwsRealistic
        } else {
            PhysicsProfile::Instant
        });
    let physics = Arc::new(PhysicsEngine::new(
        PhysicsConfig::for_profile(physics_profile),
        chaos_seed.unwrap_or(0x51A7_C0DE_1234_5678),
    ));

    let iam_mode = run_flags
        .iam_mode
        .or_else(|| {
            settings::var("RUSTACK_IAM_MODE")
                .ok()
                .map(|v| IamMode::from_env_str(&v))
        })
        .unwrap_or(if strict_aws {
            IamMode::Enforce
        } else {
            IamMode::Off
        });
    let iam = Arc::new(IamEvaluator::new(iam_mode));

    let recorder_enabled = settings::var("RUSTACK_RECORDER_ENABLED")
        .is_ok_and(|v| matches!(v.as_str(), "1" | "true" | "yes" | "TRUE" | "YES"));
    let recorder_capacity = settings::var("RUSTACK_RECORDER_CAPACITY")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(DEFAULT_RECORDER_CAPACITY);
    let recorder = Arc::new(RequestRecorder::new(recorder_enabled, recorder_capacity));
    let metrics = Arc::new(GatewayMetrics::new());
    let finops = Arc::new(FinOpsTracker::default());
    let health_guard = Arc::new(BenchmarkHealthGuard::new());
    let _health_guard_task = health_guard.spawn_monitor();
    let namespaces = Arc::new(NamespaceRegistry::new());
    let traces = Arc::new(TraceStore::default());

    let tls_acceptor = resolve_tls_acceptor(run_flags.tls_self_signed).await?;
    let admin_listen_addr = run_flags
        .admin_listen
        .or_else(|| settings::var("RUSTACK_ADMIN_LISTEN").ok());
    let admin_token = settings::var("RUSTACK_ADMIN_TOKEN")
        .ok()
        .filter(|v| !v.is_empty())
        .map(|v| Arc::new(SecretString::from(v)));
    let admin_readonly_token = settings::var("RUSTACK_ADMIN_READONLY_TOKEN")
        .ok()
        .filter(|v| !v.is_empty())
        .map(|v| Arc::new(SecretString::from(v)));
    if let Some(seed) = chaos_seed {
        rustack_core::rng::global().reseed(seed);
    }

    let snapshot_config = run_flags
        .snapshot
        .map(SnapshotConfig::from_name)
        .transpose()?;

    let enabled = parse_enabled_services();

    for name in &enabled {
        if !is_compiled_in(name) {
            anyhow::bail!(
                "requested service '{name}' is unknown or not compiled in; see rustack --help"
            );
        }
    }
    config.validate_credentials(&enabled)?;
    info!(settings = ?config, "validated runtime configuration");
    let startup_deadline =
        Instant::now() + Duration::from_secs(settings::budgets().startup_seconds);
    #[cfg(feature = "lambda")]
    let gateway_instance = if enabled.iter().any(|name| name == "lambda") {
        Some(
            GatewayInstanceId::generate_owned(
                startup_deadline.min(Instant::now() + Duration::from_secs(60)),
            )
            .await
            .context("generate runtime gateway identity")?,
        )
    } else {
        None
    };
    #[cfg(all(feature = "lambda", unix))]
    let mut docker: Option<DockerRuntime> = None;
    #[cfg(all(feature = "lambda", unix))]
    let mut startup_listener = None;
    #[cfg(all(feature = "lambda", unix))]
    let installation = if enabled.iter().any(|name| name == "lambda") {
        let lambda = LambdaConfig::from_env()?;
        if lambda.executor == ExecutorBackend::Docker {
            let settings = DockerRuntimeSettings::from_lookup(
                |key| settings::var(key).ok(),
                &settings::budgets(),
                lambda.idle_timeout,
            )?;
            let instance = gateway_instance.context("Lambda gateway identity absent")?;
            let startup =
                DockerStartupConfig::new(settings, lambda_data_directory(), instance, lambda)?;
            let mut owner = DockerRuntime::new(startup)?;
            let qualification = async {
                let addr: SocketAddr = listen_addr.parse().context("invalid bind address")?;
                let listener = Arc::new(bind_before_deadline(addr, startup_deadline).await?);
                lambda_docker::qualify(listener.clone(), &mut owner, instance, startup_deadline)
                    .await?;
                let installed = owner.installation()?;
                Result::<_>::Ok((listener, installed))
            }
            .await;
            let (listener, installed) = match qualification {
                Ok(qualified) => qualified,
                Err(error) => {
                    let cleanup = owner
                        .shutdown(
                            Instant::now()
                                + Duration::from_secs(settings::budgets().shutdown_seconds),
                        )
                        .await;
                    if cleanup.is_err() {
                        tracing::error!("startup Docker cleanup remains owned");
                    }
                    return Err(error);
                }
            };
            startup_listener = Some(listener);
            docker = Some(owner);
            Some(installed)
        } else {
            None
        }
    } else {
        None
    };
    let construction = build_services_with_runtime(
        |name| enabled.iter().any(|s| s == name),
        &faults,
        &physics,
        &traces,
        #[cfg(all(feature = "lambda", unix))]
        installation,
    );
    let mut runtime = match construction {
        Ok(runtime) => runtime,
        Err(error) => {
            #[cfg(all(feature = "lambda", unix))]
            if lambda_docker::shutdown(
                &mut docker,
                Instant::now() + Duration::from_secs(settings::budgets().shutdown_seconds),
            )
            .await
            .is_err()
            {
                tracing::error!("startup Docker cleanup remains owned");
            }
            return Err(error);
        }
    };
    #[cfg(all(feature = "lambda", unix))]
    if let Some(owner) = &docker {
        runtime.workers.docker = Some(owner.status());
    }

    if runtime.services.is_empty() {
        anyhow::bail!(
            "no services enabled. Check the SERVICES environment variable and compiled feature \
             flags."
        );
    }

    let mut snapshot = SnapshotSession::new(snapshot_config);
    #[cfg(all(feature = "lambda", unix))]
    let diagnostic_startup = startup_listener.is_some();
    let startup_work = async {
        let work = async {
            snapshot.load(&runtime.providers, startup_deadline).await?;
            #[cfg(feature = "lambda")]
            if let Some(lambda) = &runtime.workers.lambda {
                lambda.validate_runtime_restore()?;
            }
            #[cfg(all(feature = "lambda", unix))]
            if let Some(owner) = &docker {
                owner.installation()?;
            }
            Result::<()>::Ok(())
        };
        #[cfg(all(feature = "lambda", unix))]
        match startup_listener.as_ref() {
            Some(listener) => {
                lambda_docker::observe(
                    listener.clone(),
                    gateway_instance.context("Lambda gateway identity absent")?,
                    work,
                    startup_deadline,
                )
                .await?;
            }
            None => work.await?,
        }
        #[cfg(not(all(feature = "lambda", unix)))]
        work.await?;
        let addr: SocketAddr = listen_addr
            .parse()
            .with_context(|| format!("invalid bind address: {listen_addr}"))?;
        #[cfg(all(feature = "lambda", unix))]
        let listener = match startup_listener.take() {
            Some(listener) => listener,
            None => Arc::new(bind_before_deadline(addr, startup_deadline).await?),
        };
        #[cfg(not(all(feature = "lambda", unix)))]
        let listener = Arc::new(bind_before_deadline(addr, startup_deadline).await?);
        Result::<_>::Ok((addr, listener))
    };
    #[cfg(all(feature = "lambda", unix))]
    let startup = if diagnostic_startup {
        startup_work.await
    } else {
        tokio::time::timeout_at(startup_deadline, startup_work)
            .await
            .context("runtime startup observation deadline exceeded")
            .and_then(|result| result)
    };
    #[cfg(not(all(feature = "lambda", unix)))]
    let startup = tokio::time::timeout_at(startup_deadline, startup_work)
        .await
        .context("runtime startup observation deadline exceeded")
        .and_then(|result| result);
    let (addr, listener) = match startup {
        Ok(started) => started,
        Err(error) => {
            let cleanup_deadline =
                Instant::now() + Duration::from_secs(settings::budgets().shutdown_seconds);
            if let Err(cleanup) = snapshot.finish(cleanup_deadline).await {
                tracing::error!(error = %cleanup, "startup snapshot cleanup incomplete");
            }
            let cleanup = runtime.abort_startup(cleanup_deadline).await;
            #[cfg(all(feature = "lambda", unix))]
            if lambda_docker::shutdown(&mut docker, cleanup_deadline)
                .await
                .is_err()
            {
                tracing::error!("startup Docker cleanup remains owned");
            }
            snapshot.quarantine();
            if let Err(cleanup) = cleanup {
                tracing::error!(error = %cleanup, "startup cleanup incomplete");
            }
            return Err(error);
        }
    };

    let admin_listener = if let Some(ref admin_addr_str) = admin_listen_addr {
        let admin_addr: SocketAddr = admin_addr_str
            .parse()
            .with_context(|| format!("invalid admin bind address: {admin_addr_str}"))?;
        Some(Arc::new(
            bind_before_deadline(admin_addr, startup_deadline).await?,
        ))
    } else {
        None
    };

    let Runtime {
        services,
        providers,
        workers,
        #[cfg(feature = "stepfunctions")]
        mut workflows,
    } = runtime;
    let workers = Arc::new(workers);
    iam.set_live_resolver(Arc::new(crate::iam_bridge::LiveAwsPolicyResolver {
        #[cfg(feature = "iam")]
        iam: workers.iam.clone(),
        #[cfg(feature = "sts")]
        sts: workers.sts.clone(),
        #[cfg(feature = "s3")]
        s3: workers.s3.clone(),
        #[cfg(feature = "sqs")]
        sqs: workers.sqs.clone(),
    }));
    if let Ok(otlp_url) = std::env::var("RUSTACK_OTLP_ENDPOINT")
        && !otlp_url.trim().is_empty()
    {
        let (tx, rx) = tokio::sync::mpsc::channel(4096);
        traces.set_otlp_sender(tx);
        spawn_otlp_pusher(otlp_url, rx);
    }

    let non_loopback = !addr.ip().is_loopback();
    let control = Arc::new(ControlPlane {
        faults: Arc::clone(&faults),
        metrics,
        recorder,
        physics,
        finops,
        iam,
        health_guard,
        namespaces,
        traces,
        workers: Arc::clone(&workers),
        security: AdminSecurity {
            token: admin_token,
            readonly_token: admin_readonly_token,
            fail_closed_non_loopback: non_loopback && admin_listener.is_none(),
        },
    });
    let gateway = GatewayService::new(services)
        .with_budgets(budgets.clone())
        .with_control_plane(control);
    #[cfg(feature = "lambda")]
    let gateway = match gateway_instance {
        Some(instance) => gateway.with_runtime_identity(instance),
        None => gateway,
    };
    let service_names = gateway.service_names();

    info!(
        %addr,
        profile = profile.as_str(),
        tls = tls_acceptor.is_some(),
        admin_listen = ?admin_listen_addr,
        services = ?service_names,
        version = VERSION,
        "starting Rustack Server",
    );

    #[cfg(all(feature = "lambda", unix))]
    let docker_cleanup = workers
        .docker
        .as_ref()
        .map(|_| Duration::from_secs(settings::budgets().lambda_docker_cleanup_seconds));
    #[cfg(not(all(feature = "lambda", unix)))]
    let docker_cleanup = None;
    let cleanup_reserve = shutdown_cleanup_reserve(
        Duration::from_secs(budgets.shutdown_seconds),
        docker_cleanup,
    );
    let (deadline, serve_result) = match serve(
        listener,
        admin_listener,
        tls_acceptor,
        gateway,
        budgets,
        cleanup_reserve,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => (
            Instant::now() + Duration::from_secs(settings::budgets().shutdown_seconds),
            Err(error),
        ),
    };
    let work_deadline = deadline - cleanup_reserve;
    let save_result = async {
        serve_result?;
        workers.quiesce_producers(work_deadline).await?;
        #[cfg(feature = "stepfunctions")]
        if let Some(workflows) = &mut workflows {
            workflows.quiesce(work_deadline).await?;
        }
        workers.quiesce_consumers(work_deadline).await?;
        snapshot.save(&providers, VERSION, work_deadline).await?;
        Result::<()>::Ok(())
    }
    .await;
    let stop_result = async {
        let snapshot_result = snapshot.finish(deadline).await;
        #[cfg(feature = "stepfunctions")]
        let workflow_result = match &mut workflows {
            Some(workflows) => workflows.shutdown(deadline).await,
            None => Ok(()),
        };
        let worker_result =
            match tokio::time::timeout_at(deadline, workers.shutdown(deadline)).await {
                Ok(result) => result.context("runtime shutdown failed"),
                Err(_) => Err(anyhow::anyhow!(
                    "resource cleanup incomplete: shutdown deadline exceeded; dropping providers \
                     now (kill_on_drop reaps remaining children)"
                )),
            };
        #[cfg(all(feature = "lambda", unix))]
        let docker_result = lambda_docker::shutdown(&mut docker, deadline).await;
        snapshot_result?;
        #[cfg(feature = "stepfunctions")]
        workflow_result?;
        worker_result?;
        #[cfg(all(feature = "lambda", unix))]
        docker_result?;
        Result::<()>::Ok(())
    }
    .await;
    if save_result.is_err() || stop_result.is_err() {
        snapshot.quarantine();
    }
    save_result?;
    stop_result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_should_reserve_docker_cleanup_within_the_deadline_and_preserve_native_grace() {
        for (seconds, cleanup, expected_millis) in [
            (30, None, 1000),
            (60, None, 1000),
            (1, None, 100),
            (30, Some(10), 10000),
            (60, Some(60), 30000),
            (1, Some(60), 500),
        ] {
            assert_eq!(
                shutdown_cleanup_reserve(
                    Duration::from_secs(seconds),
                    cleanup.map(Duration::from_secs)
                ),
                Duration::from_millis(expected_millis)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_should_refuse_expired_startup_before_opening_listener() -> Result<()> {
        let reservation = TcpListener::bind("127.0.0.1:0").await?;
        let address = reservation.local_addr()?;
        drop(reservation);
        let deadline = Instant::now() + Duration::from_secs(1);
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(bind_before_deadline(address, deadline).await.is_err());
        assert!(tokio::net::TcpStream::connect(address).await.is_err());
        Ok(())
    }

    #[cfg(feature = "stepfunctions")]
    use std::num::NonZeroU64;

    #[cfg(feature = "stepfunctions")]
    use hyper::server::conn::http1;
    #[cfg(feature = "stepfunctions")]
    use rustack_core::http::BodyBudget;
    use tokio::io::AsyncWriteExt;
    #[cfg(feature = "stepfunctions")]
    use tokio::{io::AsyncReadExt, net::TcpStream};

    use super::*;

    async fn probe_fixture(status: &str, body: &str) -> Result<Result<()>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: \
             {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut servers = JoinSet::new();
        servers.spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            stream.write_all(response.as_bytes()).await
        });
        let result = run_health_check(&address.to_string()).await;
        while let Some(joined) = servers.join_next().await {
            joined??;
        }
        Ok(result)
    }

    #[cfg(feature = "stepfunctions")]
    async fn gateway_exchange(gateway: GatewayService, wire: String) -> Result<String> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let server = async {
            let (stream, _) = listener.accept().await?;
            http1::Builder::new()
                .serve_connection(TokioIo::new(stream), gateway)
                .await?;
            Result::<()>::Ok(())
        };
        let client = async {
            let mut stream = TcpStream::connect(address).await?;
            stream.write_all(wire.as_bytes()).await?;
            let mut response = Vec::new();
            stream.take(32_769).read_to_end(&mut response).await?;
            anyhow::ensure!(response.len() <= 32_768, "fixture response exceeded cap");
            Result::<String>::Ok(String::from_utf8(response)?)
        };
        let (server, client) = tokio::join!(
            tokio::time::timeout_at(deadline, server),
            tokio::time::timeout_at(deadline, client)
        );
        server??;
        client?
    }

    #[cfg(feature = "stepfunctions")]
    #[tokio::test]
    async fn test_should_prioritize_workflow_target_over_conflicting_path_and_signing_scope()
    -> Result<()> {
        let runtime = build_services(|name| {
            ["stepfunctions", "lambda", "sns", "sqs", "s3", "dynamodb"].contains(&name)
        })?;
        let Runtime {
            services,
            workers,
            mut workflows,
            ..
        } = runtime;
        assert_eq!(
            services.first().map(|service| service.name()),
            Some("stepfunctions")
        );
        let workers = Arc::new(workers);
        let gateway = GatewayService::new(services).with_workers(workers.clone());
        let result = async {
            for (path, headers) in [
                (
                    "/2015-03-31/functions/Fn/invocations",
                    "X-Amz-Target: AWSStepFunctions.ListStateMachines\r\nContent-Type: \
                     application/x-amz-json-1.0\r\n",
                ),
                (
                    "/",
                    "X-Amz-Target: AWSStepFunctions.ListStateMachines\r\nContent-Type: \
                     application/x-www-form-urlencoded\r\nAuthorization: AWS4-HMAC-SHA256 \
                     Credential=local/date/us-east-1/sns/aws4_request\r\n",
                ),
                (
                    "/",
                    "X-Amz-Target: DynamoDB_20120810.ListTables\r\nX-Amz-Target: \
                     AWSStepFunctions.ListStateMachines\r\nContent-Type: \
                     application/x-amz-json-1.0\r\n",
                ),
            ] {
                let wire = format!(
                    "POST {path} HTTP/1.1\r\nHost: localhost\r\n{headers}Content-Length: \
                     2\r\nConnection: close\r\n\r\n{{}}"
                );
                let response = gateway_exchange(gateway.clone(), wire).await?;
                anyhow::ensure!(
                    response.starts_with("HTTP/1.1 400"),
                    "wrong route response: {response}"
                );
                let (_, body) = response.split_once("\r\n\r\n").context("error body")?;
                let error: serde_json::Value = serde_json::from_str(body)?;
                assert_eq!(error["__type"], "ValidationException");
                assert_eq!(error["message"], "Invalid HTTP request envelope");
            }
            Result::<()>::Ok(())
        }
        .await;
        workflows
            .as_mut()
            .context("workflow owner")?
            .shutdown(Instant::now() + Duration::from_secs(5))
            .await?;
        workers
            .shutdown(Instant::now() + Duration::from_secs(30))
            .await?;
        result
    }

    #[cfg(feature = "stepfunctions")]
    #[tokio::test]
    async fn test_should_preserve_modeled_timeout_envelope_through_actual_gateway() -> Result<()> {
        let runtime = WorkflowRuntime::new(
            TenantScope::default(),
            settings::RuntimeBudgets::default(),
            #[cfg(feature = "lambda")]
            None,
        )?;
        let scope = RequestScope::new("aws".into(), "us-east-1".into(), "000000000000".into())?;
        let total = Duration::from_secs(1);
        let body = BodyBudget::new(2 * 1024 * 1024, total, total)?;
        let config = StepFunctionsHttpConfig::new(scope, true, None)?.with_budgets(body, total)?;
        let router = service::StepFunctionsServiceRouter::new(StepFunctionsHttpService::new(
            runtime.api,
            config,
        ));
        let gateway = GatewayService::new(vec![Box::new(router)])
            .with_request_seconds(NonZeroU64::new(1).context("request duration")?);
        let mut owner = runtime.owner;
        let response = gateway_exchange(
            gateway,
            "POST / HTTP/1.1\r\nHost: localhost\r\nX-Amz-Target: \
             AWSStepFunctions.ListStateMachines\r\nContent-Type: \
             application/x-amz-json-1.0\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{"
                .to_owned(),
        )
        .await;
        owner
            .quiesce(Instant::now() + Duration::from_secs(5))
            .await?;
        let response = response?;
        assert!(response.starts_with("HTTP/1.1 408"), "{response}");
        assert!(
            response.to_ascii_lowercase().contains("x-amzn-requestid:"),
            "{response}"
        );
        let (_, body) = response.split_once("\r\n\r\n").context("timeout body")?;
        let error: serde_json::Value = serde_json::from_str(body)?;
        assert_eq!(error["__type"], "RequestTimeoutException");
        Ok(())
    }

    #[cfg(feature = "stepfunctions")]
    #[tokio::test]
    async fn test_should_route_actual_socket_requests_to_real_workflow_and_capabilities()
    -> Result<()> {
        let runtime = build_services(|name| name == "stepfunctions")?;
        let Runtime {
            services,
            workers,
            mut workflows,
            ..
        } = runtime;
        let gateway = GatewayService::new(services).with_workers(Arc::new(workers));
        let result = async {
            let response = gateway_exchange(
                gateway.clone(),
                "POST / HTTP/1.1\r\nHost: localhost\r\nX-Amz-Target: \
                 AWSStepFunctions.ListStateMachines\r\nContent-Type: \
                 application/x-amz-json-1.0\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                    .to_owned(),
            )
            .await?;
            anyhow::ensure!(
                response.starts_with("HTTP/1.1 200"),
                "workflow route did not succeed"
            );
            anyhow::ensure!(
                response.contains("\"stateMachines\":[]"),
                "real empty registry response missing"
            );
            let response = gateway_exchange(
                gateway,
                "GET /_rustack/capabilities HTTP/1.1\r\nHost: localhost\r\nConnection: \
                 close\r\n\r\n"
                    .to_owned(),
            )
            .await?;
            let (_, body) = response.split_once("\r\n\r\n").context("capability body")?;
            let capabilities: serde_json::Value = serde_json::from_str(body)?;
            anyhow::ensure!(capabilities["ready"] == true, "workflow gateway not ready");
            anyhow::ensure!(
                capabilities["workflows"]["stateTypes"]
                    .as_array()
                    .is_some_and(|states| states.len() == 8
                        && states.contains(&serde_json::json!("Parallel"))
                        && states.contains(&serde_json::json!("Map")))
                    && capabilities["workflows"]["limits"]["frames"] == 4096,
                "installed structured profile or frame limit not reported"
            );
            anyhow::ensure!(
                capabilities["workflows"]["lambdaRequestResponse"] == false,
                "pure service advertised Lambda"
            );
            anyhow::ensure!(
                capabilities["workflows"]["snapshot"] == "resources-and-history",
                "snapshot coverage was overstated"
            );
            Result::<()>::Ok(())
        }
        .await;
        let cleanup = workflows
            .as_mut()
            .context("workflow owner")?
            .quiesce(Instant::now() + Duration::from_secs(5))
            .await;
        cleanup?;
        result
    }

    #[cfg(feature = "stepfunctions")]
    #[tokio::test]
    async fn test_should_register_real_workflow_service_and_shared_health() -> Result<()> {
        let mut runtime = build_services(|name| name == "stepfunctions" || name == "s3")?;
        let workflow = runtime
            .services
            .iter()
            .position(|service| service.name() == "stepfunctions")
            .context("workflow router")?;
        if let Some(s3) = runtime
            .services
            .iter()
            .position(|service| service.name() == "s3")
        {
            assert!(workflow < s3);
        }
        assert!(is_compiled_in("stepfunctions"));
        assert!(
            parse_services_value("")
                .iter()
                .any(|name| name == "stepfunctions")
        );
        assert!(runtime.workers.diagnostics().ready);
        assert!(runtime.workers.workflow_capabilities().is_some());
        runtime
            .workflows
            .as_mut()
            .context("workflow owner")?
            .quiesce(Instant::now() + Duration::from_secs(5))
            .await?;
        assert!(!runtime.workers.diagnostics().ready);
        Ok(())
    }

    #[tokio::test]
    async fn test_should_parse_health_status_not_substrings() -> Result<()> {
        let valid = r#"{"ready":true,"services":{"s3":"running"}}"#;
        probe_fixture("200 OK", valid).await??;
        assert!(probe_fixture("500 Error", valid).await?.is_err());
        assert!(probe_fixture("200 OK", "200 OK running").await?.is_err());
        assert!(
            probe_fixture("200 OK", r#"{"ready":false,"services":{"s3":"running"}}"#)
                .await?
                .is_err()
        );
        assert!(
            probe_fixture("200 OK", r#"{"ready":true,"services":{}}"#)
                .await?
                .is_err()
        );
        assert!(probe_fixture("200 OK", &"x".repeat(65_537)).await?.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_should_bound_health_probe_without_response_eof() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let mut servers = JoinSet::new();
        servers.spawn(async move {
            let (stream, _) = listener.accept().await?;
            let _held_stream = stream;
            std::future::pending::<()>().await;
            Result::<()>::Ok(())
        });
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            run_health_check(&address.to_string()),
        )
        .await?;
        assert!(result.is_err());
        servers.abort_all();
        while let Some(joined) = servers.join_next().await {
            assert!(joined.is_err_and(|error| error.is_cancelled()));
        }
        Ok(())
    }

    #[test]
    fn test_should_reject_positionals_and_conflicting_runtime_flags() {
        for args in [
            vec!["rustack", "typo"],
            vec!["rustack", "--snapshot", "one", "--snapshot", "two"],
            vec!["rustack", "--health-check", "--snapshot", "dev"],
            vec!["rustack", "--snapshot=dev", "--health-check"],
        ] {
            assert!(matches!(classify_args(args), CliAction::UnknownFlag(_)));
        }
    }

    #[test]
    fn test_should_parse_services_value_default() {
        // Empty string = all compiled-in services.
        let services = parse_services_value("");
        if cfg!(feature = "s3") {
            assert!(services.contains(&"s3".to_string()));
        }
        if cfg!(feature = "dynamodb") {
            assert!(services.contains(&"dynamodb".to_string()));
        }
    }

    #[test]
    fn test_should_parse_services_value_explicit() {
        let services = parse_services_value("dynamodb");
        assert_eq!(services, vec!["dynamodb"]);
    }

    #[test]
    fn test_should_parse_services_value_multiple() {
        let services = parse_services_value("s3, dynamodb");
        assert_eq!(services, vec!["s3", "dynamodb"]);
    }

    #[test]
    fn test_should_parse_services_value_whitespace() {
        // Whitespace-only = all compiled-in services.
        let services = parse_services_value("  ");
        assert_eq!(services, parse_services_value(""));
    }

    #[test]
    fn test_should_parse_services_value_case_insensitive() {
        let services = parse_services_value("S3,DynamoDB");
        assert_eq!(services, vec!["s3", "dynamodb"]);
    }

    #[test]
    fn test_should_detect_compiled_services() {
        assert_eq!(is_compiled_in("s3"), cfg!(feature = "s3"));
        assert_eq!(is_compiled_in("dynamodb"), cfg!(feature = "dynamodb"));
        assert_eq!(is_compiled_in("sqs"), cfg!(feature = "sqs"));
        assert_eq!(is_compiled_in("ssm"), cfg!(feature = "ssm"));
        assert_eq!(is_compiled_in("sns"), cfg!(feature = "sns"));
        assert_eq!(is_compiled_in("lambda"), cfg!(feature = "lambda"));
        assert_eq!(is_compiled_in("events"), cfg!(feature = "events"));
        assert_eq!(is_compiled_in("logs"), cfg!(feature = "logs"));
        assert_eq!(is_compiled_in("kms"), cfg!(feature = "kms"));
        assert_eq!(is_compiled_in("kinesis"), cfg!(feature = "kinesis"));
        assert_eq!(
            is_compiled_in("secretsmanager"),
            cfg!(feature = "secretsmanager")
        );
        assert_eq!(is_compiled_in("ses"), cfg!(feature = "ses"));
        assert_eq!(
            is_compiled_in("apigatewayv2"),
            cfg!(feature = "apigatewayv2")
        );
    }

    #[cfg(feature = "s3")]
    #[test]
    fn test_should_build_s3_http_config_from_s3_config() {
        let config = S3Config::from_env();
        let http_config = build_s3_http_config(&config);

        assert_eq!(http_config.domain, config.s3_domain);
        assert_eq!(http_config.virtual_hosting, config.s3_virtual_hosting);
        assert_eq!(
            http_config.skip_signature_validation,
            config.s3_skip_signature_validation
        );
        assert_eq!(http_config.region, config.default_region);
    }

    #[test]
    fn test_should_classify_no_args_as_run() {
        assert_eq!(
            classify_args(["rustack"]),
            CliAction::Run(RunFlags::default())
        );
    }

    #[test]
    fn test_should_classify_enable_faults_flag() {
        assert_eq!(
            classify_args(["rustack", "--enable-faults"]),
            CliAction::Run(RunFlags {
                enable_faults: true,
                ..RunFlags::default()
            })
        );
        assert_eq!(
            classify_args([
                "rustack",
                "--snapshot=dev",
                "--enable-faults",
                "--profile",
                "benchmark",
                "--physics",
                "aws_realistic",
                "--iam-mode=audit",
                "--chaos-seed",
                "12345",
                "--tls-self-signed",
                "--strict-aws",
            ]),
            CliAction::Run(RunFlags {
                snapshot: Some("dev".to_owned()),
                enable_faults: true,
                profile: Some(RuntimeProfile::Benchmark),
                admin_listen: None,
                physics: Some(PhysicsProfile::AwsRealistic),
                iam_mode: Some(IamMode::Audit),
                chaos_seed: Some(12345),
                tls_self_signed: true,
                strict_aws: true,
            })
        );
    }

    #[test]
    fn test_should_classify_long_help_flag() {
        assert_eq!(classify_args(["rustack", "--help"]), CliAction::Help);
    }

    #[test]
    fn test_should_classify_short_help_flag() {
        assert_eq!(classify_args(["rustack", "-h"]), CliAction::Help);
    }

    #[test]
    fn test_should_classify_long_version_flag() {
        assert_eq!(classify_args(["rustack", "--version"]), CliAction::Version);
    }

    #[test]
    fn test_should_classify_short_version_flag() {
        assert_eq!(classify_args(["rustack", "-v"]), CliAction::Version);
    }

    #[test]
    fn test_should_classify_health_check_flag() {
        assert_eq!(
            classify_args(["rustack", "--health-check"]),
            CliAction::HealthCheck
        );
    }

    #[test]
    fn test_should_prefer_help_over_other_flags() {
        // Help wins even when combined with --health-check.
        assert_eq!(
            classify_args(["rustack", "--health-check", "--help"]),
            CliAction::Help
        );
    }

    #[test]
    fn test_should_classify_unknown_flag() {
        assert_eq!(
            classify_args(["rustack", "--nope"]),
            CliAction::UnknownFlag("--nope".to_string())
        );
    }

    #[test]
    fn test_should_classify_snapshot_flag() {
        assert_eq!(
            classify_args(["rustack", "--snapshot", "dev"]),
            CliAction::Run(RunFlags {
                snapshot: Some("dev".to_owned()),
                ..RunFlags::default()
            })
        );
    }

    #[test]
    fn test_should_classify_snapshot_equals_flag() {
        assert_eq!(
            classify_args(["rustack", "--snapshot=dev"]),
            CliAction::Run(RunFlags {
                snapshot: Some("dev".to_owned()),
                ..RunFlags::default()
            })
        );
    }

    #[test]
    fn test_should_reject_missing_snapshot_value() {
        assert_eq!(
            classify_args(["rustack", "--snapshot"]),
            CliAction::MissingFlagValue("--snapshot".to_owned())
        );
    }

    #[test]
    fn test_help_text_includes_binary_name_and_version() {
        let text = help_text();
        assert!(text.contains(BIN_NAME));
        assert!(text.contains(VERSION));
        assert!(text.contains("--help"));
        assert!(text.contains("--version"));
        assert!(text.contains("--health-check"));
        assert!(text.contains("--snapshot"));
        assert!(text.contains("GATEWAY_LISTEN"));
    }

    #[test]
    fn test_version_text_is_name_and_version() {
        assert_eq!(version_text(), format!("{BIN_NAME} {VERSION}\n"));
    }

    #[cfg(feature = "dynamodb")]
    #[test]
    fn test_should_build_dynamodb_http_config_from_dynamodb_config() {
        let config = DynamoDBConfig::from_env();
        let http_config = build_dynamodb_http_config(&config);

        assert_eq!(
            http_config.skip_signature_validation,
            config.skip_signature_validation
        );
        assert_eq!(http_config.region, config.default_region);
    }
}
