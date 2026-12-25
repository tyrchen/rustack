//! Application-owned `EventBridge` → SQS / Lambda / SNS / Kinesis / StepFunctions
//! delivery bridge with automatic SQS DLQ (`DeadLetterConfig`) fallback.
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use async_trait::async_trait;
use rustack_core::faults::{FaultAction, FaultContext, FaultRegistry};
use rustack_events_core::delivery::{DeliveryError, Target, TargetDelivery};
use rustack_sqs_core::provider::RustackSqs;
use rustack_sqs_model::input::SendMessageInput;

/// Actual in-process EventBridge target delivery (SQS, Lambda, SNS, Kinesis, Step Functions).
#[derive(Debug)]
pub struct LocalTargetDelivery {
    sqs: Arc<RustackSqs>,
    #[cfg(feature = "lambda")]
    lambda: OnceLock<Arc<rustack_lambda_core::provider::RustackLambda>>,
    #[cfg(feature = "sns")]
    sns: OnceLock<Arc<rustack_sns_core::provider::RustackSns>>,
    #[cfg(feature = "kinesis")]
    kinesis: OnceLock<Arc<rustack_kinesis_core::provider::RustackKinesis>>,
    #[cfg(feature = "stepfunctions")]
    stepfunctions: OnceLock<Arc<rustack_cli::stepfunctions_api::StepFunctionsApi>>,
    faults: Option<Arc<FaultRegistry>>,
}
impl LocalTargetDelivery {
    /// Connect the bridge to an enabled SQS provider.
    pub fn new(sqs: Arc<RustackSqs>) -> Self {
        Self {
            sqs,
            #[cfg(feature = "lambda")]
            lambda: OnceLock::new(),
            #[cfg(feature = "sns")]
            sns: OnceLock::new(),
            #[cfg(feature = "kinesis")]
            kinesis: OnceLock::new(),
            #[cfg(feature = "stepfunctions")]
            stepfunctions: OnceLock::new(),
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

    /// Attach an SNS provider after construction to enable `EventBridge → SNS` delivery.
    #[cfg(feature = "sns")]
    pub fn attach_sns(&self, sns: Arc<rustack_sns_core::provider::RustackSns>) {
        let _ = self.sns.set(sns);
    }

    /// Attach a Kinesis provider after construction to enable `EventBridge → Kinesis` delivery.
    #[cfg(feature = "kinesis")]
    pub fn attach_kinesis(&self, kinesis: Arc<rustack_kinesis_core::provider::RustackKinesis>) {
        let _ = self.kinesis.set(kinesis);
    }

    /// Attach a Step Functions API handle to enable `EventBridge → Step Functions` delivery.
    #[cfg(feature = "stepfunctions")]
    pub fn attach_stepfunctions(&self, api: Arc<rustack_cli::stepfunctions_api::StepFunctionsApi>) {
        let _ = self.stepfunctions.set(api);
    }

    fn arn_to_queue_url(&self, arn: &str) -> Result<String, DeliveryError> {
        self.sqs
            .queue_url_for_arn(arn)
            .map_err(|error| DeliveryError::InvalidArn(error.to_string()))
    }

    async fn forward_to_dlq(&self, target: &Target, event_json: &str, reason: &str) {
        let Some(dlq_arn) = target
            .dead_letter_config
            .as_ref()
            .and_then(|cfg| cfg.arn.as_deref())
        else {
            return;
        };
        let Ok(queue_url) = self.arn_to_queue_url(dlq_arn) else {
            tracing::warn!(dlq_arn, "EventBridge target DLQ queue ARN not found");
            return;
        };
        let mut message_attributes = std::collections::HashMap::new();
        message_attributes.insert(
            "ERROR_MESSAGE".to_owned(),
            rustack_sqs_model::types::MessageAttributeValue {
                data_type: "String".to_owned(),
                string_value: Some(reason.to_owned()),
                ..Default::default()
            },
        );
        message_attributes.insert(
            "TARGET_ARN".to_owned(),
            rustack_sqs_model::types::MessageAttributeValue {
                data_type: "String".to_owned(),
                string_value: Some(target.arn.clone()),
                ..Default::default()
            },
        );
        if let Err(err) = self
            .sqs
            .send_message(SendMessageInput {
                queue_url,
                message_body: event_json.to_owned(),
                message_attributes,
                ..Default::default()
            })
            .await
        {
            tracing::warn!(dlq_arn, error = %err, "Failed to forward EventBridge event to DLQ");
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn deliver_primary(
        &self,
        target: &Target,
        event_json: &str,
    ) -> Result<(), DeliveryError> {
        if let ["arn", _, service, ..] = target.arn.split(':').collect::<Vec<_>>().as_slice() {
            match *service {
                "lambda" => {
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
                                        "TooManyRequestsException: simulated Lambda throttle"
                                            .into(),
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
                "sns" => {
                    #[cfg(feature = "sns")]
                    if let Some(sns) = self.sns.get() {
                        sns.publish(rustack_sns_model::input::PublishInput {
                            topic_arn: Some(target.arn.clone()),
                            message: event_json.to_owned(),
                            ..Default::default()
                        })
                        .await
                        .map_err(|error| DeliveryError::TargetError(error.to_string()))?;
                        return Ok(());
                    }
                    return Err(DeliveryError::Unsupported(
                        "SNS service is not enabled".into(),
                    ));
                }
                "kinesis" => {
                    #[cfg(feature = "kinesis")]
                    if let Some(kinesis) = self.kinesis.get() {
                        let partition_key = target
                            .kinesis_parameters
                            .as_ref()
                            .and_then(|k| k.get("PartitionKeyPath"))
                            .and_then(serde_json::Value::as_str)
                            .map_or_else(|| target.id.clone(), str::to_owned);
                        kinesis
                            .put_record(rustack_kinesis_model::input::PutRecordInput {
                                stream_arn: Some(target.arn.clone()),
                                data: bytes::Bytes::copy_from_slice(event_json.as_bytes()),
                                partition_key,
                                ..Default::default()
                            })
                            .await
                            .map_err(|error| DeliveryError::TargetError(error.to_string()))?;
                        return Ok(());
                    }
                    return Err(DeliveryError::Unsupported(
                        "Kinesis service is not enabled".into(),
                    ));
                }
                "states" => {
                    #[cfg(feature = "stepfunctions")]
                    if let Some(sfn) = self.stepfunctions.get() {
                        sfn.start_execution_internal(
                            target.arn.clone(),
                            Some(event_json.to_owned()),
                        )
                        .await
                        .map_err(|error| DeliveryError::TargetError(error.to_string()))?;
                        return Ok(());
                    }
                    return Err(DeliveryError::Unsupported(
                        "Step Functions service is not enabled".into(),
                    ));
                }
                _ => {}
            }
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
#[async_trait]
impl TargetDelivery for LocalTargetDelivery {
    fn validate(&self, target: &Target) -> Result<(), DeliveryError> {
        if let ["arn", _, service, ..] = target.arn.split(':').collect::<Vec<_>>().as_slice() {
            match *service {
                "lambda" => {
                    #[cfg(feature = "lambda")]
                    if self.lambda.get().is_some() {
                        return Ok(());
                    }
                    return Err(DeliveryError::Unsupported(
                        "Lambda service is not enabled for EventBridge target".into(),
                    ));
                }
                "sns" => {
                    #[cfg(feature = "sns")]
                    if self.sns.get().is_some() {
                        return Ok(());
                    }
                    return Err(DeliveryError::Unsupported(
                        "SNS service is not enabled for EventBridge target".into(),
                    ));
                }
                "kinesis" => {
                    #[cfg(feature = "kinesis")]
                    if self.kinesis.get().is_some() {
                        return Ok(());
                    }
                    return Err(DeliveryError::Unsupported(
                        "Kinesis service is not enabled for EventBridge target".into(),
                    ));
                }
                "states" => {
                    #[cfg(feature = "stepfunctions")]
                    if self.stepfunctions.get().is_some() {
                        return Ok(());
                    }
                    return Err(DeliveryError::Unsupported(
                        "Step Functions service is not enabled for EventBridge target".into(),
                    ));
                }
                "sqs" => {}
                _ => {
                    return Err(DeliveryError::Unsupported(
                        "Only SQS, Lambda, SNS, Kinesis, and Step Functions targets are executable"
                            .into(),
                    ));
                }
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
        match self.deliver_primary(target, event_json).await {
            Ok(()) => Ok(()),
            Err(err) => {
                self.forward_to_dlq(target, event_json, &err.to_string())
                    .await;
                Err(err)
            }
        }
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

    #[cfg(feature = "sns")]
    #[tokio::test]
    async fn test_should_deliver_to_sns_and_forward_failed_target_to_dlq() {
        let sqs = Arc::new(RustackSqs::new(SqsConfig::default()));
        let dlq_url = sqs
            .create_queue(
                serde_json::from_value::<CreateQueueInput>(
                    serde_json::json!({"QueueName": "eb-dlq"}),
                )
                .unwrap(),
            )
            .await
            .unwrap()
            .queue_url
            .unwrap();
        let sns = Arc::new(rustack_sns_core::provider::RustackSns::new(
            rustack_sns_core::config::SnsConfig::default(),
            Arc::new(crate::sns_bridge::RustackSqsPublisher::new(sqs.clone())),
        ));
        let bridge = Arc::new(LocalTargetDelivery::new(sqs.clone()));
        bridge.attach_sns(sns.clone());
        let events = RustackEvents::new(EventsConfig::default(), bridge);
        events
            .handle_put_rule(
                serde_json::from_value(
                    serde_json::json!({"Name": "r-dlq", "EventPattern": "{\"source\":[\"app\"]}"}),
                )
                .unwrap(),
            )
            .unwrap();
        // Point at a non-existent SNS topic so delivery fails and triggers DeadLetterConfig.
        events
            .handle_put_targets(
                serde_json::from_value(serde_json::json!({
                    "Rule": "r-dlq",
                    "Targets": [{
                        "Id": "missing-sns",
                        "Arn": "arn:aws:sns:us-east-1:000000000000:does-not-exist",
                        "DeadLetterConfig": {
                            "Arn": "arn:aws:sqs:us-east-1:000000000000:eb-dlq"
                        }
                    }]
                }))
                .unwrap(),
            )
            .unwrap();
        let res = events
            .handle_put_events(
                &serde_json::from_value(serde_json::json!({
                    "Entries": [{"Source": "app", "DetailType": "fail", "Detail": "{\"id\":99}"}]
                }))
                .unwrap(),
            )
            .unwrap();
        assert_eq!(res.failed_entry_count, 0);
        events.quiesce().await.unwrap();
        assert_eq!(events.delivery_stats().failed, 1);

        let dlq_msgs = sqs
            .receive_message(ReceiveMessageInput {
                queue_url: dlq_url,
                message_attribute_names: vec!["All".to_owned()],
                ..Default::default()
            })
            .await
            .unwrap()
            .messages;
        assert_eq!(dlq_msgs.len(), 1);
        assert!(
            dlq_msgs[0]
                .body
                .as_deref()
                .unwrap_or("")
                .contains("\"id\":99")
        );
        sqs.shutdown_all().await;
    }
}
