//! HTTP transport config builders, credential provider wiring, and CloudWatch
//! alarm notifier bridge extracted from `main.rs` for crisp module boundaries.

#[cfg(any(
    feature = "s3",
    feature = "dynamodb",
    feature = "sqs",
    feature = "ssm",
    feature = "sns",
    feature = "lambda",
    feature = "stepfunctions",
    feature = "events",
    feature = "logs",
    feature = "kms",
    feature = "kinesis",
    feature = "secretsmanager",
    feature = "ses",
    feature = "apigatewayv2",
    feature = "cloudwatch",
    feature = "dynamodbstreams",
    feature = "iam",
    feature = "sts",
    feature = "cloudfront"
))]
use std::sync::Arc;

#[cfg(feature = "apigatewayv2")]
use rustack_apigatewayv2_core::config::ApiGatewayV2Config;
#[cfg(feature = "apigatewayv2")]
use rustack_apigatewayv2_http::service::ApiGatewayV2HttpConfig;
#[cfg(feature = "cloudfront")]
use rustack_cloudfront_core::CloudFrontConfig;
#[cfg(feature = "cloudfront")]
use rustack_cloudfront_http::service::CloudFrontHttpConfig;
#[cfg(feature = "cloudwatch")]
use rustack_cloudwatch_core::config::CloudWatchConfig;
#[cfg(feature = "cloudwatch")]
use rustack_cloudwatch_http::service::CloudWatchHttpConfig;
#[cfg(any(
    feature = "s3",
    feature = "dynamodb",
    feature = "sqs",
    feature = "ssm",
    feature = "sns",
    feature = "lambda",
    feature = "stepfunctions",
    feature = "events",
    feature = "logs",
    feature = "kms",
    feature = "kinesis",
    feature = "secretsmanager",
    feature = "ses",
    feature = "apigatewayv2",
    feature = "cloudwatch",
    feature = "dynamodbstreams",
    feature = "iam",
    feature = "sts",
    feature = "cloudfront"
))]
use rustack_core::settings;
#[cfg(feature = "dynamodb")]
use rustack_dynamodb_core::config::DynamoDBConfig;
#[cfg(feature = "dynamodb")]
use rustack_dynamodb_http::service::DynamoDBHttpConfig;
#[cfg(feature = "dynamodbstreams")]
use rustack_dynamodbstreams_core::config::DynamoDBStreamsConfig;
#[cfg(feature = "dynamodbstreams")]
use rustack_dynamodbstreams_http::service::DynamoDBStreamsHttpConfig;
#[cfg(feature = "events")]
use rustack_events_core::config::EventsConfig;
#[cfg(feature = "events")]
use rustack_events_http::service::EventsHttpConfig;
#[cfg(feature = "iam")]
use rustack_iam_core::config::IamConfig;
#[cfg(feature = "iam")]
use rustack_iam_http::service::IamHttpConfig;
#[cfg(feature = "kinesis")]
use rustack_kinesis_core::config::KinesisConfig;
#[cfg(feature = "kinesis")]
use rustack_kinesis_http::service::KinesisHttpConfig;
#[cfg(feature = "kms")]
use rustack_kms_core::config::KmsConfig;
#[cfg(feature = "kms")]
use rustack_kms_http::service::KmsHttpConfig;
#[cfg(feature = "lambda")]
use rustack_lambda_core::config::LambdaConfig;
#[cfg(feature = "lambda")]
use rustack_lambda_http::service::LambdaHttpConfig;
#[cfg(feature = "logs")]
use rustack_logs_core::config::LogsConfig;
#[cfg(feature = "logs")]
use rustack_logs_http::service::LogsHttpConfig;
#[cfg(feature = "s3")]
use rustack_s3_core::S3Config;
#[cfg(feature = "s3")]
use rustack_s3_http::service::S3HttpConfig;
#[cfg(feature = "secretsmanager")]
use rustack_secretsmanager_core::config::SecretsManagerConfig;
#[cfg(feature = "secretsmanager")]
use rustack_secretsmanager_http::service::SecretsManagerHttpConfig;
#[cfg(feature = "ses")]
use rustack_ses_core::config::SesConfig;
#[cfg(feature = "ses")]
use rustack_ses_http::service::SesHttpConfig;
#[cfg(feature = "sns")]
use rustack_sns_core::config::SnsConfig;
#[cfg(all(feature = "cloudwatch", feature = "sns"))]
use rustack_sns_core::provider::RustackSns;
#[cfg(feature = "sns")]
use rustack_sns_http::service::SnsHttpConfig;
#[cfg(feature = "sqs")]
use rustack_sqs_core::config::SqsConfig;
#[cfg(feature = "sqs")]
use rustack_sqs_http::service::SqsHttpConfig;
#[cfg(feature = "ssm")]
use rustack_ssm_core::config::SsmConfig;
#[cfg(feature = "ssm")]
use rustack_ssm_http::service::SsmHttpConfig;
#[cfg(feature = "sts")]
use rustack_sts_core::config::StsConfig;
#[cfg(feature = "sts")]
use rustack_sts_http::service::StsHttpConfig;
#[cfg(any(
    feature = "s3",
    feature = "dynamodb",
    feature = "sqs",
    feature = "ssm",
    feature = "sns",
    feature = "lambda",
    feature = "stepfunctions",
    feature = "events",
    feature = "logs",
    feature = "kms",
    feature = "kinesis",
    feature = "secretsmanager",
    feature = "ses",
    feature = "apigatewayv2",
    feature = "cloudwatch",
    feature = "dynamodbstreams",
    feature = "iam",
    feature = "sts",
    feature = "cloudfront"
))]
use tracing::info;

#[cfg(feature = "s3")]
pub(crate) fn build_s3_http_config(config: &S3Config) -> S3HttpConfig {
    let credential_provider = build_credential_provider();

    S3HttpConfig {
        domain: config.s3_domain.clone(),
        virtual_hosting: config.s3_virtual_hosting,
        skip_signature_validation: config.s3_skip_signature_validation,
        region: config.default_region.clone(),
        credential_provider,
    }
}

#[cfg(feature = "dynamodb")]
pub(crate) fn build_dynamodb_http_config(config: &DynamoDBConfig) -> DynamoDBHttpConfig {
    DynamoDBHttpConfig {
        skip_signature_validation: config.skip_signature_validation,
        region: config.default_region.clone(),
        credential_provider: build_credential_provider(),
    }
}

#[cfg(feature = "sqs")]
pub(crate) fn build_sqs_http_config(config: &SqsConfig) -> SqsHttpConfig {
    SqsHttpConfig {
        skip_signature_validation: config.skip_signature_validation,
        region: config.default_region.clone(),
        credential_provider: build_credential_provider(),
    }
}

#[cfg(feature = "ssm")]
pub(crate) fn build_ssm_http_config(config: &SsmConfig) -> SsmHttpConfig {
    SsmHttpConfig {
        skip_signature_validation: config.skip_signature_validation,
        region: config.default_region.clone(),
        credential_provider: build_credential_provider(),
    }
}

#[cfg(feature = "sns")]
pub(crate) fn build_sns_http_config(config: &SnsConfig) -> SnsHttpConfig {
    SnsHttpConfig {
        skip_signature_validation: config.skip_signature_validation,
        region: config.default_region.clone(),
        credential_provider: build_credential_provider(),
    }
}

#[cfg(feature = "lambda")]
pub(crate) fn build_lambda_http_config(config: &LambdaConfig) -> LambdaHttpConfig {
    LambdaHttpConfig {
        skip_signature_validation: config.skip_signature_validation,
        region: config.default_region.clone(),
        credential_provider: build_credential_provider(),
    }
}

#[cfg(feature = "events")]
pub(crate) fn build_events_http_config(config: &EventsConfig) -> EventsHttpConfig {
    EventsHttpConfig {
        skip_signature_validation: config.skip_signature_validation,
        region: config.default_region.clone(),
        credential_provider: build_credential_provider(),
    }
}

#[cfg(feature = "logs")]
pub(crate) fn build_logs_http_config(config: &LogsConfig) -> LogsHttpConfig {
    LogsHttpConfig {
        skip_signature_validation: config.skip_signature_validation,
        region: config.default_region.clone(),
        credential_provider: build_credential_provider(),
    }
}

#[cfg(feature = "kms")]
pub(crate) fn build_kms_http_config(config: &KmsConfig) -> KmsHttpConfig {
    KmsHttpConfig {
        skip_signature_validation: config.skip_signature_validation,
        region: config.default_region.clone(),
        credential_provider: build_credential_provider(),
    }
}

#[cfg(feature = "kinesis")]
pub(crate) fn build_kinesis_http_config(config: &KinesisConfig) -> KinesisHttpConfig {
    KinesisHttpConfig {
        skip_signature_validation: config.skip_signature_validation,
        region: config.default_region.clone(),
        credential_provider: build_credential_provider(),
    }
}

#[cfg(feature = "secretsmanager")]
pub(crate) fn build_secretsmanager_http_config(
    config: &SecretsManagerConfig,
) -> SecretsManagerHttpConfig {
    SecretsManagerHttpConfig {
        skip_signature_validation: config.skip_signature_validation,
        region: config.default_region.clone(),
        credential_provider: build_credential_provider(),
    }
}

#[cfg(feature = "ses")]
pub(crate) fn build_ses_http_config(config: &SesConfig) -> SesHttpConfig {
    SesHttpConfig {
        skip_signature_validation: config.skip_signature_validation,
        region: config.default_region.clone(),
        credential_provider: build_credential_provider(),
    }
}

#[cfg(feature = "apigatewayv2")]
pub(crate) fn build_apigatewayv2_http_config(
    config: &ApiGatewayV2Config,
) -> ApiGatewayV2HttpConfig {
    ApiGatewayV2HttpConfig {
        skip_signature_validation: config.skip_signature_validation,
        region: config.default_region.clone(),
        credential_provider: build_credential_provider(),
    }
}

#[cfg(feature = "dynamodbstreams")]
pub(crate) fn build_dynamodbstreams_http_config(
    config: &DynamoDBStreamsConfig,
) -> DynamoDBStreamsHttpConfig {
    DynamoDBStreamsHttpConfig {
        skip_signature_validation: config.skip_signature_validation,
        region: config.default_region.clone(),
        credential_provider: build_credential_provider(),
    }
}

#[cfg(feature = "cloudwatch")]
pub(crate) fn build_cloudwatch_http_config(config: &CloudWatchConfig) -> CloudWatchHttpConfig {
    CloudWatchHttpConfig {
        skip_signature_validation: config.skip_signature_validation,
        region: config.default_region.clone(),
        credential_provider: build_credential_provider(),
    }
}

#[cfg(feature = "iam")]
pub(crate) fn build_iam_http_config(config: &IamConfig) -> IamHttpConfig {
    IamHttpConfig {
        skip_signature_validation: config.skip_signature_validation,
        region: "us-east-1".to_owned(),
        credential_provider: build_credential_provider(),
    }
}

#[cfg(feature = "cloudfront")]
pub(crate) fn build_cloudfront_http_config(config: &CloudFrontConfig) -> CloudFrontHttpConfig {
    CloudFrontHttpConfig {
        skip_signature_validation: config.skip_signature_validation,
        region: config.default_region.clone(),
        credential_provider: build_credential_provider(),
    }
}

#[cfg(feature = "sts")]
pub(crate) fn build_sts_http_config(config: &StsConfig) -> StsHttpConfig {
    StsHttpConfig {
        skip_signature_validation: config.skip_signature_validation,
        region: config.default_region.clone(),
        credential_provider: build_credential_provider(),
    }
}

/// Build a credential provider from `ACCESS_KEY` / `SECRET_KEY` environment
/// variables (used by `MinIO` Mint and other test harnesses).
#[cfg(any(
    feature = "s3",
    feature = "dynamodb",
    feature = "sqs",
    feature = "ssm",
    feature = "sns",
    feature = "lambda",
    feature = "stepfunctions",
    feature = "events",
    feature = "logs",
    feature = "kms",
    feature = "kinesis",
    feature = "secretsmanager",
    feature = "ses",
    feature = "apigatewayv2",
    feature = "cloudwatch",
    feature = "dynamodbstreams",
    feature = "iam",
    feature = "sts",
    feature = "cloudfront"
))]
pub(crate) fn build_credential_provider() -> Option<Arc<dyn rustack_auth::CredentialProvider>> {
    use rustack_auth::StaticCredentialProvider;

    let access_key = settings::var("ACCESS_KEY")
        .or_else(|_| settings::var("AWS_ACCESS_KEY_ID"))
        .ok()?;
    let secret_key = settings::var("SECRET_KEY")
        .or_else(|_| settings::var("AWS_SECRET_ACCESS_KEY"))
        .ok()?;

    info!("configured credential provider (values redacted)");

    Some(Arc::new(StaticCredentialProvider::new(vec![(
        access_key, secret_key,
    )])))
}

/// Application-owned bridge dispatching CloudWatch Alarm transitions to SNS topics.
#[cfg(all(feature = "cloudwatch", feature = "sns"))]
#[derive(Debug)]
pub(crate) struct LocalCloudWatchAlarmNotifier {
    pub(crate) sns: Arc<std::sync::OnceLock<Arc<RustackSns>>>,
}

#[cfg(all(feature = "cloudwatch", feature = "sns"))]
impl rustack_cloudwatch_core::provider::AlarmNotifier for LocalCloudWatchAlarmNotifier {
    fn notify(&self, action_arns: Vec<String>, subject: String, payload_json: String) {
        let Some(sns) = self.sns.get().map(Arc::clone) else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        handle.spawn(async move {
            for arn in action_arns {
                if !arn.contains(":sns:") {
                    continue;
                }
                let _ = sns
                    .publish(rustack_sns_model::input::PublishInput {
                        topic_arn: Some(arn),
                        subject: Some(subject.clone()),
                        message: payload_json.clone(),
                        ..Default::default()
                    })
                    .await;
            }
        });
    }
}
