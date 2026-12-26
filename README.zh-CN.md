<p align="center">
  <a href="README.md">English</a> · <strong>简体中文</strong> · <a href="https://tyrchen.github.io/rustack/?lang=zh">文档总览</a> · <a href="https://tyrchen.github.io/rustack/services.html?lang=zh">33 项 AWS 服务</a> · <a href="https://tyrchen.github.io/rustack/chaos.html?lang=zh">Chaos 5.0 与自动探索</a> · <a href="https://tyrchen.github.io/rustack/api.html?lang=zh">CLI 与控制面 API</a> · <a href="https://github.com/tyrchen/rustack/releases">Releases</a>
</p>

# Rustack

[![Release](https://img.shields.io/github/v/release/tyrchen/rustack?color=D97757&label=release)](https://github.com/tyrchen/rustack/releases)
[![crates.io](https://img.shields.io/crates/v/rustack-cli?color=orange)](https://crates.io/crates/rustack-cli)
[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg)](LICENSE)
[![AWS 服务](https://img.shields.io/badge/AWS%20Services-33%20全生命周期闭环-0071E3)](https://tyrchen.github.io/rustack/services.html?lang=zh)
[![黑盒 E2E](https://img.shields.io/badge/Black--Box%20E2E-1%2C621%20全部通过-1B7A4E)](https://tyrchen.github.io/rustack/?lang=zh)
[![Rust 2024](https://img.shields.io/badge/Rust-2024%20Edition-orange.svg)](rust-toolchain.toml)

**一个纯 Rust 单二进制的 AWS 本地数字孪生、高并发压测与混沌工程 5.0 平台——在 `http://127.0.0.1:4566` 背后原生托管 33 个全生命周期闭环 AWS 服务，全仓 `#![forbid(unsafe_code)]`，内置全统一确定性 `SimClock` 时间旅行、微秒级内存热快照、AWS 热分区物理节流引擎、FinOps 成本归因以及带实时 X-Ray 依赖拓扑图的全宽嵌入式 Chaos Studio 5.0 Web 工作台。**

Rustack 让团队无需支付云端测试费用、无需忍受笨重的 Docker 容器或不稳定沙箱，就能以原生 Rust 极限速度对真实 AWS SDK / CLI / IaC 应用开展高保真全栈测试，并在上线前自动挖掘非幂等重复扣款、重试风暴雪崩、陈旧读竞态与级联依赖故障。

---

## 核心能力矩阵

| 核心支柱 | 覆盖能力 | 工程与测试保障 | 详细文档 |
| :--- | :--- | :--- | :--- |
| **33 项 AWS 服务（9 维全生命周期闭环）** | **存储与数据库**：S3（条件删除 `If-Match`/`x-amz-if-match-size`/`DeleteObjects`、分段 `partNumber` 精确切片、跨桶实时复制 Replication、S3 Select SQL EventStream、Object Lock、Lifecycle、预签名 URL）、DynamoDB（稀疏 GSI/LSI、事务、PartiQL `ExecuteStatement`/`BatchExecuteStatement`/`ExecuteTransaction`、备份/恢复/PITR、S3 导出导入）、DynamoDB Streams · **消息与数据管道**：SQS（FIFO、DLQ、`StartMessageMoveTask` 重驱）、SNS、EventBridge、EventBridge Scheduler、EventBridge Pipes、Kinesis、Data Firehose（GZIP 刷盘 S3）、SES · **计算、边缘与 GenAI**：Lambda（Native/Docker + 热重载开发桥 + Function URL + `InvokeWithResponseStream` + Alias 权重灰度路由）、Step Functions（ASL + `RedriveExecution` + `TestState`）、API Gateway v1 & v2（HTTP/WebSocket + JWT + API Key 配额限流）、CloudFront、Route 53（Hosted Zones、健康检查、`TestDNSAnswer` 联动区域黑洞自动切流）、Bedrock Runtime（Converse/Stream、工具调用、Agent 混沌、`ApplyGuardrail`）、Bedrock Agent Runtime（本地 KB `Retrieve`、`RetrieveAndGenerate` 引用、`InvokeAgent` EventStream 与 RAG 混沌） · **安全、身份与运维**：IAM（`--iam-mode enforce`）、STS、KMS（RFC 5480 EC/RSA）、Cognito 用户池（RS256 JWKS + 热轮转）、Cognito Identity Pools（JWT 换临时 STS 凭证）、SSM、Secrets Manager（双阶段轮转）、CloudWatch 指标与告警、CloudWatch Logs、AWS X-Ray（融合网关实时 `ServiceGraph`）、AWS FIS、AWS AppConfig（渐进灰度 + 告警联动自动回滚） | 全部 33 个规范服务均通过自动化 **9 维全生命周期闭环** 契约校验（`GET /_rustack/lifecycle` 返回 `closed: true`, `closureGaps: []`，31/31 全状态服务支持 `reset()` 与微秒级热快照）、S3（CRUD + Versioning/DeleteMarker）/DynamoDB（事务 + 稀疏 GSI）/SQS FIFO/IAM Policy 状态属性模型检验（`proptest`）与 **1,621 项正交黑盒运行时 E2E 测试** | [33 服务矩阵 ↗](https://tyrchen.github.io/rustack/services.html?lang=zh) |
| **Chaos 5.0 混沌引擎与自动探索器 2.0** | **并发竞态、凭证轮转与动态故障**：`BarrierRace`（微秒级确定性并发碰撞栅栏，稳定暴露 TOCTOU/丢更新/超卖）、`CredentialExpiry`（真实 `ExpiredTokenException`/`ExpiredToken`）、Cognito JWKS 热轮转与 Secrets Manager 双阶段轮转混沌、`MetastableOverload`（亚稳态并发过载迟滞坍塌）、`StaleConnectionReset`（Keep-Alive 连接池毒化）、`RegionReadOnly` / `RegionBlackout`（原生联动 Route 53 自动故障转移）、`FaultWaveform`（`RampUp`/`Sawtooth`/`Spike`）、`DependencyOutage`、`PostExecution`、`StaleRead`、`ClockSkew`、`PoisonPill`、`SqsLeaseExpiryRace`、`PartialBatch`、L4 `AcceptReset`/`TcpReset`/`Blackhole`/`BandwidthThrottle` · **确定性切点探索器 2.0**：`rustack chaos explore` 组合热快照 + `SimClock` + 异步语义切点 + **Delta-Debugging 自动收缩（Shrinking）**，导出最小 `.rustack-repro` 复现包 · **AWS FIS 与 GameDay CLI**：原生 `/experimentTemplates` + `/experiments` 接口及 `rustack gameday run` 韧性评分卡 CI 门禁 | **空闲零开销**（单次 `Relaxed` 原子读快路径放行）；10ms 内稳定触发并发竞态并自动收缩最小反例 | [Chaos 5.0 指南 ↗](https://tyrchen.github.io/rustack/chaos.html?lang=zh) |
| **31/31 全栈热快照、O(1) 网关、`--strict-aws` 2.0 与进程内嵌入式引擎** | **O(1) 零分配路由网关与滑动窗口守卫**：L1 缓存常驻 O(1) 快速路由分发器 + 4 秒无锁滑动窗口 `BenchmarkHealthGuard` · **31/31 全状态服务热快照与 6 服务命名空间**：微秒级全栈原子回滚覆盖全部 31 个有状态服务（含 Step Functions、KMS、SNS、EventBridge、Logs、Kinesis、Cognito、Firehose、Pipes、AppConfig、X-Ray），配合 `rustack replay --save-baseline / --diff-baseline` 实现确定性流量回归门禁 · **`--strict-aws` 2.0**：强制校验 SigV4 `X-Amz-Date` 15 分钟 `SimClock` 漂移窗口（`403 RequestTimeTooSkewed`）、S3 `MaxKeys <= 1000` 截断、Lambda 256 KiB 异步与 EventBridge 256 KiB 整批上限、SQS 256 KiB 批总长与 DynamoDB 16 MiB 批写，默认启用 `--iam-mode enforce` + `aws_realistic` · **FinOps 与 Chaos Studio 5.0**：30 天预测账单（USD）归因与全宽内置工作台 `/_rustack/ui` | 单个 `rustack` 二进制 + 零子进程 `< 2ms` 启动的 **`rustack_cli::embedded::InProcessRustack`** + `rustack bench`、`rustack replay --diff-baseline`、`rustack terraform-override`、`doctor`、`env`、`deploy` | [CLI 与 API 参考 ↗](https://tyrchen.github.io/rustack/api.html?lang=zh) |

---

## 快速开始

### 1. 安装

```bash
# 从 crates.io 安装
cargo install rustack-cli

# 从源码安装（Rust 2024 edition）
cargo install --git https://github.com/tyrchen/rustack rustack-cli
```

### 2. 启动并一键对接任意 AWS SDK / CLI

```bash
# 以基准压测配置启动全部 33 项服务并开启混沌控制面
rustack --profile benchmark --enable-faults

# 一行配置终端环境变量
eval "$(rustack env)"

# 直接使用原生 AWS CLI 或任意语言 AWS SDK（Rust / Go / Python / TypeScript / Java）
aws s3 mb s3://orders
aws dynamodb create-table --table-name ledger \
  --key-schema AttributeName=pk,KeyType=HASH \
  --attribute-definitions AttributeName=pk,AttributeType=S \
  --billing-mode PAY_PER_REQUEST

# 在浏览器打开全宽 Chaos Studio 5.0、实时 X-Ray 拓扑图与数据浏览器
open http://127.0.0.1:4566/_rustack/ui
```

### 3. 混沌演练、自动 Bug 挖掘与开环压测

```bash
# 运行内置黄金混沌演练并校验韧性评分卡（Resilience Scorecard）门禁
rustack gameday run --preset kms-blast-radius

# 自动遍历业务流程中的每一个 AWS 调用切点，发现破坏不变量的隐藏 Bug 并导出复现包
rustack chaos explore \
  --workload "./scripts/checkout_flow.sh" \
  --invariant "./scripts/verify_ledger_balance.sh" \
  --faults post_exec_500,pre_exec_503 \
  --output-repro ./bug-repro.json

# 一键生成覆盖全部 33 项服务的 Terraform override.tf
rustack terraform-override --output override.tf

# 开启生产严格模式（严格 AWS 硬限制 + IAM enforce + 真实物理延迟）
rustack --strict-aws --enable-faults
```

---

## 文档导航

| 主题 | 仓库文档 | 在线交互式文档站 |
| :--- | :--- | :--- |
| **项目总览与核心架构** | [docs/index.md](docs/index.md) | [tyrchen.github.io/rustack/?lang=zh](https://tyrchen.github.io/rustack/?lang=zh) |
| **33 项 AWS 服务完整矩阵** | [docs/workflows-guide.md](docs/workflows-guide.md) | [tyrchen.github.io/rustack/services.html?lang=zh](https://tyrchen.github.io/rustack/services.html?lang=zh) |
| **Chaos 5.0、FIS 与自动切点探索** | [docs/runtime-hardening.md](docs/runtime-hardening.md) | [tyrchen.github.io/rustack/chaos.html?lang=zh](https://tyrchen.github.io/rustack/chaos.html?lang=zh) |
| **CLI、控制面 API 与 FinOps** | [docs/smoke-tests.md](docs/smoke-tests.md) · [docs/pulumi.md](docs/pulumi.md) | [tyrchen.github.io/rustack/api.html?lang=zh](https://tyrchen.github.io/rustack/api.html?lang=zh) |
| **版本发布与历史变更** | [docs/releasing.md](docs/releasing.md) · [CHANGELOG.md](CHANGELOG.md) | [GitHub Releases](https://github.com/tyrchen/rustack/releases) |

---

## 工作区结构

```text
rustack/
├── apps/rustack/    # 单一 `rustack` 二进制：网关、控制面、Chaos Studio 5.0 Web UI、
│                    # CLI 子命令（bench / chaos / gameday / replay / deploy / doctor）、
│                    # Bedrock 2.0 + Agent Runtime / X-Ray / Route 53 / Cognito Identity /
│                    # FIS / Scheduler / APIGW v1 / Firehose / Pipes / AppConfig
│                    # 以及 12 组共 1,621 项黑盒运行时 E2E 测试
├── crates/          # 核心引擎（`rustack-core`, `rustack-auth`）及各服务独立 model/http/core crate
│                    # （S3, DynamoDB, Streams, SQS, SNS, Events, Lambda, Step Functions,
│                    #   KMS, IAM, STS, SSM, Secrets Manager, CloudWatch, Logs, Kinesis, SES,
│                    #   API Gateway v2, CloudFront）
└── docs/            # 中英双语 GitHub Pages 在线文档站与工程指南
```

---

## 许可证

MIT + NO CLAUDE (`MITNC-1.0`) — 详见 [LICENSE](LICENSE)。

Copyright © 2025–2026 Tyr Chen
