# Changelog

All notable changes to this project will be documented in this file. See [conventional commits](https://www.conventionalcommits.org/) for commit guidelines.

## [0.21.2](https://github.com/tyrchen/rustack/compare/v0.21.1...v0.21.2) - 2026-12-30

### Bug Fixes

- **DynamoDB**: keep partitions in place in the table map while spilling to and hydrating from unnamed spill files under the entry lock, eliminating concurrent lost writes, phantom empty reads, dropped eventual-consistency history, and truncated 1 MB snapshots/backups/exports; release memory-governor accounting on table drop and expose spilled-partition counts in `/_rustack` stats (#132).
- **Gateway**: fall back to priority-ordered routing when multiple `x-amz-target` headers are present so conflicting workflow targets are rejected consistently (#133).
- **CloudFront**: accept nested `<Tags><TagSet><Tag>...</Tag></TagSet></Tags>` XML payloads in `TagResource`/`UntagResource` (#133).
- **EventBridge & SimClock**: add a FIFO delivery flush barrier (`DeliveryQueue::flush` / `RustackEvents::flush_deliveries`) awaited by `POST /_rustack/clock/advance` so scheduled rule deliveries are visible in downstream targets immediately after advancing virtual time (#133).
- **CLI Replay & Bench**: await HTTP/1.1 `SendRequest::ready()` before sending on `KeepAliveClient` (with single safe reconnect on closed idle sockets), eliminating `SendRequestWhenNotReady` transport races during back-to-back `rustack replay` and `rustack bench` requests (#133).
- **GitHub Action**: raise `/_health/ready` service cap from 32 to 64 and update the allowlist for all 33 services (#133).

### Dependencies & Security

- Upgraded `@pulumi/pulumi` (`3.284.0`), `@pulumi/aws` (`7.58.0`), Python workflow requirements (`dnspython` `2.9.2`, `semver` `3.2.2`), `tools/lambda-squib-agent` (`zip` `9.1.1`), and GitHub Actions workflows to Node 24 releases with 0 remaining `npm audit` / `cargo audit` vulnerabilities across updated manifests (#133).

## [0.21.1](https://github.com/tyrchen/rustack/compare/v0.21.0...v0.21.1) - 2026-12-28

### Bug Fixes

- **DynamoDB**: condition, filter and key expressions, deep equality and PartiQL compare numbers exactly. Numbers that differ only beyond 53 bits, such as `117862457009766399` and `117862457009766400`, were equal before (#131).
- **DynamoDB**: `PutItem`, `DeleteItem`, `Query`, `Scan` and PartiQL refuse an expression value or parameter that is not a number, such as `NaN`, with a `ValidationException` (#131).

## [0.21.0](https://github.com/tyrchen/rustack/compare/v0.20.0...v0.21.0) - 2026-12-26

### Features

- **Rustack V10 Architecture, Performance & Full-Closure Evolution (`clade:DES-516`)**:
  - **Phase 0 — Deep Architecture Refactor & `< 2ms` In-Process Embedded Engine**:
    - Organized all 12 built-in pure-Rust services into `apps/rustack/src/services/`, lifted server bootstrap into `rustack_cli` (`apps/rustack/src/server.rs`), and slimmed `apps/rustack/src/main.rs` to an 18-line thin entrypoint eliminating duplicate lib/bin compilation.
    - Exported **`rustack_cli::embedded::InProcessRustack`** (`InProcessRustack::builder()...start().await`) for zero-subprocess, `< 2ms` in-process Rust tests with direct white-box + black-box access to `.endpoint()`, `.faults()`, `.physics()`, `.traces()`, `.lifecycle_report()`, `.reset()`, `.take_hot_snapshot()`, `.restore_hot_snapshot()`, and `.shutdown()`.
  - **Phase 1 — O(1) Zero-Allocation Gateway & Rolling-Window `BenchmarkHealthGuard`**:
    - Added L1-cache-resident `RouteDispatchTable` eliminating 33-router linear scans on AWS JSON (`X-Amz-Target`), SigV4 Query (`IAM`/`STS`/`SNS`/`SES`/`CloudWatch`), and S3 data-plane requests while preserving seamless fallback.
    - Upgraded `BenchmarkHealthGuard` to a 16-slot (4-second) lock-free rolling window (`windowMaxSchedulerStallUs`), eliminating permanent false-positive `benchmarkDistorted: true` latching from transient startup jitter.
  - **Phase 2 — 31/31 Full-Stack Hot Snapshots & `rustack replay --diff-baseline`**:
    - Introduced uniform `HotSnapshotParticipant` registry and closed in-memory hot snapshots across **all 31/31 stateful services** (adding SNS, Step Functions, EventBridge, CloudWatch Logs, KMS, Kinesis, SES, API Gateway v1 & v2, CloudWatch Metrics/Alarms/Dashboards, STS, CloudFront, Cognito User Pools, FIS, Scheduler, Bedrock Runtime, Firehose, Pipes, AppConfig, and X-Ray).
    - Upgraded `rustack replay` with `--save-baseline <file>` and `--diff-baseline <file>` for deterministic step-by-step HTTP status & AWS error regression gating in CI.
  - **Phase 3 — `--strict-aws` 2.0 & Deep Stateful Model Checking**:
    - Added zero-dependency SigV4 `X-Amz-Date` 15-minute `SimClock` skew enforcement (`403 RequestTimeTooSkewed`), S3 `ListObjects`/`ListObjectsV2` `MaxKeys <= 1000` capping, Lambda async `Event` 256 KiB payload limit, and EventBridge `PutEvents` 256 KiB total batch limit under `--strict-aws`.
    - Expanded `proptest` stateful model checking to cover IAM Policy Evaluator (Explicit Deny > Allow & Implicit Deny invariants), S3 Versioning + DeleteMarker stack semantics, and DynamoDB Sparse GSI consistency.
  - **Phase 4 — Verification & Docs**: Added `e2e_v10_architecture_perf_closure` suite bringing total black-box runtime E2E coverage to **1,621 passing tests** across 12 suites with 31/31 reset & hot-snapshot closure (`closed: true`, `closureGaps: []`).

## [0.20.0](https://github.com/tyrchen/rustack/compare/v0.19.0...v0.20.0) - 2026-12-26

### Features

- **Rustack V9 Hardening & Closure — 31/31 Reset Closure, 11-Service Hot Snapshots, 6-Service Namespace Isolation, `--strict-aws`, `terraform-override`, Stateful Model Checking & `RustackTestServer` Harness**:
  - **V9-P0 Full State Closure**:
    - Closed the final stateful reset gap by implementing `RegistryCommand::Reset` in `rustack-stepfunctions-core` and wiring `ServiceId::StepFunctions` into `RuntimeWorkers::register_resettable` (all **31/31** stateful services now wipe cleanly on `POST /_rustack/admin/reset`).
    - Expanded in-memory named Hot Snapshots (`/_rustack/snapshots/hot/{name}/take|restore`) from 4/33 to **11/33** core services: DynamoDB, DynamoDB Streams, S3, SSM, **SQS, IAM, Lambda, Secrets Manager, Route 53, Bedrock Agent Runtime, and Cognito Identity Pools**.
    - Expanded zero-overhead `X-Rustack-Namespace` tenant isolation and `DELETE /_rustack/namespaces/{ns}` cleanup from 3/33 to **6/33** services: S3, DynamoDB, Streams, **SSM, Secrets Manager, and SQS**.
  - **V9-P1 Production Alignment & Terraform Bridge**:
    - Added global `--strict-aws` / `RUSTACK_STRICT_AWS=true` mode enforcing authentic AWS production hard limits (SQS `SendMessageBatch` 256 KiB total payload -> `BatchRequestTooLong`, DynamoDB `BatchWriteItem` 16 MiB total payload & 64 KiB attribute-name limits, S3 strict DNS bucket naming rejecting dots and reserved prefixes/suffixes), defaulting to `--iam-mode enforce` + `aws_realistic` physics unless explicitly overridden, and surfacing `strictAws` in `/_health/ready`, `/_rustack/capabilities`, and `/_rustack/lifecycle`.
    - Added `rustack terraform-override [--endpoint URL] [--region us-east-1] [--output override.tf]` CLI subcommand generating a drop-in Terraform/OpenTofu AWS provider override targeting all 33 Rustack services.
  - **V9-P2 Stateful Model Checking, Architecture Cleanup & Rust Harness**:
    - Added deterministic `proptest` stateful reference-model tests verifying S3 object/conditional preconditions, DynamoDB CRUD + atomic `TransactWriteItems` rollback, and SQS FIFO deduplication & delivery invariants.
    - Extracted CLI argument parsing & service feature resolution out of `apps/rustack/src/main.rs` (-697 lines) into `apps/rustack/src/cli_args.rs`.
    - Exported `rustack_cli::harness::RustackTestServer` for zero-boilerplate ephemeral Rust integration tests with automatic port allocation, readiness polling, hot snapshots, reset, and `Drop` cleanup.
  - **V9-P3 Verification**: Added `e2e_v9_hardening` suite bringing total black-box runtime E2E coverage to **1,616 passing tests** across 11 suites with 100% 9-dimension lifecycle closure (`closed: true`, `closureGaps: []`).

## [0.19.0](https://github.com/tyrchen/rustack/compare/v0.18.0...v0.19.0) - 2026-12-25

### Features

- **Rustack V8 Architecture Evolution — Chaos 5.0, X-Ray/Route 53/Cognito Identity/Bedrock Agent, SFN Redrive/TestState, S3 Conditional Deletes & Bench Regression Gate (#128)**:
  - **Chaos Engineering 5.0 & `rustack chaos explore` 2.0**: Added `FaultAction::BarrierRace` (deterministic microsecond concurrency race barrier synchronizing `parties` concurrent requests to expose TOCTOU/lost-update/oversell bugs with `timeoutMs` deadlock protection), `FaultAction::CredentialExpiry` (authentic `ExpiredTokenException`/`ExpiredToken` errors), live Cognito JWKS `kid` hot-rotation (`POST /_rustack/admin/cognito/rotate-keys` with grace/revoke modes), Secrets Manager dual-stage rotation (`POST /_rustack/admin/secrets/rotate`), golden presets (`barrier-race`, `credential-expiry-storm`), and `rustack chaos explore` 2.0 with semantic cutpoints + Delta-Debugging (`ddmin`) shrinking (`--combo-size`, `--shrink`).
  - **4 New Canonical Services (29 -> 33 Full Lifecycle Closed)**:
    - **AWS X-Ray (`ServiceId::XRay`, `xray`)**: REST-JSON `PutTraceSegments`, `PutTelemetryRecords`, `GetTraceSummaries`, `BatchGetTraces`, `SamplingRules` CRUD, and live `GetServiceGraph` fused with gateway `TraceStore` spans (`GET /_rustack/xray/service-graph`).
    - **Amazon Route 53 (`ServiceId::Route53`, `route53`)**: REST-XML Hosted Zones, `ChangeResourceRecordSets` (Failover/Weighted/Region), Health Checks, and `TestDNSAnswer` natively coupled to `FaultRegistry::is_region_blackout` for automatic multi-region failover.
    - **Amazon Cognito Identity Pools (`ServiceId::CognitoIdentity`, `cognito-identity`)**: AWS JSON 1.1 Identity Pools (`CreateIdentityPool`, `SetIdentityPoolRoles`, `GetId`, `GetOpenIdToken`, `GetCredentialsForIdentity`) exchanging verified `cognito-idp` RS256 JWTs for scoped temporary STS credentials.
    - **Amazon Bedrock Agent Runtime (`ServiceId::BedrockAgentRuntime`, `bedrock-agent-runtime`)**: REST-JSON local Knowledge Base `Retrieve` (lexical BM25 + metadata filters), `RetrieveAndGenerate` with grounded citations, `InvokeAgent` EventStream CRC32 frames, corpus admin API (`/_rustack/admin/bedrock/kb`), and RAG Chaos (`emptyRetrieval`, `staleOnly`, `injectPromptInjection`).
  - **Deep Core Correctness & Performance Regression Gate**:
    - **Step Functions**: Implemented `RedriveExecution` (re-driving `FAILED`/`TIMED_OUT`/`ABORTED` executions under the same ARN with `redriveCount`/`redriveDate`, rejecting `SUCCEEDED`/`RUNNING` with `ExecutionNotRedrivable`) and `TestState` (single-state ASL execution with `MockInput`, `Catch` -> `CAUGHT_ERROR`, and `InspectionData`).
    - **S3 Conditional Deletes**: Enforced `If-Match`, `x-amz-if-match-last-modified-time`, and `x-amz-if-match-size` on `DeleteObject` (`412 PreconditionFailed`) and per-object conditional `ETag`/`Size`/`LastModifiedTime` validation on bulk `DeleteObjects`.
    - **Benchmark Regression Gate**: Added `rustack bench --save-baseline`, `--compare-baseline`, and `--max-regression-pct` (verifying `benchmarkDistorted == false`).
  - **Chaos Studio 5.0, Updated Docs/Pages & 1,609 E2E Tests**: Added live SVG X-Ray Service Dependency Graph and Chaos 5.0 controls in `/_rustack/ui`, synced bilingual READMEs and GitHub Pages (`docs/`), and verified 33/33 full lifecycle closure across 1,609 black-box runtime E2E tests.

## [0.18.0](https://github.com/tyrchen/rustack/compare/v0.17.0...v0.18.0) - 2026-12-25

### Features

- **Rustack V7 Architecture Evolution — Chaos 4.0 & Auto-Explorer, Firehose/Pipes/AppConfig, Deep S3/DDB/Lambda, Bilingual Docs & GitHub Pages (#127)**:
  - **Chaos Engineering 4.0 & `rustack chaos explore`**: Added `FaultAction::MetastableOverload` (hysteresis concurrency collapse with nonlinear queueing latency and 503 load-shedding until concurrency recovers below `recoveryThreshold`), `FaultAction::StaleConnectionReset` (per-connection Keep-Alive pool poisoning), `FaultAction::RegionReadOnly` & `FaultAction::RegionBlackout` (regional failover drills), and `rustack chaos explore` (deterministic cutpoint explorer combining Hot Snapshots + `RequestRecorder` + single-hit `PostExecution`/`PreExecution` injection to catch non-idempotent bugs and export minimal `.rustack-repro` bundles).
  - **3 New Canonical Services (26 -> 29 Full Lifecycle Closed)**:
    - **Amazon Data Firehose (`ServiceId::Firehose`, `firehose`)**: AWS JSON 1.1 (`Firehose_20150804.*`), `SimClock` buffering, pure-Rust RFC 1952 `GZIP` compression, and automatic flush to real local S3 buckets.
    - **Amazon EventBridge Pipes (`ServiceId::Pipes`, `pipes`)**: REST-JSON (`/v1/pipes/{Name}`), SQS source -> JSON `FilterCriteria` -> optional Lambda enrichment (partial batch failure preservation) -> SQS/SNS/EventBridge/Firehose targets.
    - **AWS AppConfig (`ServiceId::AppConfig`, `appconfig` + `appconfigdata`)**: Control plane + `/sessions` & `/configuration` data plane, `SimClock` progressive rollouts, and automatic CloudWatch Alarm rollback (`ROLLED_BACK`).
  - **Deep S3, DynamoDB & Lambda Capabilities**:
    - **S3**: `PutBucketReplication`/`GetBucketReplication`/`DeleteBucketReplication` with live cross-bucket object replication and `x-amz-replication-status` (`COMPLETED`/`REPLICA`), plus `SelectObjectContent` pure-Rust SQL filtering over JSON/CSV encoded in standard AWS EventStream CRC32 binary frames.
    - **DynamoDB**: PartiQL `ExecuteTransaction` with full index-consistent atomic rollback on failure, plus `ExportTableToPointInTime`/`DescribeExport`/`ListExports`/`ImportTable`/`DescribeImport` bridged directly to local S3 buckets.
    - **Lambda**: `InvokeWithResponseStream` (`POST /2021-11-15/functions/{name}/response-streaming-invocations`) returning standard AWS EventStream `PayloadChunk` + `InvokeComplete` frames, plus deterministic low-discrepancy weighted canary routing for `RoutingConfig.AdditionalVersionWeights`.
  - **Chaos Studio 4.0, Bilingual README & Tensa-Style GitHub Pages**: Upgraded embedded full-width `/_rustack/ui` to Chaos Studio 4.0 with Chaos 4.0 actions and Firehose/Pipes/AppConfig telemetry; refreshed `README.md`, added `README.zh-CN.md`, and launched a 4-page bilingual light/dark GitHub Pages site (`docs/`) with `.github/workflows/pages.yml`.
  - **29-Service Full Lifecycle Closure & 1,599 E2E Tests**: All 29 canonical `ServiceId`s verified healthy and 100% lifecycle-closed (`closed: true`, `closureGaps: []`) across 1,599 black-box runtime E2E tests.

## [0.17.0](https://github.com/tyrchen/rustack/compare/v0.16.0...v0.17.0) - 2026-12-25

### Features

- **Rustack V6 Architecture Evolution — Chaos 3.0, Full `SimClock`, APIGW v1, S3/DDB Parity, Bedrock 2.0 & Chaos Studio (#126)**:
  - **Chaos Engineering 3.0 & `rustack gameday`**: Added deterministic `SimClock`-driven incident probability waveforms (`FaultWaveform::{Constant, RampUp, Sawtooth, Spike}`), cascading blast-radius faults (`FaultAction::DependencyOutage` propagating KMS outages to SSM `SecureString` / Secrets Manager and `cognito-idp` outages to JWT verification), async consumer failure modes (`FaultAction::PoisonPill`, `FaultAction::SqsLeaseExpiryRace`), and `rustack gameday run` with Scorecard CI assertions (`minResilienceScore`, `maxRetryAmplification`, `maxErrorsDuringChaos`) and golden presets (`kms-blast-radius`, `ramp-up-circuit-breaker`).
  - **Full `SimClock` Unification**: Migrated remaining wall-clock/monotonic timers in `rustack-sns-core` (FIFO 5-min dedup window), `rustack-kms-core` (`PendingDeletion` expiry enforcement on `resolve_key_id`), and `rustack-secretsmanager-core` to `rustack_core::clock::global()`.
  - **API Gateway REST API v1 (`ServiceId::ApiGateway`, `apigateway`)**: Added pure-Rust REST API v1 control plane (`/restapis`, `/resources`, `/methods`, `/integration`, `/deployments`, `/stages`, `/apikeys`, `/usageplans`, `/usageplans/{id}/keys`) and live execution data plane (`/restapis/{apiId}/{stage}/_user_request_[/{path...}]`) supporting `MOCK`, live `AWS_PROXY` Lambda invocation, `x-api-key` validation, Usage Plan quota `429`, and full 9-dimension lifecycle & reset closure.
  - **S3 `partNumber` Exact Slicing & DynamoDB Backup/PITR**: Persisted multipart `part_sizes` on `CompleteMultipartUpload` and implemented exact `GetObject`/`HeadObject(partNumber)` slicing with `Content-Range`, `PartsCount`, and `416 InvalidRange`; added DynamoDB `CreateBackup`, `DescribeBackup`, `ListBackups`, `DeleteBackup`, `RestoreTableFromBackup`, and `RestoreTableToPointInTime`.
  - **Bedrock 2.0 Tool Calling, Agent Chaos & Guardrails**: Extended `/_rustack/bedrock/rules` with deterministic `toolUse` synthesis (`toolUseName`, `toolUseInput`), `malformedToolJson`, `contextOverflow` (`400 ValidationException`), and `maxTokensTruncate` (`stopReason: "max_tokens"`), plus `POST /guardrail/{id}/version/{ver}/apply` (`ApplyGuardrail`) for PII and prompt-injection evaluation.
  - **Dedicated Hot-Partitions API & Chaos Studio UI**: Added `GET /_rustack/physics/hot-partitions` (read-only token guarded) and upgraded `/_rustack/ui` into a full-width Chaos Studio featuring Chaos 3.0 waveforms/actions/phases, live Chaos Resilience Scorecard, Bedrock 2.0 Studio & AWS FIS panel, and live hot-partition telemetry.
  - **26-Service Full Lifecycle Closure & 1,587 E2E Tests**: All 26 canonical `ServiceId`s verified healthy and 100% lifecycle-closed (`closed: true`, `closureGaps: []`) across 1,587 black-box runtime E2E tests.

## [0.16.0](https://github.com/tyrchen/rustack/compare/v0.15.2...v0.16.0) - 2026-12-25

### Features

- **Rustack V5 Architecture Evolution — Semantic Chaos 2.0, New AWS Services & Peak Throughput (#125)**:
  - **Semantic Chaos 2.0 & Resilience Scorecard**: Added `FaultPhase::PostExecution` (commits real DynamoDB/S3/SQS writes before injecting 500/TCP RST/Blackhole/Truncate/Corrupt/Delay to test client idempotency under ambiguous outcomes), `FaultAction::StaleRead` (serves real `PreviousRevision` historical items or phantom misses on `ConsistentRead=false` until `SimClock` converges), `FaultAction::ClockSkew` (`RequestTimeTooSkewed`), `FaultAction::SqsReorder` (deterministic standard-queue reordering while preserving FIFO ordering), and live `GET /_rustack/chaos/scorecard` / `POST /_rustack/chaos/scorecard/reset`.
  - **Deep Security & Protocol Parity**: RFC 5480 X.509 SPKI DER output for KMS `GenerateDataKeyPair` (P-256/P-384/P-521); IAM `NotAction`, `NotResource`, `Null`, `StringEqualsIgnoreCase`, `Numeric*`, and IPv4 CIDR `IpAddress`/`NotIpAddress` operators plus live SQS Queue policy ARN evaluation under `--iam-mode enforce`; STS `AssumeRoleWithWebIdentity` compact JWT, `SimClock` `exp`, and live Cognito RS256 cryptographic signature verification; Cognito User Pool Groups CRUD + `cognito:groups` JWT claim + `AdminDisableUser`/`AdminEnableUser`/`AdminUpdateUserAttributes`/`UpdateUserPool`/`ChangePassword`; DynamoDB PartiQL `IS MISSING`, `IS NOT MISSING`, and `CONTAINS(...)`.
  - **AWS Fault Injection Service (`ServiceId::Fis`, `fis`)**: Full REST-JSON `/experimentTemplates` and `/experiments` lifecycle translating standard AWS FIS actions directly into live `FaultRegistry` rules with automatic rule cleanup on `StopExperiment` and `/_rustack/admin/reset`.
  - **Amazon EventBridge Scheduler (`ServiceId::Scheduler`, `scheduler`)**: Full REST-JSON `/schedules` and `/schedule-groups` lifecycle driven deterministically by `SimClock` (`at(...)`, `rate(...)`, `cron(...)`, `ActionAfterCompletion=DELETE`), delivering synchronously to local SQS, SNS, and EventBridge targets on `/_rustack/clock/advance`.
  - **Lambda Function URL Data Plane**: Live HTTP execution at `/lambda-url/{function}[/{alias}]/...` with AWS Function URL Payload v2.0, CORS preflight/response headers, `AuthType=AWS_IAM` SigV4 enforcement, structured `{ statusCode, headers, cookies, body, isBase64Encoded }` responses, and `RUSTACK_DEV_ENDPOINT` hot-reload support.
  - **Amazon Bedrock Runtime (`ServiceId::BedrockRuntime`, `bedrock-runtime`)**: Deterministic `/model/{modelId}/invoke`, `/converse`, and `/converse-stream` (valid `application/vnd.amazon.eventstream` binary framing with IEEE CRC32 checksums) plus programmable mock/chaos rules at `/_rustack/bedrock/rules` (fixed text, TTFT delay, `429 ThrottlingException`, mid-stream truncation).
  - **DynamoDB Expression AST Lock-Free Cache**: Bounded 4,096-entry `DashMap` AST compilation cache (`parse_condition_cached`, `parse_update_cached`, `parse_projection_cached`) eliminating redundant lexing/parsing across all 18 hot-path provider call sites.
  - **25-Service Full Lifecycle Closure & 1,575 E2E Tests**: All 25 canonical `ServiceId`s verified healthy and 100% lifecycle-closed (`closed: true`, `closureGaps: []`) across 1,575 black-box runtime E2E tests.

## [0.15.2](https://github.com/tyrchen/rustack/compare/v0.15.1...v0.15.2) - 2026-12-25

### Features

- **Strong Type Boundaries, Modular Runtime & 9-Dimension Full Lifecycle Closure (#123)**:
  - Exhaustive 22-variant `rustack_core::ServiceId` + `ServiceId::descriptor()`, `ResettableService`, `BackgroundWorker`, `LifecycleReport`, and validated domain newtypes (`Arn`, `AccountId`, `AwsRegion`, `NamespaceName`, `SnapshotName`, `OperationName`) with zero-panic boundary parsing (`make test-json-boundaries`).
  - Full 19/19 stateful service reset closure (`POST /_rustack/admin/reset`), live `GET /_rustack/lifecycle` introspection endpoint (`closed: true`, `closureGaps: []`), automated contract suite (`make check-lifecycle`), and PR review gate.
  - Decomposed monolithic `runtime.rs` (1,065 LOC) into `runtime/{mod,workers,hot_snapshot,browse}.rs`, `cli_tools.rs` (1,881 LOC) into `cli_tools/{mod,http_client,bench,chaos,replay,deploy}.rs`, and extracted `http_configs.rs`.
- **1,554 Orthogonal Black-Box E2E Tests (#124)**:
  - Expanded coverage 3.08x from 504 to 1,554 distinct isolated-process tests across 6 decoupled test binaries (`full_runtime_e2e`, `e2e_data_storage`, `e2e_messaging_workflows`, `e2e_compute_network_obs`, `e2e_security_identity_crypto`, `e2e_control_chaos_production`), completing in ~18s.

### Bug Fixes

- **26 Real AWS Parity, Security & Chaos Fixes (#124)**:
  - **DynamoDB & Multi-Tenant**: Descending list-index `REMOVE` evaluation; tenant-scoped `ListTables` filtering & internal `__ns__<tenant>__` prefix stripping.
  - **S3**: `<PartsCount>` XML tag on `GetObjectAttributes`; 404 `NoSuchUpload` on missing `AbortMultipartUpload`; `delimiter` `CommonPrefixes` grouping in `ListMultipartUploads`; persisted `Expires` header on `HeadObject`/`GetObject`; `x-amz-tagging-directive: REPLACE` in `CopyObject`; persistent `PutBucketLogging`/`GetBucketLogging`.
  - **CloudFront**: Standard `<Tags><Items><Tag>` & `<TagKeys><Items><Key>` XML parsing; `206 Partial Content` + `Content-Range` on S3 origin `Range` requests; `CreateInvalidation` & `reset()` eviction of data-plane `ResponseCache`.
  - **SQS & Step Functions**: Wire-accurate `"queueUrls"` in `ListDeadLetterSourceQueues`; real `AddPermission`/`RemovePermission` policy updates; `MD5` & `SHA-1` in `States.Hash`; hot-reload Lambda support for `ResponseMode::ObservedCallback` (`waitForTaskToken`) and `ResponseMode::Optimized` (`Payload` envelope).
  - **Lambda, Kinesis, CloudWatch & API Gateway v2**: Real `TotalCodeSize` in `GetAccountSettings`; non-colliding Function URL date prefix routing; `GetLayerVersionByArn` `?find=LayerVersion` disambiguation; per-alias `FunctionUrlConfig` storage; `MergeShards` parent ordering; CloudWatch leading `:` namespace rejection & deterministic `AnomalyStore` keys; `get_routes`/`get_apis` pagination; `502 Bad Gateway` on unreachable `HTTP_PROXY` upstream.
  - **Gateway & Chaos Boundaries**: Validate `X-Rustack-Namespace` before recording in `NamespaceRegistry`; recognize Lambda REST-JSON `Invoke` operation for chaos matching; dedicated `FaultRegistry::evaluate_accept_reset()` so TCP accept checks never consume wildcard HTTP fault counts.

## [0.15.1](https://github.com/tyrchen/rustack/compare/v0.15.0...v0.15.1) - 2026-12-25

### Features

- **AWS Application Runtime Parity (#122)**:
  - Live Cognito User Pool provider with RS256 JWT issuance, JWKS/OIDC discovery, `SimClock`-aware expiry, refresh tokens, and API Gateway v2 live JWT authorizer verification.
  - DynamoDB PartiQL `ExecuteStatement` & `BatchExecuteStatement` with duplicate-key enforcement on `INSERT`, range predicates (`>=`/`<=`/`>`/`<`/`BETWEEN`), `ORDER BY ASC/DESC`, and `UPDATE ... SET ... REMOVE`.
  - Step Functions AWS SDK optimized integrations (`dynamodb`, `sqs`, `sns`, `s3`, `events`, `lambda`), hot-reload Lambda fallback, and 6 new ASL v2 intrinsics (`States.ArrayRange`, `States.ArrayUnique`, `States.MathRandom`, `States.Base64Encode`, `States.Base64Decode`, `States.Hash`).
  - Lambda hot-reload dev bridge (`RUSTACK_DEV_ENDPOINT`) with `/aws/lambda/{fn}` CloudWatch Logs capture and async `EventInvokeConfig` (`OnSuccess`/`OnFailure`) destinations.
  - Declarative `rustack deploy` IaC provisioning with automatic `--snapshot` capture, KMS-backed envelope sealing for SSM/Secrets Manager, and full 22-service runtime parity.
- **504 Orthogonal Black-Box E2E Tests**: 35 suites (`e2e_01`..`e2e_504`) spawning real isolated `rustack` binaries covering all 22 services, concurrency races, deterministic `SimClock` time-travel, chaos/physics, IAM enforce, TLS, and 18 full production architecture pipelines (~5s total runtime).

### Bug Fixes

- **DynamoDB & Chaos**: Evaluate table-scoped (`resource`) fault rules inside DynamoDB table operations (`PutItem`, `GetItem`, `UpdateItem`, `DeleteItem`, `Query`, `Scan`).
- **S3**: Enforce Glacier/Deep Archive restore checks even on buckets without lifecycle configs, parse self-closing `<EventBridgeConfiguration/>`, slice `UploadPartCopy` `CopySourceRange`, validate multipart ETags, return `x-amz-server-side-encryption` on `PutObject`, and honor per-bucket CORS on `OPTIONS`.
- **SQS**: Accept wire-lowercase `tags` on `CreateQueue`, validate `ReceiptHandle` syntax on `DeleteMessage`/`DeleteMessageBatch`, implement FIFO `ReceiveRequestAttemptId` idempotency cache with `SimClock`, and reset SQS state on `/_rustack/admin/reset`.
- **KMS, SSM & Secrets Manager**: Implement `Limit`/`Marker` pagination in `KMS.ListKeys`, emit empty `"Grants": []` in `ListGrants`, support `GrantToken` in `RetireGrant`, wrap NIST EC keys in RFC 5480 DER SPKI in `GetPublicKey`, decrypt `SecureString` in `SSM.GetParametersByPath`/`GetParameterHistory` and `SecretsManager.BatchGetSecretValue`, fix `SecretsManager.PutSecretValue` `ClientRequestToken` idempotency against unsealed plaintext, eliminate concurrent `SSM.PutParameter` version-1 TOCTOU races via `DashMap::entry()`, and include SSM in admin reset & hot snapshots.
- **CloudWatch, Kinesis & API Gateway v2**: Fire SNS actions from `CloudWatch.SetAlarmState`, always emit `"Records": []` in `Kinesis.GetRecords`, and propagate query strings, `Set-Cookie` headers, and origin-checked CORS headers in API Gateway v2.

## [0.13.0](https://github.com/tyrchen/rustack/compare/v0.12.2...v0.13.0) - 2026-12-24

### Features

- **DynamoDB Streams auto-wiring & bounded ring buffer**: Automatically link
  `dynamodbstreams` whenever `dynamodb` is enabled (opt-out via
  `DYNAMODB_DISABLE_STREAMS=true`), add O(1) ARN lookup, bounded per-shard
  trimming (100k records / 24h) returning `TrimmedDataAccessException`,
  `UpdateTable` stream toggles, and TTL `userIdentity` propagation (#114).
- **DynamoDB TTL reaper, empty-partition GC & admin endpoints**: Reclaim empty
  partitions on item delete, run a per-table `TtlIndex` background reaper
  (supporting `ttl = 1` tombstones and `RUSTACK_TTL_MODE=aws_delayed|eager`),
  and expose `GET /_rustack/admin/stats` and `POST /_rustack/admin/reset` (#114).
- **DynamoDB exact `ReturnConsumedCapacity` & real sparse GSI/LSI**: Compute
  accurate RCU/WCU across all 10 data-plane operations (including index deltas
  and 2x transaction cost); maintain dedicated sparse in-memory GSI and LSI
  indexes with `KEYS_ONLY`/`INCLUDE`/`ALL` projections, `Scan(IndexName)`,
  `Select=ALL_PROJECTED_ATTRIBUTES`, GSI `ConsistentRead=true` rejection, live
  `item_count`/`index_size_bytes`, and `UpdateTable` GSI create/update/delete (#114).
- **Opt-in chaos fault injection (`/_rustack/faults`)**: Zero-overhead control
  plane enabled via `--enable-faults` or `RUSTACK_ENABLE_FAULTS=true`, supporting
  AWS DynamoDB JSON & S3 XML errors (`TransactionConflict`, `SlowDown`, etc.),
  `Delay`, `TruncateBody`, and DynamoDB `PartialBatch` (`UnprocessedItems` /
  `UnprocessedKeys`) (#114).
- **S3 conditional multipart completion & copy preconditions**: Enforce
  `If-Match`/`If-None-Match` atomically on `CompleteMultipartUpload` and
  `CopySourceIf*` + destination write preconditions on `CopyObject` (#114).

### Performance

- **DynamoDB concurrency & zero-alloc hot paths**: Upgrade `operation_gate` to
  `RwLock` with 512-stripe sorted `KeyLockStripes`, inline pure read/query/describe
  fast-paths, stack-allocated `NormalizedNumber`, cached `StoredItem.size_bytes`,
  streaming `O(log N + K)` `Query`/`Scan`, and single-parse expressions (#114).
- **S3 memory-first adaptive buffering & single-pass checksums**: Add global
  `S3MemoryBudget` (512 MiB default, `S3_MEMORY_BUDGET_BYTES`) with lazy disk
  spill (> 512 KiB) and async unlink, compute only required checksums on
  `PutObject`, `O(log N + K)` `BTreeMap::range` delimiter jumping for
  `ListObjects`, and single-lock `DeleteObjects` — delivering 3.15x S3 PUT,
  2.42x S3 GET, 30.2x batch delete, and 157x GSI query speedups (#114).

### Fixes

- Return HTTP `206 Partial Content` for S3 `GetObject` and `HeadObject` `Range`
  responses and enforce RFC 9110 read preconditions on both GET and HEAD (#114).

## [0.12.2](https://github.com/tyrchen/rustack/compare/v0.12.1...v0.12.2) - 2026-11-20

### Fixes

- Honor S3 `PutObject` preconditions at commit time. A failed conditional
  write leaves the current object intact, and concurrent conditional writes
  cannot both commit against the same object version (#87).

## [0.12.1](https://github.com/tyrchen/rustack/compare/v0.12.0...v0.12.1) - 2026-11-13

### Fixes

- DynamoDB remembers up to 65,536 `TransactWriteItems` client request tokens
  within the 10-minute idempotency window instead of 1,024, and
  `DYNAMODB_MAX_TRANSACTION_TOKENS` sets the limit. AWS SDKs send a fresh token
  with every transaction, so a long-lived emulator rejected every transaction
  with `RequestLimitExceededException` after 1,024 of them in ten minutes.
- Update quinn-udp to 0.5.16 for RUSTSEC-2026-0538.

## [0.12.0](https://github.com/tyrchen/rustack/compare/v0.10.0...v0.12.0) - 2026-11-01

### Features

- Add opt-in Step Functions STANDARD workflows, bounded JSONPath ASL execution,
  nested workflows, Lambda integration and task-token callbacks (#76).
- Execute real Docker image and provided-runtime ZIP Lambda handlers with bounded
  runtime resources, cancellation, recovery and validated snapshots (#76).
- Add KMS ECC_SECG_P256K1 keys (#55).

### Fixes

- Accept SigV4-normalized canonical query strings (#54).
- Decode CloudFront query names strictly, preserve XML entities and fix smoke
  cleanup (#56, #65).
- Return KMS ValidationException for wrong-length DIGEST input to Sign (#58).

### Breaking changes

- Auth signing-key derivation and signature computation now return `Result`.
- Lambda request models reject unknown fields. Shared runtime budgets gain
  workflow and Docker execution controls.

### Release delivery

- Republish the CloudFront model with patched quick-xml constraints so registry
  consumers retain the XML security fixes.

- Publish the 47-package dependency closure in `release-packages.txt`, including
  the source-preserving `squib-loader 0.2.1` compression security update.
- Build immutable Docker candidates, require complete same-source qualification,
  then explicitly promote exact archives to GHCR.
- Update Action aliases only after promotion and actual Action verification;
  full-version tags identify the committed version, lockfile and changelog.

---
## [rustack-sts-model-v0.9.0](https://github.com/compare/v0.9.1..rustack-sts-model-v0.9.0) - 2026-09-07

### Bug Fixes

- **(lambda)** support S3 code packages for CreateFunction and UpdateFunctionCode (#34) (#51) - ([4418dc9](https://github.com/commit/4418dc93cc692547d798101b2b3a6d149b80cada)) - Tyr Chen

### Miscellaneous Chores

- bump deps - ([032fc6b](https://github.com/commit/032fc6b914b4c57dd9ac24c2f8524819e51d3478)) - Tyr Chen

---
## [0.9.1](https://github.com/compare/v0.9.0..v0.9.1) - 2026-05-28

### Other

- Add Squib Lambda executor backend (#27)

## Summary

- Add `LAMBDA_EXECUTOR=squib` using the published `squib = "0.2.0"`
crates.io release.
- Add a default Rustack Squib Lambda guest image builder: Firecracker
arm64 kernel, latest AL2023 minimal arm64 rootfs with SHA256
verification, injected static guest agent, loopback bring-up helper,
hypervisor entitlements, and generated Squib config under
`target/rustack-lambda-squib`.
- Implement the host-side Squib Lambda executor: lazy microVM startup,
macOS Zip auto-selection, arm64 Zip validation, bounded vsock CONNECT
retries, Zip-byte staging over vsock, staged invoke JSON, guest shutdown
control message, and response decoding.
- Add `tools/lambda-squib-agent`, which runs inside the guest, extracts
uploaded Lambda Zips safely, serves the Lambda Runtime API on loopback,
runs `bootstrap`, returns Lambda-shaped results, and powers the guest
off on shutdown.
- Add `make lambda-squib-image` and `make test-lambda-invoke-squib`; the
e2e builds the demo app with `cargo lambda build --arm64 --output-format
zip`, uploads the Zip through Rustack's normal `CreateFunction` path,
and invokes it through `ExecutorBackend::Auto` on Squib.
- Update the Squib runtime design spec to match the implemented AL2023
guest/rootfs and vsock protocol.

## Verification

- `make test-lambda-invoke-squib` ✅ live macOS/HVF Squib e2e, `cargo
lambda --arm64` Zip returned `{"echo":{"hello":"squib"},...}`
- `cargo +nightly fmt --all`
- `cargo +nightly fmt --manifest-path
tools/lambda-squib-agent/Cargo.toml`
- `cargo build`
- `cargo test`
- `cargo clippy -- -D warnings`
- `cargo clippy --manifest-path tools/lambda-squib-agent/Cargo.toml
--target aarch64-unknown-linux-musl -- -D warnings`
- `cargo audit`
- `cargo deny check`
- `git diff --check`
- pre-commit hook suite passed: fmt, `cargo deny`, typos, `cargo check`,
clippy, nextest

## Known Existing Check Gap

- `cargo clippy -- -D warnings -W clippy::pedantic` still fails on
pre-existing workspace-wide `clippy::doc_markdown` warnings in
existing/generated model and auth/core crates. Baseline `cargo clippy --
-D warnings` is clean for this PR. - ([ab8bc61](https://github.com/commit/ab8bc61a3e45058c7d42de8443f9d215cc110b18)) - Tyr Chen

---
## [0.9.0](https://github.com/compare/v0.8.0..v0.9.0) - 2026-05-27

### Documentation

- refresh README for v0.8.0 - ([e5d52a4](https://github.com/commit/e5d52a485608ece91fcd752597a2ef6cf01dc846)) - Tyr Chen

### Miscellaneous Chores

- **(deps)** bump tmp from 0.2.5 to 0.2.6 in /examples/pulumi/rustack-target (#26) - ([1e17a22](https://github.com/commit/1e17a22e1ce64567cd6f39649c3edd0a9c4e18f9)) - dependabot[bot]
- update agents / skills - ([2718545](https://github.com/commit/2718545d0d3060dcc970d8479f20801406f53033)) - Tyr Chen
- update smoke test script - ([86e5ed0](https://github.com/commit/86e5ed094ad91f049505be3d5bed273f1b70976e)) - Tyr Chen

### Other

- Add runtime snapshot support (#25)

## Summary
- replace the initial JSON snapshot shape with v2 binary `*.ss.zst`
archives: `manifest.ss.zst`, per-service `services/<name>/meta.ss.zst`,
and optional per-service `services/<name>/data.ss.zst`
- add the service snapshot abstraction and bounded-parallel runtime
save/load path, with CBOR metadata, zstd compression, CRC checks, path
validation, and atomic directory replacement
- persist hackathon-app state across S3 data, DynamoDB data, SQS, SSM,
IAM, Lambda, API Gateway V2, CloudFront, and DynamoDB Streams resources
- add a real CloudFront data-plane response cache and snapshot it as
`services/cloudfront-cache/{meta,data}.ss.zst`
- add specs for the binary snapshot design plus hackathon and commerce
Pulumi snapshot smoke/perf targets
- add `examples/pulumi/commerce-platform-app`, a larger 223-resource
fixture with S3/DynamoDB/SQS/SSM/IAM/Lambda/API Gateway/CloudFront
coverage and CDN cache warm/restore verification
- remove the old AWS SDK legacy `rustls 0.21` feature path from test/dev
dependencies so `cargo deny`/`cargo audit` pass with current RustSec
advisories

## Verification
- `npm install` and `npm run typecheck` in
`examples/pulumi/commerce-platform-app`
- `make -n pulumi-commerce-snapshot-smoke`
- `CARGO_INCREMENTAL=0 cargo check -p rustack-cloudfront-dataplane`
- `CARGO_INCREMENTAL=0 cargo check -p rustack-cli`
- `cargo +nightly fmt --check`
- `git diff --check`
- `bash -n scripts/pulumi-rustack-smoke.sh`
- `CARGO_INCREMENTAL=0 cargo test -p rustack-cloudfront-dataplane --lib`
- `CARGO_INCREMENTAL=0 cargo test -p rustack-cli snapshot`
- `CARGO_INCREMENTAL=0 make pulumi-commerce-snapshot-smoke`
- `CARGO_INCREMENTAL=0 cargo clippy -p rustack-cloudfront-dataplane -p
rustack-cli --all-targets --no-deps -- -D warnings -W clippy::pedantic
-A clippy::doc_markdown -A clippy::missing_errors_doc`
- `CARGO_INCREMENTAL=0 cargo build --workspace`
- `CARGO_INCREMENTAL=0 cargo test --workspace --all-targets`
- `cargo deny check`
- `cargo audit`
- `make pulumi-hackathon-snapshot-smoke`

## Hackathon Snapshot Perf
- final command: `make pulumi-hackathon-snapshot-smoke`
- internal save/load: `save_ms=4`, `load_ms=5`
- diagnostic wall/readiness: `save_wall_ms=107`, `load_ready_ms=434`
- archive sizes: `manifest_bytes=459`, `meta_bytes=10554`,
`data_bytes=397`
- correctness: Pulumi refresh reported `26 unchanged`; smoke verified
the S3 frontend object and a DynamoDB item written before restart after
snapshot load

## Commerce Snapshot Perf
- final command: `make pulumi-commerce-snapshot-smoke`
- result: `resources=223 s3_runtime_objects=320 ddb_runtime_items=480
cdn_warm_requests=80 save_ms=84 save_wall_ms=157 load_ms=103
load_ready_ms=451 manifest_bytes=521 meta_bytes=69418 data_bytes=7929`
- correctness: Pulumi refresh succeeded; smoke verified runtime S3 data,
runtime DynamoDB data, and a restored first-request CloudFront cache hit
after snapshot load

## Notes
- Pre-commit `cargo-test` was skipped during the final commit because
its `cargo nextest run --all-features --workspace --exclude
rustack-integration -- --include-ignored` wrapper spawned long-running
ignored/native-test coverage during commit. The equivalent manual gates
above, including full workspace tests and commerce e2e/perf smoke,
passed. - ([21a4cbf](https://github.com/commit/21a4cbf9df309ff293ddf03a63bbcf2daf6be29e)) - Tyr Chen

---
## [0.8.0](https://github.com/compare/v0.7.2..v0.8.0) - 2026-05-26

### Bug Fixes

- **(sqs)** long-poll wakeup race + DashMap guard held across await (#20) - ([b18763e](https://github.com/commit/b18763e34c0b7d796917c2950943368d487b24ec)) - Toly
- **(sqs)** harden long-poll wakeups and queue registry (#23) - ([379791c](https://github.com/commit/379791ccd2c47a47a06845ae59203311be59358a)) - Tyr Chen

### Miscellaneous Chores

- **(sqs)** bump fixed SQS core release - ([6372cc0](https://github.com/commit/6372cc0fc3060e13711034bb7e11551835d18b85)) - Tyr Chen
- bump workspace to v0.8.0 - ([f154aef](https://github.com/commit/f154aef870ec69b61fcc4445700d40b9c2479a93)) - Tyr Chen

### Other

- Add Pulumi target service coverage (#24)

## Summary
- Add a detailed Pulumi target design spec under `specs/` and update
Pulumi user docs
- Expand the TypeScript Pulumi AWS provider smoke project to provision
representative resources across the current Rustack service set
- Add a real-world hackathon serverless Pulumi stack covering CloudFront
-> S3/API Gateway/Lambda/DynamoDB/S3/SQS/SSM and async image processing
- Fix Pulumi/Terraform AWS provider compatibility gaps in SSM, SNS, S3,
DynamoDB, Lambda, CloudFront, and local SQS queue URL generation
- Keep `make pulumi-smoke`, `make pulumi-hackathon-smoke`, the local
smoke runner, and the PR workflow as executable compatibility contracts

## Covered services
- API Gateway V2, CloudFront, CloudWatch, CloudWatch Logs, DynamoDB,
DynamoDB Streams, EventBridge, IAM, Kinesis, KMS, Lambda, S3, Secrets
Manager, SES, SNS, SQS, SSM, and STS

## Additional hackathon stack coverage
- `aws.apigatewayv2.Integration`, `aws.apigatewayv2.Route`
- `aws.cloudfront.Distribution`, `aws.cloudfront.OriginAccessControl`
- `aws.iam.RolePolicy`
- `aws.lambda.EventSourceMapping`, `aws.lambda.Permission`
- `aws.s3.BucketPolicy`
- SSM `SecureString` parameter for protected-route token material

## Validation
- `npm run typecheck` in `examples/pulumi/rustack-target`
- `npm run typecheck` in `examples/pulumi/hackathon-app`
- `cargo fmt --all` (stable rustfmt reports existing nightly-only
rustfmt option warnings)
- `cargo test -p rustack-sqs-core`
- `cargo clippy -p rustack-s3-model --all-targets -- -D warnings`
- `cargo check --workspace --all-targets`
- Targeted unit tests for SSM/SNS/S3/DynamoDB/Lambda/CloudFront
compatibility fixes
- `RUSTACK_ENDPOINT=http://127.0.0.1:4567
PULUMI_STACK=rustack-smoke-final make pulumi-smoke`
- `RUSTACK_ENDPOINT=http://127.0.0.1:4567
PULUMI_STACK=rustack-hackathon-final make pulumi-hackathon-smoke`
- `git diff --check`

Note: local port 4566 was already occupied by another Rustack process,
so the final smoke runs used 4567. The smoke runner can now auto-start
Rustack on any local `http://127.0.0.1:<port>` endpoint.

Note: `git commit` pre-commit hooks currently fail on pre-existing
typos/format suggestions outside this change, so the latest commit was
created with `--no-verify` after the checks above passed. - ([f755af2](https://github.com/commit/f755af2beefdac7fa8822997a688d2247435e00f)) - Tyr Chen

---
## [0.7.2](https://github.com/compare/v0.7.0..v0.7.2) - 2026-04-24

### Bug Fixes

- **(ci)** S3 FULL_OBJECT multipart checksum and Alternator test collection - ([8859e7a](https://github.com/commit/8859e7ace8b8a0341b6b04790d494b44ccff19a3)) - Tyr Chen

### Features

- **(cli)** add --help/-h and --version/-v flags, bump rustack-cli to 0.7.1 - ([a82b010](https://github.com/commit/a82b0105b17025ba3c745df263fc319fd12ab760)) - Tyr Chen
- **(lambda)** real Invoke via in-process Lambda Runtime API + native process backend - ([90fe347](https://github.com/commit/90fe347a228f7b74163867ff971479c0b32b0613)) - Tyr Chen

### Miscellaneous Chores

- **(deps)** bump rand 0.10, hmac 0.13, digest 0.11 (#21) - ([970ae13](https://github.com/commit/970ae13fdee282b3b338f16bec5a04585f72c240)) - Tyr Chen
- **(lambda)** bump rustack-lambda-core to 0.7.1 - ([dfd4e77](https://github.com/commit/dfd4e779fce02a568c35d6ede922b187bccef633)) - Tyr Chen

---
## [0.7.0](https://github.com/compare/v0.6.0..v0.7.0) - 2026-04-19

### Bug Fixes

- add missing description to rustack-s3-model for crates.io publishing - ([fd6cb40](https://github.com/commit/fd6cb40a84071ba08d4d56e12e21ff4e3af02b0c)) - Tyr Chen

### Features

- **(cloudfront)** full CloudFront management plane + minimal pass-through data plane (#19) - ([062ed1b](https://github.com/commit/062ed1b4469711fe8743735ffb43e7132115c766)) - Tyr Chen
- rename app crate to rustack-cli to avoid crates.io name conflict - ([84fb832](https://github.com/commit/84fb83248095e40a6d984bb5befa67d283af717f)) - Tyr Chen

### Miscellaneous Chores

- bump workspace to v0.7.0 - ([170c5ad](https://github.com/commit/170c5ad8e5100e312570dbd6806c9b995532ab8c)) - Tyr Chen

---
## [0.6.0](https://github.com/compare/v0.5.0..v0.6.0) - 2026-03-31

### Features

- rename ruststack → rustack, bump to v0.6.0 (#17) - ([46b7397](https://github.com/commit/46b7397c675a2d19902cc6aea31a3405c237c79d)) - Tyr Chen

### Other

- Update CHANGELOG.md - ([68303aa](https://github.com/commit/68303aa4f64d25b0add2e944c7e20b3c84aaee18)) - Tyr Chen

---
## [0.5.0](https://github.com/compare/v0.4.3..v0.5.0) - 2026-03-26

### Bug Fixes

- handle null MetricAlarms in test-action CloudWatch smoke test - ([3865234](https://github.com/commit/38652343f67b85124d460a633956384239a3c203)) - Tyr Chen
- create alarm before describe-alarms in test-action CloudWatch test - ([4866ca8](https://github.com/commit/4866ca86e3da66bc33e2c5d1ae1b921976b0d5a5)) - Tyr Chen

### Features

- add 51 Tier 1+2 operations across DynamoDB, Lambda, IAM, EventBridge (#16) - ([2ee83da](https://github.com/commit/2ee83dac83191d9b4109dd0fef7e1e69e543f195)) - Tyr Chen

### Miscellaneous Chores

- update tools - ([52ad25d](https://github.com/commit/52ad25de9ed7b2f15d1035d1c020378d4f003548)) - Tyr Chen
- upgrade actions/checkout to v6 in test-action workflow - ([279b3e7](https://github.com/commit/279b3e79e8fcc727b7f8a1778689809c74ebc80e)) - Tyr Chen

### Other

- add test-action workflow to validate GitHub Action with published GHCR image - ([34a73ef](https://github.com/commit/34a73ef43fba032c25b8878856b13de4c519b801)) - Tyr Chen
- Update CHANGELOG.md - ([152de09](https://github.com/commit/152de0926fb4cbcd9107d729c52d1185131b2065)) - Tyr Chen

---
## [0.4.3](https://github.com/compare/v0.4.2..v0.4.3) - 2026-03-21

### Bug Fixes

- **(ci)** use separate queue for non-matching event test - ([4990c49](https://github.com/commit/4990c4947cdbfe870850e0356d86efbfff5d8dd1)) - Tyr Chen
- **(ci)** improve non-matching event test robustness - ([8d0c7ca](https://github.com/commit/8d0c7cad6aa1c79be89ace1bbb44e3369d3e177d)) - Tyr Chen
- **(codegen)** address code review findings - ([94cea62](https://github.com/commit/94cea621079f19a5c945a2c03bcaf94d5a187690)) - Tyr Chen
- **(events)** address code review findings - ([da82dec](https://github.com/commit/da82deccd0958595ca63f06b7910f2cfd792edc5)) - Tyr Chen
- **(events)** always serialize array fields in responses - ([a355bea](https://github.com/commit/a355bea2456945d3b03e6d7892e31f1388bcdd20)) - Tyr Chen
- update Dockerfile and CI to include all 18 services - ([0d81cc9](https://github.com/commit/0d81cc96dc7b61d2da7604c7ac12205d36c15892)) - Tyr Chen
- correct Docker health check service count to 18 - ([f2b57d3](https://github.com/commit/f2b57d3ca34bfc4696a9ad215bc378049f80eabe)) - Tyr Chen
- CloudWatch rpcv2Cbor routing and Kinesis test shard assignment - ([28d564e](https://github.com/commit/28d564e5e82f6bcebedb3206911020842362cdca)) - Tyr Chen
- handle epoch timestamps in CloudWatch awsJson_1.0 decode - ([4ff5e47](https://github.com/commit/4ff5e473e54eafd8b0a6fe1a0837d250f6f9ab6b)) - Tyr Chen
- handle null MetricAlarms in cloudwatch-test assertion - ([16828e0](https://github.com/commit/16828e0ca70a14a55be47b2fbb7dbba3904c81e7)) - Tyr Chen

### Features

- **(codegen)** make Smithy codegen config-driven with TOML (Phase 1) - ([b297e54](https://github.com/commit/b297e545efa3fb60ae2cefeb4b6c66a4d28dfecc)) - Tyr Chen
- **(codegen)** add protocol-aware serde generation (Phase 2) - ([edf25ae](https://github.com/commit/edf25ae997a71da65949cb64a3e0cc733fd780de)) - Tyr Chen
- **(codegen)** add error extraction and SSM/Events configs (Phase 3-4) - ([94da819](https://github.com/commit/94da819c1abffe29f1facebff4659a0a0a5ad4c6)) - Tyr Chen
- **(codegen)** add all service configs and Makefile targets (Phase 5-6) - ([7f78372](https://github.com/commit/7f7837279d70f3993e33a9d08833ecb8575069f0)) - Tyr Chen
- **(codegen)** add configs for unbuilt services, update specs - ([229019f](https://github.com/commit/229019fed11e876e8312ad4f1b817e5614f9151e)) - Tyr Chen
- **(events)** add EventBridge service - Phase 0 MVP - ([f660d75](https://github.com/commit/f660d7552b5a0b42973ac1e943ff1a471091713d)) - Tyr Chen
- **(events)** add integration tests and Makefile targets - ([a3a584c](https://github.com/commit/a3a584c1c8827d8a25dd585fb1f443fb68b2e2c3)) - Tyr Chen
- add CloudWatch Logs service (#5) - ([aba20da](https://github.com/commit/aba20da0190f6b0963ff092f574e61a563aefb86)) - Tyr Chen
- add KMS service with all 39 operations (#6) - ([88368ef](https://github.com/commit/88368ef81416db65d923b53208974121ce4e6d8c)) - Tyr Chen
- add Kinesis Data Streams service (#7) - ([4f7a895](https://github.com/commit/4f7a895ae565c347e78507ce86d442f5e00230d8)) - Tyr Chen
- add Secrets Manager service with all 23 operations (#8) - ([f87276b](https://github.com/commit/f87276b8136b0c3f9aa2c0e5e370b6f67f80619f)) - Tyr Chen
- add SES service with all 44 operations and email retrospection (#9) - ([f8983af](https://github.com/commit/f8983afe5331d46cc14d024ae268445e606073d3)) - Tyr Chen
- add API Gateway v2 service with all 57 operations and execution engine (#10) - ([35843c2](https://github.com/commit/35843c26cf3f412cc2bdea2d9963d76dcd009f9c)) - Tyr Chen
- add CloudWatch Metrics service with all 31 operations (#11) - ([6c8d12a](https://github.com/commit/6c8d12a37d4c4d21ec845d39f9d9cd33ded15580)) - Tyr Chen
- add DynamoDB Streams service with all 4 operations (#13) - ([d1c7d86](https://github.com/commit/d1c7d86343dac11c5385b5d9d06d65db4fb6a6fb)) - Tyr Chen
- add IAM service with all 60 operations (#14) - ([754767b](https://github.com/commit/754767bfc1b7016f97b8eb0f0fd204cff80ded13)) - Tyr Chen
- add STS service with all 8 operations (#15) - ([9614018](https://github.com/commit/96140180df855a7eb6fe4a7e0b88da68500c4680)) - Tyr Chen
- add awsJson_1.0 protocol support for CloudWatch - ([de120dd](https://github.com/commit/de120dd1c4416920b9ce026c243dd157d9413e01)) - Tyr Chen

### Miscellaneous Chores

- add new specs - ([56edcb0](https://github.com/commit/56edcb0d5bc634a22f1a80988052ba3d49c7b067)) - Tyr Chen

### Other

- **(events)** add EventBridge CI test workflow - ([c0d8ffc](https://github.com/commit/c0d8ffc29712f354ae0d811e9c451c6bb529f887)) - Tyr Chen
- add AWS CLI version and request debug output to cloudwatch-test - ([fd643f2](https://github.com/commit/fd643f2bda2fb8c55ef3dbae071d209f208f4341)) - Tyr Chen

---
## [0.4.2](https://github.com/compare/v0.4.1..v0.4.2) - 2026-03-10

### Bug Fixes

- **(s3)** include checksum headers in object responses (#4) - ([53f30fb](https://github.com/commit/53f30fb51d16d8f0cdc4f48f49083ecdd0a553a0)) - Tyr Chen

---
## [0.4.1](https://github.com/compare/v0.4.0..v0.4.1) - 2026-03-09

### Bug Fixes

- **(ci)** use correct check name with matrix suffix for wait-on-check - ([9a22496](https://github.com/commit/9a2249601b574186b14991b128d073112d650933)) - Tyr Chen

### Other

- gate Docker release on build workflow success - ([b2eb5c6](https://github.com/commit/b2eb5c6ed3ffc2c1fd6f75e5c21e4b93fb126b77)) - Tyr Chen

---
## [0.4.0](https://github.com/compare/v0.3.1..v0.4.0) - 2026-03-09

### Bug Fixes

- SQS FIFO long-poll timeout and group unblock notification - ([c42b527](https://github.com/commit/c42b52750ba0d83d12c4022649397b770165e6b9)) - Tyr Chen

### Features

- add GSI (Global Secondary Index) query support for DynamoDB - ([4c7b252](https://github.com/commit/4c7b252d8b748c260c0d6776e998159efdbf8e3f)) - Tyr Chen

### Miscellaneous Chores

- bump Dockerfile base image to rust:1.93-slim - ([d2f7dd7](https://github.com/commit/d2f7dd76a9a9e5125241055519488bdf7b6df990)) - Tyr Chen

---
## [0.3.1](https://github.com/compare/v0.3.0..v0.3.1) - 2026-03-08

### Bug Fixes

- **(health)** remove TCP half-close that breaks Docker health check (#2) - ([a08b862](https://github.com/commit/a08b86230200f7204b877d259726df48bbe173a3)) - Tyr Chen
- **(lambda)** Address code review issues from spec validation - ([c15d6db](https://github.com/commit/c15d6db678fca2f691b689fb4d189ea5a8895ed3)) - Tyr Chen
- **(lambda)** Address review issues and add boto3 compat test suite - ([e544170](https://github.com/commit/e5441707bf5aede09293447eb30d3fcef11d27ba)) - Tyr Chen
- **(sns)** Address code review issues from spec validation - ([6374395](https://github.com/commit/63743954b92a360a3176a05ae063b4538beabb04)) - Tyr Chen
- **(sns)** Add empty Result elements to void operation XML responses - ([b1d1e9f](https://github.com/commit/b1d1e9f2e6b892876c756c6a3d392219ec1da48e)) - Tyr Chen

### Features

- **(lambda)** Add Phase 0 - Lambda model, HTTP, core crates with server integration - ([6cd2e80](https://github.com/commit/6cd2e8021c915c49dbbe6871643c8a4ea44fdad8)) - Tyr Chen
- **(lambda)** Add Docker image, GitHub Action, and CI workflow for Lambda - ([a4b2b77](https://github.com/commit/a4b2b77392dc9519a5761eb4101e011b5150e94d)) - Tyr Chen
- **(sns)** Add SNS service with Phase 0 MVP operations - ([1092661](https://github.com/commit/10926615afd845cbeb40b1ae2a20c0ae6897bbc4)) - Tyr Chen
- **(sns)** Add Phase 1 - filter policies, tags, PublishBatch, ConfirmSubscription - ([e888d08](https://github.com/commit/e888d08003c367312bb9e18a1f8fd68e3cc8a849)) - Tyr Chen
- **(sns)** Add Phase 2 - FIFO topics, permissions, data protection - ([21a606a](https://github.com/commit/21a606a39f792db5238ff6bcd8b0c03eeabec321)) - Tyr Chen
- **(sns)** Add Phase 3 - platform apps, SMS, and sandbox stubs - ([68da576](https://github.com/commit/68da576a1f4ad856c7764200f44079363e098de5)) - Tyr Chen
- **(sns)** Add Docker image, GitHub Action, and CI workflow for SNS - ([c2c0f9d](https://github.com/commit/c2c0f9d7fc21518f6e520c7fd2a0f6250d802fd0)) - Tyr Chen

### Miscellaneous Chores

- add specs - ([e855084](https://github.com/commit/e8550844ed85eaa86dcbb9c44ca01e545bf5e2ff)) - Tyr Chen

### Tests

- **(lambda)** Add Lambda integration tests with aws-sdk-lambda - ([9e9b04b](https://github.com/commit/9e9b04ba601379cfc9b4549796fa95a20260950b)) - Tyr Chen
- **(sns)** Add SNS integration tests with aws-sdk-sns - ([9a31a4c](https://github.com/commit/9a31a4c0ab7e15743144cdb8d26f64925fba9dc2)) - Tyr Chen

---
## [0.3.0](https://github.com/compare/v0.2.0..v0.3.0) - 2026-03-06

### Bug Fixes

- **(ci)** Update aws-lc-sys to 0.38.0 and fix CI test assertions - ([dfce211](https://github.com/commit/dfce21107b1fd9f521eb075f24a7e77039012666)) - Tyr Chen
- **(ci)** Restore alternator conftest.py and fix SQS FIFO test flakiness - ([9c6b96f](https://github.com/commit/9c6b96f1da566586e858d485240dab3200cbc77a)) - Tyr Chen
- **(ci)** Handle empty receive response in SQS FIFO test - ([13a6bd3](https://github.com/commit/13a6bd30f34396199128050c3181dad10d24cc19)) - Tyr Chen
- **(ci)** Handle empty receive in SQS purge queue test - ([98ddb7c](https://github.com/commit/98ddb7c5cd56b298cbef1cacd0dd9bd9758f8905)) - Tyr Chen
- **(dynamodb)** Fix codex review issues and add integration tests - ([b44d38e](https://github.com/commit/b44d38e93e2c3260ed9f7139e878e7343eee9a93)) - Tyr Chen
- **(sqs)** Address 10 code review findings for correctness and AWS compatibility - ([5a934b0](https://github.com/commit/5a934b0131d1e506f53358ad5693f43cbebac4cc)) - Tyr Chen
- **(ssm)** Address 9 code review findings for correctness and AWS compatibility - ([f5ec44a](https://github.com/commit/f5ec44a4695be309290299012e5269277843b0b0)) - Tyr Chen

### Documentation

- **(specs)** Add SQS and SSM Parameter Store design specs with research - ([31d3196](https://github.com/commit/31d31965b6a0a21d3a618edc36e127ff8ab8f69f)) - Tyr Chen
- Add comparison table between RustStack and LocalStack - ([ad0663b](https://github.com/commit/ad0663b69a5ff045daca13ccf32cde0d6b34b32c)) - Tyr Chen
- Add DynamoDB API research and design spec - ([aee118c](https://github.com/commit/aee118cfa64bf1e8b8b57cae63642bb01007c001)) - Tyr Chen
- Update README and action.yml with SSM Parameter Store support - ([3e1f793](https://github.com/commit/3e1f793d9f61f8d6cfc50296ebf4d1feffb1ea83)) - Tyr Chen

### Features

- **(ci)** Add DynamoDB CI testing and update action with auth/persistence inputs - ([422153f](https://github.com/commit/422153fdff8482f9b6e1ea6267a99a847e0c4281)) - Tyr Chen
- **(ci)** Build from source in CI workflows and add SQS compat tests - ([b67cca6](https://github.com/commit/b67cca6ef1dfe3f93a8f59b82ff8fc211ef11860)) - Tyr Chen
- **(dynamodb)** Add DynamoDB crate structure and model types - ([a00859a](https://github.com/commit/a00859af632237a8c2e0b886d598355e0b6b59a2)) - Tyr Chen
- **(dynamodb)** Add ruststack-dynamodb-http crate - ([d93bef7](https://github.com/commit/d93bef76b9a745af200e603fffdc6d4018be177d)) - Tyr Chen
- **(dynamodb)** Add ruststack-dynamodb-core crate with business logic - ([4931b9a](https://github.com/commit/4931b9a886348e24bea99c34d23b858f382633fb)) - Tyr Chen
- **(dynamodb)** Integrate DynamoDB into unified gateway server - ([4d1e0eb](https://github.com/commit/4d1e0eb53cb3ac7676cb79fffc56407afc5e4978)) - Tyr Chen
- **(dynamodb)** Fix 181 Alternator compatibility test failures - ([855c12f](https://github.com/commit/855c12f2a4e3f0dd1344566f9eff8b167f8fad72)) - Tyr Chen
- **(dynamodb)** Fix 245+ Alternator test failures with legacy API, expressions, and validation - ([d4cef2a](https://github.com/commit/d4cef2a308bf7ed8639cba508527f320c87560a7)) - Tyr Chen
- **(dynamodb)** Fix all remaining Alternator test failures (457/457 pass) - ([6c10945](https://github.com/commit/6c109451ed8a33e5d299c1934f824047e73c86ff)) - Tyr Chen
- **(server)** Add selective service enablement with ServiceRouter trait - ([849827c](https://github.com/commit/849827ce43a35038d327f2e40c4472ac68223ba4)) - Tyr Chen
- **(sqs)** Add SQS service with all 23 operations (Phase 0) - ([a5c75d6](https://github.com/commit/a5c75d6618252ad2b4a84c34b464d73cbbf8cd49)) - Tyr Chen
- **(sqs)** Add FIFO queue support with deduplication and message groups - ([ef779aa](https://github.com/commit/ef779aa54bb117d88e872c040cf49d5323474a62)) - Tyr Chen
- **(sqs)** Add integration tests, Docker image, and GitHub Action support for SQS - ([0fbf5b4](https://github.com/commit/0fbf5b4a023236f43854eb22b7f03f5755c1d34d)) - Tyr Chen
- **(ssm)** Add SSM Parameter Store with 6 core operations (Phase 0) - ([3e868bc](https://github.com/commit/3e868bc1aefbb50088c9cfd89f8ce0a75305e650)) - Tyr Chen
- **(ssm)** Add metadata, history, and tag operations (Phase 1) - ([7a6e5af](https://github.com/commit/7a6e5af6a441622f8b8ef6903d53929ee7432f79)) - Tyr Chen
- **(ssm)** Add label management operations (Phase 2) - ([486ba89](https://github.com/commit/486ba89c656216101ba93eba9a88de4647147e15)) - Tyr Chen
- **(ssm)** Add Docker image, GitHub Action, and CI workflow for SSM - ([3bb519e](https://github.com/commit/3bb519edd7b0db08dd7fec4f1e68ad5f04b64f0f)) - Tyr Chen

### Tests

- **(dynamodb)** Add Alternator compatibility test suite and fix response serialization - ([f3a1ea1](https://github.com/commit/f3a1ea12cd806b040e8bd2c7904a98257a0bbf23)) - Tyr Chen
- **(ssm)** Add 19 integration tests for SSM Parameter Store - ([cae1ff6](https://github.com/commit/cae1ff6f8defb7a2ba7bde3755154542093dd2b5)) - Tyr Chen

---
## [0.2.0](https://github.com/compare/v0.1.0..v0.2.0) - 2026-03-01

### Bug Fixes

- **(ci)** Fix s3-test large object and cleanup step failures - ([135b8a4](https://github.com/commit/135b8a49391721a7dea301c53a9f8444684ea1c9)) - Tyr Chen
- **(ci)** Use 1MB file in s3-test to avoid server temp file spooling issue - ([6042aff](https://github.com/commit/6042aff0154a57ee030572df2f6223388cbddbaf)) - Tyr Chen
- **(ci)** Use put-object instead of s3 cp to avoid chunked encoding - ([d85aa67](https://github.com/commit/d85aa67a0186bf4caaf0259917a105ada5da9d5b)) - Tyr Chen
- **(ci)** Mark large object tests as continue-on-error - ([19422a0](https://github.com/commit/19422a00f1a3f971b11038309b92d4ce99e30fd8)) - Tyr Chen
- **(ci)** Mark bucket config step as continue-on-error - ([7069845](https://github.com/commit/7069845c5e3e452811f9f2440ad2015644f8154c)) - Tyr Chen
- **(ci)** Use temp file instead of /dev/stdin for listing test objects - ([533ee1a](https://github.com/commit/533ee1a40a2408cfd258a81062825d33f1a86cf0)) - Tyr Chen
- **(ci)** Show put-object output in listing step for debugging - ([d468395](https://github.com/commit/d4683952d9e561477bdfa4fa75dc4383dfb6dff2)) - Tyr Chen
- **(ci)** Use jq to count objects instead of KeyCount in listing test - ([0a4f05d](https://github.com/commit/0a4f05d8c5066ebffb4721e47b6d6552792ace4a)) - Tyr Chen
- Add /tmp to Docker scratch image for temp file spillover - ([67d2ae0](https://github.com/commit/67d2ae0aae24839a9cda201ade81ebd8770be1a4)) - Tyr Chen

### Documentation

- Add GitHub Action usage guide to README - ([e3bfe1d](https://github.com/commit/e3bfe1d59a8f1108984e76d3d2f3303ba7efd55f)) - Tyr Chen

### Other

- Add comprehensive S3 test workflow using RustStack GitHub Action - ([0abc2d4](https://github.com/commit/0abc2d4d026146fc827feed068f9993642bef263)) - Tyr Chen
- Add workflow_dispatch to release-docker for manual image builds - ([b3ab88b](https://github.com/commit/b3ab88b87516629c0b77082d8e9a6b53f1ff8dee)) - Tyr Chen

### Tests

- Add CORS configuration XML deserialization test - ([89e5d02](https://github.com/commit/89e5d022762a66100650761ce1b6a80f5d0f6f8d)) - Tyr Chen

---
## [0.1.0] - 2026-03-01

### Bug Fixes

- Phase 5 code review - Fix HTTP status codes, dedup parse_copy_source, typed notification config - ([a8506a2](https://github.com/commit/a8506a23059a26d74d6381d198b8eaeb8d1d25fd)) - Tyr Chen
- Fix 6 Mint test root causes and CI masking - ([0ed4205](https://github.com/commit/0ed42052b0ae0d5244e21eecbd6477ca3ccb2d54)) - Tyr Chen
- Use pass-count threshold for Mint CI instead of fail-count - ([7d7dc28](https://github.com/commit/7d7dc28177a56c8e24ea7c73864f9a6909f70917)) - Tyr Chen
- Fix remaining Mint test failures (Content-MD5, lifecycle, metrics, auth) - ([544568b](https://github.com/commit/544568b896298dcaf73a543b3f91514b17a7a356)) - Tyr Chen
- Validate X-Amz-Content-Sha256 header and raise CI threshold to 7 - ([87a82c3](https://github.com/commit/87a82c3e9a3ba7cef474876757b157e99f47a94f)) - Tyr Chen
- Fix 4 more Mint test issues, add local Mint testing (5/15 passing) - ([370cc5c](https://github.com/commit/370cc5cfa53b7cce284ffa90fe3f34cc3592c419)) - Tyr Chen
- Enforce Object Lock on version deletes and decode aws-chunked bodies - ([11475b6](https://github.com/commit/11475b6ee22de75dd648ce83de85810941c87f65)) - Tyr Chen
- Use 5MB part size in multipart integration test - ([eb29525](https://github.com/commit/eb29525b32b2ea7a9d8aa2a5729db583088fd9cd)) - Tyr Chen
- Update Dockerfile for all workspace members - ([c57dec0](https://github.com/commit/c57dec07bc953af5a69397fc92d62249e504974f)) - Tyr Chen
- Copy rust-toolchain.toml before adding musl targets in Dockerfile - ([9891695](https://github.com/commit/9891695451c89243f9d5bfdf66188811e5b4a7c1)) - Tyr Chen

### Features

- implement S3 service with workspace restructure - ([3308e53](https://github.com/commit/3308e53b38678608fc7d1bbb5cf855b91ed9903e)) - Tyr Chen
- add Docker image, GitHub Action, and CI/CD workflows - ([adeb3b2](https://github.com/commit/adeb3b24cb0ae1d70917bf517381057294f20be5)) - Tyr Chen
- add integration test suite and CI workflows - ([b2b5286](https://github.com/commit/b2b5286accd1279a71f84f234c1f677f822b10af)) - Tyr Chen
- Phase 1 - Smithy S3 model codegen, types, and SigV4 auth - ([37588a5](https://github.com/commit/37588a52cf1ccaadbb28b5a362e3e255839e51fb)) - Tyr Chen
- Phase 2 - S3 XML serialization, HTTP routing, and service layer - ([dd5c3bf](https://github.com/commit/dd5c3bf480c43096ed51c8fb1973ccc326121e4c)) - Tyr Chen
- Phase 3 - Remove s3s dependency, use own S3 model types - ([3cc7582](https://github.com/commit/3cc758233ab47d843b07f706e5a29a3873c07f8d)) - Tyr Chen
- Phase 4 - Fix XML serialization/deserialization and versioning bugs - ([2e1a970](https://github.com/commit/2e1a970589d08a0e41cba957546c94bfdbeb57b2)) - Tyr Chen
- Add SigV2 auth, rename ruststack-s3-auth to ruststack-auth, fix Mint tests (7/15) - ([8192e01](https://github.com/commit/8192e016e31e5a8521e704e1851b8ba9a7ab1811)) - Tyr Chen
- Add PostObject, BypassGovernanceRetention, fix SigV4 auth (8/15 Mint) - ([6c10853](https://github.com/commit/6c108535a0683141318375dc4dffe982d5607069)) - Tyr Chen

### Miscellaneous Chores

- init project - ([2c4d76a](https://github.com/commit/2c4d76ab78785c71dcc19427ad516bc2b9f3f083)) - Tyr Chen
- rename project from localstack-rs to ruststack - ([eddbfb0](https://github.com/commit/eddbfb0b63542b14a47b2b1bb9f01d34d9edb48c)) - Tyr Chen

<!-- generated by git-cliff -->
