//! Canonical, exhaustive AWS service identity and lifecycle metadata.
//!
//! [`ServiceId`] eliminates stringly-typed service names across routing,
//! health reporting, chaos rules, IAM evaluation, `FinOps` accounting,
//! reset/snapshot orchestration, and full-lifecycle closure enforcement.
//!
//! Adding a new service variant to [`ServiceId`] forces compile-time
//! declaration of its wire name, `SigV4` scope, protocol, and lifecycle
//! contract via [`ServiceId::descriptor`].

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::RustackError;

/// Canonical identifier for every AWS service hosted by Rustack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ServiceId {
    /// Amazon S3 object storage.
    S3,
    /// Amazon `DynamoDB` `NoSQL` database.
    #[serde(rename = "dynamodb")]
    DynamoDb,
    /// Amazon `DynamoDB` Streams CDC log.
    #[serde(rename = "dynamodbstreams")]
    DynamoDbStreams,
    /// Amazon SQS message queues.
    Sqs,
    /// AWS Systems Manager Parameter Store.
    Ssm,
    /// Amazon SNS pub/sub topics.
    Sns,
    /// AWS Lambda serverless functions.
    Lambda,
    /// AWS Step Functions state machines.
    #[serde(rename = "stepfunctions")]
    StepFunctions,
    /// Amazon `EventBridge` event buses and schedules.
    Events,
    /// Amazon `CloudWatch` Logs.
    Logs,
    /// AWS Key Management Service.
    Kms,
    /// Amazon Kinesis Data Streams.
    Kinesis,
    /// AWS Secrets Manager.
    #[serde(rename = "secretsmanager")]
    SecretsManager,
    /// Amazon Simple Email Service.
    Ses,
    /// Amazon API Gateway v2 control plane.
    #[serde(rename = "apigatewayv2")]
    ApiGatewayV2,
    /// Amazon API Gateway v2 HTTP & WebSocket execution plane.
    #[serde(rename = "apigatewayv2-execution")]
    ApiGatewayV2Execution,
    /// Amazon `CloudWatch` Metrics and Alarms.
    #[serde(rename = "cloudwatch")]
    CloudWatch,
    /// AWS Identity and Access Management.
    Iam,
    /// AWS Security Token Service.
    Sts,
    /// Amazon `CloudFront` control plane.
    #[serde(rename = "cloudfront")]
    CloudFront,
    /// Amazon `CloudFront` edge data plane.
    #[serde(rename = "cloudfront-dataplane")]
    CloudFrontDataPlane,
    /// Amazon Cognito User Pools (`cognito-idp`).
    #[serde(rename = "cognito-idp")]
    CognitoIdp,
    /// AWS Fault Injection Service (`fis`).
    Fis,
    /// Amazon `EventBridge` Scheduler (`scheduler`).
    Scheduler,
    /// Amazon Bedrock Runtime (`bedrock-runtime`).
    #[serde(rename = "bedrock-runtime")]
    BedrockRuntime,
    /// Amazon API Gateway REST API v1 (`apigateway`).
    #[serde(rename = "apigateway")]
    ApiGateway,
    /// Amazon Data Firehose (`firehose`).
    #[serde(rename = "firehose")]
    Firehose,
    /// Amazon `EventBridge` Pipes (`pipes`).
    #[serde(rename = "pipes")]
    Pipes,
    /// AWS `AppConfig` (`appconfig` + `appconfigdata`).
    #[serde(rename = "appconfig")]
    AppConfig,
    /// AWS X-Ray distributed tracing and live service graph (`xray`).
    #[serde(rename = "xray")]
    XRay,
    /// Amazon Route 53 DNS, health checks, and regional failover (`route53`).
    #[serde(rename = "route53")]
    Route53,
    /// Amazon Cognito Identity Pools (`cognito-identity`).
    #[serde(rename = "cognito-identity")]
    CognitoIdentity,
    /// Amazon Bedrock Agent Runtime (`bedrock-agent-runtime`).
    #[serde(rename = "bedrock-agent-runtime")]
    BedrockAgentRuntime,
}

/// Wire protocol family spoken by an AWS service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WireProtocol {
    /// REST-XML (S3, `CloudFront`).
    RestXml,
    /// AWS JSON 1.0 (`X-Amz-Target`, e.g. `DynamoDB`, SQS, Step Functions).
    AwsJson10,
    /// AWS JSON 1.1 (`X-Amz-Target`, e.g. SSM, Events, Logs, KMS, Kinesis, `SecretsManager`,
    /// Cognito).
    AwsJson11,
    /// AWS Query (`application/x-www-form-urlencoded`, e.g. SNS, SES, `CloudWatch`, IAM, STS).
    AwsQuery,
    /// REST-JSON (Lambda, API Gateway v2 control plane).
    RestJson,
    /// Data-plane HTTP/WebSocket proxy (API Gateway v2 execution, `CloudFront` data plane).
    DataPlaneHttp,
}

/// Explicit 9-dimension lifecycle contract declared by every [`ServiceId`].
///
/// Used both for runtime introspection (`GET /_rustack/lifecycle`) and for
/// compile-time + CI PR review gates enforcing full lifecycle closure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::struct_excessive_bools)]
pub struct LifecycleCapabilities {
    /// Service participates in `POST /_rustack/admin/reset` when stateful.
    pub resettable: bool,
    /// Service participates in in-memory hot snapshots (`/_rustack/snapshots/hot`).
    pub hot_snapshot: bool,
    /// Service participates in on-disk cold snapshots (`--snapshot`).
    pub cold_snapshot: bool,
    /// Service reads virtual time from [`crate::clock::SimClock`] where time-dependent.
    pub sim_clock_aware: bool,
    /// Service requests flow through [`crate::faults::FaultRegistry`] & physics.
    pub chaos_aware: bool,
    /// Service requests are evaluated by [`crate::iam_eval::IamEvaluator`].
    pub iam_enforced: bool,
    /// Service supports data-plane isolation via `X-Rustack-Namespace`.
    pub namespace_isolated: bool,
    /// Service owns background tasks/supervisors requiring ordered quiesce & shutdown.
    pub background_workers: bool,
    /// Service reports live readiness in `/_localstack/health` and `/_rustack/capabilities`.
    pub health_checked: bool,
}

/// Static architectural metadata for a single [`ServiceId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceDescriptor {
    /// Canonical service identifier.
    pub id: ServiceId,
    /// Canonical LocalStack/Rustack wire name (e.g. `"dynamodb"`, `"cognito-idp"`).
    pub wire_name: &'static str,
    /// `SigV4` credential-scope service name (e.g. `"monitoring"` for `CloudWatch`).
    pub sigv4_name: &'static str,
    /// Primary wire protocol family.
    pub protocol: WireProtocol,
    /// Whether this service owns mutable in-memory state.
    pub stateful: bool,
    /// Declared 9-dimension lifecycle capabilities.
    pub lifecycle: LifecycleCapabilities,
}

impl ServiceId {
    /// Exhaustive list of all 33 Rustack services in canonical registration order.
    pub const ALL: &'static [Self] = &[
        Self::S3,
        Self::DynamoDb,
        Self::DynamoDbStreams,
        Self::Sqs,
        Self::Ssm,
        Self::Sns,
        Self::Lambda,
        Self::StepFunctions,
        Self::Events,
        Self::Logs,
        Self::Kms,
        Self::Kinesis,
        Self::SecretsManager,
        Self::Ses,
        Self::ApiGatewayV2,
        Self::ApiGatewayV2Execution,
        Self::CloudWatch,
        Self::Iam,
        Self::Sts,
        Self::CloudFront,
        Self::CloudFrontDataPlane,
        Self::CognitoIdp,
        Self::Fis,
        Self::Scheduler,
        Self::BedrockRuntime,
        Self::ApiGateway,
        Self::Firehose,
        Self::Pipes,
        Self::AppConfig,
        Self::XRay,
        Self::Route53,
        Self::CognitoIdentity,
        Self::BedrockAgentRuntime,
    ];

    /// Return the static [`ServiceDescriptor`] for this service.
    ///
    /// Exhaustive match guarantees every new [`ServiceId`] variant declares
    /// its full wire identity and lifecycle closure contract at compile time.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub const fn descriptor(self) -> ServiceDescriptor {
        match self {
            Self::S3 => ServiceDescriptor {
                id: self,
                wire_name: "s3",
                sigv4_name: "s3",
                protocol: WireProtocol::RestXml,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: true,
                    cold_snapshot: true,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: true,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::DynamoDb => ServiceDescriptor {
                id: self,
                wire_name: "dynamodb",
                sigv4_name: "dynamodb",
                protocol: WireProtocol::AwsJson10,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: true,
                    cold_snapshot: true,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: true,
                    background_workers: true,
                    health_checked: true,
                },
            },
            Self::DynamoDbStreams => ServiceDescriptor {
                id: self,
                wire_name: "dynamodbstreams",
                sigv4_name: "dynamodb",
                protocol: WireProtocol::AwsJson10,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: true,
                    cold_snapshot: true,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: true,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::Sqs => ServiceDescriptor {
                id: self,
                wire_name: "sqs",
                sigv4_name: "sqs",
                protocol: WireProtocol::AwsJson10,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: true,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: true,
                    health_checked: true,
                },
            },
            Self::Ssm => ServiceDescriptor {
                id: self,
                wire_name: "ssm",
                sigv4_name: "ssm",
                protocol: WireProtocol::AwsJson11,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: true,
                    cold_snapshot: true,
                    sim_clock_aware: false,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::Sns => ServiceDescriptor {
                id: self,
                wire_name: "sns",
                sigv4_name: "sns",
                protocol: WireProtocol::AwsQuery,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: true,
                    sim_clock_aware: false,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: true,
                    health_checked: true,
                },
            },
            Self::Lambda => ServiceDescriptor {
                id: self,
                wire_name: "lambda",
                sigv4_name: "lambda",
                protocol: WireProtocol::RestJson,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: true,
                    sim_clock_aware: false,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: true,
                    health_checked: true,
                },
            },
            Self::StepFunctions => ServiceDescriptor {
                id: self,
                wire_name: "stepfunctions",
                sigv4_name: "states",
                protocol: WireProtocol::AwsJson10,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: false,
                    hot_snapshot: false,
                    cold_snapshot: true,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: true,
                    health_checked: true,
                },
            },
            Self::Events => ServiceDescriptor {
                id: self,
                wire_name: "events",
                sigv4_name: "events",
                protocol: WireProtocol::AwsJson11,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: true,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: true,
                    health_checked: true,
                },
            },
            Self::Logs => ServiceDescriptor {
                id: self,
                wire_name: "logs",
                sigv4_name: "logs",
                protocol: WireProtocol::AwsJson11,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: true,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::Kms => ServiceDescriptor {
                id: self,
                wire_name: "kms",
                sigv4_name: "kms",
                protocol: WireProtocol::AwsJson11,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: false,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::Kinesis => ServiceDescriptor {
                id: self,
                wire_name: "kinesis",
                sigv4_name: "kinesis",
                protocol: WireProtocol::AwsJson11,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: false,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::SecretsManager => ServiceDescriptor {
                id: self,
                wire_name: "secretsmanager",
                sigv4_name: "secretsmanager",
                protocol: WireProtocol::AwsJson11,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: false,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::Ses => ServiceDescriptor {
                id: self,
                wire_name: "ses",
                sigv4_name: "ses",
                protocol: WireProtocol::AwsQuery,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: false,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::ApiGatewayV2 => ServiceDescriptor {
                id: self,
                wire_name: "apigatewayv2",
                sigv4_name: "apigateway",
                protocol: WireProtocol::RestJson,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: false,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::ApiGatewayV2Execution => ServiceDescriptor {
                id: self,
                wire_name: "apigatewayv2-execution",
                sigv4_name: "execute-api",
                protocol: WireProtocol::DataPlaneHttp,
                stateful: false,
                lifecycle: LifecycleCapabilities {
                    resettable: false,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::CloudWatch => ServiceDescriptor {
                id: self,
                wire_name: "cloudwatch",
                sigv4_name: "monitoring",
                protocol: WireProtocol::AwsQuery,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: false,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::Iam => ServiceDescriptor {
                id: self,
                wire_name: "iam",
                sigv4_name: "iam",
                protocol: WireProtocol::AwsQuery,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: false,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::Sts => ServiceDescriptor {
                id: self,
                wire_name: "sts",
                sigv4_name: "sts",
                protocol: WireProtocol::AwsQuery,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::CloudFront => ServiceDescriptor {
                id: self,
                wire_name: "cloudfront",
                sigv4_name: "cloudfront",
                protocol: WireProtocol::RestXml,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: false,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::CloudFrontDataPlane => ServiceDescriptor {
                id: self,
                wire_name: "cloudfront-dataplane",
                sigv4_name: "cloudfront",
                protocol: WireProtocol::DataPlaneHttp,
                stateful: false,
                lifecycle: LifecycleCapabilities {
                    resettable: false,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: false,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::CognitoIdp => ServiceDescriptor {
                id: self,
                wire_name: "cognito-idp",
                sigv4_name: "cognito-idp",
                protocol: WireProtocol::AwsJson11,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::Fis => ServiceDescriptor {
                id: self,
                wire_name: "fis",
                sigv4_name: "fis",
                protocol: WireProtocol::RestJson,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::Scheduler => ServiceDescriptor {
                id: self,
                wire_name: "scheduler",
                sigv4_name: "scheduler",
                protocol: WireProtocol::RestJson,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::BedrockRuntime => ServiceDescriptor {
                id: self,
                wire_name: "bedrock-runtime",
                sigv4_name: "bedrock",
                protocol: WireProtocol::RestJson,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::ApiGateway => ServiceDescriptor {
                id: self,
                wire_name: "apigateway",
                sigv4_name: "apigateway",
                protocol: WireProtocol::RestJson,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::Firehose => ServiceDescriptor {
                id: self,
                wire_name: "firehose",
                sigv4_name: "firehose",
                protocol: WireProtocol::AwsJson11,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::Pipes => ServiceDescriptor {
                id: self,
                wire_name: "pipes",
                sigv4_name: "pipes",
                protocol: WireProtocol::RestJson,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::AppConfig => ServiceDescriptor {
                id: self,
                wire_name: "appconfig",
                sigv4_name: "appconfig",
                protocol: WireProtocol::RestJson,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::XRay => ServiceDescriptor {
                id: self,
                wire_name: "xray",
                sigv4_name: "xray",
                protocol: WireProtocol::RestJson,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::Route53 => ServiceDescriptor {
                id: self,
                wire_name: "route53",
                sigv4_name: "route53",
                protocol: WireProtocol::RestXml,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::CognitoIdentity => ServiceDescriptor {
                id: self,
                wire_name: "cognito-identity",
                sigv4_name: "cognito-identity",
                protocol: WireProtocol::AwsJson11,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: true,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
            Self::BedrockAgentRuntime => ServiceDescriptor {
                id: self,
                wire_name: "bedrock-agent-runtime",
                sigv4_name: "bedrock",
                protocol: WireProtocol::RestJson,
                stateful: true,
                lifecycle: LifecycleCapabilities {
                    resettable: true,
                    hot_snapshot: false,
                    cold_snapshot: false,
                    sim_clock_aware: false,
                    chaos_aware: true,
                    iam_enforced: true,
                    namespace_isolated: false,
                    background_workers: false,
                    health_checked: true,
                },
            },
        }
    }

    /// Canonical wire name (e.g. `"s3"`, `"dynamodb"`, `"cognito-idp"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.descriptor().wire_name
    }

    /// `SigV4` credential-scope service name.
    #[must_use]
    pub const fn sigv4_name(self) -> &'static str {
        self.descriptor().sigv4_name
    }
}

impl fmt::Display for ServiceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ServiceId {
    type Err = RustackError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "s3" => Ok(Self::S3),
            "dynamodb" | "ddb" => Ok(Self::DynamoDb),
            "dynamodbstreams" | "dynamodb-streams" => Ok(Self::DynamoDbStreams),
            "sqs" => Ok(Self::Sqs),
            "ssm" => Ok(Self::Ssm),
            "sns" => Ok(Self::Sns),
            "lambda" => Ok(Self::Lambda),
            "stepfunctions" | "states" | "sfn" => Ok(Self::StepFunctions),
            "events" | "eventbridge" => Ok(Self::Events),
            "logs" | "cloudwatch-logs" => Ok(Self::Logs),
            "kms" => Ok(Self::Kms),
            "kinesis" => Ok(Self::Kinesis),
            "secretsmanager" | "secrets-manager" => Ok(Self::SecretsManager),
            "ses" | "email" => Ok(Self::Ses),
            "apigatewayv2" => Ok(Self::ApiGatewayV2),
            "apigateway" | "apigateway-v1" => Ok(Self::ApiGateway),
            "apigatewayv2-execution" | "execute-api" => Ok(Self::ApiGatewayV2Execution),
            "cloudwatch" | "monitoring" => Ok(Self::CloudWatch),
            "iam" => Ok(Self::Iam),
            "sts" => Ok(Self::Sts),
            "cloudfront" => Ok(Self::CloudFront),
            "cloudfront-dataplane" => Ok(Self::CloudFrontDataPlane),
            "cognito-idp" | "cognito" => Ok(Self::CognitoIdp),
            "fis" => Ok(Self::Fis),
            "scheduler" | "eventbridge-scheduler" => Ok(Self::Scheduler),
            "bedrock-runtime" | "bedrock" => Ok(Self::BedrockRuntime),
            "firehose" => Ok(Self::Firehose),
            "pipes" | "eventbridge-pipes" => Ok(Self::Pipes),
            "appconfig" | "appconfigdata" => Ok(Self::AppConfig),
            "xray" | "x-ray" => Ok(Self::XRay),
            "route53" => Ok(Self::Route53),
            "cognito-identity" => Ok(Self::CognitoIdentity),
            "bedrock-agent-runtime" | "bedrock-agent" => Ok(Self::BedrockAgentRuntime),
            other => Err(RustackError::InvalidServiceId(other.to_owned())),
        }
    }
}

impl TryFrom<&str> for ServiceId {
    type Error = RustackError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::from_str(value)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn test_should_roundtrip_all_canonical_service_ids() {
        let mut names = BTreeSet::new();
        for &id in ServiceId::ALL {
            let desc = id.descriptor();
            assert_eq!(desc.id, id);
            assert!(
                names.insert(desc.wire_name),
                "duplicate wire_name {}",
                desc.wire_name
            );
            assert_eq!(ServiceId::from_str(desc.wire_name).ok(), Some(id));
            assert!(desc.lifecycle.health_checked);
            assert!(desc.lifecycle.chaos_aware);
            assert!(desc.lifecycle.iam_enforced);
        }
        assert_eq!(ServiceId::ALL.len(), 33);
    }

    #[test]
    fn test_should_parse_common_aliases_and_reject_unknown() {
        assert_eq!(
            ServiceId::from_str("states").ok(),
            Some(ServiceId::StepFunctions)
        );
        assert_eq!(
            ServiceId::from_str("monitoring").ok(),
            Some(ServiceId::CloudWatch)
        );
        assert_eq!(
            ServiceId::from_str("cognito").ok(),
            Some(ServiceId::CognitoIdp)
        );
        assert_eq!(ServiceId::from_str("email").ok(), Some(ServiceId::Ses));
        assert!(ServiceId::from_str("nonexistent-aws-svc").is_err());
    }
}
