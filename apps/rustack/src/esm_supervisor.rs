//! Background Lambda Event Source Mapping (ESM) supervisor.
//!
//! Polls enabled [`EventSourceMappingRecord`]s for SQS queues and DynamoDB
//! Streams, delivers AWS-formatted batch events to target Lambda functions,
//! honors `ReportBatchItemFailures` and `BisectBatchOnFunctionError`, and stops
//! cleanly during server quiescence and shutdown.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use rustack_core::faults::{FaultAction, FaultContext, FaultRegistry};
use rustack_lambda_core::{
    provider::{InvokeKind, RustackLambda},
    storage::EventSourceMappingRecord,
};
use serde::Deserialize;
use tokio::runtime::Handle;
use tracing::{debug, warn};

/// Owned handle to the background ESM polling task.
pub(crate) struct EsmSupervisorHandle {
    stop: tokio::sync::watch::Sender<bool>,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchItemFailuresResponse {
    #[serde(default)]
    batch_item_failures: Vec<BatchItemFailure>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchItemFailure {
    item_identifier: String,
}

impl EsmSupervisorHandle {
    /// Start the background ESM polling supervisor if a Tokio runtime is active.
    pub(crate) fn start(
        lambda: Arc<RustackLambda>,
        faults: Arc<FaultRegistry>,
        #[cfg(feature = "sqs")] sqs: Option<Arc<rustack_sqs_core::provider::RustackSqs>>,
        #[cfg(feature = "dynamodbstreams")] streams: Option<
            Arc<rustack_dynamodbstreams_core::storage::StreamStore>,
        >,
    ) -> Option<Self> {
        let handle = Handle::try_current().ok()?;
        let (stop, mut rx) = tokio::sync::watch::channel(false);
        let task = handle.spawn(async move {
            let mut stream_cursors: HashMap<String, u64> = HashMap::new();
            let mut ticker = tokio::time::interval(Duration::from_millis(100));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                tokio::select! {
                    biased;
                    changed = rx.changed() => {
                        if changed.is_err() || *rx.borrow() {
                            break;
                        }
                    }
                    _ = ticker.tick() => {
                        let mappings = lambda.esm_store().list(None, None);
                        for esm in mappings {
                            if *rx.borrow() {
                                return;
                            }
                            if !esm.enabled {
                                continue;
                            }
                            #[cfg(feature = "sqs")]
                            if esm.event_source_arn.contains(":sqs:") {
                                if let Some(ref sqs) = sqs {
                                    poll_sqs_esm(&lambda, sqs, &esm, &faults).await;
                                }
                                continue;
                            }
                            #[cfg(feature = "dynamodbstreams")]
                            if esm.event_source_arn.contains(":dynamodb:") {
                                if let Some(ref store) = streams {
                                    poll_ddb_stream_esm(&lambda, store, &esm, &mut stream_cursors, &faults).await;
                                }
                            }
                        }
                    }
                }
            }
        });
        Some(Self {
            stop,
            task: tokio::sync::Mutex::new(Some(task)),
        })
    }

    /// Signal the supervisor to exit and await completion.
    pub(crate) async fn stop(&self) {
        let _ = self.stop.send(true);
        let handle = self.task.lock().await.take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }
}

fn parse_batch_failures(payload: &[u8]) -> Option<HashSet<String>> {
    let parsed: BatchItemFailuresResponse = serde_json::from_slice(payload).ok()?;
    Some(
        parsed
            .batch_item_failures
            .into_iter()
            .map(|f| f.item_identifier)
            .collect(),
    )
}

fn reports_batch_failures(esm: &EventSourceMappingRecord) -> bool {
    esm.function_response_types
        .iter()
        .any(|t| t == "ReportBatchItemFailures")
}

async fn apply_lambda_chaos(faults: &FaultRegistry, function_arn: &str) -> bool {
    if !faults.has_active_rules() {
        return true;
    }
    match faults.evaluate_gateway(&FaultContext {
        service: "lambda",
        operation: Some("Invoke"),
        resource: Some(function_arn),
        key: None,
        region: None,
        az: None,
    }) {
        Some(FaultAction::LambdaColdStart { delay_ms }) => {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            true
        }
        Some(FaultAction::LambdaThrottle429) => false,
        _ => true,
    }
}

#[cfg(feature = "sqs")]
async fn poll_sqs_esm(
    lambda: &RustackLambda,
    sqs: &rustack_sqs_core::provider::RustackSqs,
    esm: &EventSourceMappingRecord,
    faults: &FaultRegistry,
) {
    let Ok(queue_url) = sqs.queue_url_for_arn(&esm.event_source_arn) else {
        return;
    };
    let batch_size = esm.batch_size.clamp(1, 10);
    let Ok(received) = sqs
        .receive_message(rustack_sqs_model::input::ReceiveMessageInput {
            queue_url: queue_url.clone(),
            max_number_of_messages: Some(batch_size),
            wait_time_seconds: Some(0),
            message_system_attribute_names: vec!["All".to_owned()],
            ..Default::default()
        })
        .await
    else {
        return;
    };
    if received.messages.is_empty() {
        return;
    }

    if !apply_lambda_chaos(faults, &esm.function_arn).await {
        let _ = lambda.esm_store().update(&esm.uuid, |rec| {
            "PROBLEM: TooManyRequestsException (simulated LambdaThrottle429)"
                .clone_into(&mut rec.last_processing_result);
        });
        return;
    }

    let records: Vec<serde_json::Value> = received
        .messages
        .iter()
        .map(|msg| {
            serde_json::json!({
                "messageId": msg.message_id.as_deref().unwrap_or(""),
                "receiptHandle": msg.receipt_handle.as_deref().unwrap_or(""),
                "body": msg.body.as_deref().unwrap_or(""),
                "attributes": msg.attributes,
                "md5OfBody": msg.md5_of_body.as_deref().unwrap_or(""),
                "eventSource": "aws:sqs",
                "eventSourceARN": esm.event_source_arn,
                "awsRegion": "us-east-1",
            })
        })
        .collect();
    let payload = serde_json::json!({ "Records": records }).to_string();

    match lambda
        .invoke(
            &esm.function_arn,
            None,
            payload.as_bytes(),
            InvokeKind::RequestResponse,
        )
        .await
    {
        Ok(rustack_lambda_core::provider::InvokeOutcome::Sync(outcome))
            if outcome.function_error.is_none() =>
        {
            let failed_ids = if reports_batch_failures(esm) {
                parse_batch_failures(&outcome.payload).unwrap_or_default()
            } else {
                HashSet::new()
            };
            for msg in &received.messages {
                let id = msg.message_id.as_deref().unwrap_or("");
                if failed_ids.contains(id) {
                    continue;
                }
                if let Some(ref handle) = msg.receipt_handle {
                    let _ = sqs
                        .delete_message(rustack_sqs_model::input::DeleteMessageInput {
                            queue_url: queue_url.clone(),
                            receipt_handle: handle.clone(),
                        })
                        .await;
                }
            }
            let _ = lambda.esm_store().update(&esm.uuid, |rec| {
                "OK".clone_into(&mut rec.last_processing_result);
            });
            debug!(uuid = %esm.uuid, delivered = received.messages.len(), "SQS ESM batch processed");
        }
        Ok(rustack_lambda_core::provider::InvokeOutcome::Sync(outcome)) => {
            let reason = outcome
                .function_error
                .unwrap_or_else(|| "FunctionError".to_owned());
            let _ = lambda.esm_store().update(&esm.uuid, |rec| {
                rec.last_processing_result = format!("PROBLEM: {reason}");
            });
            warn!(uuid = %esm.uuid, %reason, "SQS ESM Lambda invocation returned function error");
        }
        Ok(_) => {}
        Err(err) => {
            let _ = lambda.esm_store().update(&esm.uuid, |rec| {
                rec.last_processing_result = format!("PROBLEM: {err}");
            });
            warn!(uuid = %esm.uuid, error = %err, "SQS ESM Lambda invocation failed");
        }
    }
}

#[cfg(feature = "dynamodbstreams")]
async fn poll_ddb_stream_esm(
    lambda: &RustackLambda,
    store: &rustack_dynamodbstreams_core::storage::StreamStore,
    esm: &EventSourceMappingRecord,
    cursors: &mut HashMap<String, u64>,
    faults: &FaultRegistry,
) {
    let start_seq = if let Some(&cursor) = cursors.get(&esm.uuid) {
        cursor
    } else {
        let init = if esm.starting_position.as_deref() == Some("LATEST") {
            store.latest_sequence(&esm.event_source_arn).unwrap_or(0)
        } else {
            0
        };
        cursors.insert(esm.uuid.clone(), init);
        init
    };

    let limit = usize::try_from(esm.batch_size.clamp(1, 1000)).unwrap_or(100);
    let Some((records, next_seq)) =
        store.read_records_from(&esm.event_source_arn, start_seq, limit)
    else {
        return;
    };
    if records.is_empty() {
        return;
    }

    if !apply_lambda_chaos(faults, &esm.function_arn).await {
        let _ = lambda.esm_store().update(&esm.uuid, |rec| {
            "PROBLEM: TooManyRequestsException (simulated LambdaThrottle429)"
                .clone_into(&mut rec.last_processing_result);
        });
        return;
    }

    let ok = deliver_stream_batch(lambda, esm, &records).await;
    if ok {
        cursors.insert(esm.uuid.clone(), next_seq);
        let _ = lambda.esm_store().update(&esm.uuid, |rec| {
            "OK".clone_into(&mut rec.last_processing_result);
        });
    } else if esm.bisect_batch_on_function_error == Some(true) && records.len() > 1 {
        let mid = records.len() / 2;
        let left_ok = deliver_stream_batch(lambda, esm, &records[..mid]).await;
        if left_ok {
            let right_ok = deliver_stream_batch(lambda, esm, &records[mid..]).await;
            if right_ok {
                cursors.insert(esm.uuid.clone(), next_seq);
            } else {
                cursors.insert(esm.uuid.clone(), start_seq + mid as u64);
            }
        }
    }
}

#[cfg(feature = "dynamodbstreams")]
async fn deliver_stream_batch(
    lambda: &RustackLambda,
    esm: &EventSourceMappingRecord,
    records: &[rustack_dynamodbstreams_core::storage::StreamChangeRecord],
) -> bool {
    let payload = serde_json::json!({ "Records": records }).to_string();
    match lambda
        .invoke(
            &esm.function_arn,
            None,
            payload.as_bytes(),
            InvokeKind::RequestResponse,
        )
        .await
    {
        Ok(rustack_lambda_core::provider::InvokeOutcome::Sync(outcome))
            if outcome.function_error.is_none() =>
        {
            if reports_batch_failures(esm)
                && parse_batch_failures(&outcome.payload).is_some_and(|f| !f.is_empty())
            {
                return false;
            }
            true
        }
        Ok(rustack_lambda_core::provider::InvokeOutcome::Sync(outcome)) => {
            let reason = outcome
                .function_error
                .unwrap_or_else(|| "FunctionError".to_owned());
            let _ = lambda.esm_store().update(&esm.uuid, |rec| {
                rec.last_processing_result = format!("PROBLEM: {reason}");
            });
            false
        }
        Ok(_) => true,
        Err(err) => {
            let _ = lambda.esm_store().update(&esm.uuid, |rec| {
                rec.last_processing_result = format!("PROBLEM: {err}");
            });
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_parse_report_batch_item_failures_payload() {
        let raw =
            br#"{"batchItemFailures":[{"itemIdentifier":"msg-2"},{"itemIdentifier":"msg-5"}]}"#;
        let failed = parse_batch_failures(raw).unwrap();
        assert!(failed.contains("msg-2"));
        assert!(failed.contains("msg-5"));
        assert!(!failed.contains("msg-1"));
    }
}
