//! Application-owned SNS → SQS / Lambda / HTTP webhook bridge; no core-to-core dependency.
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use bytes::Bytes;
use http::Request;
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use rustack_sns_core::publisher::{DeliveryError, SqsPublisher};
use rustack_sqs_core::provider::RustackSqs;
use rustack_sqs_model::input::SendMessageInput;
use tokio::net::TcpStream;

/// Production publisher delivering SNS messages to SQS, Lambda, and HTTP webhooks.
#[derive(Debug)]
pub struct RustackSqsPublisher {
    sqs: Arc<RustackSqs>,
    #[cfg(feature = "lambda")]
    lambda: OnceLock<Arc<rustack_lambda_core::provider::RustackLambda>>,
}
impl RustackSqsPublisher {
    /// Connect to an enabled SQS provider.
    pub fn new(sqs: Arc<RustackSqs>) -> Self {
        Self {
            sqs,
            #[cfg(feature = "lambda")]
            lambda: OnceLock::new(),
        }
    }

    /// Attach a Lambda provider after construction to enable `SNS → Lambda` fan-out.
    #[cfg(feature = "lambda")]
    pub fn attach_lambda(&self, lambda: Arc<rustack_lambda_core::provider::RustackLambda>) {
        let _ = self.lambda.set(lambda);
    }
}
#[async_trait]
impl SqsPublisher for RustackSqsPublisher {
    fn validate(&self, arn: &str) -> Result<(), DeliveryError> {
        self.sqs
            .queue_url_for_arn(arn)
            .map(|_| ())
            .map_err(|error| DeliveryError::Unsupported(error.to_string()))
    }
    async fn send_message(
        &self,
        queue_arn: &str,
        body: &str,
        group: Option<&str>,
        dedup: Option<&str>,
    ) -> Result<(), DeliveryError> {
        self.validate(queue_arn)?;
        let queue_url = self
            .sqs
            .queue_url_for_arn(queue_arn)
            .map_err(|error| DeliveryError::Unsupported(error.to_string()))?;
        self.sqs
            .send_message(SendMessageInput {
                queue_url,
                message_body: body.to_owned(),
                message_group_id: group.map(str::to_owned),
                message_deduplication_id: dedup.map(str::to_owned),
                ..Default::default()
            })
            .await
            .map_err(|error| DeliveryError::SqsDeliveryFailed {
                queue_arn: queue_arn.to_owned(),
                reason: error.to_string(),
            })?;
        Ok(())
    }

    fn validate_lambda(&self, function_arn: &str) -> Result<(), DeliveryError> {
        if !function_arn.starts_with("arn:") || !function_arn.contains(":lambda:") {
            return Err(DeliveryError::Unsupported(format!(
                "Invalid Lambda function ARN: {function_arn}"
            )));
        }
        #[cfg(feature = "lambda")]
        if self.lambda.get().is_some() {
            return Ok(());
        }
        Err(DeliveryError::Unavailable(
            "Lambda service is not enabled for SNS target".into(),
        ))
    }

    async fn invoke_lambda(
        &self,
        function_arn: &str,
        event_json: &str,
    ) -> Result<(), DeliveryError> {
        #[cfg(feature = "lambda")]
        if let Some(lambda) = self.lambda.get() {
            lambda
                .invoke(
                    function_arn,
                    None,
                    event_json.as_bytes(),
                    rustack_lambda_core::provider::InvokeKind::Event,
                )
                .await
                .map_err(|error| DeliveryError::SqsDeliveryFailed {
                    queue_arn: function_arn.to_owned(),
                    reason: error.to_string(),
                })?;
            return Ok(());
        }
        Err(DeliveryError::Unavailable(
            "Lambda service is not enabled for SNS target".into(),
        ))
    }

    fn auto_confirm_http(&self) -> bool {
        true
    }

    async fn post_http(
        &self,
        url: &str,
        body: &str,
        message_id: &str,
        topic_arn: &str,
        subscription_arn: &str,
    ) -> Result<(), DeliveryError> {
        let uri: http::Uri = url.parse().map_err(|error| {
            DeliveryError::Unsupported(format!("Invalid HTTP webhook URL {url}: {error}"))
        })?;
        if uri.scheme_str() != Some("http") {
            return Err(DeliveryError::Unsupported(format!(
                "Only plaintext http:// local webhooks are supported directly, got: {url}"
            )));
        }
        let host = uri.host().ok_or_else(|| {
            DeliveryError::Unsupported(format!("Webhook URL missing host: {url}"))
        })?;
        let port = uri.port_u16().unwrap_or(80);
        let path_and_query = uri.path_and_query().map_or("/", |pq| pq.as_str());
        let stream = TcpStream::connect((host, port)).await.map_err(|error| {
            DeliveryError::SqsDeliveryFailed {
                queue_arn: url.to_owned(),
                reason: format!("connect failed: {error}"),
            }
        })?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|error| DeliveryError::SqsDeliveryFailed {
                queue_arn: url.to_owned(),
                reason: format!("http handshake failed: {error}"),
            })?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let host_header = if port == 80 {
            host.to_owned()
        } else {
            format!("{host}:{port}")
        };
        let req = Request::builder()
            .method("POST")
            .uri(path_and_query)
            .header("host", host_header)
            .header("content-type", "text/plain; charset=UTF-8")
            .header("x-amz-sns-message-type", "Notification")
            .header("x-amz-sns-message-id", message_id)
            .header("x-amz-sns-topic-arn", topic_arn)
            .header("x-amz-sns-subscription-arn", subscription_arn)
            .body(Full::new(Bytes::copy_from_slice(body.as_bytes())))
            .map_err(|error| DeliveryError::SqsDeliveryFailed {
                queue_arn: url.to_owned(),
                reason: format!("build request failed: {error}"),
            })?;
        let resp =
            sender
                .send_request(req)
                .await
                .map_err(|error| DeliveryError::SqsDeliveryFailed {
                    queue_arn: url.to_owned(),
                    reason: format!("http send failed: {error}"),
                })?;
        let status = resp.status();
        let _ = resp.into_body().collect().await;
        if !status.is_success() {
            return Err(DeliveryError::SqsDeliveryFailed {
                queue_arn: url.to_owned(),
                reason: format!("webhook returned HTTP {}", status.as_u16()),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rustack_sns_core::{config::SnsConfig, provider::RustackSns};
    use rustack_sqs_core::config::SqsConfig;
    use rustack_sqs_model::input::{CreateQueueInput, ReceiveMessageInput};

    use super::*;

    #[tokio::test]
    async fn test_should_deliver_sns_fifo_to_real_queue_with_identity() {
        let sqs = Arc::new(RustackSqs::new(SqsConfig::default()));
        let queue = sqs
            .create_queue(
                serde_json::from_value::<CreateQueueInput>(serde_json::json!({
                    "QueueName":"sns.fifo","Attributes":{"FifoQueue":"true"}
                }))
                .unwrap(),
            )
            .await
            .unwrap()
            .queue_url
            .unwrap();
        let sns = RustackSns::new(
            SnsConfig::default(),
            Arc::new(RustackSqsPublisher::new(sqs.clone())),
        );
        let topic = sns
            .create_topic(
                serde_json::from_value(
                    serde_json::json!({"Name":"topic.fifo","Attributes":{"FifoTopic":"true"}}),
                )
                .unwrap(),
            )
            .unwrap()
            .topic_arn;
        sns.subscribe(serde_json::from_value(serde_json::json!({"TopicArn":topic,"Protocol":"sqs","Endpoint":"arn:aws:sqs:us-east-1:000000000000:sns.fifo"})).unwrap()).unwrap();
        sns.publish(serde_json::from_value(serde_json::json!({"TopicArn":topic,"Message":"payload","MessageGroupId":"g","MessageDeduplicationId":"d"})).unwrap()).await.unwrap();
        sns.quiesce().await;
        let messages = sqs
            .receive_message(ReceiveMessageInput {
                queue_url: queue,
                message_system_attribute_names: vec!["All".into()],
                ..Default::default()
            })
            .await
            .unwrap()
            .messages;
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0]
                .attributes
                .get("MessageGroupId")
                .map(String::as_str),
            Some("g")
        );
        assert_eq!(
            messages[0]
                .attributes
                .get("MessageDeduplicationId")
                .map(String::as_str),
            Some("d")
        );
        assert_eq!(sns.delivery_stats().delivered, 1);
        sqs.shutdown_all().await;
    }

    #[tokio::test]
    async fn test_should_deliver_sns_http_webhook_with_filter_policy_and_raw_mode() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let received = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let received_srv = Arc::clone(&received);
        let server = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                received_srv
                    .lock()
                    .await
                    .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            }
        });

        let sqs = Arc::new(RustackSqs::new(SqsConfig::default()));
        let sns = RustackSns::new(
            SnsConfig::default(),
            Arc::new(RustackSqsPublisher::new(sqs.clone())),
        );
        let topic = sns
            .create_topic(serde_json::from_value(serde_json::json!({"Name":"hook-topic"})).unwrap())
            .unwrap()
            .topic_arn;
        let url = format!("http://{addr}/notify");
        sns.subscribe(
            serde_json::from_value(serde_json::json!({
                "TopicArn": topic,
                "Protocol": "http",
                "Endpoint": url,
                "Attributes": {
                    "FilterPolicy": "{\"event\":[\"paid\"]}"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        // Filtered-out message should not be delivered.
        sns.publish(
            serde_json::from_value(serde_json::json!({
                "TopicArn": topic,
                "Message": "ignored",
                "MessageAttributes": {"event": {"DataType": "String", "StringValue": "cancelled"}}
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        // Matching message should hit the webhook with full SNS JSON envelope.
        sns.publish(
            serde_json::from_value(serde_json::json!({
                "TopicArn": topic,
                "Message": "order-paid-42",
                "MessageAttributes": {"event": {"DataType": "String", "StringValue": "paid"}}
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        sns.quiesce().await;
        let _ = server.await;
        let reqs = received.lock().await;
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].contains("x-amz-sns-message-type: Notification"));
        assert!(reqs[0].contains("order-paid-42"));
        assert_eq!(sns.delivery_stats().delivered, 1);
        sqs.shutdown_all().await;
    }
}
