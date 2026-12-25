//! Application-owned S3 Event Notification bridge delivering `NotificationConfiguration`
//! events to SQS, SNS, EventBridge, and Lambda without introducing core-to-core dependencies.

use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use rustack_core::faults::{FaultAction, FaultContext, FaultRegistry};
use rustack_s3_core::notification::{S3EventSink, S3NotificationEvent, S3NotificationTarget};
use tokio::runtime::Handle;
use tracing::warn;

/// Production S3 event sink dispatching bucket notifications asynchronously onto the Tokio runtime.
#[derive(Debug, Default)]
pub struct LocalS3EventSink {
    #[cfg(feature = "sqs")]
    pub sqs: Option<Arc<rustack_sqs_core::provider::RustackSqs>>,
    #[cfg(feature = "sns")]
    pub sns: Option<Arc<rustack_sns_core::provider::RustackSns>>,
    #[cfg(feature = "events")]
    pub events: Option<Arc<rustack_events_core::provider::RustackEvents>>,
    #[cfg(feature = "lambda")]
    pub lambda: OnceLock<Arc<rustack_lambda_core::provider::RustackLambda>>,
    pub faults: Option<Arc<FaultRegistry>>,
}

impl S3EventSink for LocalS3EventSink {
    #[allow(clippy::too_many_lines)]
    fn emit(&self, target: S3NotificationTarget, event: S3NotificationEvent) {
        let Ok(handle) = Handle::try_current() else {
            return;
        };
        let payload_json = event.to_s3_event_json();
        let faults = self.faults.clone();

        match target {
            S3NotificationTarget::Queue(queue_arn) => {
                #[cfg(feature = "sqs")]
                if let Some(sqs) = self.sqs.as_ref().map(Arc::clone) {
                    handle.spawn(async move {
                        let Ok(queue_url) = sqs.queue_url_for_arn(&queue_arn) else {
                            warn!(%queue_arn, "S3 notification target SQS queue not found");
                            return;
                        };
                        let copies = faults
                            .as_ref()
                            .filter(|f| f.has_active_rules())
                            .and_then(|f| {
                                f.evaluate_gateway(&FaultContext {
                                    service: "sqs",
                                    operation: Some("DeliverMessage"),
                                    resource: Some(&queue_arn),
                                    key: None,
                                    region: None,
                                    az: None,
                                })
                            })
                            .map_or(1u8, |act| match act {
                                FaultAction::SqsDuplicate { copies } => copies.clamp(2, 10),
                                _ => 1,
                            });
                        for _ in 0..copies {
                            if let Err(err) = sqs
                                .send_message(rustack_sqs_model::input::SendMessageInput {
                                    queue_url: queue_url.clone(),
                                    message_body: payload_json.clone(),
                                    ..Default::default()
                                })
                                .await
                            {
                                warn!(%queue_arn, error = %err, "S3 → SQS notification delivery failed");
                            }
                        }
                    });
                }
                #[cfg(not(feature = "sqs"))]
                let _ = (queue_arn, payload_json, faults);
            }
            S3NotificationTarget::Topic(topic_arn) => {
                #[cfg(feature = "sns")]
                if let Some(sns) = self.sns.as_ref().map(Arc::clone) {
                    handle.spawn(async move {
                        let input = rustack_sns_model::input::PublishInput {
                            topic_arn: Some(topic_arn.clone()),
                            message: payload_json,
                            subject: Some("Amazon S3 Notification".to_owned()),
                            ..Default::default()
                        };
                        if let Err(err) = sns.publish(input).await {
                            warn!(%topic_arn, error = %err, "S3 → SNS notification delivery failed");
                        }
                    });
                }
                #[cfg(not(feature = "sns"))]
                let _ = (topic_arn, payload_json);
            }
            S3NotificationTarget::Lambda(function_arn) => {
                #[cfg(feature = "lambda")]
                if let Some(lambda) = self.lambda.get().map(Arc::clone) {
                    handle.spawn(async move {
                        if let Some(ref f) = faults
                            && f.has_active_rules()
                        {
                            match f.evaluate_gateway(&FaultContext {
                                service: "lambda",
                                operation: Some("Invoke"),
                                resource: Some(&function_arn),
                                key: None,
                                region: None,
                                az: None,
                            }) {
                                Some(FaultAction::LambdaColdStart { delay_ms }) => {
                                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                                }
                                Some(FaultAction::LambdaThrottle429) => {
                                    warn!(%function_arn, "S3 → Lambda invocation throttled by LambdaThrottle429 fault");
                                    return;
                                }
                                _ => {}
                            }
                        }
                        if let Err(err) = lambda
                            .invoke(
                                &function_arn,
                                None,
                                payload_json.as_bytes(),
                                rustack_lambda_core::provider::InvokeKind::Event,
                            )
                            .await
                        {
                            warn!(%function_arn, error = %err, "S3 → Lambda notification delivery failed");
                        }
                    });
                }
                #[cfg(not(feature = "lambda"))]
                let _ = (function_arn, payload_json);
            }
            S3NotificationTarget::EventBridge =>
            {
                #[cfg(feature = "events")]
                if let Some(events) = self.events.as_ref() {
                    let dropped = faults
                        .as_ref()
                        .filter(|f| f.has_active_rules())
                        .and_then(|f| {
                            f.evaluate_gateway(&FaultContext {
                                service: "events",
                                operation: Some("DeliverEvent"),
                                resource: Some(&event.bucket),
                                key: Some(&event.key),
                                region: None,
                                az: None,
                            })
                        })
                        .is_some_and(|act| matches!(act, FaultAction::EventBridgeDrop));
                    if dropped {
                        warn!(bucket = %event.bucket, key = %event.key, "S3 → EventBridge event dropped by EventBridgeDrop fault");
                    } else {
                        emit_to_eventbridge(events, &event);
                    }
                }
            }
        }
    }
}

#[cfg(feature = "events")]
fn emit_to_eventbridge(
    events: &rustack_events_core::provider::RustackEvents,
    event: &S3NotificationEvent,
) {
    let detail_type = if event.event_name.starts_with("s3:ObjectCreated") {
        "Object Created"
    } else {
        "Object Deleted"
    };
    let detail = serde_json::json!({
        "version": "0",
        "bucket": { "name": event.bucket },
        "object": {
            "key": event.key,
            "size": event.size,
            "etag": event.etag.as_deref().unwrap_or("").trim_matches('"'),
        },
        "reason": event.event_name,
    })
    .to_string();
    let entry = rustack_events_model::input::PutEventsRequestEntry {
        source: Some("aws.s3".to_owned()),
        detail_type: Some(detail_type.to_owned()),
        detail: Some(detail),
        resources: vec![format!("arn:aws:s3:::{}", event.bucket)],
        ..Default::default()
    };
    let input = rustack_events_model::input::PutEventsInput {
        entries: vec![entry],
        endpoint_id: None,
    };
    if let Err(err) = events.handle_put_events(&input) {
        warn!(error = %err, "S3 → EventBridge notification delivery failed");
    }
}

#[cfg(all(test, feature = "sqs"))]
mod tests {
    use rustack_s3_core::{RustackS3, S3Config};
    use rustack_s3_model::{
        input::{CreateBucketInput, PutBucketNotificationConfigurationInput, PutObjectInput},
        request::StreamingBlob,
        types::{Event, NotificationConfiguration, QueueConfiguration},
    };
    use rustack_sqs_core::{config::SqsConfig, provider::RustackSqs};
    use rustack_sqs_model::input::{CreateQueueInput, ReceiveMessageInput};

    use super::*;

    #[tokio::test]
    async fn test_should_deliver_s3_put_object_notification_to_sqs_queue() {
        let sqs = Arc::new(RustackSqs::new(SqsConfig::default()));
        let queue_url = sqs
            .create_queue(CreateQueueInput {
                queue_name: "s3-events".to_owned(),
                ..Default::default()
            })
            .await
            .unwrap()
            .queue_url
            .unwrap();

        let mut s3 = RustackS3::new(S3Config::default());
        s3.set_event_sink(Arc::new(LocalS3EventSink {
            sqs: Some(Arc::clone(&sqs)),
            ..LocalS3EventSink::default()
        }));

        s3.handle_create_bucket(CreateBucketInput {
            bucket: "notify-bucket".to_owned(),
            ..Default::default()
        })
        .await
        .unwrap();

        s3.handle_put_bucket_notification_configuration(PutBucketNotificationConfigurationInput {
            bucket: "notify-bucket".to_owned(),
            notification_configuration: NotificationConfiguration {
                queue_configurations: vec![QueueConfiguration {
                    events: vec![Event::S3ObjectCreated],
                    filter: None,
                    id: Some("q-rule".to_owned()),
                    queue_arn: "arn:aws:sqs:us-east-1:000000000000:s3-events".to_owned(),
                }],
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();

        s3.handle_put_object(PutObjectInput {
            bucket: "notify-bucket".to_owned(),
            key: "incoming/file.json".to_owned(),
            body: Some(StreamingBlob::new(bytes::Bytes::from_static(
                b"{\"ok\":true}",
            ))),
            ..Default::default()
        })
        .await
        .unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let received = sqs
            .receive_message(ReceiveMessageInput {
                queue_url,
                max_number_of_messages: Some(10),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(received.messages.len(), 1);
        let body = received.messages[0].body.as_deref().unwrap_or("");
        assert!(body.contains("incoming/file.json"));
        assert!(body.contains("ObjectCreated:Put"));
        sqs.shutdown_all().await;
    }
}
