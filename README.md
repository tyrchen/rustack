<p align="center">
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a> · <a href="https://tyrchen.github.io/rustack/">Docs &amp; Overview</a> · <a href="https://tyrchen.github.io/rustack/services.html">33 AWS Services</a> · <a href="https://tyrchen.github.io/rustack/chaos.html">Chaos 5.0 &amp; Explore</a> · <a href="https://tyrchen.github.io/rustack/api.html">CLI &amp; API</a> · <a href="https://github.com/tyrchen/rustack/releases">Releases</a>
</p>

# Rustack

[![Release](https://img.shields.io/github/v/release/tyrchen/rustack?color=D97757&label=release)](https://github.com/tyrchen/rustack/releases)
[![crates.io](https://img.shields.io/crates/v/rustack-cli?color=orange)](https://crates.io/crates/rustack-cli)
[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg)](LICENSE)
[![AWS Services](https://img.shields.io/badge/AWS%20Services-33%20Closed%20Lifecycle-0071E3)](https://tyrchen.github.io/rustack/services.html)
[![Runtime E2E](https://img.shields.io/badge/Black--Box%20E2E-1%2C621%20Passing-1B7A4E)](https://tyrchen.github.io/rustack/)
[![Rust 2024](https://img.shields.io/badge/Rust-2024%20Edition-orange.svg)](rust-toolchain.toml)

**A single-binary, pure-Rust AWS digital twin, high-concurrency benchmark engine, and Chaos Engineering 5.0 platform — hosting 33 canonical AWS services behind `http://127.0.0.1:4566` with `#![forbid(unsafe_code)]`, deterministic `SimClock` time-travel, microsecond hot snapshots, AWS physics throttling, FinOps cost attribution, and an embedded Chaos Studio 5.0 Web UI with a live X-Ray Service Dependency Graph.**

Rustack lets you test real AWS SDK, CLI, and IaC applications at native speed without cloud bills, flaky external sandboxes, or slow Docker-heavy emulators — and automatically hunt down non-idempotent writes, retry storms, stale-read races, and cascading outages before production.

---

## What Rustack Does

| Pillar | What's Included | Highlights | Docs |
| :--- | :--- | :--- | :--- |
| **33 AWS Services (9-Dimension Closure)** | **Storage & Data**: S3 (Conditional Deletes `If-Match`/`x-amz-if-match-size`/`DeleteObjects`, Multipart `partNumber` slicing, CRR Bucket Replication, S3 Select SQL EventStream, Object Lock, Lifecycle, Presigned URLs), DynamoDB (Sparse GSI/LSI, Transactions, PartiQL `ExecuteStatement`/`BatchExecuteStatement`/`ExecuteTransaction`, Backup/Restore/PITR, S3 `ExportTableToPointInTime`/`ImportTable`), DynamoDB Streams · **Messaging & Pipelines**: SQS (FIFO, DLQ, `StartMessageMoveTask`), SNS, EventBridge, EventBridge Scheduler, EventBridge Pipes, Kinesis, Data Firehose (GZIP -> S3), SES · **Compute, Edge & GenAI**: Lambda (Native/Docker + Hot-Reload Dev Bridge + Function URLs + `InvokeWithResponseStream` + Alias Weighted Canary Routing), Step Functions (ASL + `RedriveExecution` + `TestState`), API Gateway v1 & v2 (HTTP/WebSocket + JWT + API Key Quotas), CloudFront, Route 53 (Hosted Zones, Health Checks, `TestDNSAnswer` with live `RegionBlackout` failover), Bedrock Runtime (Converse/Stream, Tool Calling, Agent Chaos, `ApplyGuardrail`), Bedrock Agent Runtime (local KB `Retrieve`, `RetrieveAndGenerate` citations, `InvokeAgent` EventStream & RAG Chaos) · **Security, Identity & Ops**: IAM (`--iam-mode enforce`), STS, KMS (RFC 5480 EC/RSA), Cognito User Pools (RS256 JWKS + live key rotation), Cognito Identity Pools (JWT -> temporary STS credentials), SSM, Secrets Manager (dual-stage rotation), CloudWatch Metrics/Alarms, CloudWatch Logs, AWS X-Ray (fused live `ServiceGraph`), AWS FIS, AWS AppConfig (Progressive Rollout + Alarm Auto-Rollback) | Every single service passes an automated **9-dimension full lifecycle closure** contract (`GET /_rustack/lifecycle` -> `closed: true`, `closureGaps: []`, `31/31` stateful services resettable & hot-snapshottable), stateful `proptest` reference-model checking across S3 (CRUD + Versioning/DeleteMarker), DynamoDB (CRUD + Transactions + Sparse GSI), SQS FIFO & IAM Policy evaluator, and **1,621 orthogonal black-box runtime E2E tests** | [33 Services Matrix ↗](https://tyrchen.github.io/rustack/services.html) |
| **Chaos Engineering 5.0 & Auto-Explorer 2.0** | **Concurrency, Auth & Dynamic Faults**: `BarrierRace` (deterministic microsecond concurrency collision barrier for TOCTOU/lost-update/oversell races), `CredentialExpiry` (`ExpiredTokenException`/`ExpiredToken`), Cognito JWKS hot-rotation & Secrets Manager dual-stage rotation chaos, `MetastableOverload` (hysteresis concurrency collapse), `StaleConnectionReset` (Keep-Alive pool poisoning), `RegionReadOnly` / `RegionBlackout` (coupled to Route 53 DNS failover), `FaultWaveform` (`RampUp` / `Sawtooth` / `Spike`), `DependencyOutage`, `PostExecution`, `StaleRead`, `ClockSkew`, `PoisonPill`, `SqsLeaseExpiryRace`, `PartialBatch`, L4 `AcceptReset` / `TcpReset` / `Blackhole` / `BandwidthThrottle` · **Deterministic Cutpoint Explorer 2.0**: `rustack chaos explore` combines Hot Snapshots + `SimClock` + semantic cutpoints + **Delta-Debugging Shrinking** (`--combo-size`, `--shrink`) to minimize failing fault sets into `.rustack-repro` bundles · **AWS FIS & GameDay CLI**: Native `/experimentTemplates` + `/experiments` API and `rustack gameday run` with Resilience Scorecard CI gates | **Zero overhead when idle** (single `Relaxed` atomic fast-path load); reproduces concurrency races in <10ms and discovers non-idempotent bugs automatically | [Chaos 5.0 Guide ↗](https://tyrchen.github.io/rustack/chaos.html) |
| **31/31 Hot Snapshots, O(1) Gateway, `--strict-aws` 2.0 & Embedded Engine** | **O(1) Zero-Allocation Gateway & Rolling Health Guard**: L1-cache-resident O(1) route dispatch table across AWS JSON, SigV4 Query & S3 requests + 4-second lock-free rolling-window `BenchmarkHealthGuard` · **31/31 Full-Stack Hot Snapshots & 6-Service `X-Rustack-Namespace`**: Microsecond atomic take/restore across all 31 stateful services (including Step Functions, KMS, SNS, EventBridge, Logs, Kinesis, Cognito, Firehose, Pipes, AppConfig, X-Ray) + `rustack replay --save-baseline / --diff-baseline` deterministic CI regression engine · **`--strict-aws` 2.0**: Enforces SigV4 `X-Amz-Date` 15-min `SimClock` skew window (`403 RequestTimeTooSkewed`), S3 `MaxKeys <= 1000` cap, Lambda 256 KiB async & EventBridge 256 KiB batch limits, SQS 256 KiB batch total, DynamoDB 16 MiB batch write, defaulting to `--iam-mode enforce` + `aws_realistic` physics · **FinOps & Chaos Studio 5.0**: Live projected 30-day USD bill attribution and full-width embedded Web Inspector at `/_rustack/ui` | Single `rustack` binary + zero-subprocess `< 2ms` **`rustack_cli::embedded::InProcessRustack`** + `rustack bench`, `rustack replay --diff-baseline`, `rustack terraform-override`, `rustack doctor`, `rustack env`, `rustack deploy` | [CLI & API Reference ↗](https://tyrchen.github.io/rustack/api.html) |

---

## Quick Start

### 1. Install

```bash
# From crates.io
cargo install rustack-cli

# From source (Rust 2024 edition)
cargo install --git https://github.com/tyrchen/rustack rustack-cli
```

### 2. Boot & Point Any AWS SDK / CLI at Rustack

```bash
# Start all 33 services with benchmark profile and opt-in chaos control plane
rustack --profile benchmark --enable-faults

# Configure your shell in one line
eval "$(rustack env)"

# Use standard AWS CLI or any AWS SDK (Rust, Go, Python, TypeScript, Java)
aws s3 mb s3://orders
aws dynamodb create-table --table-name ledger \
  --key-schema AttributeName=pk,KeyType=HASH \
  --attribute-definitions AttributeName=pk,AttributeType=S \
  --billing-mode PAY_PER_REQUEST

# Open Chaos Studio 5.0 & Live X-Ray Service Graph in your browser
open http://127.0.0.1:4566/_rustack/ui
```

### 3. Run GameDays, Discover Bugs Automatically & Benchmark

```bash
# Run a built-in Golden Chaos GameDay drill with Resilience Scorecard assertions
rustack gameday run --preset kms-blast-radius

# Automatically search every AWS call cutpoint for non-idempotent / invariant bugs
rustack chaos explore \
  --workload "./scripts/checkout_flow.sh" \
  --invariant "./scripts/verify_ledger_balance.sh" \
  --faults post_exec_500,pre_exec_503 \
  --output-repro ./bug-repro.json

# Generate a drop-in Terraform override.tf for all 33 services
rustack terraform-override --output override.tf

# Run with strict AWS production limits + IAM enforce + realistic physics
rustack --strict-aws --enable-faults
```

---

## Documentation

| Topic | Markdown / Repo Guide | Interactive Web Docs |
| :--- | :--- | :--- |
| **Overview & Architecture** | [docs/index.md](docs/index.md) | [tyrchen.github.io/rustack/](https://tyrchen.github.io/rustack/) |
| **33 AWS Services Matrix** | [docs/workflows-guide.md](docs/workflows-guide.md) | [tyrchen.github.io/rustack/services.html](https://tyrchen.github.io/rustack/services.html) |
| **Chaos 5.0, FIS & `chaos explore`** | [docs/runtime-hardening.md](docs/runtime-hardening.md) | [tyrchen.github.io/rustack/chaos.html](https://tyrchen.github.io/rustack/chaos.html) |
| **CLI, Control-Plane API & FinOps** | [docs/smoke-tests.md](docs/smoke-tests.md) · [docs/pulumi.md](docs/pulumi.md) | [tyrchen.github.io/rustack/api.html](https://tyrchen.github.io/rustack/api.html) |
| **Releasing & Qualification** | [docs/releasing.md](docs/releasing.md) · [CHANGELOG.md](CHANGELOG.md) | [GitHub Releases](https://github.com/tyrchen/rustack/releases) |

---

## Workspace Overview

```text
rustack/
├── apps/rustack/    # Single `rustack` binary: gateway, control plane, Chaos Studio 5.0 UI,
│                    # CLI subcommands (bench, chaos, gameday, replay, deploy, doctor),
│                    # Bedrock 2.0 + Agent Runtime, X-Ray, Route 53, Cognito Identity Pools,
│                    # FIS, Scheduler, APIGW v1, Firehose, Pipes, AppConfig,
│                    # and 1,621 black-box runtime E2E tests across 12 suites
├── crates/          # Core runtime (`rustack-core`, `rustack-auth`) plus dedicated model/http/core
│                    # crates for S3, DynamoDB, Streams, SQS, SNS, Events, Lambda, Step Functions,
│                    # KMS, IAM, STS, SSM, Secrets Manager, CloudWatch, Logs, Kinesis, SES,
│                    # API Gateway v2, and CloudFront
└── docs/            # Bilingual GitHub Pages documentation site & technical guides
```

---

## License

MIT + NO CLAUDE (`MITNC-1.0`) — see [LICENSE](LICENSE).

Copyright © 2025–2026 Tyr Chen
