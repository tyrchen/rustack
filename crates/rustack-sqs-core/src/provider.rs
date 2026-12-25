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

/// Main SQS provider. Acts as the queue manager that owns all queue actors.
#[derive(Debug)]
pub struct RustackSqs {
    /// Queue registry: queue_name -> QueueHandle.
    queues: Arc<DashMap<String, Arc<QueueHandle>>>,
    /// Mirrored SQS resource policies (`queue_name -> Policy JSON`) for lock-free
    /// synchronous IAM resource-policy resolution.
    queue_policies: Arc<DashMap<String, String>>,
    /// Configuration.
    config: Arc<SqsConfig>,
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
            config: Arc::new(config),
            quiescing: AtomicBool::new(false),
        }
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
        input: ReceiveMessageInput,
    ) -> Result<ReceiveMessageOutput, SqsError> {
        let handle = self.get_queue(&input.queue_url)?;
        handle.receive_message(input).await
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

    // ---- Permission Operations (store only, no enforcement) ----

    /// Handle `AddPermission`.
    pub async fn add_permission(
        &self,
        input: AddPermissionInput,
    ) -> Result<AddPermissionOutput, SqsError> {
        // Accept and store in Policy attribute, but do not enforce.
        let handle = self.get_queue(&input.queue_url)?;
        let mut attrs: HashMap<String, String> =
            handle.get_attributes(vec!["Policy".to_owned()]).await?;
        let _policy = attrs.remove("Policy").unwrap_or_else(|| "{}".to_owned());
        // Simplified: we accept the call but don't modify the policy in detail.
        Ok(AddPermissionOutput {})
    }

    /// Handle `RemovePermission`.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "Keep the provider API lazy and awaitable like the async handler interface"
    )]
    pub async fn remove_permission(
        &self,
        input: RemovePermissionInput,
    ) -> Result<RemovePermissionOutput, SqsError> {
        let _handle = self.get_queue(&input.queue_url)?;
        Ok(RemovePermissionOutput {})
    }

    // ---- Message Move Task Operations (stubs) ----

    /// Handle `StartMessageMoveTask`.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "Keep the provider API lazy and awaitable like the async handler interface"
    )]
    pub async fn start_message_move_task(
        &self,
        _input: StartMessageMoveTaskInput,
    ) -> Result<StartMessageMoveTaskOutput, SqsError> {
        Err(SqsError::new(
            rustack_sqs_model::error::SqsErrorCode::UnsupportedOperation,
            "StartMessageMoveTask is not yet implemented.",
        ))
    }

    /// Handle `CancelMessageMoveTask`.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "Keep the provider API lazy and awaitable like the async handler interface"
    )]
    pub async fn cancel_message_move_task(
        &self,
        _input: CancelMessageMoveTaskInput,
    ) -> Result<CancelMessageMoveTaskOutput, SqsError> {
        Err(SqsError::new(
            rustack_sqs_model::error::SqsErrorCode::UnsupportedOperation,
            "CancelMessageMoveTask is not yet implemented.",
        ))
    }

    /// Handle `ListMessageMoveTasks`.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "Keep the provider API lazy and awaitable like the async handler interface"
    )]
    pub async fn list_message_move_tasks(
        &self,
        _input: ListMessageMoveTasksInput,
    ) -> Result<ListMessageMoveTasksOutput, SqsError> {
        Ok(ListMessageMoveTasksOutput {
            results: Vec::new(),
        })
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
