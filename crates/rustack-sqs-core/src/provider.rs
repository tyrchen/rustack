//! Main SQS provider implementing all operations.
//!
//! Acts as the queue manager that owns all queue actors, creating and
//! destroying them as queues are created and deleted.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use dashmap::DashMap;
use rustack_sqs_model::{
    error::SqsError,
    input::{
        AddPermissionInput, CancelMessageMoveTaskInput, ChangeMessageVisibilityBatchInput,
        ChangeMessageVisibilityInput, CreateQueueInput, DeleteMessageBatchInput,
        DeleteMessageInput, DeleteQueueInput, GetQueueAttributesInput, GetQueueUrlInput,
        ListDeadLetterSourceQueuesInput, ListMessageMoveTasksInput, ListQueueTagsInput,
        ListQueuesInput, PurgeQueueInput, ReceiveMessageInput, RemovePermissionInput,
        SendMessageBatchInput, SendMessageInput, SetQueueAttributesInput,
        StartMessageMoveTaskInput, TagQueueInput, UntagQueueInput,
    },
    output::{
        AddPermissionOutput, CancelMessageMoveTaskOutput, ChangeMessageVisibilityBatchOutput,
        ChangeMessageVisibilityOutput, CreateQueueOutput, DeleteMessageBatchOutput,
        DeleteMessageOutput, DeleteQueueOutput, GetQueueAttributesOutput, GetQueueUrlOutput,
        ListDeadLetterSourceQueuesOutput, ListMessageMoveTasksOutput, ListQueueTagsOutput,
        ListQueuesOutput, PurgeQueueOutput, ReceiveMessageOutput, RemovePermissionOutput,
        SendMessageBatchOutput, SendMessageOutput, SetQueueAttributesOutput,
        StartMessageMoveTaskOutput, TagQueueOutput, UntagQueueOutput,
    },
};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};

use crate::{
    config::SqsConfig,
    message::now_epoch_seconds,
    queue::{
        actor::{QueueActor, QueueHandle, QueueMetadata},
        attributes::QueueAttributes,
        url::{extract_queue_name, queue_arn, queue_url},
    },
};

#[cfg(test)]
#[path = "redrive_tests.rs"]
mod redrive_tests;

/// Live state of an asynchronous DLQ message move task (`StartMessageMoveTask`).
#[derive(Debug)]
struct MoveTaskRecord {
    task_handle: String,
    source_arn: String,
    destination_arn: Option<String>,
    max_per_second: Option<i32>,
    moved: Arc<std::sync::atomic::AtomicI64>,
    to_move: i64,
    status: Arc<parking_lot::RwLock<String>>,
    failure_reason: Arc<parking_lot::RwLock<Option<String>>>,
    started_timestamp: i64,
    cancel: Arc<AtomicBool>,
}

/// Main SQS provider. Acts as the queue manager that owns all queue actors.
#[derive(Debug)]
pub struct RustackSqs {
    /// Queue registry: queue_name -> QueueHandle.
    queues: Arc<DashMap<String, Arc<QueueHandle>>>,
    /// Mirrored SQS resource policies (`queue_name -> Policy JSON`) for lock-free
    /// synchronous IAM resource-policy resolution.
    queue_policies: Arc<DashMap<String, String>>,
    /// Active and historical DLQ message move tasks keyed by `task_handle`.
    move_tasks: Arc<DashMap<String, Arc<MoveTaskRecord>>>,
    /// Configuration.
    config: Arc<SqsConfig>,
    faults: Arc<rustack_core::faults::FaultRegistry>,
    quiescing: AtomicBool,
}

/// Summary entry for the Data Browser (`GET /_rustack/browse/sqs`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SqsQueueBrowseEntry {
    /// Queue name.
    pub name: String,
    /// Queue URL.
    pub url: String,
    /// Queue ARN.
    pub arn: String,
    /// Whether this is a FIFO queue.
    pub is_fifo: bool,
    /// Approximate visible messages.
    pub approximate_messages: u64,
    /// Approximate in-flight messages.
    pub approximate_not_visible: u64,
    /// Approximate delayed messages.
    pub approximate_delayed: u64,
}

/// Serializable SQS provider snapshot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqsSnapshot {
    /// Queues.
    pub queues: Vec<SqsQueueSnapshot>,
}

/// Serializable SQS queue snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqsQueueSnapshot {
    /// Queue name.
    pub name: String,
    /// Settable queue attributes.
    pub attributes: HashMap<String, String>,
    /// Queue tags.
    pub tags: HashMap<String, String>,
}

impl RustackSqs {
    /// Create a new SQS provider.
    #[must_use]
    pub fn new(config: SqsConfig) -> Self {
        Self {
            queues: Arc::new(DashMap::new()),
            queue_policies: Arc::new(DashMap::new()),
            move_tasks: Arc::new(DashMap::new()),
            config: Arc::new(config),
            faults: Arc::new(rustack_core::faults::FaultRegistry::default()),
            quiescing: AtomicBool::new(false),
        }
    }

    /// Attach a shared [`rustack_core::faults::FaultRegistry`] for semantic SQS
    /// chaos injection (such as `SqsReorder` on standard queues).
    pub fn set_faults(&mut self, faults: Arc<rustack_core::faults::FaultRegistry>) {
        self.faults = faults;
    }

    /// Clear all in-memory queues, resource policies, and move tasks (used by
    /// `/_rustack/admin/reset`).
    pub fn reset(&self) {
        self.queues.clear();
        self.queue_policies.clear();
        self.move_tasks.clear();
    }

    /// Delete all SQS queues whose name begins with `prefix` (namespace cleanup).
    #[must_use]
    pub fn delete_namespace_prefix(&self, prefix: &str) -> usize {
        let keys: Vec<String> = self
            .queues
            .iter()
            .filter(|e| e.key().starts_with(prefix))
            .map(|e| e.key().clone())
            .collect();
        let count = keys.len();
        for key in keys {
            self.queues.remove(&key);
            self.queue_policies.remove(&key);
        }
        count
    }

    /// Synchronously look up the raw JSON `Policy` attribute for a queue by name
    /// (used by live IAM resource-policy evaluation).
    #[must_use]
    pub fn queue_policy(&self, queue_name: &str) -> Option<String> {
        self.queue_policies
            .get(queue_name)
            .map(|entry| entry.value().clone())
    }

    /// Return live summaries (name, ARN, URL, depth counters) for all queues.
    pub async fn browse_queues(&self) -> Vec<SqsQueueBrowseEntry> {
        let handles: Vec<Arc<QueueHandle>> =
            self.queues.iter().map(|e| Arc::clone(e.value())).collect();
        let mut out = Vec::with_capacity(handles.len());
        for handle in handles {
            let attrs = handle
                .get_attributes(vec!["All".to_owned()])
                .await
                .unwrap_or_default();
            let parse_u64 = |k: &str| {
                attrs
                    .get(k)
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0)
            };
            out.push(SqsQueueBrowseEntry {
                name: handle.metadata.name.clone(),
                url: handle.metadata.url.clone(),
                arn: handle.metadata.arn.clone(),
                is_fifo: handle.metadata.is_fifo,
                approximate_messages: parse_u64("ApproximateNumberOfMessages"),
                approximate_not_visible: parse_u64("ApproximateNumberOfMessagesNotVisible"),
                approximate_delayed: parse_u64("ApproximateNumberOfMessagesDelayed"),
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Whether the provider and every currently registered queue actor are healthy.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        !self.quiescing.load(Ordering::Acquire)
            && self.queues.iter().all(|queue| {
                !queue.shutdown.load(Ordering::Acquire)
                    && !queue.sender.is_closed()
                    && queue.completion.borrow().is_none()
                    && queue.completion.has_changed().is_ok()
            })
    }

    /// Resolve an exact local-account/region SQS ARN to its configured queue URL.
    ///
    /// # Errors
    /// Rejects malformed, foreign-account, foreign-region and unsupported ARNs.
    pub fn queue_url_for_arn(&self, arn: &str) -> Result<String, SqsError> {
        let parts: Vec<_> = arn.split(':').collect();
        let ["arn", "aws", "sqs", region, account, name] = parts.as_slice() else {
            return Err(SqsError::invalid_parameter_value(
                "Expected an SQS queue ARN",
            ));
        };
        if *region != self.config.default_region || *account != self.config.account_id {
            return Err(SqsError::invalid_parameter_value(
                "SQS queue ARN must use the local account and region",
            ));
        }
        validate_queue_name(name)?;
        let host = if self.config.host.contains(':') && !self.config.host.starts_with('[') {
            format!("[{}]", self.config.host)
        } else {
            self.config.host.clone()
        };
        Ok(queue_url(&host, self.config.port, account, name))
    }

    /// Resolve a queue name from a queue URL.
    fn resolve_queue_name(queue_url_str: &str) -> Result<String, SqsError> {
        extract_queue_name(queue_url_str)
            .map(String::from)
            .ok_or_else(|| {
                SqsError::non_existent_queue(format!(
                    "The specified queue does not exist for this wsdl version. QueueUrl: \
                     {queue_url_str}"
                ))
            })
    }

    /// Get an owned queue handle by URL.
    fn get_queue(&self, queue_url_str: &str) -> Result<Arc<QueueHandle>, SqsError> {
        let name = Self::resolve_queue_name(queue_url_str)?;
        self.queues
            .get(&name)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| {
                SqsError::non_existent_queue(
                    "The specified queue does not exist for this wsdl version.",
                )
            })
    }

    /// Export all SQS queue resources in deterministic order.
    ///
    /// # Errors
    ///
    /// Returns an error if a queue actor cannot provide attributes or tags.
    pub async fn export_snapshot(&self) -> Result<SqsSnapshot, SqsError> {
        let mut names: Vec<String> = self
            .queues
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        names.sort();

        let mut queues = Vec::with_capacity(names.len());
        for name in names {
            let Some(handle) = self
                .queues
                .get(&name)
                .map(|entry| Arc::clone(entry.value()))
            else {
                continue;
            };
            let attributes = handle
                .get_attributes(settable_attribute_names())
                .await?
                .into_iter()
                .filter(|(key, _)| is_settable_attribute(key))
                .collect();
            let tags = handle.get_tags().await?;
            queues.push(SqsQueueSnapshot {
                name,
                attributes,
                tags,
            });
        }

        Ok(SqsSnapshot { queues })
    }

    /// Replace all SQS queues from a snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if a queue cannot be recreated.
    pub async fn import_snapshot(&self, snapshot: SqsSnapshot) -> Result<(), SqsError> {
        self.shutdown_all().await;
        for queue in snapshot.queues {
            self.create_queue(CreateQueueInput {
                queue_name: queue.name,
                attributes: queue.attributes,
                tags: queue.tags,
            })
            .await?;
        }
        self.quiescing.store(false, Ordering::Release);
        Ok(())
    }

    /// Quiesce DLQ handoffs without deleting queues or messages.
    ///
    /// # Errors
    /// Returns an error if an actor cannot acknowledge its consistency barrier.
    pub async fn quiesce(&self) -> Result<(), SqsError> {
        self.quiescing.store(true, Ordering::Release);
        let handles: Vec<_> = self
            .queues
            .iter()
            .map(|entry| Arc::clone(entry.value()))
            .collect();
        for handle in handles {
            handle.quiesce().await?;
        }
        Ok(())
    }

    /// Shut down all queue actors and clear the registry.
    pub async fn shutdown_all(&self) {
        self.quiescing.store(true, Ordering::Release);
        let handles: Vec<Arc<QueueHandle>> = self
            .queues
            .iter()
            .map(|entry| Arc::clone(entry.value()))
            .collect();
        self.queues.clear();
        for handle in handles {
            handle.shutdown().await;
        }
    }

    // ---- Queue Management Operations ----

    /// Handle `CreateQueue`.
    pub async fn create_queue(
        &self,
        input: CreateQueueInput,
    ) -> Result<CreateQueueOutput, SqsError> {
        let queue_name = &input.queue_name;

        // Validate queue name: 1-80 chars, alphanumeric + hyphens + underscores.
        validate_queue_name(queue_name)?;

        // Not a file extension - this is an AWS SQS FIFO queue naming convention.
        #[allow(clippy::case_sensitive_file_extension_comparisons)]
        let is_fifo = queue_name.ends_with(".fifo");

        // Check if FifoQueue attribute is consistent with name.
        if let Some(fifo_attr) = input.attributes.get("FifoQueue") {
            if fifo_attr == "true" && !is_fifo {
                return Err(SqsError::invalid_parameter_value(
                    "The queue name must end with the .fifo suffix for FIFO queues.",
                ));
            }
            if fifo_attr != "true" && is_fifo {
                return Err(SqsError::invalid_parameter_value(
                    "The queue name for a FIFO queue must end with the .fifo suffix.",
                ));
            }
        }

        // Idempotent create: if queue exists with same attributes, return existing URL.
        // If attributes differ, return QueueAlreadyExists.
        if let Some(existing) = self
            .queues
            .get(queue_name)
            .map(|entry| Arc::clone(entry.value()))
        {
            if !input.attributes.is_empty() {
                let existing_attrs = existing
                    .get_attributes(vec!["All".to_owned()])
                    .await
                    .unwrap_or_default();

                // Check each requested attribute against the existing queue's attributes.
                for (key, value) in &input.attributes {
                    // Skip FifoQueue since it's validated by name convention.
                    if key == "FifoQueue" {
                        continue;
                    }
                    if let Some(existing_value) = existing_attrs.get(key) {
                        if existing_value != value {
                            return Err(SqsError::queue_already_exists(format!(
                                "A queue already exists with the same name and a different value \
                                 for attribute {key}."
                            )));
                        }
                    }
                }
            }
            return Ok(CreateQueueOutput {
                queue_url: Some(existing.metadata.url.clone()),
            });
        }

        let attributes = QueueAttributes::from_map(&input.attributes, is_fifo)?;
        let url = queue_url(
            &self.config.host,
            self.config.port,
            &self.config.account_id,
            queue_name,
        );
        let arn = queue_arn(
            &self.config.default_region,
            &self.config.account_id,
            queue_name,
        );

        // Spawn queue actor.
        let (sender, receiver) = mpsc::channel(256);
        let now = now_epoch_seconds();

        let initial_policy = attributes.policy.clone();
        let actor = QueueActor::new(
            queue_name.clone(),
            arn.clone(),
            is_fifo,
            attributes,
            receiver,
            input.tags,
            self.config.account_id.clone(),
            now,
        )
        .with_routes(Arc::downgrade(&self.queues));
        let (finished, completion) = watch::channel(None);
        // One supervisor per queue observes actor panics and makes shutdown joinable.
        tokio::spawn(async move {
            let result = tokio::spawn(actor.run()).await;
            if let Err(error) = &result {
                tracing::error!(error = %error, "SQS queue actor failed");
            }
            let _ = finished.send(Some(result.is_ok()));
        });

        let handle = Arc::new(QueueHandle {
            sender,
            metadata: QueueMetadata {
                name: queue_name.clone(),
                url: url.clone(),
                arn,
                is_fifo,
                created_at: now,
            },
            completion,
            shutdown: Arc::new(AtomicBool::new(false)),
        });

        if let Some(policy) = initial_policy {
            self.queue_policies.insert(queue_name.clone(), policy);
        }
        self.queues.insert(queue_name.clone(), handle);
        tracing::info!(queue = %queue_name, "created SQS queue");

        Ok(CreateQueueOutput {
            queue_url: Some(url),
        })
    }

    /// Handle `DeleteQueue`.
    pub async fn delete_queue(
        &self,
        input: DeleteQueueInput,
    ) -> Result<DeleteQueueOutput, SqsError> {
        let name = Self::resolve_queue_name(&input.queue_url)?;
        self.queue_policies.remove(&name);
        if let Some((_, handle)) = self.queues.remove(&name) {
            handle.shutdown().await;
            tracing::info!(queue = %name, "deleted SQS queue");
        }
        // AWS doesn't error if queue doesn't exist for delete.
        Ok(DeleteQueueOutput {})
    }

    /// Handle `GetQueueUrl`.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "Keep the provider API lazy and awaitable like the async handler interface"
    )]
    pub async fn get_queue_url(
        &self,
        input: GetQueueUrlInput,
    ) -> Result<GetQueueUrlOutput, SqsError> {
        let handle = self.queues.get(&input.queue_name).ok_or_else(|| {
            SqsError::non_existent_queue(
                "The specified queue does not exist for this wsdl version.",
            )
        })?;
        Ok(GetQueueUrlOutput {
            queue_url: Some(handle.metadata.url.clone()),
        })
    }

    /// Handle `ListQueues`.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "Keep the provider API lazy and awaitable like the async handler interface"
    )]
    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
    // max_results clamped to 1..=1000, always positive and fits in usize.
    pub async fn list_queues(&self, input: ListQueuesInput) -> Result<ListQueuesOutput, SqsError> {
        let max_results = input.max_results.unwrap_or(1000).clamp(1, 1000) as usize;

        let mut urls: Vec<String> = self
            .queues
            .iter()
            .filter(|entry| {
                if let Some(ref prefix) = input.queue_name_prefix {
                    entry.key().starts_with(prefix.as_str())
                } else {
                    true
                }
            })
            .map(|entry| entry.value().metadata.url.clone())
            .collect();

        urls.sort();

        // Simple pagination using NextToken as offset index.
        let start = input
            .next_token
            .as_ref()
            .and_then(|t| t.parse::<usize>().ok())
            .unwrap_or(0);

        let page: Vec<String> = urls.into_iter().skip(start).take(max_results).collect();
        let next_token = if start + max_results < self.queues.len() {
            Some((start + max_results).to_string())
        } else {
            None
        };

        Ok(ListQueuesOutput {
            queue_urls: page,
            next_token,
        })
    }

    /// Handle `GetQueueAttributes`.
    pub async fn get_queue_attributes(
        &self,
        input: GetQueueAttributesInput,
    ) -> Result<GetQueueAttributesOutput, SqsError> {
        let handle = self.get_queue(&input.queue_url)?;
        let attrs = handle.get_attributes(input.attribute_names).await?;
        Ok(GetQueueAttributesOutput { attributes: attrs })
    }

    /// Handle `SetQueueAttributes`.
    pub async fn set_queue_attributes(
        &self,
        input: SetQueueAttributesInput,
    ) -> Result<SetQueueAttributesOutput, SqsError> {
        let name = Self::resolve_queue_name(&input.queue_url)?;
        let policy_update = input.attributes.get("Policy").cloned();
        let handle = self.get_queue(&input.queue_url)?;
        handle.set_attributes(input.attributes).await?;
        if let Some(policy) = policy_update {
            if policy.trim().is_empty() {
                self.queue_policies.remove(&name);
            } else {
                self.queue_policies.insert(name, policy);
            }
        }
        Ok(SetQueueAttributesOutput {})
    }

    // ---- Message Operations ----

    /// Handle `SendMessage`.
    pub async fn send_message(
        &self,
        input: SendMessageInput,
    ) -> Result<SendMessageOutput, SqsError> {
        let handle = self.get_queue(&input.queue_url)?;
        handle.send_message(input).await
    }

    /// Handle `ReceiveMessage`.
    pub async fn receive_message(
        &self,
        mut input: ReceiveMessageInput,
    ) -> Result<ReceiveMessageOutput, SqsError> {
        let handle = self.get_queue(&input.queue_url)?;
        if self
            .faults
            .evaluate_sqs_lease_expiry_race(&handle.metadata.name)
        {
            input.visibility_timeout = Some(0);
        }
        let mut output = handle.receive_message(input).await?;
        if !handle.metadata.is_fifo
            && output.messages.len() >= 2
            && self.faults.evaluate_sqs_reorder(&handle.metadata.name)
        {
            output.messages.reverse();
        }
        if let Some(first) = output.messages.first_mut()
            && let Some(corrupt) = self
                .faults
                .evaluate_poison_pill("sqs", Some(&handle.metadata.name))
        {
            first.body = Some(corrupt);
        }
        Ok(output)
    }

    /// Handle `DeleteMessage`.
    pub async fn delete_message(
        &self,
        input: DeleteMessageInput,
    ) -> Result<DeleteMessageOutput, SqsError> {
        let handle = self.get_queue(&input.queue_url)?;
        handle.delete_message(input.receipt_handle).await?;
        Ok(DeleteMessageOutput {})
    }

    /// Handle `PurgeQueue`.
    pub async fn purge_queue(&self, input: PurgeQueueInput) -> Result<PurgeQueueOutput, SqsError> {
        let handle = self.get_queue(&input.queue_url)?;
        handle.purge().await?;
        Ok(PurgeQueueOutput {})
    }

    /// Handle `ChangeMessageVisibility`.
    pub async fn change_message_visibility(
        &self,
        input: ChangeMessageVisibilityInput,
    ) -> Result<ChangeMessageVisibilityOutput, SqsError> {
        let handle = self.get_queue(&input.queue_url)?;
        handle
            .change_visibility(input.receipt_handle, input.visibility_timeout)
            .await?;
        Ok(ChangeMessageVisibilityOutput {})
    }

    // ---- Batch Operations ----

    /// Handle `SendMessageBatch`.
    pub async fn send_message_batch(
        &self,
        input: SendMessageBatchInput,
    ) -> Result<SendMessageBatchOutput, SqsError> {
        validate_batch_entries(
            &input
                .entries
                .iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>(),
        )?;

        if rustack_core::settings::is_strict_aws() {
            const MAX_BATCH_TOTAL_BYTES: usize = 262_144;
            let total_bytes: usize = input.entries.iter().map(|e| e.message_body.len()).sum();
            if total_bytes > MAX_BATCH_TOTAL_BYTES {
                return Err(SqsError::new(
                    rustack_sqs_model::error::SqsErrorCode::BatchRequestTooLong,
                    format!(
                        "Batch requests cannot be longer than {MAX_BATCH_TOTAL_BYTES} bytes. You \
                         have sent {total_bytes} bytes."
                    ),
                ));
            }
        }

        let handle = self.get_queue(&input.queue_url)?;
        let mut successful = Vec::new();
        let mut failed = Vec::new();

        for entry in input.entries {
            let send_input = SendMessageInput {
                queue_url: input.queue_url.clone(),
                message_body: entry.message_body,
                delay_seconds: entry.delay_seconds,
                message_deduplication_id: entry.message_deduplication_id,
                message_group_id: entry.message_group_id,
                message_attributes: entry.message_attributes,
                message_system_attributes: entry.message_system_attributes,
            };
            match handle.send_message(send_input).await {
                Ok(output) => {
                    successful.push(rustack_sqs_model::types::SendMessageBatchResultEntry {
                        id: entry.id,
                        message_id: output.message_id.unwrap_or_default(),
                        md5_of_message_body: output.md5_of_message_body.unwrap_or_default(),
                        md5_of_message_attributes: output.md5_of_message_attributes,
                        sequence_number: output.sequence_number,
                    });
                }
                Err(err) => {
                    failed.push(rustack_sqs_model::types::BatchResultErrorEntry {
                        id: entry.id,
                        sender_fault: err.code.is_sender_fault(),
                        code: err.code.error_type().to_owned(),
                        message: Some(err.message),
                    });
                }
            }
        }

        Ok(SendMessageBatchOutput { successful, failed })
    }

    /// Handle `DeleteMessageBatch`.
    pub async fn delete_message_batch(
        &self,
        input: DeleteMessageBatchInput,
    ) -> Result<DeleteMessageBatchOutput, SqsError> {
        validate_batch_entries(
            &input
                .entries
                .iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>(),
        )?;

        let handle = self.get_queue(&input.queue_url)?;
        let mut successful = Vec::new();
        let mut failed = Vec::new();

        for entry in input.entries {
            match handle.delete_message(entry.receipt_handle).await {
                Ok(()) => {
                    successful.push(rustack_sqs_model::types::DeleteMessageBatchResultEntry {
                        id: entry.id,
                    });
                }
                Err(err) => {
                    failed.push(rustack_sqs_model::types::BatchResultErrorEntry {
                        id: entry.id,
                        sender_fault: err.code.is_sender_fault(),
                        code: err.code.error_type().to_owned(),
                        message: Some(err.message),
                    });
                }
            }
        }

        Ok(DeleteMessageBatchOutput { successful, failed })
    }

    /// Handle `ChangeMessageVisibilityBatch`.
    pub async fn change_message_visibility_batch(
        &self,
        input: ChangeMessageVisibilityBatchInput,
    ) -> Result<ChangeMessageVisibilityBatchOutput, SqsError> {
        validate_batch_entries(
            &input
                .entries
                .iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>(),
        )?;

        let handle = self.get_queue(&input.queue_url)?;
        let mut successful = Vec::new();
        let mut failed = Vec::new();

        for entry in input.entries {
            match handle
                .change_visibility(entry.receipt_handle, entry.visibility_timeout)
                .await
            {
                Ok(()) => {
                    successful.push(
                        rustack_sqs_model::types::ChangeMessageVisibilityBatchResultEntry {
                            id: entry.id,
                        },
                    );
                }
                Err(err) => {
                    failed.push(rustack_sqs_model::types::BatchResultErrorEntry {
                        id: entry.id,
                        sender_fault: err.code.is_sender_fault(),
                        code: err.code.error_type().to_owned(),
                        message: Some(err.message),
                    });
                }
            }
        }

        Ok(ChangeMessageVisibilityBatchOutput { successful, failed })
    }

    // ---- Tag Operations ----

    /// Handle `TagQueue`.
    pub async fn tag_queue(&self, input: TagQueueInput) -> Result<TagQueueOutput, SqsError> {
        let handle = self.get_queue(&input.queue_url)?;
        handle.set_tags(input.tags).await?;
        Ok(TagQueueOutput {})
    }

    /// Handle `UntagQueue`.
    pub async fn untag_queue(&self, input: UntagQueueInput) -> Result<UntagQueueOutput, SqsError> {
        let handle = self.get_queue(&input.queue_url)?;
        handle.remove_tags(input.tag_keys).await?;
        Ok(UntagQueueOutput {})
    }

    /// Handle `ListQueueTags`.
    pub async fn list_queue_tags(
        &self,
        input: ListQueueTagsInput,
    ) -> Result<ListQueueTagsOutput, SqsError> {
        let handle = self.get_queue(&input.queue_url)?;
        let tags = handle.get_tags().await?;
        Ok(ListQueueTagsOutput { tags })
    }

    // ---- DLQ Operations ----

    /// Handle `ListDeadLetterSourceQueues`.
    pub async fn list_dead_letter_source_queues(
        &self,
        input: ListDeadLetterSourceQueuesInput,
    ) -> Result<ListDeadLetterSourceQueuesOutput, SqsError> {
        let target_handle = self.get_queue(&input.queue_url)?;
        let target_arn = target_handle.metadata.arn.clone();

        let source_handles: Vec<_> = self
            .queues
            .iter()
            .map(|entry| Arc::clone(entry.value()))
            .collect();
        let mut source_urls = Vec::new();
        for handle in source_handles {
            let attrs: Result<HashMap<String, String>, SqsError> = handle
                .get_attributes(vec!["RedrivePolicy".to_owned()])
                .await;
            if let Ok(attrs) = attrs {
                if let Some(policy_json) = attrs.get("RedrivePolicy") {
                    if let Ok(policy) =
                        serde_json::from_str::<rustack_sqs_model::types::RedrivePolicy>(policy_json)
                    {
                        if policy.dead_letter_target_arn == target_arn {
                            source_urls.push(handle.metadata.url.clone());
                        }
                    }
                }
            }
        }

        Ok(ListDeadLetterSourceQueuesOutput {
            queue_urls: source_urls,
            next_token: None,
        })
    }

    // ---- Permission Operations ----

    /// Handle `AddPermission`.
    pub async fn add_permission(
        &self,
        input: AddPermissionInput,
    ) -> Result<AddPermissionOutput, SqsError> {
        if input.label.is_empty() || input.label.len() > 80 {
            return Err(SqsError::invalid_parameter_value(
                "Value for parameter Label is invalid. Reason: Must be 1-80 characters.",
            ));
        }
        if input.aws_account_ids.is_empty() || input.actions.is_empty() {
            return Err(SqsError::invalid_parameter_value(
                "AWSAccountIds and Actions must not be empty.",
            ));
        }

        let handle = self.get_queue(&input.queue_url)?;
        let queue_arn = handle.metadata.arn.clone();
        let mut attrs: HashMap<String, String> =
            handle.get_attributes(vec!["Policy".to_owned()]).await?;

        let mut doc: serde_json::Value = attrs
            .remove("Policy")
            .filter(|s| !s.trim().is_empty())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| {
                serde_json::json!({
                    "Version": "2012-10-17",
                    "Id": format!("{queue_arn}/SQSDefaultPolicy"),
                    "Statement": []
                })
            });

        let statements = doc
            .as_object_mut()
            .and_then(|obj| {
                obj.entry("Statement")
                    .or_insert_with(|| serde_json::Value::Array(Vec::new()))
                    .as_array_mut()
            })
            .ok_or_else(|| SqsError::invalid_parameter_value("Invalid queue Policy document."))?;

        if statements
            .iter()
            .any(|s| s.get("Sid").and_then(serde_json::Value::as_str) == Some(input.label.as_str()))
        {
            return Err(SqsError::invalid_parameter_value(format!(
                "Value {} for parameter Label is invalid. Reason: Already exists.",
                input.label
            )));
        }

        let principals: Vec<serde_json::Value> = input
            .aws_account_ids
            .iter()
            .map(|id| {
                if id == "*" || id.starts_with("arn:") {
                    serde_json::Value::String(id.clone())
                } else {
                    serde_json::Value::String(format!("arn:aws:iam::{id}:root"))
                }
            })
            .collect();
        let principal_val = if principals.len() == 1 {
            principals
                .into_iter()
                .next()
                .unwrap_or(serde_json::Value::Null)
        } else {
            serde_json::Value::Array(principals)
        };

        let actions: Vec<serde_json::Value> = input
            .actions
            .iter()
            .map(|a| {
                let normalized = if a == "*" {
                    "SQS:*".to_owned()
                } else if a.contains(':') {
                    a.clone()
                } else {
                    format!("SQS:{a}")
                };
                serde_json::Value::String(normalized)
            })
            .collect();
        let action_val = if actions.len() == 1 {
            actions
                .into_iter()
                .next()
                .unwrap_or(serde_json::Value::Null)
        } else {
            serde_json::Value::Array(actions)
        };

        statements.push(serde_json::json!({
            "Sid": input.label,
            "Effect": "Allow",
            "Principal": { "AWS": principal_val },
            "Action": action_val,
            "Resource": queue_arn,
        }));

        let serialized = serde_json::to_string(&doc).map_err(|e| {
            SqsError::invalid_parameter_value(format!("Failed to serialize policy: {e}"))
        })?;
        let mut update = HashMap::new();
        update.insert("Policy".to_owned(), serialized);
        handle.set_attributes(update).await?;
        Ok(AddPermissionOutput {})
    }

    /// Handle `RemovePermission`.
    pub async fn remove_permission(
        &self,
        input: RemovePermissionInput,
    ) -> Result<RemovePermissionOutput, SqsError> {
        let handle = self.get_queue(&input.queue_url)?;
        let mut attrs: HashMap<String, String> =
            handle.get_attributes(vec!["Policy".to_owned()]).await?;
        let raw = attrs.remove("Policy").unwrap_or_default();
        let mut doc: serde_json::Value = serde_json::from_str(&raw).map_err(|_| {
            SqsError::invalid_parameter_value(format!(
                "Value {} for parameter Label is invalid. Reason: can't find label on queue.",
                input.label
            ))
        })?;
        let statements = doc
            .get_mut("Statement")
            .and_then(serde_json::Value::as_array_mut)
            .ok_or_else(|| {
                SqsError::invalid_parameter_value(format!(
                    "Value {} for parameter Label is invalid. Reason: can't find label on queue.",
                    input.label
                ))
            })?;
        let before = statements.len();
        statements.retain(|s| {
            s.get("Sid").and_then(serde_json::Value::as_str) != Some(input.label.as_str())
        });
        if statements.len() == before {
            return Err(SqsError::invalid_parameter_value(format!(
                "Value {} for parameter Label is invalid. Reason: can't find label on queue.",
                input.label
            )));
        }
        let next_policy = if statements.is_empty() {
            String::new()
        } else {
            serde_json::to_string(&doc).map_err(|e| {
                SqsError::invalid_parameter_value(format!("Failed to serialize policy: {e}"))
            })?
        };
        let mut update = HashMap::new();
        update.insert("Policy".to_owned(), next_policy);
        handle.set_attributes(update).await?;
        Ok(RemovePermissionOutput {})
    }

    // ---- Message Move Task Operations ----

    /// Handle `StartMessageMoveTask` — asynchronously redrives messages from a
    /// source DLQ back to `destination_arn` (or each message's recorded source queue).
    #[allow(clippy::too_many_lines)]
    pub async fn start_message_move_task(
        &self,
        input: StartMessageMoveTaskInput,
    ) -> Result<StartMessageMoveTaskOutput, SqsError> {
        let source_url = self.queue_url_for_arn(&input.source_arn)?;
        let source_handle = self.get_queue(&source_url)?;
        if let Some(ref dest_arn) = input.destination_arn {
            let dest_url = self.queue_url_for_arn(dest_arn)?;
            let _ = self.get_queue(&dest_url)?;
        }

        let attrs = source_handle
            .get_attributes(vec!["ApproximateNumberOfMessages".to_owned()])
            .await?;
        let to_move = attrs
            .get("ApproximateNumberOfMessages")
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0);

        let task_handle = rustack_core::rng::global().next_uuid_v4();
        let moved = Arc::new(std::sync::atomic::AtomicI64::new(0));
        let status = Arc::new(parking_lot::RwLock::new("RUNNING".to_owned()));
        let failure_reason = Arc::new(parking_lot::RwLock::new(None));
        let cancel = Arc::new(AtomicBool::new(false));
        let started_timestamp = rustack_core::clock::global().now_millis();

        let record = Arc::new(MoveTaskRecord {
            task_handle: task_handle.clone(),
            source_arn: input.source_arn.clone(),
            destination_arn: input.destination_arn.clone(),
            max_per_second: input.max_number_of_messages_per_second,
            moved: Arc::clone(&moved),
            to_move,
            status: Arc::clone(&status),
            failure_reason: Arc::clone(&failure_reason),
            started_timestamp,
            cancel: Arc::clone(&cancel),
        });
        self.move_tasks.insert(task_handle.clone(), record);

        let fallback_dest_url = if let Some(ref dest_arn) = input.destination_arn {
            Some(self.queue_url_for_arn(dest_arn)?)
        } else {
            self.list_dead_letter_source_queues(ListDeadLetterSourceQueuesInput {
                queue_url: source_url.clone(),
                max_results: Some(1),
                next_token: None,
            })
            .await
            .ok()
            .and_then(|out| out.queue_urls.into_iter().next())
        };

        let queues = Arc::clone(&self.queues);
        let config = Arc::clone(&self.config);
        let max_per_sec = input.max_number_of_messages_per_second;

        let move_task_fut = async move {
            let mut remaining_budget = to_move.max(1000);
            while remaining_budget > 0 {
                if cancel.load(Ordering::Acquire) {
                    "CANCELLED".clone_into(&mut status.write());
                    return;
                }
                let Ok(received) = source_handle
                    .receive_message(ReceiveMessageInput {
                        queue_url: source_url.clone(),
                        max_number_of_messages: Some(10),
                        wait_time_seconds: Some(0),
                        message_system_attribute_names: vec!["All".to_owned()],
                        message_attribute_names: vec!["All".to_owned()],
                        ..Default::default()
                    })
                    .await
                else {
                    "FAILED".clone_into(&mut status.write());
                    *failure_reason.write() = Some("failed to read from source queue".to_owned());
                    return;
                };
                if received.messages.is_empty() {
                    break;
                }
                for msg in received.messages {
                    if cancel.load(Ordering::Acquire) {
                        "CANCELLED".clone_into(&mut status.write());
                        return;
                    }
                    let target_url = msg
                        .attributes
                        .get("DeadLetterQueueSourceArn")
                        .and_then(|arn| arn.rsplit(':').next())
                        .map(|name| queue_url(&config.host, config.port, &config.account_id, name))
                        .or_else(|| fallback_dest_url.clone());
                    let Some(dest_url) = target_url else {
                        "FAILED".clone_into(&mut status.write());
                        *failure_reason.write() =
                            Some("cannot resolve destination queue for moved message".to_owned());
                        return;
                    };
                    let Some(dest_name) = extract_queue_name(&dest_url) else {
                        continue;
                    };
                    let Some(dest_handle) = queues.get(dest_name).map(|e| Arc::clone(e.value()))
                    else {
                        "FAILED".clone_into(&mut status.write());
                        *failure_reason.write() =
                            Some(format!("destination queue {dest_name} not found"));
                        return;
                    };
                    let send_res = dest_handle
                        .send_message(SendMessageInput {
                            queue_url: dest_url,
                            message_body: msg.body.unwrap_or_default(),
                            message_attributes: msg.message_attributes,
                            message_group_id: msg.attributes.get("MessageGroupId").cloned(),
                            message_deduplication_id: msg
                                .attributes
                                .get("MessageDeduplicationId")
                                .cloned(),
                            ..Default::default()
                        })
                        .await;
                    if let Err(err) = send_res {
                        "FAILED".clone_into(&mut status.write());
                        *failure_reason.write() = Some(err.to_string());
                        return;
                    }
                    if let Some(rh) = msg.receipt_handle {
                        let _ = source_handle.delete_message(rh).await;
                    }
                    moved.fetch_add(1, Ordering::Relaxed);
                    remaining_budget -= 1;
                    if let Some(rps) = max_per_sec
                        && rps > 0
                    {
                        let delay_ms = (1_000 / u64::try_from(rps).unwrap_or(1)).max(1);
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    }
                }
            }
            if cancel.load(Ordering::Acquire) {
                "CANCELLED".clone_into(&mut status.write());
            } else {
                "COMPLETED".clone_into(&mut status.write());
            }
        };

        if max_per_sec.is_some_and(|rps| rps > 0) {
            tokio::spawn(move_task_fut);
        } else {
            move_task_fut.await;
        }

        Ok(StartMessageMoveTaskOutput {
            task_handle: Some(task_handle),
        })
    }

    /// Handle `CancelMessageMoveTask`.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "Keep the provider API lazy and awaitable like the async handler interface"
    )]
    pub async fn cancel_message_move_task(
        &self,
        input: CancelMessageMoveTaskInput,
    ) -> Result<CancelMessageMoveTaskOutput, SqsError> {
        let Some(rec) = self.move_tasks.get(&input.task_handle) else {
            return Err(SqsError::new(
                rustack_sqs_model::error::SqsErrorCode::ResourceNotFoundException,
                format!("Message move task not found: {}", input.task_handle),
            ));
        };
        rec.cancel.store(true, Ordering::Release);
        "CANCELLED".clone_into(&mut rec.status.write());
        Ok(CancelMessageMoveTaskOutput {
            approximate_number_of_messages_moved: Some(rec.moved.load(Ordering::Relaxed)),
        })
    }

    /// Handle `ListMessageMoveTasks`.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "Keep the provider API lazy and awaitable like the async handler interface"
    )]
    pub async fn list_message_move_tasks(
        &self,
        input: ListMessageMoveTasksInput,
    ) -> Result<ListMessageMoveTasksOutput, SqsError> {
        let max_results =
            usize::try_from(input.max_results.unwrap_or(10).clamp(1, 10)).unwrap_or(10);
        let mut results: Vec<rustack_sqs_model::types::ListMessageMoveTasksResultEntry> = self
            .move_tasks
            .iter()
            .filter(|e| e.value().source_arn == input.source_arn)
            .map(|e| {
                let r = e.value();
                rustack_sqs_model::types::ListMessageMoveTasksResultEntry {
                    task_handle: Some(r.task_handle.clone()),
                    source_arn: Some(r.source_arn.clone()),
                    destination_arn: r.destination_arn.clone(),
                    max_number_of_messages_per_second: r.max_per_second,
                    approximate_number_of_messages_moved: Some(r.moved.load(Ordering::Relaxed)),
                    approximate_number_of_messages_to_move: Some(r.to_move),
                    failure_reason: r.failure_reason.read().clone(),
                    status: Some(r.status.read().clone()),
                    started_timestamp: Some(r.started_timestamp),
                }
            })
            .collect();
        results.sort_by_key(|a| std::cmp::Reverse(a.started_timestamp));
        results.truncate(max_results);
        Ok(ListMessageMoveTasksOutput { results })
    }
}

/// Validate a queue name (1-80 chars, alphanumeric + hyphens + underscores + dots).
fn validate_queue_name(name: &str) -> Result<(), SqsError> {
    if name.is_empty() || name.len() > 80 {
        return Err(SqsError::invalid_parameter_value(
            "Queue name must be between 1 and 80 characters long.",
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(SqsError::invalid_parameter_value(
            "Queue name can only include alphanumeric characters, hyphens, or underscores.",
        ));
    }
    Ok(())
}

fn settable_attribute_names() -> Vec<String> {
    [
        "DelaySeconds",
        "MaximumMessageSize",
        "MessageRetentionPeriod",
        "ReceiveMessageWaitTimeSeconds",
        "VisibilityTimeout",
        "RedrivePolicy",
        "RedriveAllowPolicy",
        "Policy",
        "FifoQueue",
        "ContentBasedDeduplication",
        "DeduplicationScope",
        "FifoThroughputLimit",
        "SqsManagedSseEnabled",
        "KmsMasterKeyId",
        "KmsDataKeyReusePeriodSeconds",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn is_settable_attribute(name: &str) -> bool {
    matches!(
        name,
        "DelaySeconds"
            | "MaximumMessageSize"
            | "MessageRetentionPeriod"
            | "ReceiveMessageWaitTimeSeconds"
            | "VisibilityTimeout"
            | "RedrivePolicy"
            | "RedriveAllowPolicy"
            | "Policy"
            | "FifoQueue"
            | "ContentBasedDeduplication"
            | "DeduplicationScope"
            | "FifoThroughputLimit"
            | "SqsManagedSseEnabled"
            | "KmsMasterKeyId"
            | "KmsDataKeyReusePeriodSeconds"
    )
}

/// Validate batch entry IDs.
fn validate_batch_entries(ids: &[&str]) -> Result<(), SqsError> {
    if ids.is_empty() {
        return Err(SqsError::empty_batch_request());
    }
    if ids.len() > 10 {
        return Err(SqsError::too_many_entries_in_batch());
    }
    let mut seen = std::collections::HashSet::new();
    for id in ids {
        if !seen.insert(*id) {
            return Err(SqsError::batch_entry_ids_not_distinct());
        }
    }
    Ok(())
}

#[cfg(test)]
mod v4_tests {
    use super::*;

    #[tokio::test]
    async fn test_should_wake_delayed_and_expired_inflight_messages_on_sim_clock_advance() {
        let clock = rustack_core::clock::global();
        clock.reset();
        let sqs = RustackSqs::new(SqsConfig::default());
        let q = sqs
            .create_queue(CreateQueueInput {
                queue_name: "simclock-q".to_owned(),
                ..Default::default()
            })
            .await
            .unwrap()
            .queue_url
            .unwrap();

        sqs.send_message(SendMessageInput {
            queue_url: q.clone(),
            message_body: "delayed-hello".to_owned(),
            delay_seconds: Some(60),
            ..Default::default()
        })
        .await
        .unwrap();
        let empty = sqs
            .receive_message(ReceiveMessageInput {
                queue_url: q.clone(),
                visibility_timeout: Some(30),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(empty.messages.is_empty());

        clock.advance_millis(61_000);
        let first = sqs
            .receive_message(ReceiveMessageInput {
                queue_url: q.clone(),
                visibility_timeout: Some(30),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(first.messages.len(), 1);
        assert_eq!(first.messages[0].body.as_deref(), Some("delayed-hello"));

        let hidden = sqs
            .receive_message(ReceiveMessageInput {
                queue_url: q.clone(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(hidden.messages.is_empty());

        clock.advance_millis(31_000);
        let redelivered = sqs
            .receive_message(ReceiveMessageInput {
                queue_url: q.clone(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(redelivered.messages.len(), 1);
        assert_eq!(
            redelivered.messages[0].body.as_deref(),
            Some("delayed-hello")
        );

        sqs.shutdown_all().await;
        clock.reset();
    }

    #[tokio::test]
    async fn test_should_move_dlq_messages_back_to_source_queue_via_message_move_task() {
        let sqs = RustackSqs::new(SqsConfig::default());
        let src_url = sqs
            .create_queue(CreateQueueInput {
                queue_name: "orders".to_owned(),
                ..Default::default()
            })
            .await
            .unwrap()
            .queue_url
            .unwrap();
        let dlq_url = sqs
            .create_queue(CreateQueueInput {
                queue_name: "orders-dlq".to_owned(),
                ..Default::default()
            })
            .await
            .unwrap()
            .queue_url
            .unwrap();
        for i in 0..3 {
            sqs.send_message(SendMessageInput {
                queue_url: dlq_url.clone(),
                message_body: format!("failed-order-{i}"),
                ..Default::default()
            })
            .await
            .unwrap();
        }
        let started = sqs
            .start_message_move_task(StartMessageMoveTaskInput {
                source_arn: "arn:aws:sqs:us-east-1:000000000000:orders-dlq".to_owned(),
                destination_arn: Some("arn:aws:sqs:us-east-1:000000000000:orders".to_owned()),
                max_number_of_messages_per_second: None,
            })
            .await
            .unwrap();
        assert!(started.task_handle.is_some());

        // Unthrottled moves complete deterministically before StartMessageMoveTask returns.
        let listed = sqs
            .list_message_move_tasks(ListMessageMoveTasksInput {
                source_arn: "arn:aws:sqs:us-east-1:000000000000:orders-dlq".to_owned(),
                max_results: Some(5),
            })
            .await
            .unwrap();
        assert_eq!(listed.results.len(), 1);
        assert_eq!(listed.results[0].status.as_deref(), Some("COMPLETED"));
        assert_eq!(
            listed.results[0].approximate_number_of_messages_moved,
            Some(3)
        );

        let received = sqs
            .receive_message(ReceiveMessageInput {
                queue_url: src_url,
                max_number_of_messages: Some(10),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(received.messages.len(), 3);
        sqs.shutdown_all().await;
    }

    #[tokio::test]
    async fn test_should_allow_cancelling_rate_limited_message_move_task() {
        let sqs = RustackSqs::new(SqsConfig::default());
        let _src_url = sqs
            .create_queue(CreateQueueInput {
                queue_name: "cancel-dst".to_owned(),
                ..Default::default()
            })
            .await
            .unwrap()
            .queue_url
            .unwrap();
        let dlq_url = sqs
            .create_queue(CreateQueueInput {
                queue_name: "cancel-dlq".to_owned(),
                ..Default::default()
            })
            .await
            .unwrap()
            .queue_url
            .unwrap();
        for i in 0..3 {
            sqs.send_message(SendMessageInput {
                queue_url: dlq_url.clone(),
                message_body: format!("msg-{i}"),
                ..Default::default()
            })
            .await
            .unwrap();
        }
        let started = sqs
            .start_message_move_task(StartMessageMoveTaskInput {
                source_arn: "arn:aws:sqs:us-east-1:000000000000:cancel-dlq".to_owned(),
                destination_arn: Some("arn:aws:sqs:us-east-1:000000000000:cancel-dst".to_owned()),
                max_number_of_messages_per_second: Some(1),
            })
            .await
            .unwrap();
        let handle = started.task_handle.unwrap();
        let _ = sqs
            .cancel_message_move_task(CancelMessageMoveTaskInput {
                task_handle: handle,
            })
            .await
            .unwrap();
        let listed = sqs
            .list_message_move_tasks(ListMessageMoveTasksInput {
                source_arn: "arn:aws:sqs:us-east-1:000000000000:cancel-dlq".to_owned(),
                max_results: Some(5),
            })
            .await
            .unwrap();
        assert_eq!(listed.results.len(), 1);
        assert_eq!(listed.results[0].status.as_deref(), Some("CANCELLED"));
        sqs.shutdown_all().await;
    }

    #[derive(Debug, Clone)]
    enum SqsFifoOp {
        Send { group: u8, dedup: u8, payload: u16 },
        ReceiveAndDelete,
    }

    fn sqs_fifo_op_strategy() -> impl proptest::strategy::Strategy<Value = SqsFifoOp> {
        use proptest::prelude::*;
        prop_oneof![
            3 => (0u8..3, 0u8..6, 0u16..1000).prop_map(|(group, dedup, payload)| SqsFifoOp::Send {
                group,
                dedup,
                payload,
            }),
            2 => Just(SqsFifoOp::ReceiveAndDelete),
        ]
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(24))]

        #[test]
        fn test_should_preserve_fifo_dedup_and_delivery_invariants_under_random_sequences(
            ops in proptest::collection::vec(sqs_fifo_op_strategy(), 1..25)
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let sqs = RustackSqs::new(SqsConfig::default());
                let queue_url = sqs
                    .create_queue(CreateQueueInput {
                        queue_name: "prop-orders.fifo".to_owned(),
                        attributes: HashMap::from([(
                            "FifoQueue".to_owned(),
                            "true".to_owned(),
                        )]),
                        ..Default::default()
                    })
                    .await
                    .unwrap()
                    .queue_url
                    .unwrap();

                let mut accepted_dedups: std::collections::HashSet<u8> =
                    std::collections::HashSet::new();
                let mut expected_bodies: std::collections::BTreeSet<String> =
                    std::collections::BTreeSet::new();
                let mut delivered_bodies: std::collections::BTreeSet<String> =
                    std::collections::BTreeSet::new();

                for op in ops {
                    match op {
                        SqsFifoOp::Send {
                            group,
                            dedup,
                            payload,
                        } => {
                            let body = format!("g{group}-d{dedup}-p{payload}");
                            sqs.send_message(SendMessageInput {
                                queue_url: queue_url.clone(),
                                message_body: body.clone(),
                                message_group_id: Some(format!("grp-{group}")),
                                message_deduplication_id: Some(format!("dedup-{dedup}")),
                                ..Default::default()
                            })
                            .await
                            .unwrap();
                            if accepted_dedups.insert(dedup) {
                                expected_bodies.insert(body);
                            }
                        }
                        SqsFifoOp::ReceiveAndDelete => {
                            let out = sqs
                                .receive_message(ReceiveMessageInput {
                                    queue_url: queue_url.clone(),
                                    max_number_of_messages: Some(5),
                                    visibility_timeout: Some(30),
                                    ..Default::default()
                                })
                                .await
                                .unwrap();
                            for msg in out.messages {
                                let body = msg.body.expect("body");
                                // Never deliver duplicates or unknown payloads.
                                assert!(
                                    delivered_bodies.insert(body.clone()),
                                    "duplicate FIFO delivery detected: {body}"
                                );
                                assert!(expected_bodies.contains(&body));
                                sqs.delete_message(DeleteMessageInput {
                                    queue_url: queue_url.clone(),
                                    receipt_handle: msg.receipt_handle.expect("receipt handle"),
                                })
                                .await
                                .unwrap();
                            }
                        }
                    }
                }

                // Drain all remaining messages and verify exact 1-to-1 set equivalence.
                loop {
                    let out = sqs
                        .receive_message(ReceiveMessageInput {
                            queue_url: queue_url.clone(),
                            max_number_of_messages: Some(10),
                            visibility_timeout: Some(30),
                            ..Default::default()
                        })
                        .await
                        .unwrap();
                    if out.messages.is_empty() {
                        break;
                    }
                    for msg in out.messages {
                        let body = msg.body.expect("body");
                        assert!(delivered_bodies.insert(body));
                        sqs.delete_message(DeleteMessageInput {
                            queue_url: queue_url.clone(),
                            receipt_handle: msg.receipt_handle.expect("receipt handle"),
                        })
                        .await
                        .unwrap();
                    }
                }

                assert_eq!(delivered_bodies, expected_bodies);
                sqs.shutdown_all().await;
            });
        }
    }
}
