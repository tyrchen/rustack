//! Application-owned `EventBridge` → SQS delivery bridge.
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use async_trait::async_trait;
use rustack_core::faults::{FaultAction, FaultContext, FaultRegistry};
use rustack_events_core::delivery::{DeliveryError, Target, TargetDelivery};
use rustack_sqs_core::provider::RustackSqs;
use rustack_sqs_model::input::SendMessageInput;

/// Actual in-process EventBridge target delivery (SQS and Lambda).
#[derive(Debug)]
pub struct LocalTargetDelivery {
    sqs: Arc<RustackSqs>,
    #[cfg(feature = "lambda")]
    lambda: OnceLock<Arc<rustack_lambda_core::provider::RustackLambda>>,
    faults: Option<Arc<FaultRegistry>>,
}
impl LocalTargetDelivery {
    /// Connect the bridge to an enabled SQS provider.
    pub fn new(sqs: Arc<RustackSqs>) -> Self {
        Self {
            sqs,
            #[cfg(feature = "lambda")]
            lambda: OnceLock::new(),
            faults: None,
        }
    }

    /// Attach a chaos fault registry for async delivery chaos (`EventBridgeDrop`,
    /// `SqsDuplicate`, `LambdaColdStart`, `LambdaThrottle429`).
    pub fn with_faults(mut self, faults: Arc<FaultRegistry>) -> Self {
        self.faults = Some(faults);
        self
    }

    /// Attach a Lambda provider after construction to enable `EventBridge → Lambda` delivery.
    #[cfg(feature = "lambda")]
    pub fn attach_lambda(&self, lambda: Arc<rustack_lambda_core::provider::RustackLambda>) {
        let _ = self.lambda.set(lambda);
    }

    fn arn_to_queue_url(&self, arn: &str) -> Result<String, DeliveryError> {
        self.sqs
            .queue_url_for_arn(arn)
            .map_err(|error| DeliveryError::InvalidArn(error.to_string()))
    }
}
#[async_trait]
impl TargetDelivery for LocalTargetDelivery {
    fn validate(&self, target: &Target) -> Result<(), DeliveryError> {
        if let ["arn", _, service, ..] = target.arn.split(':').collect::<Vec<_>>().as_slice() {
            if *service == "lambda" {
                #[cfg(feature = "lambda")]
                if self.lambda.get().is_some() {
                    return Ok(());
                }
                return Err(DeliveryError::Unsupported(
                    "Lambda service is not enabled for EventBridge target".into(),
                ));
            }
            if *service != "sqs" {
                return Err(DeliveryError::Unsupported(
                    "Only SQS and Lambda targets are executable".into(),
                ));
            }
        }
        self.arn_to_queue_url(&target.arn)?;
        let fifo = std::path::Path::new(&target.arn)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("fifo"));
        if fifo && target.sqs_parameters.is_none() {
            return Err(DeliveryError::Unsupported(
                "FIFO target requires SqsParameters.MessageGroupId".into(),
            ));
        }
        if !fifo && target.sqs_parameters.is_some() {
            return Err(DeliveryError::Unsupported(
                "SqsParameters requires a FIFO queue".into(),
            ));
        }
        Ok(())
    }
    async fn deliver(&self, target: &Target, event_json: &str) -> Result<(), DeliveryError> {
        self.validate(target)?;
        if let Some(ref f) = self.faults
            && f.has_active_rules()
            && matches!(
                f.evaluate_gateway(&FaultContext {
                    service: "events",
                    operation: Some("DeliverEvent"),
                    resource: Some(&target.arn),
                    key: None,
                    region: None,
                    az: None,
                }),
                Some(FaultAction::EventBridgeDrop)
            )
        {
            return Ok(());
        }
        if target.arn.starts_with("arn:") && target.arn.contains(":lambda:") {
            #[cfg(feature = "lambda")]
            if let Some(lambda) = self.lambda.get() {
                if let Some(ref f) = self.faults
                    && f.has_active_rules()
                {
                    match f.evaluate_gateway(&FaultContext {
                        service: "lambda",
                        operation: Some("Invoke"),
                        resource: Some(&target.arn),
                        key: None,
                        region: None,
                        az: None,
                    }) {
                        Some(FaultAction::LambdaColdStart { delay_ms }) => {
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        }
                        Some(FaultAction::LambdaThrottle429) => {
                            return Err(DeliveryError::TargetError(
                                "TooManyRequestsException: simulated Lambda throttle".into(),
                            ));
                        }
                        _ => {}
                    }
                }
                lambda
                    .invoke(
                        &target.arn,
                        None,
                        event_json.as_bytes(),
                        rustack_lambda_core::provider::InvokeKind::Event,
                    )
                    .await
                    .map_err(|error| DeliveryError::TargetError(error.to_string()))?;
                return Ok(());
            }
            return Err(DeliveryError::Unsupported(
                "Lambda service is not enabled".into(),
            ));
        }
        let copies = self
            .faults
            .as_ref()
            .filter(|f| f.has_active_rules())
            .and_then(|f| {
                f.evaluate_gateway(&FaultContext {
                    service: "sqs",
                    operation: Some("DeliverMessage"),
                    resource: Some(&target.arn),
                    key: None,
                    region: None,
                    az: None,
                })
            })
            .map_or(1u8, |act| match act {
                FaultAction::SqsDuplicate { copies } => copies.clamp(2, 10),
                _ => 1,
            });
        let queue_url = self.arn_to_queue_url(&target.arn)?;
        for _ in 0..copies {
            self.sqs
                .send_message(SendMessageInput {
                    queue_url: queue_url.clone(),
                    message_body: event_json.to_owned(),
                    message_group_id: target
                        .sqs_parameters
                        .as_ref()
                        .map(|parameters| parameters.message_group_id.clone()),
                    ..Default::default()
                })
                .await
                .map_err(|error| DeliveryError::TargetError(error.to_string()))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rustack_events_core::{config::EventsConfig, provider::RustackEvents};
    use rustack_sqs_core::config::SqsConfig;
    use rustack_sqs_model::input::{CreateQueueInput, ReceiveMessageInput};

    use super::*;

    #[tokio::test]
    async fn test_should_roundtrip_sqs_parameters_and_deliver_fifo_group() {
        let sqs = Arc::new(RustackSqs::new(SqsConfig::default()));
        let queue = sqs.create_queue(serde_json::from_value::<CreateQueueInput>(serde_json::json!({
            "QueueName":"events.fifo", "Attributes":{"FifoQueue":"true","ContentBasedDeduplication":"true"}
        })).unwrap()).await.unwrap().queue_url.unwrap();
        let bridge = Arc::new(LocalTargetDelivery::new(sqs.clone()));
        let events = RustackEvents::new(EventsConfig::default(), bridge);
        events
            .handle_put_rule(
                serde_json::from_value(
                    serde_json::json!({"Name":"rule", "EventPattern":"{\"source\":[\"test\"]}"}),
                )
                .unwrap(),
            )
            .unwrap();
        let target = serde_json::json!({"Id":"fifo","Arn":"arn:aws:sqs:us-east-1:000000000000:events.fifo", "SqsParameters":{"MessageGroupId":"g"}});
        let result = events
            .handle_put_targets(
                serde_json::from_value(
                    serde_json::json!({"Rule":"rule","Targets":[target.clone()]}),
                )
                .unwrap(),
            )
            .unwrap();
        assert_eq!(result.failed_entry_count, 0);
        let listed = events
            .handle_list_targets_by_rule(
                &serde_json::from_value(serde_json::json!({"Rule":"rule"})).unwrap(),
            )
            .unwrap();
        assert_eq!(serde_json::to_value(&listed.targets[0]).unwrap(), target);
        let result = events.handle_put_events(&serde_json::from_value(serde_json::json!({"Entries":[{"Source":"test","DetailType":"test","Detail":"{}"}]})).unwrap()).unwrap();
        assert_eq!(result.failed_entry_count, 0);
        events.quiesce().await.unwrap();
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
        assert_eq!(events.delivery_stats().delivered, 1);
        sqs.shutdown_all().await;
    }
}
