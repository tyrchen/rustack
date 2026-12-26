<p align="center">
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a> · <a href="https://tyrchen.github.io/rustack/">Docs &amp; Overview</a> · <a href="https://tyrchen.github.io/rustack/services.html">29 AWS Services</a> · <a href="https://tyrchen.github.io/rustack/chaos.html">Chaos 4.0 &amp; Explore</a> · <a href="https://tyrchen.github.io/rustack/api.html">CLI &amp; API</a> · <a href="https://github.com/tyrchen/rustack/releases">Releases</a>
</p>

# Rustack

[![Release](https://img.shields.io/github/v/release/tyrchen/rustack?color=D97757&label=release)](https://github.com/tyrchen/rustack/releases)
[![crates.io](https://img.shields.io/crates/v/rustack-cli?color=orange)](https://crates.io/crates/rustack-cli)
[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg)](LICENSE)
[![AWS Services](https://img.shields.io/badge/AWS%20Services-29%20Closed%20Lifecycle-0071E3)](https://tyrchen.github.io/rustack/services.html)
[![Runtime E2E](https://img.shields.io/badge/Black--Box%20E2E-1%2C599%20Passing-1B7A4E)](https://tyrchen.github.io/rustack/)
[![Rust 2024](https://img.shields.io/badge/Rust-2024%20Edition-orange.svg)](rust-toolchain.toml)

**A single-binary, pure-Rust AWS digital twin, high-concurrency benchmark engine, and Chaos Engineering 4.0 platform — hosting 29 canonical AWS services behind `http://127.0.0.1:4566` with `#![forbid(unsafe_code)]`, deterministic `SimClock` time-travel, microsecond hot snapshots, AWS physics throttling, FinOps cost attribution, and an embedded Chaos Studio 4.0 Web UI.**

Rustack lets you test real AWS SDK, CLI, and IaC applications at native speed without cloud bills, flaky external sandboxes, or slow Docker-heavy emulators — and automatically hunt down non-idempotent writes, retry storms, stale-read races, and cascading outages before production.

---

## What Rustack Does

| Pillar | What's Included | Highlights | Docs |
| :--- | :--- | :--- | :--- |
| **29 AWS Services (9-Dimension Closure)** | **Storage & Data**: S3 (Multipart `partNumber` slicing, CRR Bucket Replication, S3 Select SQL EventStream, Object Lock, Lifecycle, Presigned URLs), DynamoDB (Sparse GSI/LSI, Transactions, PartiQL `ExecuteStatement`/`BatchExecuteStatement`/`ExecuteTransaction`, Backup/Restore/PITR, S3 `ExportTableToPointInTime`/`ImportTable`), DynamoDB Streams · **Messaging & Pipelines**: SQS (FIFO, DLQ, `StartMessageMoveTask`), SNS, EventBridge, EventBridge Scheduler, EventBridge Pipes, Kinesis, Data Firehose (GZIP -> S3), SES · **Compute, API & GenAI**: Lambda (Native/Docker + Hot-Reload Dev Bridge + Function URLs + `InvokeWithResponseStream` + Alias Weighted Canary Routing), Step Functions, API Gateway v1 & v2 (HTTP/WebSocket + JWT + API Key Quotas), CloudFront, Amazon Bedrock Runtime (Converse/Stream, Tool Calling, Agent Chaos, `ApplyGuardrail`) · **Security, Config & Ops**: IAM (`--iam-mode enforce`), STS, KMS (RFC 5480 EC/RSA), Cognito User Pools (RS256 JWKS), SSM, Secrets Manager, CloudWatch Metrics/Alarms, CloudWatch Logs, AWS FIS, AWS AppConfig (Progressive Rollout + Alarm Auto-Rollback) | Every single service passes an automated **9-dimension full lifecycle closure** contract (`GET /_rustack/lifecycle` -> `closed: true`, `closureGaps: []`) and **1,599 orthogonal black-box runtime E2E tests** | [29 Services Matrix ↗](https://tyrchen.github.io/rustack/services.html) |
| **Chaos Engineering 4.0 & Auto-Explorer** | **Dynamic & Structural Faults**: `MetastableOverload` (hysteresis concurrency collapse & retry-storm load-shedding), `StaleConnectionReset` (Keep-Alive pool poisoning), `RegionReadOnly` / `RegionBlackout`, `FaultWaveform` (`RampUp` / `Sawtooth` / `Spike`), `DependencyOutage` (KMS -> SSM/SecretsManager, Cognito -> JWT), `PostExecution` ambiguous failures, `StaleRead`, `ClockSkew`, `PoisonPill`, `SqsLeaseExpiryRace`, `PartialBatch`, L4 `AcceptReset` / `TcpReset` / `Blackhole` / `BandwidthThrottle` · **Deterministic Cutpoint Explorer**: `rustack chaos explore` combines Hot Snapshots + `SimClock` + `PostExecution` faults to systematically uncover invariant violations and export minimal `.rustack-repro` bundles · **AWS FIS & GameDay CLI**: Native `/experimentTemplates` + `/experiments` API and `rustack gameday run` with Resilience Scorecard CI gates | **Zero overhead when idle** (single `Relaxed` atomic fast-path load); discovers double-debit & non-idempotent bugs automatically in seconds | [Chaos 4.0 Guide ↗](https://tyrchen.github.io/rustack/chaos.html) |
| **Physics, `SimClock`, Snapshots & FinOps** | **Unified `SimClock`**: Freeze, rewind, or jump hours/days deterministically across DynamoDB TTL, S3 Lifecycle/Object Lock, SQS visibility/FIFO dedup, SNS FIFO dedup, KMS `PendingDeletion`, STS/Cognito JWT expiry, EventBridge Scheduler, Firehose flush intervals, and AppConfig rollouts · **AWS Physics Engine**: Per-partition DynamoDB WCU/RCU token buckets (`GET /_rustack/physics/hot-partitions`), S3 prefix limits, and Log-Normal tail latency (`instant`, `aws_realistic`, `aws_stressed`) · **Hot Snapshots & State Diff**: Microsecond in-memory take/restore/diff (`/_rustack/snapshots/hot/{a}/diff/{b}`) · **FinOps & Studio UI**: Live projected 30-day USD bill attribution, What-If optimizer, and full-width embedded Web Inspector at `/_rustack/ui` | Single `rustack` binary with built-in open-loop `rustack bench --rate <RPS>`, `rustack doctor`, `rustack env`, `rustack replay`, and `rustack deploy` | [CLI & API Reference ↗](https://tyrchen.github.io/rustack/api.html) |

---

## Quick Start

### 1. Install

```bash
# From crates.io
cargo install rustack-cli

# From source (Rust 2024 edition)
cargo install --git https://github.com/tyrchen/rustack rustack-cli

# Or run via Docker
docker run --rm -p 127.0.0.1:4566:4566 ghcr.io/tyrchen/rustack:latest
```

### 2. Boot & Point Any AWS SDK / CLI at Rustack

```bash
# Start all 29 services with benchmark profile and opt-in chaos control plane
rustack --profile benchmark --enable-faults

# Configure your shell in one line
eval "$(rustack env)"

# Use standard AWS CLI or any AWS SDK (Rust, Go, Python, TypeScript, Java)
aws s3 mb s3://orders
aws dynamodb create-table --table-name ledger \
  --key-schema AttributeName=pk,KeyType=HASH \
  --attribute-definitions AttributeName=pk,AttributeType=S \
  --billing-mode PAY_PER_REQUEST

# Open Chaos Studio 4.0 & Data Browser in your browser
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

# Run open-loop anti-Coordinated-Omission benchmarks
rustack bench --workload ddb-batch --concurrency 32 --duration 15 --rate 10000
```

---

## Documentation

| Topic | Markdown / Repo Guide | Interactive Web Docs |
| :--- | :--- | :--- |
| **Overview & Architecture** | [docs/index.md](docs/index.md) | [tyrchen.github.io/rustack/](https://tyrchen.github.io/rustack/) |
| **29 AWS Services Matrix** | [docs/workflows-guide.md](docs/workflows-guide.md) | [tyrchen.github.io/rustack/services.html](https://tyrchen.github.io/rustack/services.html) |
| **Chaos 4.0, FIS & `chaos explore`** | [docs/runtime-hardening.md](docs/runtime-hardening.md) | [tyrchen.github.io/rustack/chaos.html](https://tyrchen.github.io/rustack/chaos.html) |
| **CLI, Control-Plane API & FinOps** | [docs/smoke-tests.md](docs/smoke-tests.md) · [docs/pulumi.md](docs/pulumi.md) | [tyrchen.github.io/rustack/api.html](https://tyrchen.github.io/rustack/api.html) |
| **Releasing & Qualification** | [docs/releasing.md](docs/releasing.md) · [CHANGELOG.md](CHANGELOG.md) | [GitHub Releases](https://github.com/tyrchen/rustack/releases) |

---

## Workspace Overview

```text
rustack/
├── apps/rustack/    # Single `rustack` binary: gateway, control plane, Chaos Studio 4.0 UI,
│                    # CLI subcommands (bench, chaos, gameday, replay, deploy, doctor),
│                    # Bedrock 2.0, FIS, Scheduler, APIGW v1, Firehose, Pipes, AppConfig,
│                    # and 1,599 black-box runtime E2E tests across 9 suites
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
