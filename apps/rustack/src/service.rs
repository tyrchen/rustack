//! Service router abstraction for the gateway.
//!
//! Each AWS service (S3, `DynamoDB`, etc.) implements [`ServiceRouter`] to
//! declare how it matches incoming requests and handles them. The gateway
//! holds a list of routers and dispatches to the first match.
//!
//! [`GatewayBody`] is a type-erased HTTP response body shared by all services.

use std::{convert::Infallible, future::Future, io, pin::Pin};

use bytes::Bytes;
#[cfg(any(
    feature = "sns",
    feature = "ses",
    feature = "cloudwatch",
    feature = "iam",
    feature = "sts",
    feature = "cloudfront"
))]
use http::HeaderMap;
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::Incoming;

/// Type-erased response body used by the gateway.
///
/// All service routers convert their native response body into this type
/// so the gateway can handle responses uniformly.
pub type GatewayBody = BoxBody<Bytes, io::Error>;

/// Create a [`GatewayBody`] from a string.
pub fn gateway_body_from_string(s: impl Into<String>) -> GatewayBody {
    Full::new(Bytes::from(s.into()))
        .map_err(|never: Infallible| match never {})
        .boxed()
}

/// Preserve arbitrary data-plane bytes without lossy UTF-8 conversion.
#[cfg(any(feature = "apigatewayv2", feature = "lambda"))]
pub fn gateway_body_from_bytes(bytes: Bytes) -> GatewayBody {
    Full::new(bytes)
        .map_err(|never: Infallible| match never {})
        .boxed()
}

#[cfg(any(feature = "apigatewayv2", feature = "cloudfront-dataplane"))]
fn body_error_response(error: &rustack_core::http::BodyReadError) -> http::Response<GatewayBody> {
    use rustack_core::http::BodyReadError;
    let status = match &error {
        BodyReadError::TooLarge => http::StatusCode::PAYLOAD_TOO_LARGE,
        BodyReadError::Deadline | BodyReadError::Idle => http::StatusCode::REQUEST_TIMEOUT,
        BodyReadError::Transport(_) => http::StatusCode::BAD_REQUEST,
        BodyReadError::InvalidBudget | BodyReadError::Allocation(_) => {
            http::StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    let mut response = http::Response::new(gateway_body_from_string(
        serde_json::json!({"message": error.to_string()}).to_string(),
    ));
    *response.status_mut() = status;
    response.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    response
}

/// A routable AWS service registered with the gateway.
///
/// Implementors declare which requests they handle (via [`matches`](ServiceRouter::matches))
/// and how to process them (via [`call`](ServiceRouter::call)).
pub trait ServiceRouter: Send + Sync {
    /// Canonical typed service identity for routing, health, IAM, chaos, and lifecycle closure.
    fn service_id(&self) -> rustack_core::ServiceId;

    /// Service wire name for health reporting (derived from [`Self::service_id`]).
    fn name(&self) -> &'static str {
        self.service_id().as_str()
    }

    /// Returns `true` if this router should handle the given request.
    fn matches(&self, req: &http::Request<Incoming>) -> bool;

    /// Whether this bounded transport owns its complete modeled request timeout.
    ///
    /// Other services keep the gateway's generic deadline.
    fn owns_request_deadline(&self) -> bool {
        false
    }

    /// Handle the request, producing a response with a type-erased body.
    fn call(
        &self,
        req: http::Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>;
}

#[cfg(any(
    feature = "sns",
    feature = "ses",
    feature = "cloudwatch",
    feature = "iam",
    feature = "sts",
    feature = "cloudfront"
))]
fn extract_sigv4_service(headers: &HeaderMap) -> Option<&str> {
    let auth = headers.get("authorization")?.to_str().ok()?;
    let (_, rest) = auth.split_once("Credential=")?;
    rest.split(',').next()?.split('/').nth(3)
}

// ---------------------------------------------------------------------------
// S3
// ---------------------------------------------------------------------------

#[cfg(feature = "s3")]
mod s3_router {
    use std::{convert::Infallible, future::Future, pin::Pin};

    use http_body_util::BodyExt;
    use hyper::{body::Incoming, service::Service};
    use rustack_s3_http::{dispatch::S3Handler, service::S3HttpService};

    use super::{GatewayBody, ServiceRouter};

    /// Routes requests to the S3 service.
    ///
    /// S3 acts as the catch-all: it matches every request that no other
    /// service has claimed. Register it **last** in the gateway's service list.
    pub struct S3ServiceRouter<H: S3Handler> {
        inner: S3HttpService<H>,
    }

    impl<H: S3Handler> S3ServiceRouter<H> {
        /// Wrap an [`S3HttpService`] in a router.
        pub fn new(inner: S3HttpService<H>) -> Self {
            Self { inner }
        }
    }

    impl<H: S3Handler> ServiceRouter for S3ServiceRouter<H> {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::S3
        }

        /// S3 is the default service — it matches every request.
        fn matches(&self, _req: &http::Request<Incoming>) -> bool {
            true
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let svc = self.inner.clone();
            Box::pin(async move {
                let resp = svc.call(req).await;
                Ok(resp.unwrap_or_else(|e| match e {}).map(BodyExt::boxed))
            })
        }
    }
}

#[cfg(feature = "s3")]
pub use s3_router::S3ServiceRouter;

// ---------------------------------------------------------------------------
// DynamoDB
// ---------------------------------------------------------------------------

#[cfg(feature = "dynamodb")]
mod dynamodb_router {
    use std::{convert::Infallible, future::Future, pin::Pin};

    use http_body_util::BodyExt;
    use hyper::{body::Incoming, service::Service};
    use rustack_dynamodb_http::{dispatch::DynamoDBHandler, service::DynamoDBHttpService};

    use super::{GatewayBody, ServiceRouter};

    /// Routes requests to the `DynamoDB` service.
    ///
    /// Matches requests whose `X-Amz-Target` header starts with `DynamoDB_`.
    pub struct DynamoDBServiceRouter<H: DynamoDBHandler> {
        inner: DynamoDBHttpService<H>,
    }

    impl<H: DynamoDBHandler> DynamoDBServiceRouter<H> {
        /// Wrap a [`DynamoDBHttpService`] in a router.
        pub fn new(inner: DynamoDBHttpService<H>) -> Self {
            Self { inner }
        }
    }

    impl<H: DynamoDBHandler> ServiceRouter for DynamoDBServiceRouter<H> {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::DynamoDb
        }

        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            req.headers()
                .get("x-amz-target")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|t| t.starts_with("DynamoDB_"))
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let svc = self.inner.clone();
            Box::pin(async move {
                let resp = svc.call(req).await;
                Ok(resp.unwrap_or_else(|e| match e {}).map(BodyExt::boxed))
            })
        }
    }
}

#[cfg(feature = "dynamodb")]
pub use dynamodb_router::DynamoDBServiceRouter;

// ---------------------------------------------------------------------------
// DynamoDB Streams
// ---------------------------------------------------------------------------

#[cfg(feature = "dynamodbstreams")]
mod dynamodbstreams_router {
    use std::{convert::Infallible, future::Future, pin::Pin};

    use http_body_util::BodyExt;
    use hyper::{body::Incoming, service::Service};
    use rustack_dynamodbstreams_http::{
        dispatch::DynamoDBStreamsHandler, service::DynamoDBStreamsHttpService,
    };

    use super::{GatewayBody, ServiceRouter};

    /// Routes requests to the `DynamoDB` Streams service.
    ///
    /// Matches requests whose `X-Amz-Target` header starts with `DynamoDBStreams_`.
    pub struct DynamoDBStreamsServiceRouter<H: DynamoDBStreamsHandler> {
        inner: DynamoDBStreamsHttpService<H>,
    }

    impl<H: DynamoDBStreamsHandler> DynamoDBStreamsServiceRouter<H> {
        /// Wrap a [`DynamoDBStreamsHttpService`] in a router.
        pub fn new(inner: DynamoDBStreamsHttpService<H>) -> Self {
            Self { inner }
        }
    }

    impl<H: DynamoDBStreamsHandler> ServiceRouter for DynamoDBStreamsServiceRouter<H> {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::DynamoDbStreams
        }

        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            req.headers()
                .get("x-amz-target")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|t| t.starts_with("DynamoDBStreams_"))
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let svc = self.inner.clone();
            Box::pin(async move {
                let resp = svc.call(req).await;
                Ok(resp.unwrap_or_else(|e| match e {}).map(BodyExt::boxed))
            })
        }
    }
}

#[cfg(feature = "dynamodbstreams")]
pub use dynamodbstreams_router::DynamoDBStreamsServiceRouter;

// ---------------------------------------------------------------------------
// SQS
// ---------------------------------------------------------------------------

#[cfg(feature = "sqs")]
mod sqs_router {
    use std::{convert::Infallible, future::Future, pin::Pin};

    use http_body_util::BodyExt;
    use hyper::{body::Incoming, service::Service};
    use rustack_sqs_http::{dispatch::SqsHandler, service::SqsHttpService};

    use super::{GatewayBody, ServiceRouter};

    /// Routes requests to the SQS service.
    ///
    /// Matches requests whose `X-Amz-Target` header starts with `AmazonSQS`.
    pub struct SqsServiceRouter<H: SqsHandler> {
        inner: SqsHttpService<H>,
    }

    impl<H: SqsHandler> SqsServiceRouter<H> {
        /// Wrap an [`SqsHttpService`] in a router.
        pub fn new(inner: SqsHttpService<H>) -> Self {
            Self { inner }
        }
    }

    impl<H: SqsHandler> ServiceRouter for SqsServiceRouter<H> {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::Sqs
        }

        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            req.headers()
                .get("x-amz-target")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|t| t.starts_with("AmazonSQS"))
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let svc = self.inner.clone();
            Box::pin(async move {
                let resp = svc.call(req).await;
                Ok(resp.unwrap_or_else(|e| match e {}).map(BodyExt::boxed))
            })
        }
    }
}

#[cfg(feature = "sqs")]
pub use sqs_router::SqsServiceRouter;

// ---------------------------------------------------------------------------
// SSM
// ---------------------------------------------------------------------------

#[cfg(feature = "ssm")]
mod ssm_router {
    use std::{convert::Infallible, future::Future, pin::Pin};

    use http_body_util::BodyExt;
    use hyper::{body::Incoming, service::Service};
    use rustack_ssm_http::{dispatch::SsmHandler, service::SsmHttpService};

    use super::{GatewayBody, ServiceRouter};

    /// Routes requests to the SSM service.
    ///
    /// Matches requests whose `X-Amz-Target` header starts with `AmazonSSM.`.
    pub struct SsmServiceRouter<H: SsmHandler> {
        inner: SsmHttpService<H>,
    }

    impl<H: SsmHandler> SsmServiceRouter<H> {
        /// Wrap an [`SsmHttpService`] in a router.
        pub fn new(inner: SsmHttpService<H>) -> Self {
            Self { inner }
        }
    }

    impl<H: SsmHandler> ServiceRouter for SsmServiceRouter<H> {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::Ssm
        }

        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            req.headers()
                .get("x-amz-target")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|t| t.starts_with("AmazonSSM."))
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let svc = self.inner.clone();
            Box::pin(async move {
                let resp = svc.call(req).await;
                Ok(resp.unwrap_or_else(|e| match e {}).map(BodyExt::boxed))
            })
        }
    }
}

#[cfg(feature = "ssm")]
pub use ssm_router::SsmServiceRouter;

// ---------------------------------------------------------------------------
// SNS
// ---------------------------------------------------------------------------

#[cfg(feature = "sns")]
mod sns_router {
    use std::{convert::Infallible, future::Future, pin::Pin};

    use http_body_util::BodyExt;
    use hyper::{body::Incoming, service::Service};
    use rustack_sns_http::{dispatch::SnsHandler, service::SnsHttpService};

    use super::{GatewayBody, ServiceRouter, extract_sigv4_service};

    /// Routes requests to the SNS service.
    ///
    /// Matches `POST /` requests with `Content-Type: application/x-www-form-urlencoded`
    /// where the `SigV4` signing service is `sns`. SNS uses the `awsQuery` protocol
    /// where the operation is determined by the `Action=` parameter in the form body.
    pub struct SnsServiceRouter<H: SnsHandler> {
        inner: SnsHttpService<H>,
    }

    impl<H: SnsHandler> SnsServiceRouter<H> {
        /// Wrap an [`SnsHttpService`] in a router.
        pub fn new(inner: SnsHttpService<H>) -> Self {
            Self { inner }
        }
    }

    impl<H: SnsHandler> ServiceRouter for SnsServiceRouter<H> {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::Sns
        }

        /// SNS matches form-urlencoded POST requests signed with `sns` `SigV4`
        /// service name. All SNS operations require `SigV4` authentication.
        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            if *req.method() != http::Method::POST {
                return false;
            }
            let is_form_encoded = req
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.contains("x-www-form-urlencoded"));
            if !is_form_encoded {
                return false;
            }
            // Check SigV4 signing service name.
            extract_sigv4_service(req.headers()).is_some_and(|svc| svc == "sns")
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let svc = self.inner.clone();
            Box::pin(async move {
                let resp = svc.call(req).await;
                Ok(resp.unwrap_or_else(|e| match e {}).map(BodyExt::boxed))
            })
        }
    }
}

#[cfg(feature = "sns")]
pub use sns_router::SnsServiceRouter;

// ---------------------------------------------------------------------------
// Lambda
// ---------------------------------------------------------------------------

#[cfg(feature = "lambda")]
mod lambda_router {
    use std::{convert::Infallible, future::Future, pin::Pin, sync::Arc};

    use http_body_util::BodyExt;
    use hyper::{body::Incoming, service::Service};
    use rustack_lambda_core::provider::RustackLambda;
    use rustack_lambda_http::{dispatch::LambdaHandler, service::LambdaHttpService};

    use super::{GatewayBody, ServiceRouter};

    /// Lambda API uses multiple date-versioned path prefixes.
    /// The SDK may use different dates than the spec documents.
    fn is_lambda_path(path: &str) -> bool {
        path.starts_with("/lambda-url/")
            || path
                .strip_prefix('/')
                .and_then(|rest| rest.split_once('/'))
                .is_some_and(|(date, resource)| {
                    date.len() == 10
                        && (resource.starts_with("functions")
                            || resource.starts_with("tags/")
                            || resource == "account-settings"
                            || resource.starts_with("layers")
                            || resource.starts_with("event-source-mappings"))
                })
    }

    /// Routes requests to the Lambda service.
    ///
    /// Matches requests whose URL path starts with a date-versioned Lambda API
    /// prefix (e.g., `/2015-03-31/functions`, `/2017-03-31/tags`).
    pub struct LambdaServiceRouter<H: LambdaHandler> {
        inner: LambdaHttpService<H>,
        provider: Arc<RustackLambda>,
    }

    impl<H: LambdaHandler> LambdaServiceRouter<H> {
        /// Wrap a [`LambdaHttpService`] and [`RustackLambda`] provider in a router.
        pub fn new(inner: LambdaHttpService<H>, provider: Arc<RustackLambda>) -> Self {
            Self { inner, provider }
        }
    }

    impl<H: LambdaHandler> ServiceRouter for LambdaServiceRouter<H> {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::Lambda
        }

        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            let path = req.uri().path();
            is_lambda_path(path)
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            if req.uri().path().starts_with("/lambda-url/") {
                let provider = Arc::clone(&self.provider);
                return Box::pin(async move {
                    Ok(crate::lambda_fn_url::handle_function_url(&provider, req).await)
                });
            }
            let svc = self.inner.clone();
            Box::pin(async move {
                let resp = svc.call(req).await;
                Ok(resp.unwrap_or_else(|e| match e {}).map(BodyExt::boxed))
            })
        }
    }
    #[cfg(test)]
    mod tests {
        use super::is_lambda_path;

        #[test]
        fn test_should_preserve_lambda_prefix_classification_without_indexing() {
            for path in [
                "/2015-03-31/functions/Fn/invocations",
                "/2017-03-31/tags/arn",
                "/2016-08-19/account-settings",
                "/2018-10-31/layers/L/versions",
                "/2015-03-31/event-source-mappings/",
                "/lambda-url/Fn/",
            ] {
                assert!(is_lambda_path(path), "{path}");
            }
            for path in [
                "",
                "/",
                "/functions",
                "/2015-03-3/functions",
                "/2015-03-311/functions",
                "/2015-03-31/tags",
                "/2015-03-31/account-settings/other",
                "/bucket/key",
            ] {
                assert!(!is_lambda_path(path), "{path}");
            }
        }
    }
}

#[cfg(feature = "lambda")]
pub use lambda_router::LambdaServiceRouter;

// ---------------------------------------------------------------------------
// EventBridge
// ---------------------------------------------------------------------------

#[cfg(feature = "events")]
mod events_router {
    use std::{convert::Infallible, future::Future, pin::Pin};

    use http_body_util::BodyExt;
    use hyper::{body::Incoming, service::Service};
    use rustack_events_http::{dispatch::EventsHandler, service::EventsHttpService};

    use super::{GatewayBody, ServiceRouter};

    /// Routes requests to the `EventBridge` service.
    ///
    /// Matches requests whose `X-Amz-Target` header starts with `AWSEvents.`.
    pub struct EventsServiceRouter<H: EventsHandler> {
        inner: EventsHttpService<H>,
    }

    impl<H: EventsHandler> EventsServiceRouter<H> {
        /// Wrap an [`EventsHttpService`] in a router.
        pub fn new(inner: EventsHttpService<H>) -> Self {
            Self { inner }
        }
    }

    impl<H: EventsHandler> ServiceRouter for EventsServiceRouter<H> {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::Events
        }

        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            req.headers()
                .get("x-amz-target")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|t| t.starts_with("AWSEvents."))
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let svc = self.inner.clone();
            Box::pin(async move {
                let resp = svc.call(req).await;
                Ok(resp.unwrap_or_else(|e| match e {}).map(BodyExt::boxed))
            })
        }
    }
}

#[cfg(feature = "events")]
pub use events_router::EventsServiceRouter;

// ---------------------------------------------------------------------------
// CloudWatch Logs
// ---------------------------------------------------------------------------

#[cfg(feature = "logs")]
mod logs_router {
    use std::{convert::Infallible, future::Future, pin::Pin};

    use http_body_util::BodyExt;
    use hyper::{body::Incoming, service::Service};
    use rustack_logs_http::{dispatch::LogsHandler, service::LogsHttpService};

    use super::{GatewayBody, ServiceRouter};

    /// Routes requests to the `CloudWatch` Logs service.
    ///
    /// Matches requests whose `X-Amz-Target` header starts with `Logs_20140328.`.
    pub struct LogsServiceRouter<H: LogsHandler> {
        inner: LogsHttpService<H>,
    }

    impl<H: LogsHandler> LogsServiceRouter<H> {
        /// Wrap a [`LogsHttpService`] in a router.
        pub fn new(inner: LogsHttpService<H>) -> Self {
            Self { inner }
        }
    }

    impl<H: LogsHandler> ServiceRouter for LogsServiceRouter<H> {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::Logs
        }

        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            req.headers()
                .get("x-amz-target")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|t| t.starts_with("Logs_20140328."))
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let svc = self.inner.clone();
            Box::pin(async move {
                let resp = svc.call(req).await;
                Ok(resp.unwrap_or_else(|e| match e {}).map(BodyExt::boxed))
            })
        }
    }
}

#[cfg(feature = "logs")]
pub use logs_router::LogsServiceRouter;

// ---------------------------------------------------------------------------
// KMS
// ---------------------------------------------------------------------------

#[cfg(feature = "kms")]
mod kms_router {
    use std::{convert::Infallible, future::Future, pin::Pin};

    use http_body_util::BodyExt;
    use hyper::{body::Incoming, service::Service};
    use rustack_kms_http::{dispatch::KmsHandler, service::KmsHttpService};

    use super::{GatewayBody, ServiceRouter};

    /// Routes requests to the KMS service.
    ///
    /// Matches requests whose `X-Amz-Target` header starts with `TrentService.`.
    pub struct KmsServiceRouter<H: KmsHandler> {
        inner: KmsHttpService<H>,
    }

    impl<H: KmsHandler> KmsServiceRouter<H> {
        /// Wrap a [`KmsHttpService`] in a router.
        pub fn new(inner: KmsHttpService<H>) -> Self {
            Self { inner }
        }
    }

    impl<H: KmsHandler> ServiceRouter for KmsServiceRouter<H> {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::Kms
        }

        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            req.headers()
                .get("x-amz-target")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|t| t.starts_with("TrentService."))
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let svc = self.inner.clone();
            Box::pin(async move {
                let resp = svc.call(req).await;
                Ok(resp.unwrap_or_else(|e| match e {}).map(BodyExt::boxed))
            })
        }
    }
}

#[cfg(feature = "kms")]
pub use kms_router::KmsServiceRouter;

// ---------------------------------------------------------------------------
// Kinesis
// ---------------------------------------------------------------------------

#[cfg(feature = "kinesis")]
mod kinesis_router {
    use std::{convert::Infallible, future::Future, pin::Pin};

    use http_body_util::BodyExt;
    use hyper::{body::Incoming, service::Service};
    use rustack_kinesis_http::{dispatch::KinesisHandler, service::KinesisHttpService};

    use super::{GatewayBody, ServiceRouter};

    /// Routes requests to the Kinesis service.
    ///
    /// Matches requests whose `X-Amz-Target` header starts with `Kinesis_20131202.`.
    pub struct KinesisServiceRouter<H: KinesisHandler> {
        inner: KinesisHttpService<H>,
    }

    impl<H: KinesisHandler> KinesisServiceRouter<H> {
        /// Wrap a [`KinesisHttpService`] in a router.
        pub fn new(inner: KinesisHttpService<H>) -> Self {
            Self { inner }
        }
    }

    impl<H: KinesisHandler> ServiceRouter for KinesisServiceRouter<H> {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::Kinesis
        }

        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            req.headers()
                .get("x-amz-target")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|t| t.starts_with("Kinesis_20131202."))
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let svc = self.inner.clone();
            Box::pin(async move {
                let resp = svc.call(req).await;
                Ok(resp.unwrap_or_else(|e| match e {}).map(BodyExt::boxed))
            })
        }
    }
}

#[cfg(feature = "kinesis")]
pub use kinesis_router::KinesisServiceRouter;

// ---------------------------------------------------------------------------
// Secrets Manager
// ---------------------------------------------------------------------------

#[cfg(feature = "secretsmanager")]
mod secretsmanager_router {
    use std::{convert::Infallible, future::Future, pin::Pin};

    use http_body_util::BodyExt;
    use hyper::{body::Incoming, service::Service};
    use rustack_secretsmanager_http::{
        dispatch::SecretsManagerHandler, service::SecretsManagerHttpService,
    };

    use super::{GatewayBody, ServiceRouter};

    /// Routes requests to the Secrets Manager service.
    ///
    /// Matches requests whose `X-Amz-Target` header starts with `secretsmanager.`.
    pub struct SecretsManagerServiceRouter<H: SecretsManagerHandler> {
        inner: SecretsManagerHttpService<H>,
    }

    impl<H: SecretsManagerHandler> SecretsManagerServiceRouter<H> {
        /// Wrap a [`SecretsManagerHttpService`] in a router.
        pub fn new(inner: SecretsManagerHttpService<H>) -> Self {
            Self { inner }
        }
    }

    impl<H: SecretsManagerHandler> ServiceRouter for SecretsManagerServiceRouter<H> {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::SecretsManager
        }

        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            req.headers()
                .get("x-amz-target")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|t| t.starts_with("secretsmanager."))
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let svc = self.inner.clone();
            Box::pin(async move {
                let resp = svc.call(req).await;
                Ok(resp.unwrap_or_else(|e| match e {}).map(BodyExt::boxed))
            })
        }
    }
}

#[cfg(feature = "secretsmanager")]
pub use secretsmanager_router::SecretsManagerServiceRouter;

// ---------------------------------------------------------------------------
// SES
// ---------------------------------------------------------------------------

#[cfg(feature = "ses")]
mod ses_router {
    use std::{convert::Infallible, future::Future, pin::Pin};

    use http_body_util::BodyExt;
    use hyper::{body::Incoming, service::Service};
    use rustack_ses_http::{dispatch::SesHandler, service::SesHttpService, v2::SesV2HttpService};

    use super::{GatewayBody, ServiceRouter, extract_sigv4_service};

    /// Routes requests to the SES service.
    ///
    /// Matches SES v1 (`awsQuery` via `SigV4` service=`email`) and SES v2
    /// (`restJson1` via `/v2/email/` path prefix). Also handles the
    /// `/_aws/ses` retrospection endpoint.
    pub struct SesServiceRouter<H: SesHandler> {
        inner_v1: SesHttpService<H>,
        inner_v2: SesV2HttpService<H>,
    }

    impl<H: SesHandler> SesServiceRouter<H> {
        /// Create a new SES service router.
        pub fn new(v1: SesHttpService<H>, v2: SesV2HttpService<H>) -> Self {
            Self {
                inner_v1: v1,
                inner_v2: v2,
            }
        }
    }

    impl<H: SesHandler> ServiceRouter for SesServiceRouter<H> {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::Ses
        }

        /// SES matches in three ways:
        /// 1. SES v2: path starts with `/v2/email/`
        /// 2. SES retrospection: path starts with `/_aws/ses`
        /// 3. SES v1: form-urlencoded POST with `SigV4` service=`email`
        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            let path = req.uri().path();

            // SES v2: path-based routing.
            if path.starts_with("/v2/email/") || path == "/v2/email" {
                return true;
            }

            // SES retrospection endpoint.
            if path == "/_aws/ses" {
                return true;
            }

            // SES v1: form-urlencoded POST with SigV4 service=email.
            if *req.method() != http::Method::POST {
                return false;
            }

            let is_form = req
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.contains("x-www-form-urlencoded"));

            if !is_form {
                return false;
            }

            // Check SigV4 Credential for service=ses (or email).
            // The AWS SDK and CLI sign SES v1 with service name "ses".
            // Some older SDKs may use "email" as the signing name.
            extract_sigv4_service(req.headers()).is_some_and(|svc| svc == "ses" || svc == "email")
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let path = req.uri().path().to_owned();

            if path.starts_with("/v2/email") || path == "/_aws/ses" {
                // Route to SES v2 / retrospection handler.
                let svc = self.inner_v2.clone();
                return Box::pin(async move {
                    let resp = svc.call(req).await;
                    Ok(resp.unwrap_or_else(|e| match e {}).map(BodyExt::boxed))
                });
            }

            // Route to SES v1 handler.
            let svc = self.inner_v1.clone();
            Box::pin(async move {
                let resp = svc.call(req).await;
                Ok(resp.unwrap_or_else(|e| match e {}).map(BodyExt::boxed))
            })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn test_should_extract_sigv4_service_ses() {
            let mut headers = http::HeaderMap::new();
            headers.insert(
                "authorization",
                http::HeaderValue::from_static(
                    "AWS4-HMAC-SHA256 Credential=test/20260319/us-east-1/ses/aws4_request, \
                     SignedHeaders=content-type;host;x-amz-date, Signature=abc123",
                ),
            );
            assert_eq!(extract_sigv4_service(&headers), Some("ses"));
        }

        #[test]
        fn test_should_extract_sigv4_service_email() {
            let mut headers = http::HeaderMap::new();
            headers.insert(
                "authorization",
                http::HeaderValue::from_static(
                    "AWS4-HMAC-SHA256 Credential=AKID/20260319/us-east-1/email/aws4_request, \
                     SignedHeaders=host, Signature=abc123",
                ),
            );
            assert_eq!(extract_sigv4_service(&headers), Some("email"));
        }

        #[test]
        fn test_should_extract_sigv4_service_sns() {
            let mut headers = http::HeaderMap::new();
            headers.insert(
                "authorization",
                http::HeaderValue::from_static(
                    "AWS4-HMAC-SHA256 Credential=AKID/20260319/us-east-1/sns/aws4_request, \
                     SignedHeaders=host, Signature=abc123",
                ),
            );
            assert_eq!(extract_sigv4_service(&headers), Some("sns"));
        }

        #[test]
        fn test_should_return_none_for_missing_auth_header() {
            let headers = http::HeaderMap::new();
            assert_eq!(extract_sigv4_service(&headers), None);
        }

        #[test]
        fn test_should_return_none_for_malformed_credential() {
            let mut headers = http::HeaderMap::new();
            headers.insert(
                "authorization",
                http::HeaderValue::from_static("AWS4-HMAC-SHA256 Credential=AKID, Signature=abc"),
            );
            assert_eq!(extract_sigv4_service(&headers), None);
        }
    }
}

#[cfg(feature = "ses")]
pub use ses_router::SesServiceRouter;

// ---------------------------------------------------------------------------
// API Gateway v2
// ---------------------------------------------------------------------------

#[cfg(feature = "apigatewayv2")]
mod apigatewayv2_router {
    use std::{convert::Infallible, future::Future, pin::Pin, sync::Arc};

    use bytes::Bytes;
    use http_body_util::BodyExt;
    use hyper::{body::Incoming, service::Service};
    use rustack_apigatewayv2_core::{
        execution::{handle_execution, parse_execution_path},
        provider::RustackApiGatewayV2,
    };
    use rustack_apigatewayv2_http::{
        dispatch::ApiGatewayV2Handler, service::ApiGatewayV2HttpService,
    };

    use super::{GatewayBody, ServiceRouter, gateway_body_from_string};

    /// Routes management API requests to the API Gateway v2 service.
    ///
    /// Matches requests whose URL path starts with `/v2/apis`, `/v2/domainnames`,
    /// `/v2/vpclinks`, or `/v2/tags`.
    pub struct ApiGatewayV2ManagementRouter<H: ApiGatewayV2Handler> {
        inner: ApiGatewayV2HttpService<H>,
    }

    impl<H: ApiGatewayV2Handler> ApiGatewayV2ManagementRouter<H> {
        /// Wrap an [`ApiGatewayV2HttpService`] in a management router.
        pub fn new(inner: ApiGatewayV2HttpService<H>) -> Self {
            Self { inner }
        }
    }

    impl<H: ApiGatewayV2Handler> ServiceRouter for ApiGatewayV2ManagementRouter<H> {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::ApiGatewayV2
        }

        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            let path = req.uri().path();
            path.starts_with("/v2/apis")
                || path.starts_with("/v2/domainnames")
                || path.starts_with("/v2/vpclinks")
                || path.starts_with("/v2/tags")
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let svc = self.inner.clone();
            Box::pin(async move {
                let resp = svc.call(req).await;
                Ok(resp.unwrap_or_else(|e| match e {}).map(BodyExt::boxed))
            })
        }
    }

    /// Routes execution requests to the API Gateway v2 execution engine.
    ///
    /// Matches requests whose URL path starts with `/_aws/execute-api/`.
    pub struct ApiGatewayV2ExecutionRouter {
        provider: Arc<RustackApiGatewayV2>,
    }

    impl ApiGatewayV2ExecutionRouter {
        /// Create a new execution router.
        pub fn new(provider: Arc<RustackApiGatewayV2>) -> Self {
            Self { provider }
        }
    }

    impl ServiceRouter for ApiGatewayV2ExecutionRouter {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::ApiGatewayV2Execution
        }

        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            req.uri().path().starts_with("/_aws/execute-api/")
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let provider = Arc::clone(&self.provider);
            Box::pin(async move {
                let method = req.method().clone();
                let path = req.uri().path().to_owned();
                let headers = req.headers().clone();

                // Strip the /_aws/execute-api prefix.
                let exec_path = path.strip_prefix("/_aws/execute-api").unwrap_or(&path);

                let target = match parse_execution_path(exec_path) {
                    Ok(t) => t,
                    Err(e) => {
                        let body = serde_json::json!({"message": e.to_string()});
                        let resp = http::Response::builder()
                            .status(http::StatusCode::BAD_REQUEST)
                            .header("content-type", "application/json")
                            .body(gateway_body_from_string(body.to_string()))
                            .unwrap_or_else(|_| {
                                http::Response::new(gateway_body_from_string(
                                    "Bad Request".to_owned(),
                                ))
                            });
                        return Ok(resp);
                    }
                };

                let raw_query = req.uri().query().map(str::to_owned);
                let exec_path_with_query = match raw_query {
                    Some(ref q) if !q.is_empty() => format!("{}?{q}", target.path),
                    _ => target.path.clone(),
                };

                // Collect request body.
                let body_bytes: Bytes = match rustack_core::http::collect_body(
                    req.into_body(),
                    rustack_core::http::BodyBudget::control(),
                )
                .await
                {
                    Ok(b) => b,
                    Err(error) => return Ok(super::body_error_response(&error)),
                };

                match handle_execution(
                    &provider,
                    &target.api_id,
                    &target.stage_name,
                    &method,
                    &exec_path_with_query,
                    &headers,
                    &body_bytes,
                )
                .await
                {
                    Ok(resp) => {
                        let (parts, body) = resp.into_parts();
                        Ok(http::Response::from_parts(
                            parts,
                            super::gateway_body_from_bytes(body),
                        ))
                    }
                    Err(e) => {
                        let status = match &e {
                            rustack_apigatewayv2_core::error::ApiGatewayV2ServiceError::NotFound(_) => {
                                http::StatusCode::NOT_FOUND
                            }
                            rustack_apigatewayv2_core::error::ApiGatewayV2ServiceError::BadRequest(_) => {
                                http::StatusCode::BAD_REQUEST
                            }
                            rustack_apigatewayv2_core::error::ApiGatewayV2ServiceError::IntegrationError(_) => {
                                http::StatusCode::BAD_GATEWAY
                            }
                            _ => http::StatusCode::INTERNAL_SERVER_ERROR,
                        };
                        let body = serde_json::json!({"message": e.to_string()});
                        let resp = http::Response::builder()
                            .status(status)
                            .header("content-type", "application/json")
                            .body(gateway_body_from_string(body.to_string()))
                            .unwrap_or_else(|_| {
                                http::Response::new(gateway_body_from_string(
                                    "Internal error".to_owned(),
                                ))
                            });
                        Ok(resp)
                    }
                }
            })
        }
    }
}

#[cfg(feature = "apigatewayv2")]
pub use apigatewayv2_router::{ApiGatewayV2ExecutionRouter, ApiGatewayV2ManagementRouter};

// ---------------------------------------------------------------------------
// CloudWatch Metrics
// ---------------------------------------------------------------------------

#[cfg(feature = "cloudwatch")]
mod cloudwatch_router {
    use std::{convert::Infallible, future::Future, pin::Pin};

    use http_body_util::BodyExt;
    use hyper::{body::Incoming, service::Service};
    use rustack_cloudwatch_http::{dispatch::CloudWatchHandler, service::CloudWatchHttpService};

    use super::{GatewayBody, ServiceRouter, extract_sigv4_service};

    /// Routes requests to the `CloudWatch` Metrics service.
    ///
    /// Matches awsQuery requests (`POST /` with form-urlencoded body signed
    /// with `monitoring` `SigV4` service) and rpcv2Cbor requests (POST to
    /// `/service/GraniteServiceVersion20100801/operation/{Op}`).
    pub struct CloudWatchServiceRouter<H: CloudWatchHandler> {
        inner: CloudWatchHttpService<H>,
    }

    impl<H: CloudWatchHandler> CloudWatchServiceRouter<H> {
        /// Wrap a [`CloudWatchHttpService`] in a router.
        pub fn new(inner: CloudWatchHttpService<H>) -> Self {
            Self { inner }
        }
    }

    impl<H: CloudWatchHandler> ServiceRouter for CloudWatchServiceRouter<H> {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::CloudWatch
        }

        /// `CloudWatch` Metrics matches in three ways:
        /// 1. awsQuery: form-urlencoded POST signed with `monitoring` `SigV4` service.
        /// 2. rpcv2Cbor path: POST to `/service/GraniteServiceVersion20100801/...`.
        /// 3. rpcv2Cbor header: POST with `smithy-protocol: rpc-v2-cbor` signed with `monitoring`
        ///    `SigV4` service (AWS SDK v1.108+).
        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            if *req.method() != http::Method::POST {
                return false;
            }

            // rpcv2Cbor path-based routing.
            if req
                .uri()
                .path()
                .starts_with("/service/GraniteServiceVersion20100801/")
            {
                return true;
            }

            let headers = req.headers();

            // awsJson_1.0: X-Amz-Target starts with GraniteServiceVersion20100801.
            if headers
                .get("x-amz-target")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|t| t.starts_with("GraniteServiceVersion20100801."))
            {
                return true;
            }

            // rpcv2Cbor header-based routing.
            let is_rpcv2_cbor = headers
                .get("smithy-protocol")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v == "rpc-v2-cbor");
            if is_rpcv2_cbor {
                return extract_sigv4_service(headers).is_some_and(|svc| svc == "monitoring");
            }

            // awsQuery form-urlencoded routing.
            let is_form_encoded = headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.contains("x-www-form-urlencoded"));
            if !is_form_encoded {
                return false;
            }
            // Check SigV4 signing service name.
            extract_sigv4_service(headers).is_some_and(|svc| svc == "monitoring")
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let svc = self.inner.clone();
            Box::pin(async move {
                let resp = svc.call(req).await;
                Ok(resp.unwrap_or_else(|e| match e {}).map(BodyExt::boxed))
            })
        }
    }
}

#[cfg(feature = "cloudwatch")]
pub use cloudwatch_router::CloudWatchServiceRouter;

// ---------------------------------------------------------------------------
// IAM
// ---------------------------------------------------------------------------

#[cfg(feature = "iam")]
mod iam_router {
    use std::{convert::Infallible, future::Future, pin::Pin};

    use http_body_util::BodyExt;
    use hyper::{body::Incoming, service::Service};
    use rustack_iam_http::{dispatch::IamHandler, service::IamHttpService};

    use super::{GatewayBody, ServiceRouter, extract_sigv4_service};

    /// Routes requests to the IAM service.
    ///
    /// Matches `POST /` requests with `Content-Type: application/x-www-form-urlencoded`
    /// where the `SigV4` signing service is `iam`.
    pub struct IamServiceRouter<H: IamHandler> {
        inner: IamHttpService<H>,
    }

    impl<H: IamHandler> IamServiceRouter<H> {
        /// Wrap an [`IamHttpService`] in a router.
        pub fn new(inner: IamHttpService<H>) -> Self {
            Self { inner }
        }
    }

    impl<H: IamHandler> ServiceRouter for IamServiceRouter<H> {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::Iam
        }

        /// IAM matches form-urlencoded POST requests signed
        /// with the `iam` `SigV4` service name.
        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            if *req.method() != http::Method::POST {
                return false;
            }
            let is_form_encoded = req
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.contains("x-www-form-urlencoded"));
            if !is_form_encoded {
                return false;
            }
            // Check SigV4 signing service name.
            extract_sigv4_service(req.headers()).is_some_and(|svc| svc == "iam")
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let svc = self.inner.clone();
            Box::pin(async move {
                let resp = svc.call(req).await;
                Ok(resp.unwrap_or_else(|e| match e {}).map(BodyExt::boxed))
            })
        }
    }
}

#[cfg(feature = "iam")]
pub use iam_router::IamServiceRouter;

// ---------------------------------------------------------------------------
// STS
// ---------------------------------------------------------------------------

#[cfg(feature = "sts")]
mod sts_router {
    use std::{convert::Infallible, future::Future, pin::Pin};

    use http_body_util::BodyExt;
    use hyper::{body::Incoming, service::Service};
    use rustack_sts_http::{dispatch::StsHandler, service::StsHttpService};

    use super::{GatewayBody, ServiceRouter, extract_sigv4_service};

    /// Routes requests to the STS service.
    ///
    /// Matches `POST /` requests with `Content-Type: application/x-www-form-urlencoded`
    /// where the `SigV4` signing service is `sts`.
    pub struct StsServiceRouter<H: StsHandler> {
        inner: StsHttpService<H>,
    }

    impl<H: StsHandler> StsServiceRouter<H> {
        /// Wrap an [`StsHttpService`] in a router.
        pub fn new(inner: StsHttpService<H>) -> Self {
            Self { inner }
        }
    }

    impl<H: StsHandler> ServiceRouter for StsServiceRouter<H> {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::Sts
        }

        /// STS matches form-urlencoded POST requests signed with `sts` `SigV4`
        /// service name, or unsigned form-urlencoded requests (for federation
        /// operations like `AssumeRoleWithWebIdentity` and `AssumeRoleWithSAML`
        /// which do not require `SigV4` signing).
        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            if *req.method() != http::Method::POST {
                return false;
            }
            let is_form_encoded = req
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.contains("x-www-form-urlencoded"));
            if !is_form_encoded {
                return false;
            }
            // If SigV4 Authorization is present, check service=sts.
            // If no Authorization header, accept the request (unsigned
            // federation operations like AssumeRoleWithWebIdentity/SAML).
            match extract_sigv4_service(req.headers()) {
                Some(svc) => svc == "sts",
                None => {
                    // No SigV4: accept if no Authorization header at all
                    // (unsigned STS federation operations).
                    !req.headers().contains_key("authorization")
                }
            }
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let svc = self.inner.clone();
            Box::pin(async move {
                let resp = svc.call(req).await;
                Ok(resp.unwrap_or_else(|e| match e {}).map(BodyExt::boxed))
            })
        }
    }
}

#[cfg(feature = "sts")]
pub use sts_router::StsServiceRouter;

// ---------------------------------------------------------------------------
// CloudFront management
// ---------------------------------------------------------------------------

#[cfg(feature = "cloudfront")]
mod cloudfront_router {
    use std::{convert::Infallible, future::Future, pin::Pin};

    use http_body_util::BodyExt;
    use hyper::{body::Incoming, service::Service};
    use rustack_cloudfront_http::{dispatch::CloudFrontHandler, service::CloudFrontHttpService};

    use super::{GatewayBody, ServiceRouter, extract_sigv4_service};

    /// Routes requests to the `CloudFront` management service.
    ///
    /// Matches `/2020-05-31/` path prefix OR `SigV4` signing service `cloudfront`.
    pub struct CloudFrontServiceRouter<H: CloudFrontHandler> {
        inner: CloudFrontHttpService<H>,
    }

    impl<H: CloudFrontHandler> CloudFrontServiceRouter<H> {
        /// Wrap service.
        pub fn new(inner: CloudFrontHttpService<H>) -> Self {
            Self { inner }
        }
    }

    impl<H: CloudFrontHandler> ServiceRouter for CloudFrontServiceRouter<H> {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::CloudFront
        }

        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            if req.uri().path().starts_with("/2020-05-31/") {
                return true;
            }
            extract_sigv4_service(req.headers()).is_some_and(|s| s == "cloudfront")
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let svc = self.inner.clone();
            Box::pin(async move {
                let resp = svc.call(req).await;
                Ok(resp
                    .unwrap_or_else(|e| match e {})
                    .map(|b| b.map_err(std::io::Error::other).boxed()))
            })
        }
    }
}

#[cfg(feature = "cloudfront")]
pub use cloudfront_router::CloudFrontServiceRouter;

// ---------------------------------------------------------------------------
// CloudFront data plane
// ---------------------------------------------------------------------------

#[cfg(feature = "cloudfront-dataplane")]
mod cloudfront_dataplane_router {
    use std::{convert::Infallible, future::Future, pin::Pin};

    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::body::Incoming;
    use rustack_cloudfront_dataplane::DataPlane;

    use super::{GatewayBody, ServiceRouter};

    /// Routes requests to the `CloudFront` pass-through data plane.
    pub struct CloudFrontDataPlaneRouter {
        plane: DataPlane,
    }

    impl CloudFrontDataPlaneRouter {
        /// Wrap a `DataPlane`.
        pub fn new(plane: DataPlane) -> Self {
            Self { plane }
        }
    }

    impl ServiceRouter for CloudFrontDataPlaneRouter {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::CloudFrontDataPlane
        }

        fn matches(&self, req: &http::Request<Incoming>) -> bool {
            if req.uri().path().starts_with("/_aws/cloudfront/") {
                return true;
            }
            if let Some(host) = req
                .headers()
                .get(http::header::HOST)
                .and_then(|v| v.to_str().ok())
            {
                return self.plane.matches_host(host);
            }
            false
        }

        fn call(
            &self,
            req: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let plane = self.plane.clone();
            Box::pin(async move {
                let (parts, incoming) = req.into_parts();
                let body_bytes: Bytes = match rustack_core::http::collect_body(
                    incoming,
                    rustack_core::http::BodyBudget::control(),
                )
                .await
                {
                    Ok(body) => body,
                    Err(error) => return Ok(super::body_error_response(&error)),
                };
                let resp = plane
                    .handle_request(
                        parts.method.clone(),
                        parts.uri.clone(),
                        parts.headers.clone(),
                        body_bytes,
                    )
                    .await;
                let (rparts, rbody) = resp.into_parts();
                let body: GatewayBody = Full::new(rbody)
                    .map_err(|never: Infallible| match never {})
                    .boxed();
                Ok(http::Response::from_parts(rparts, body))
            })
        }
    }
}

#[cfg(feature = "cloudfront-dataplane")]
pub use cloudfront_dataplane_router::CloudFrontDataPlaneRouter;

#[cfg(feature = "stepfunctions")]
mod stepfunctions_router {
    use std::{convert::Infallible, future::Future, pin::Pin};

    use http_body_util::BodyExt;
    use hyper::body::Incoming;
    use rustack_stepfunctions_http::{StepFunctionsHttpService, claims_request};

    use super::{GatewayBody, ServiceRouter};

    /// Claims the exact target family, including unsupported operations.
    pub struct StepFunctionsServiceRouter {
        inner: StepFunctionsHttpService,
    }
    impl StepFunctionsServiceRouter {
        pub fn new(inner: StepFunctionsHttpService) -> Self {
            Self { inner }
        }
    }
    impl ServiceRouter for StepFunctionsServiceRouter {
        fn service_id(&self) -> rustack_core::ServiceId {
            rustack_core::ServiceId::StepFunctions
        }
        fn matches(&self, request: &http::Request<Incoming>) -> bool {
            claims_request(request.headers())
        }
        fn owns_request_deadline(&self) -> bool {
            true
        }
        fn call(
            &self,
            request: http::Request<Incoming>,
        ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>>
        {
            let service = self.inner.clone();
            Box::pin(async move {
                Ok(service
                    .handle(request)
                    .await
                    .map(|body| body.map_err(|never: Infallible| match never {}).boxed()))
            })
        }
    }
}
#[cfg(feature = "stepfunctions")]
pub use stepfunctions_router::StepFunctionsServiceRouter;

#[cfg(all(
    test,
    any(
        feature = "sns",
        feature = "ses",
        feature = "cloudwatch",
        feature = "iam",
        feature = "sts",
        feature = "cloudfront"
    )
))]
mod routing_boundary_tests {
    use http::{HeaderMap, HeaderValue};

    use super::extract_sigv4_service;

    #[test]
    fn test_should_classify_credential_service_without_slicing_or_allocating() {
        for (header, expected) in [
            (
                "AWS4-HMAC-SHA256 Credential=key/date/region/ses/aws4_request, SignedHeaders=host",
                Some("ses"),
            ),
            (
                "Credential=key/date/region/states/aws4_request",
                Some("states"),
            ),
            ("Credential=key/date/region/sts", Some("sts")),
            ("Credential=key/date/region", None),
            (
                "Credential=, Credential=key/date/region/iam/aws4_request",
                None,
            ),
            ("Credential", None),
            ("", None),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("authorization", HeaderValue::from_static(header));
            assert_eq!(extract_sigv4_service(&headers), expected);
        }
        assert_eq!(extract_sigv4_service(&HeaderMap::new()), None);
    }
}
