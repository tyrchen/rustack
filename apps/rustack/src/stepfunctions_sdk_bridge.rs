//! Application-owned bridges for Step Functions AWS SDK optimized integrations
//! and Lambda CloudWatch Logs / Async Destination sinks.
//!
//! Keeps all cross-service wiring inside `apps/rustack` so core crates remain
//! strictly decoupled.

#[cfg(any(feature = "lambda", all(feature = "stepfunctions", feature = "lambda")))]
use std::sync::Arc;
#[cfg(feature = "lambda")]
use std::sync::OnceLock;

#[cfg(all(feature = "stepfunctions", feature = "lambda"))]
use async_trait::async_trait;

/// In-process executor for Step Functions AWS SDK optimized integrations:
/// `dynamodb:{getItem,putItem,updateItem,deleteItem}`, `sqs:sendMessage`,
/// `sns:publish`, `events:putEvents`, `s3:{getObject,putObject}`.
#[cfg(all(feature = "stepfunctions", feature = "lambda"))]
#[derive(Debug, Default)]
pub(crate) struct LocalAwsSdkTaskExecutor {
    #[cfg(feature = "dynamodb")]
    pub(crate) dynamodb: Option<Arc<rustack_dynamodb_core::provider::RustackDynamoDB>>,
    #[cfg(feature = "sqs")]
    pub(crate) sqs: Option<Arc<rustack_sqs_core::provider::RustackSqs>>,
    #[cfg(feature = "sns")]
    pub(crate) sns: Option<Arc<rustack_sns_core::provider::RustackSns>>,
    #[cfg(feature = "events")]
    pub(crate) events: Option<Arc<rustack_events_core::provider::RustackEvents>>,
    #[cfg(feature = "s3")]
    pub(crate) s3: Option<Arc<rustack_s3_core::RustackS3>>,
}

#[cfg(all(feature = "stepfunctions", feature = "lambda"))]
#[async_trait]
impl rustack_cli::stepfunctions_bridge::AwsSdkTaskExecutor for LocalAwsSdkTaskExecutor {
    #[allow(clippy::too_many_lines)]
    async fn execute(
        &self,
        service: &str,
        action: &str,
        parameters: &serde_json::Value,
    ) -> Result<serde_json::Value, (String, String)> {
        match (service, action) {
            #[cfg(feature = "dynamodb")]
            ("dynamodb", "getItem") => {
                let ddb = self.dynamodb.as_ref().ok_or_else(|| {
                    (
                        "DynamoDB.Unavailable".to_owned(),
                        "DynamoDB disabled".to_owned(),
                    )
                })?;
                let input: rustack_dynamodb_model::input::GetItemInput =
                    serde_json::from_value(parameters.clone())
                        .map_err(|e| ("DynamoDB.ValidationException".to_owned(), e.to_string()))?;
                let out = ddb
                    .handle_get_item(input)
                    .map_err(|e| ("DynamoDB.ServiceException".to_owned(), e.to_string()))?;
                serde_json::to_value(&out).map_err(|e| ("States.Runtime".to_owned(), e.to_string()))
            }
            #[cfg(feature = "dynamodb")]
            ("dynamodb", "putItem") => {
                let ddb = self.dynamodb.as_ref().ok_or_else(|| {
                    (
                        "DynamoDB.Unavailable".to_owned(),
                        "DynamoDB disabled".to_owned(),
                    )
                })?;
                let input: rustack_dynamodb_model::input::PutItemInput =
                    serde_json::from_value(parameters.clone())
                        .map_err(|e| ("DynamoDB.ValidationException".to_owned(), e.to_string()))?;
                let out = ddb
                    .handle_put_item(input)
                    .map_err(|e| ("DynamoDB.ServiceException".to_owned(), e.to_string()))?;
                serde_json::to_value(&out).map_err(|e| ("States.Runtime".to_owned(), e.to_string()))
            }
            #[cfg(feature = "dynamodb")]
            ("dynamodb", "updateItem") => {
                let ddb = self.dynamodb.as_ref().ok_or_else(|| {
                    (
                        "DynamoDB.Unavailable".to_owned(),
                        "DynamoDB disabled".to_owned(),
                    )
                })?;
                let input: rustack_dynamodb_model::input::UpdateItemInput =
                    serde_json::from_value(parameters.clone())
                        .map_err(|e| ("DynamoDB.ValidationException".to_owned(), e.to_string()))?;
                let out = ddb
                    .handle_update_item(input)
                    .map_err(|e| ("DynamoDB.ServiceException".to_owned(), e.to_string()))?;
                serde_json::to_value(&out).map_err(|e| ("States.Runtime".to_owned(), e.to_string()))
            }
            #[cfg(feature = "dynamodb")]
            ("dynamodb", "deleteItem") => {
                let ddb = self.dynamodb.as_ref().ok_or_else(|| {
                    (
                        "DynamoDB.Unavailable".to_owned(),
                        "DynamoDB disabled".to_owned(),
                    )
                })?;
                let input: rustack_dynamodb_model::input::DeleteItemInput =
                    serde_json::from_value(parameters.clone())
                        .map_err(|e| ("DynamoDB.ValidationException".to_owned(), e.to_string()))?;
                let out = ddb
                    .handle_delete_item(input)
                    .map_err(|e| ("DynamoDB.ServiceException".to_owned(), e.to_string()))?;
                serde_json::to_value(&out).map_err(|e| ("States.Runtime".to_owned(), e.to_string()))
            }
            #[cfg(feature = "sqs")]
            ("sqs", "sendMessage") => {
                let sqs = self
                    .sqs
                    .as_ref()
                    .ok_or_else(|| ("SQS.Unavailable".to_owned(), "SQS disabled".to_owned()))?;
                let queue_url = parameters
                    .get("QueueUrl")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        (
                            "SQS.ValidationException".to_owned(),
                            "QueueUrl is required".to_owned(),
                        )
                    })?
                    .to_owned();
                let message_body = match parameters.get("MessageBody") {
                    Some(serde_json::Value::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                    None => {
                        return Err((
                            "SQS.ValidationException".to_owned(),
                            "MessageBody is required".to_owned(),
                        ));
                    }
                };
                let message_group_id = parameters
                    .get("MessageGroupId")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                let message_deduplication_id = parameters
                    .get("MessageDeduplicationId")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                let out = sqs
                    .send_message(rustack_sqs_model::input::SendMessageInput {
                        queue_url,
                        message_body,
                        message_group_id,
                        message_deduplication_id,
                        ..Default::default()
                    })
                    .await
                    .map_err(|e| ("SQS.ServiceException".to_owned(), e.to_string()))?;
                Ok(serde_json::json!({
                    "MessageId": out.message_id,
                    "MD5OfMessageBody": out.md5_of_message_body,
                }))
            }
            #[cfg(feature = "sns")]
            ("sns", "publish") => {
                let sns = self
                    .sns
                    .as_ref()
                    .ok_or_else(|| ("SNS.Unavailable".to_owned(), "SNS disabled".to_owned()))?;
                let topic_arn = parameters
                    .get("TopicArn")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                let message = match parameters.get("Message") {
                    Some(serde_json::Value::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                    None => String::new(),
                };
                let subject = parameters
                    .get("Subject")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                let out = sns
                    .publish(rustack_sns_model::input::PublishInput {
                        topic_arn,
                        message,
                        subject,
                        ..Default::default()
                    })
                    .await
                    .map_err(|e| ("SNS.ServiceException".to_owned(), e.to_string()))?;
                Ok(serde_json::json!({
                    "MessageId": out.message_id,
                }))
            }
            #[cfg(feature = "events")]
            ("events", "putEvents") => {
                let events = self.events.as_ref().ok_or_else(|| {
                    (
                        "EventBridge.Unavailable".to_owned(),
                        "EventBridge disabled".to_owned(),
                    )
                })?;
                let input: rustack_events_model::input::PutEventsInput =
                    serde_json::from_value(parameters.clone()).map_err(|e| {
                        ("EventBridge.ValidationException".to_owned(), e.to_string())
                    })?;
                let out = events
                    .handle_put_events(&input)
                    .map_err(|e| ("EventBridge.ServiceException".to_owned(), e.to_string()))?;
                serde_json::to_value(&out).map_err(|e| ("States.Runtime".to_owned(), e.to_string()))
            }
            #[cfg(feature = "s3")]
            ("s3", "getObject") => {
                let s3 = self
                    .s3
                    .as_ref()
                    .ok_or_else(|| ("S3.Unavailable".to_owned(), "S3 disabled".to_owned()))?;
                let bucket = parameters
                    .get("Bucket")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        (
                            "S3.ValidationException".to_owned(),
                            "Bucket is required".to_owned(),
                        )
                    })?
                    .to_owned();
                let key = parameters
                    .get("Key")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        (
                            "S3.ValidationException".to_owned(),
                            "Key is required".to_owned(),
                        )
                    })?
                    .to_owned();
                let out = s3
                    .handle_get_object(rustack_s3_model::input::GetObjectInput {
                        bucket,
                        key,
                        ..Default::default()
                    })
                    .await
                    .map_err(|e| ("S3.ServiceException".to_owned(), e.to_string()))?;
                let body_str = out
                    .body
                    .map(|b| String::from_utf8_lossy(&b.data).into_owned())
                    .unwrap_or_default();
                Ok(serde_json::json!({
                    "Body": body_str,
                    "ContentType": out.content_type,
                    "ETag": out.e_tag,
                }))
            }
            #[cfg(feature = "s3")]
            ("s3", "putObject") => {
                let s3 = self
                    .s3
                    .as_ref()
                    .ok_or_else(|| ("S3.Unavailable".to_owned(), "S3 disabled".to_owned()))?;
                let bucket = parameters
                    .get("Bucket")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        (
                            "S3.ValidationException".to_owned(),
                            "Bucket is required".to_owned(),
                        )
                    })?
                    .to_owned();
                let key = parameters
                    .get("Key")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        (
                            "S3.ValidationException".to_owned(),
                            "Key is required".to_owned(),
                        )
                    })?
                    .to_owned();
                let body_bytes = match parameters.get("Body") {
                    Some(serde_json::Value::String(s)) => {
                        bytes::Bytes::copy_from_slice(s.as_bytes())
                    }
                    Some(other) => bytes::Bytes::from(other.to_string()),
                    None => bytes::Bytes::new(),
                };
                let content_type = parameters
                    .get("ContentType")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                let out = s3
                    .handle_put_object(rustack_s3_model::input::PutObjectInput {
                        bucket,
                        key,
                        body: Some(rustack_s3_model::StreamingBlob::new(body_bytes)),
                        content_type,
                        ..Default::default()
                    })
                    .await
                    .map_err(|e| ("S3.ServiceException".to_owned(), e.to_string()))?;
                Ok(serde_json::json!({
                    "ETag": out.e_tag,
                }))
            }
            _ => Err((
                "States.Runtime".to_owned(),
                format!("Unsupported AWS SDK integration: {service}:{action}"),
            )),
        }
    }
}

/// Persists Lambda execution logs into CloudWatch Logs (`/aws/lambda/{fn}`).
#[cfg(all(feature = "lambda", feature = "logs"))]
#[derive(Debug)]
pub(crate) struct LocalLambdaLogSink {
    pub(crate) logs: Arc<rustack_logs_core::provider::RustackLogs>,
}

#[cfg(all(feature = "lambda", feature = "logs"))]
impl rustack_lambda_core::provider::LambdaLogSink for LocalLambdaLogSink {
    fn emit_log(&self, function_name: &str, request_id: &str, log_output: &str) {
        let group_name = format!("/aws/lambda/{function_name}");
        let date = rustack_core::clock::global()
            .now_utc()
            .format("%Y/%m/%d")
            .to_string();
        let stream_name = format!("{date}/[$LATEST]{request_id}");
        let _ =
            self.logs
                .handle_create_log_group(&rustack_logs_model::input::CreateLogGroupInput {
                    log_group_name: group_name.clone(),
                    ..Default::default()
                });
        let _ =
            self.logs
                .handle_create_log_stream(&rustack_logs_model::input::CreateLogStreamInput {
                    log_group_name: group_name.clone(),
                    log_stream_name: stream_name.clone(),
                });
        let ts = rustack_core::clock::global().now_millis();
        let events: Vec<rustack_logs_model::types::InputLogEvent> = log_output
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| rustack_logs_model::types::InputLogEvent {
                timestamp: ts,
                message: line.to_owned(),
            })
            .collect();
        if events.is_empty() {
            return;
        }
        let _ = self
            .logs
            .handle_put_log_events(&rustack_logs_model::input::PutLogEventsInput {
                log_group_name: group_name,
                log_stream_name: stream_name,
                log_events: events,
                ..Default::default()
            });
    }
}

/// Delivers Lambda async `EventInvokeConfig` (`OnSuccess` / `OnFailure`) and DLQ
/// envelopes to SQS, SNS, Lambda, or EventBridge targets.
#[cfg(feature = "lambda")]
#[derive(Debug, Default)]
pub(crate) struct LocalLambdaAsyncDestSink {
    #[cfg(feature = "sqs")]
    pub(crate) sqs: Option<Arc<rustack_sqs_core::provider::RustackSqs>>,
    #[cfg(feature = "sns")]
    pub(crate) sns: Option<Arc<rustack_sns_core::provider::RustackSns>>,
    #[cfg(feature = "events")]
    pub(crate) events: Option<Arc<rustack_events_core::provider::RustackEvents>>,
    pub(crate) lambda: OnceLock<Arc<rustack_lambda_core::provider::RustackLambda>>,
}

#[cfg(feature = "lambda")]
#[async_trait]
impl rustack_lambda_core::provider::AsyncDestinationSink for LocalLambdaAsyncDestSink {
    async fn deliver(&self, destination_arn: &str, payload_json: &str) -> Result<(), String> {
        let service = destination_arn.split(':').nth(2).unwrap_or("");
        match service {
            #[cfg(feature = "sqs")]
            "sqs" => {
                let sqs = self
                    .sqs
                    .as_ref()
                    .ok_or_else(|| "SQS is not enabled".to_owned())?;
                let queue_url = sqs
                    .queue_url_for_arn(destination_arn)
                    .map_err(|e| e.to_string())?;
                sqs.send_message(rustack_sqs_model::input::SendMessageInput {
                    queue_url,
                    message_body: payload_json.to_owned(),
                    ..Default::default()
                })
                .await
                .map_err(|e| e.to_string())?;
                Ok(())
            }
            #[cfg(feature = "sns")]
            "sns" => {
                let sns = self
                    .sns
                    .as_ref()
                    .ok_or_else(|| "SNS is not enabled".to_owned())?;
                sns.publish(rustack_sns_model::input::PublishInput {
                    topic_arn: Some(destination_arn.to_owned()),
                    message: payload_json.to_owned(),
                    ..Default::default()
                })
                .await
                .map_err(|e| e.to_string())?;
                Ok(())
            }
            "lambda" => {
                let lambda = self
                    .lambda
                    .get()
                    .ok_or_else(|| "Lambda is not attached".to_owned())?;
                lambda
                    .invoke(
                        destination_arn,
                        None,
                        payload_json.as_bytes(),
                        rustack_lambda_core::provider::InvokeKind::Event,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            #[cfg(feature = "events")]
            "events" => {
                let events = self
                    .events
                    .as_ref()
                    .ok_or_else(|| "EventBridge is not enabled".to_owned())?;
                let bus_name = destination_arn.rsplit('/').next().unwrap_or("default");
                let put_input: rustack_events_model::input::PutEventsInput =
                    serde_json::from_value(serde_json::json!({
                        "Entries": [{
                            "EventBusName": bus_name,
                            "Source": "lambda",
                            "DetailType": "Lambda Function Invocation Result",
                            "Detail": payload_json,
                        }]
                    }))
                    .map_err(|e| e.to_string())?;
                events
                    .handle_put_events(&put_input)
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            _ => Err(format!("Unsupported destination ARN: {destination_arn}")),
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(all(
        feature = "stepfunctions",
        feature = "lambda",
        feature = "dynamodb",
        feature = "sqs"
    ))]
    use super::*;

    #[cfg(all(
        feature = "stepfunctions",
        feature = "lambda",
        feature = "dynamodb",
        feature = "sqs"
    ))]
    #[tokio::test]
    async fn test_should_execute_stepfunctions_dynamodb_and_sqs_sdk_tasks() {
        use rustack_cli::stepfunctions_bridge::AwsSdkTaskExecutor;

        let ddb = Arc::new(rustack_dynamodb_core::provider::RustackDynamoDB::new(
            rustack_dynamodb_core::config::DynamoDBConfig::default(),
        ));
        let create_tbl: rustack_dynamodb_model::input::CreateTableInput =
            serde_json::from_value(serde_json::json!({
                "TableName": "orders",
                "AttributeDefinitions": [{"AttributeName": "pk", "AttributeType": "S"}],
                "KeySchema": [{"AttributeName": "pk", "KeyType": "HASH"}],
                "BillingMode": "PAY_PER_REQUEST"
            }))
            .unwrap();
        ddb.handle_create_table(create_tbl).unwrap();

        let sqs = Arc::new(rustack_sqs_core::provider::RustackSqs::new(
            rustack_sqs_core::config::SqsConfig::default(),
        ));
        let queue_url = sqs
            .create_queue(
                serde_json::from_value(serde_json::json!({"QueueName": "sfn-q"})).unwrap(),
            )
            .await
            .unwrap()
            .queue_url
            .unwrap();

        let exec = LocalAwsSdkTaskExecutor {
            dynamodb: Some(ddb),
            sqs: Some(sqs.clone()),
            #[cfg(feature = "sns")]
            sns: None,
            #[cfg(feature = "events")]
            events: None,
            #[cfg(feature = "s3")]
            s3: None,
        };

        exec.execute(
            "dynamodb",
            "putItem",
            &serde_json::json!({
                "TableName": "orders",
                "Item": {"pk": {"S": "ord-1"}, "status": {"S": "PAID"}}
            }),
        )
        .await
        .unwrap();

        let got = exec
            .execute(
                "dynamodb",
                "getItem",
                &serde_json::json!({
                    "TableName": "orders",
                    "Key": {"pk": {"S": "ord-1"}}
                }),
            )
            .await
            .unwrap();
        assert_eq!(got["Item"]["status"]["S"], "PAID");

        let sent = exec
            .execute(
                "sqs",
                "sendMessage",
                &serde_json::json!({
                    "QueueUrl": queue_url,
                    "MessageBody": "workflow-done"
                }),
            )
            .await
            .unwrap();
        assert!(sent["MessageId"].as_str().is_some());
        sqs.shutdown_all().await;
    }

    #[cfg(all(feature = "lambda", feature = "logs"))]
    #[test]
    fn test_should_persist_lambda_logs_to_cloudwatch_logs_group() {
        use rustack_lambda_core::provider::LambdaLogSink;

        let logs = Arc::new(rustack_logs_core::provider::RustackLogs::new(
            rustack_logs_core::config::LogsConfig::default(),
        ));
        let sink = LocalLambdaLogSink { logs: logs.clone() };
        sink.emit_log(
            "my-worker",
            "req-42",
            "START RequestId: req-42\nhello world\n",
        );

        let groups = logs
            .handle_describe_log_groups(&rustack_logs_model::input::DescribeLogGroupsInput {
                log_group_name_prefix: Some("/aws/lambda/my-worker".to_owned()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(groups.log_groups.len(), 1);
    }
}
