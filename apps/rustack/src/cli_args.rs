//! Command-line argument classification, help/version formatting, and service
//! feature-flag resolution for the `rustack` binary.

use rustack_core::{
    iam_eval::IamMode,
    physics::PhysicsProfile,
    settings::{self, RuntimeProfile},
};

use crate::cli_tools;

/// Server version reported in health check and `--version` responses.
pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Binary name reported in `--help` / `--version` output.
pub(crate) const BIN_NAME: &str = "rustack";

/// Short product description used by `--help`.
pub(crate) const DESCRIPTION: &str = env!("CARGO_PKG_DESCRIPTION");

/// Runtime flags parsed for [`CliAction::Run`].
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RunFlags {
    pub(crate) snapshot: Option<String>,
    pub(crate) enable_faults: bool,
    pub(crate) profile: Option<RuntimeProfile>,
    pub(crate) admin_listen: Option<String>,
    pub(crate) physics: Option<PhysicsProfile>,
    pub(crate) iam_mode: Option<IamMode>,
    pub(crate) chaos_seed: Option<u64>,
    pub(crate) tls_self_signed: bool,
    pub(crate) strict_aws: bool,
}

/// Classification of command-line invocation.
///
/// Parsed once up front by [`classify_args`] so `main` can dispatch without
/// scanning argv repeatedly.
#[derive(Debug, PartialEq)]
pub(crate) enum CliAction {
    /// Start the gateway server (the default).
    Run(RunFlags),
    /// Execute a built-in CLI subcommand (`doctor`, `env`, `bench`, `chaos`, `replay`,
    /// `tls trust`, `deploy`, `terraform-override`).
    Subcommand(cli_tools::Subcommand),
    /// Print help text to stdout and exit 0.
    Help,
    /// Print version to stdout and exit 0.
    Version,
    /// Probe the gateway health endpoint.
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
            let mut save_baseline = None;
            let mut diff_baseline = None;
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
                    "--save-baseline" if i + 1 < rest.len() => {
                        save_baseline = Some(std::path::PathBuf::from(&rest[i + 1]));
                        i += 2;
                    }
                    "--diff-baseline" if i + 1 < rest.len() => {
                        diff_baseline = Some(std::path::PathBuf::from(&rest[i + 1]));
                        i += 2;
                    }
                    other => return Some(CliAction::UnknownFlag(other.to_owned())),
                }
            }
            Some(CliAction::Subcommand(cli_tools::Subcommand::Replay {
                trace_path: std::path::PathBuf::from(trace),
                endpoint,
                speed,
                save_baseline,
                diff_baseline,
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
/// Precedence: `--help` > `--version` > `--health-check`.
#[allow(clippy::too_many_lines)]
pub(crate) fn classify_args<I, S>(args: I) -> CliAction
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
pub(crate) fn help_text() -> String {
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
pub(crate) fn version_text() -> String {
    format!("{BIN_NAME} {VERSION}\n")
}

/// Exhaustive compile-time check of whether a canonical [`rustack_core::ServiceId`]
/// was compiled into this binary.
pub(crate) const fn is_service_compiled_in(id: rustack_core::ServiceId) -> bool {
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
pub(crate) fn is_compiled_in(name: &str) -> bool {
    name.parse::<rustack_core::ServiceId>()
        .is_ok_and(is_service_compiled_in)
}

/// Parse the `SERVICES` environment variable into a list of service names.
///
/// If `SERVICES` is unset or empty, returns all compiled-in services.
pub(crate) fn parse_enabled_services() -> Vec<String> {
    let raw = settings::var("SERVICES").unwrap_or_default();
    parse_services_value(&raw)
}

/// Parse a comma-separated services string into a list of service names.
///
/// If the input is empty, returns all compiled-in top-level services derived
/// exhaustively from [`rustack_core::ServiceId::ALL`].
pub(crate) fn parse_services_value(raw: &str) -> Vec<String> {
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
