//! Runtime worker ownership independent of snapshot participation.

#[cfg(not(all(
    any(feature = "events", feature = "sns", feature = "dynamodb"),
    any(feature = "lambda", feature = "sqs")
)))]
use std::future::{Ready, ready};
#[cfg(any(
    feature = "dynamodb",
    feature = "dynamodbstreams",
    feature = "s3",
    feature = "events",
    feature = "sns",
    feature = "lambda",
    feature = "sqs"
))]
use std::sync::Arc;
use std::{collections::BTreeMap, fmt};

#[cfg(any(
    feature = "events",
    feature = "sns",
    feature = "dynamodb",
    feature = "sqs"
))]
use anyhow::Context;
use anyhow::Result;
#[cfg(feature = "lambda")]
use rustack_lambda_core::diagnostics::InvocationWorkStatus;
use serde::Serialize;
use tokio::runtime::Handle;

/// Background handle owning the DynamoDB TTL reaper task so shutdown and
/// snapshot quiescence always stop and join it cleanly.
#[cfg(feature = "dynamodb")]
pub(crate) struct TtlReaperHandle {
    stop: tokio::sync::watch::Sender<bool>,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

#[cfg(feature = "dynamodb")]
impl TtlReaperHandle {
    /// Start the periodic TTL reaper if configured (`ttl_reap_interval_ms > 0`)
    /// and a Tokio runtime is active.
    pub(crate) fn start(
        provider: Arc<rustack_dynamodb_core::provider::RustackDynamoDB>,
    ) -> Option<Self> {
        let interval_ms = provider.config.ttl_reap_interval_ms;
        if interval_ms == 0 {
            return None;
        }
        let handle = Handle::try_current().ok()?;
        let (stop, mut rx) = tokio::sync::watch::channel(false);
        let task = handle.spawn(async move {
            const BATCH_PER_TABLE: usize = 512;
            let mut ticker = tokio::time::interval(std::time::Duration::from_millis(interval_ms));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip immediate first tick so startup does not contend with snapshot restore.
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
                        // Drain bursts of expired TTL items in bounded micro-batches.
                        loop {
                            if *rx.borrow() {
                                return;
                            }
                            let p = Arc::clone(&provider);
                            let reaped = tokio::task::spawn_blocking(move || {
                                p.reap_expired_ttl_items(BATCH_PER_TABLE)
                            })
                            .await
                            .unwrap_or(0);
                            if reaped < BATCH_PER_TABLE {
                                break;
                            }
                            tokio::task::yield_now().await;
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

    /// Signal the reaper loop to exit and await its completion.
    pub(crate) async fn stop(&self) {
        let _ = self.stop.send(true);
        let handle = self.task.lock().await.take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }
}

/// Owned handle to the background EventBridge `SimClock` rule scheduler.
#[cfg(feature = "events")]
pub(crate) struct EventSchedulerHandle {
    stop: tokio::sync::watch::Sender<bool>,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

#[cfg(feature = "events")]
impl EventSchedulerHandle {
    /// Start polling scheduled EventBridge rules once per second against `SimClock`.
    pub(crate) fn start(events: Arc<rustack_events_core::provider::RustackEvents>) -> Option<Self> {
        let handle = tokio::runtime::Handle::try_current().ok()?;
        let (stop, mut rx) = tokio::sync::watch::channel(false);
        let task = handle.spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(1));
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
                        let now_ms = rustack_core::clock::global().now_millis();
                        let _ = events.fire_due_scheduled_rules(now_ms);
                    }
                }
            }
        });
        Some(Self {
            stop,
            task: tokio::sync::Mutex::new(Some(task)),
        })
    }

    /// Signal the scheduler loop to exit and await its completion.
    pub(crate) async fn stop(&self) {
        let _ = self.stop.send(true);
        let handle = self.task.lock().await.take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }
}

/// In-memory named hot snapshot for instant rollback between chaos / benchmark runs.
pub(crate) struct HotSnapshotEntry {
    created_at_ms: i64,
    #[cfg(feature = "dynamodb")]
    dynamodb: Option<rustack_dynamodb_core::snapshot::DynamoDBSnapshot>,
    #[cfg(feature = "dynamodbstreams")]
    dynamodb_streams: Option<rustack_dynamodbstreams_core::storage::StreamStoreSnapshot>,
    #[cfg(feature = "s3")]
    s3: Option<(rustack_s3_core::snapshot::S3Snapshot, tempfile::TempDir)>,
    #[cfg(feature = "ssm")]
    ssm: Option<rustack_ssm_core::storage::ParameterStoreSnapshot>,
}

/// Summary view of one named hot snapshot.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HotSnapshotInfo {
    pub(crate) name: String,
    pub(crate) created_at_ms: i64,
}

/// Per-table DynamoDB diff between two hot snapshots.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DdbTableDiff {
    pub(crate) table: String,
    pub(crate) added_items: usize,
    pub(crate) removed_items: usize,
    pub(crate) modified_items: usize,
}

/// Per-bucket S3 diff between two hot snapshots.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct S3BucketDiff {
    pub(crate) bucket: String,
    pub(crate) added_keys: Vec<String>,
    pub(crate) removed_keys: Vec<String>,
    pub(crate) modified_keys: Vec<String>,
}

/// Structured state diff between two named hot snapshots (`from` -> `to`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HotSnapshotDiff {
    pub(crate) from: String,
    pub(crate) to: String,
    pub(crate) dynamodb_added_tables: Vec<String>,
    pub(crate) dynamodb_removed_tables: Vec<String>,
    pub(crate) dynamodb_table_diffs: Vec<DdbTableDiff>,
    pub(crate) s3_added_buckets: Vec<String>,
    pub(crate) s3_removed_buckets: Vec<String>,
    pub(crate) s3_bucket_diffs: Vec<S3BucketDiff>,
}

/// Handles retained until quiescence, snapshot publication, and final shutdown.
#[derive(Default)]
pub(crate) struct RuntimeWorkers {
    #[cfg(feature = "stepfunctions")]
    pub(crate) workflows: Option<crate::workflows::WorkflowStatus>,
    #[cfg(feature = "dynamodb")]
    pub(crate) dynamodb: Option<Arc<rustack_dynamodb_core::provider::RustackDynamoDB>>,
    #[cfg(feature = "dynamodb")]
    pub(crate) dynamodb_ttl_reaper: Option<TtlReaperHandle>,
    #[cfg(feature = "dynamodbstreams")]
    pub(crate) dynamodb_streams: Option<Arc<rustack_dynamodbstreams_core::storage::StreamStore>>,
    #[cfg(feature = "s3")]
    pub(crate) s3: Option<Arc<rustack_s3_core::RustackS3>>,
    #[cfg(feature = "events")]
    pub(crate) events: Option<Arc<rustack_events_core::provider::RustackEvents>>,
    #[cfg(feature = "events")]
    pub(crate) events_scheduler: Option<EventSchedulerHandle>,
    #[cfg(feature = "sns")]
    pub(crate) sns: Option<Arc<rustack_sns_core::provider::RustackSns>>,
    #[cfg(feature = "lambda")]
    pub(crate) lambda: Option<Arc<rustack_lambda_core::provider::RustackLambda>>,
    #[cfg(feature = "lambda")]
    pub(crate) esm_supervisor: Option<crate::esm_supervisor::EsmSupervisorHandle>,
    #[cfg(all(feature = "lambda", unix))]
    pub(crate) docker: Option<rustack_lambda_core::docker::DockerRuntimeStatus>,
    #[cfg(feature = "sqs")]
    pub(crate) sqs: Option<Arc<rustack_sqs_core::provider::RustackSqs>>,
    #[cfg(feature = "ssm")]
    pub(crate) ssm: Option<Arc<rustack_ssm_core::provider::RustackSsm>>,
    #[cfg(feature = "iam")]
    pub(crate) iam: Option<Arc<rustack_iam_core::provider::RustackIam>>,
    #[cfg(feature = "sts")]
    pub(crate) sts: Option<Arc<rustack_sts_core::provider::RustackSts>>,
    pub(crate) hot_snapshots: tokio::sync::Mutex<BTreeMap<String, HotSnapshotEntry>>,
}

impl fmt::Debug for RuntimeWorkers {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RuntimeWorkers")
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeliverySummary {
    accepted: u64,
    delivered: u64,
    failed: u64,
    rejected: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkerDiagnostics {
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime_tasks: Option<usize>,
    #[cfg(feature = "lambda")]
    #[serde(skip_serializing_if = "Option::is_none")]
    lambda_admission: Option<InvocationWorkStatus>,
    #[cfg(all(feature = "lambda", unix))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) docker: Option<rustack_lambda_core::docker::DockerCapabilities>,
    pub(crate) ready: bool,
    pub(crate) services: BTreeMap<&'static str, &'static str>,
    delivery: BTreeMap<&'static str, DeliverySummary>,
}

impl RuntimeWorkers {
    /// Report live supervisor state, independently of historical delivery failures.
    pub(crate) fn diagnostics(&self) -> WorkerDiagnostics {
        let readiness: &[Option<(&'static str, bool)>] = &[
            #[cfg(feature = "lambda")]
            self.lambda
                .as_ref()
                .map(|provider| ("lambda", provider.is_ready())),
            #[cfg(feature = "stepfunctions")]
            self.workflows
                .as_ref()
                .map(|workflow| ("stepfunctions", workflow.is_ready())),
            #[cfg(feature = "events")]
            self.events
                .as_ref()
                .map(|provider| ("events", provider.is_ready())),
            #[cfg(feature = "sns")]
            self.sns
                .as_ref()
                .map(|provider| ("sns", provider.is_ready())),
            #[cfg(feature = "dynamodb")]
            self.dynamodb
                .as_ref()
                .map(|provider| ("dynamodb", provider.is_ready())),
            #[cfg(feature = "sqs")]
            self.sqs
                .as_ref()
                .map(|provider| ("sqs", provider.is_ready())),
        ];
        let deliveries: &[Option<(&'static str, DeliverySummary)>] = &[
            #[cfg(feature = "events")]
            self.events.as_ref().map(|provider| {
                let stats = provider.delivery_stats();
                (
                    "events",
                    DeliverySummary {
                        accepted: stats.accepted,
                        delivered: stats.delivered,
                        failed: stats.failed,
                        rejected: stats.rejected,
                    },
                )
            }),
            #[cfg(feature = "sns")]
            self.sns.as_ref().map(|provider| {
                let stats = provider.delivery_stats();
                (
                    "sns",
                    DeliverySummary {
                        accepted: stats.accepted,
                        delivered: stats.delivered,
                        failed: stats.failed,
                        rejected: stats.rejected,
                    },
                )
            }),
        ];
        WorkerDiagnostics {
            runtime_tasks: Handle::try_current()
                .ok()
                .map(|handle| handle.metrics().num_alive_tasks()),
            #[cfg(feature = "lambda")]
            lambda_admission: self.lambda.as_ref().map(|provider| provider.work_status()),
            #[cfg(all(feature = "lambda", unix))]
            docker: self
                .docker
                .as_ref()
                .map(rustack_lambda_core::docker::DockerRuntimeStatus::capabilities),
            ready: readiness.iter().flatten().all(|(_, ready)| *ready),
            services: readiness
                .iter()
                .flatten()
                .map(|(name, ready)| (*name, if *ready { "running" } else { "failed" }))
                .collect(),
            delivery: deliveries.iter().flatten().copied().collect(),
        }
    }

    #[cfg(feature = "stepfunctions")]
    pub(crate) fn workflow_capabilities(&self) -> Option<serde_json::Value> {
        self.workflows
            .as_ref()
            .map(crate::workflows::WorkflowStatus::capabilities)
    }

    /// Return `(dynamodb_bytes, s3_bytes)` storage footprint for FinOps and Prometheus gauges.
    pub(crate) fn storage_footprint_bytes(&self) -> (u64, u64) {
        #[cfg(feature = "dynamodb")]
        let ddb_bytes = self
            .dynamodb
            .as_ref()
            .map_or(0, |d| d.stats().total_size_bytes);
        #[cfg(not(feature = "dynamodb"))]
        let ddb_bytes = 0u64;

        #[cfg(feature = "s3")]
        let s3_bytes = self
            .s3
            .as_ref()
            .map_or(0, |s| s.storage().memory_used_bytes());
        #[cfg(not(feature = "s3"))]
        let s3_bytes = 0u64;

        (ddb_bytes, s3_bytes)
    }

    /// Build Prometheus extra gauges summarizing live DynamoDB / S3 / Streams footprints.
    pub(crate) fn prometheus_gauges(&self) -> Vec<(&'static str, &'static str, u64)> {
        let mut gauges = Vec::new();
        #[cfg(feature = "dynamodb")]
        if let Some(ddb) = &self.dynamodb {
            let s = ddb.stats();
            gauges.push((
                "rustack_dynamodb_tables",
                "Number of active DynamoDB tables.",
                s.table_count as u64,
            ));
            gauges.push((
                "rustack_dynamodb_items",
                "Total stored DynamoDB items across all tables.",
                s.total_items,
            ));
            gauges.push((
                "rustack_dynamodb_bytes",
                "Estimated DynamoDB item storage bytes.",
                s.total_size_bytes,
            ));
        }
        #[cfg(feature = "dynamodbstreams")]
        if let Some(streams) = &self.dynamodb_streams {
            let s = streams.stats();
            gauges.push((
                "rustack_dynamodb_streams_buffered_records",
                "Total buffered DynamoDB Streams records.",
                s.total_buffered_records as u64,
            ));
        }
        #[cfg(feature = "s3")]
        if let Some(s3) = &self.s3 {
            let s = s3.stats();
            gauges.push((
                "rustack_s3_buckets",
                "Number of active S3 buckets.",
                s.bucket_count as u64,
            ));
            gauges.push((
                "rustack_s3_stored_objects",
                "Number of stored S3 object bodies.",
                s.stored_objects as u64,
            ));
            gauges.push((
                "rustack_s3_memory_used_bytes",
                "Live bytes charged against S3MemoryBudget.",
                s3.storage().memory_used_bytes(),
            ));
        }
        gauges
    }

    /// Trigger an immediate EventBridge scheduled-rule evaluation against `now_ms`.
    pub(crate) fn fire_due_events_now(&self, now_ms: i64) -> usize {
        #[cfg(feature = "events")]
        if let Some(events) = &self.events {
            return events.fire_due_scheduled_rules(now_ms);
        }
        let _ = now_ms;
        0
    }

    /// Trigger an immediate DynamoDB TTL expiration sweep (used after virtual clock advance).
    pub(crate) fn reap_ttl_now(&self) -> usize {
        #[cfg(feature = "dynamodb")]
        if let Some(ddb) = &self.dynamodb {
            let mut total = 0usize;
            loop {
                let reaped = ddb.reap_expired_ttl_items(1024);
                total += reaped;
                if reaped < 1024 {
                    break;
                }
            }
            return total;
        }
        0
    }

    /// List currently stored named hot snapshots.
    pub(crate) async fn list_hot_snapshots(&self) -> Vec<HotSnapshotInfo> {
        self.hot_snapshots
            .lock()
            .await
            .iter()
            .map(|(name, entry)| HotSnapshotInfo {
                name: name.clone(),
                created_at_ms: entry.created_at_ms,
            })
            .collect()
    }

    /// Capture an in-memory hot snapshot of DynamoDB, Streams, and S3 without stopping the server.
    pub(crate) async fn take_hot_snapshot(&self, name: String) -> Result<HotSnapshotInfo> {
        let created_at_ms = rustack_core::clock::global().now_millis();
        #[cfg(feature = "dynamodb")]
        let dynamodb = self.dynamodb.as_ref().map(|d| d.export_snapshot());
        #[cfg(feature = "dynamodbstreams")]
        let dynamodb_streams = self.dynamodb_streams.as_ref().map(|s| s.export_snapshot());
        #[cfg(feature = "s3")]
        let s3 = if let Some(s3) = &self.s3 {
            let dir = tempfile::tempdir()?;
            let snap = s3
                .export_snapshot(dir.path())
                .await
                .map_err(|err| anyhow::anyhow!("S3 hot snapshot export failed: {err}"))?;
            Some((snap, dir))
        } else {
            None
        };
        #[cfg(feature = "ssm")]
        let ssm = self.ssm.as_ref().map(|s| s.export_snapshot());
        let info = HotSnapshotInfo {
            name: name.clone(),
            created_at_ms,
        };
        self.hot_snapshots.lock().await.insert(
            name,
            HotSnapshotEntry {
                created_at_ms,
                #[cfg(feature = "dynamodb")]
                dynamodb,
                #[cfg(feature = "dynamodbstreams")]
                dynamodb_streams,
                #[cfg(feature = "s3")]
                s3,
                #[cfg(feature = "ssm")]
                ssm,
            },
        );
        Ok(info)
    }

    /// Restore DynamoDB, Streams, and S3 state from a previously captured hot snapshot.
    pub(crate) async fn restore_hot_snapshot(&self, name: &str) -> Result<bool> {
        let guard = self.hot_snapshots.lock().await;
        let Some(entry) = guard.get(name) else {
            return Ok(false);
        };
        #[cfg(feature = "dynamodb")]
        if let (Some(ddb), Some(snap)) = (&self.dynamodb, &entry.dynamodb) {
            ddb.import_snapshot(snap.clone())
                .map_err(|err| anyhow::anyhow!("DynamoDB hot snapshot restore failed: {err}"))?;
        }
        #[cfg(feature = "dynamodbstreams")]
        if let (Some(streams), Some(snap)) = (&self.dynamodb_streams, &entry.dynamodb_streams) {
            streams.import_snapshot(snap.clone());
        }
        #[cfg(feature = "s3")]
        if let (Some(s3), Some((snap, dir))) = (&self.s3, &entry.s3) {
            s3.import_snapshot(snap.clone(), dir.path())
                .await
                .map_err(|err| anyhow::anyhow!("S3 hot snapshot restore failed: {err}"))?;
        }
        #[cfg(feature = "ssm")]
        if let (Some(ssm), Some(snap)) = (&self.ssm, &entry.ssm) {
            ssm.import_snapshot(snap.clone());
        }
        Ok(true)
    }

    /// Delete a stored hot snapshot by name.
    pub(crate) async fn delete_hot_snapshot(&self, name: &str) -> bool {
        self.hot_snapshots.lock().await.remove(name).is_some()
    }

    /// Compute a structured state diff between two named hot snapshots (`from` -> `to`).
    #[allow(clippy::too_many_lines)]
    pub(crate) async fn diff_hot_snapshots(&self, from: &str, to: &str) -> Option<HotSnapshotDiff> {
        let guard = self.hot_snapshots.lock().await;
        let a = guard.get(from)?;
        let b = guard.get(to)?;

        let mut ddb_added = Vec::new();
        let mut ddb_removed = Vec::new();
        let mut ddb_diffs = Vec::new();

        #[cfg(feature = "dynamodb")]
        if let (Some(da), Some(db)) = (&a.dynamodb, &b.dynamodb) {
            let map_a: BTreeMap<&str, &rustack_dynamodb_core::snapshot::DynamoDBTableSnapshot> =
                da.tables.iter().map(|t| (t.name.as_str(), t)).collect();
            let map_b: BTreeMap<&str, &rustack_dynamodb_core::snapshot::DynamoDBTableSnapshot> =
                db.tables.iter().map(|t| (t.name.as_str(), t)).collect();

            for name in map_b.keys() {
                if !map_a.contains_key(name) {
                    ddb_added.push((*name).to_owned());
                }
            }
            for name in map_a.keys() {
                if !map_b.contains_key(name) {
                    ddb_removed.push((*name).to_owned());
                }
            }
            for (name, ta) in &map_a {
                let Some(tb) = map_b.get(name) else {
                    continue;
                };
                let index_items =
                    |tbl: &rustack_dynamodb_core::snapshot::DynamoDBTableSnapshot| -> BTreeMap<String, String> {
                        let mut m = BTreeMap::new();
                        for item in &tbl.items {
                            let pk_part = item
                                .get(&tbl.key_schema.partition_key.name)
                                .and_then(|v| serde_json::to_string(v).ok())
                                .unwrap_or_default();
                            let sk_part = tbl
                                .key_schema
                                .sort_key
                                .as_ref()
                                .and_then(|k| item.get(&k.name))
                                .and_then(|v| serde_json::to_string(v).ok())
                                .unwrap_or_default();
                            let key = format!("{pk_part}|{sk_part}");
                            // Canonicalize via BTreeMap for deterministic item comparison.
                            let sorted: BTreeMap<_, _> = item.iter().collect();
                            let val = serde_json::to_string(&sorted).unwrap_or_default();
                            m.insert(key, val);
                        }
                        m
                    };
                let ia = index_items(ta);
                let ib = index_items(tb);
                let added_items = ib.keys().filter(|k| !ia.contains_key(*k)).count();
                let removed_items = ia.keys().filter(|k| !ib.contains_key(*k)).count();
                let modified_items = ia
                    .iter()
                    .filter(|(k, va)| ib.get(*k).is_some_and(|vb| vb != *va))
                    .count();
                if added_items > 0 || removed_items > 0 || modified_items > 0 {
                    ddb_diffs.push(DdbTableDiff {
                        table: (*name).to_owned(),
                        added_items,
                        removed_items,
                        modified_items,
                    });
                }
            }
        }

        let mut s3_added = Vec::new();
        let mut s3_removed = Vec::new();
        let mut s3_diffs = Vec::new();

        #[cfg(feature = "s3")]
        if let (Some((sa, _)), Some((sb, _))) = (&a.s3, &b.s3) {
            let map_a: BTreeMap<&str, &rustack_s3_core::snapshot::S3BucketSnapshot> =
                sa.buckets.iter().map(|b| (b.name.as_str(), b)).collect();
            let map_b: BTreeMap<&str, &rustack_s3_core::snapshot::S3BucketSnapshot> =
                sb.buckets.iter().map(|b| (b.name.as_str(), b)).collect();

            for name in map_b.keys() {
                if !map_a.contains_key(name) {
                    s3_added.push((*name).to_owned());
                }
            }
            for name in map_a.keys() {
                if !map_b.contains_key(name) {
                    s3_removed.push((*name).to_owned());
                }
            }
            for (name, ba) in &map_a {
                let Some(bb) = map_b.get(name) else {
                    continue;
                };
                let index_objs =
                    |bucket: &rustack_s3_core::snapshot::S3BucketSnapshot| -> BTreeMap<String, (String, u64)> {
                        let mut m = BTreeMap::new();
                        for ver in &bucket.object_versions {
                            if let rustack_s3_core::snapshot::S3ObjectVersionSnapshot::Object {
                                object,
                                ..
                            } = ver
                            {
                                m.entry(object.key.clone())
                                    .or_insert_with(|| (object.etag.clone(), object.size));
                            }
                        }
                        m
                    };
                let oa = index_objs(ba);
                let ob = index_objs(bb);
                let added_keys: Vec<String> = ob
                    .keys()
                    .filter(|k| !oa.contains_key(*k))
                    .take(100)
                    .cloned()
                    .collect();
                let removed_keys: Vec<String> = oa
                    .keys()
                    .filter(|k| !ob.contains_key(*k))
                    .take(100)
                    .cloned()
                    .collect();
                let modified_keys: Vec<String> = oa
                    .iter()
                    .filter(|(k, va)| ob.get(*k).is_some_and(|vb| vb != *va))
                    .map(|(k, _)| k.clone())
                    .take(100)
                    .collect();
                if !added_keys.is_empty() || !removed_keys.is_empty() || !modified_keys.is_empty() {
                    s3_diffs.push(S3BucketDiff {
                        bucket: (*name).to_owned(),
                        added_keys,
                        removed_keys,
                        modified_keys,
                    });
                }
            }
        }

        Some(HotSnapshotDiff {
            from: from.to_owned(),
            to: to.to_owned(),
            dynamodb_added_tables: ddb_added,
            dynamodb_removed_tables: ddb_removed,
            dynamodb_table_diffs: ddb_diffs,
            s3_added_buckets: s3_added,
            s3_removed_buckets: s3_removed,
            s3_bucket_diffs: s3_diffs,
        })
    }

    /// Browse DynamoDB tables summary for `GET /_rustack/browse/dynamodb`.
    pub(crate) fn browse_dynamodb_tables(&self) -> serde_json::Value {
        #[cfg(feature = "dynamodb")]
        if let Some(ddb) = &self.dynamodb {
            let stats = ddb.stats();
            return serde_json::json!({
                "tableCount": stats.table_count,
                "totalItems": stats.total_items,
                "totalSizeBytes": stats.total_size_bytes,
                "tables": stats.tables,
            });
        }
        serde_json::json!({ "tableCount": 0, "totalItems": 0, "totalSizeBytes": 0, "tables": [] })
    }

    /// Browse items inside one DynamoDB table for `GET /_rustack/browse/dynamodb/{table}`.
    pub(crate) fn browse_dynamodb_table(
        &self,
        table_name: &str,
        limit: usize,
    ) -> Option<serde_json::Value> {
        #[cfg(feature = "dynamodb")]
        if let Some(ddb) = &self.dynamodb {
            return ddb.browse_table(table_name, limit);
        }
        let _ = (table_name, limit);
        None
    }

    /// Browse S3 buckets summary for `GET /_rustack/browse/s3`.
    pub(crate) fn browse_s3_buckets(&self) -> serde_json::Value {
        #[cfg(feature = "s3")]
        if let Some(s3) = &self.s3 {
            let buckets: Vec<serde_json::Value> = s3
                .state()
                .list_buckets()
                .into_iter()
                .map(|(name, created_at)| {
                    let object_count = s3.state().get_bucket(&name).map_or(0, |b| {
                        b.objects
                            .read()
                            .list_objects("", "", "", 100_000)
                            .objects
                            .len()
                    });
                    serde_json::json!({
                        "name": name,
                        "creationDate": created_at.to_rfc3339(),
                        "objectCount": object_count,
                    })
                })
                .collect();
            return serde_json::json!({
                "bucketCount": buckets.len(),
                "buckets": buckets,
            });
        }
        serde_json::json!({ "bucketCount": 0, "buckets": [] })
    }

    /// Browse objects inside one S3 bucket for `GET /_rustack/browse/s3/{bucket}`.
    pub(crate) fn browse_s3_bucket(
        &self,
        bucket_name: &str,
        prefix: &str,
        limit: usize,
    ) -> Option<serde_json::Value> {
        #[cfg(feature = "s3")]
        if let Some(s3) = &self.s3 {
            let bucket = s3.state().get_bucket(bucket_name).ok()?;
            let capped = limit.clamp(1, 500);
            let store = bucket.objects.read();
            let listed = store.list_objects(prefix, "", "", capped);
            let total_all = store.list_objects(prefix, "", "", 100_000).objects.len();
            let objects: Vec<serde_json::Value> = listed
                .objects
                .into_iter()
                .map(|obj| {
                    serde_json::json!({
                        "key": obj.key,
                        "size": obj.size,
                        "etag": obj.etag,
                        "storageClass": obj.storage_class,
                        "lastModified": obj.last_modified.to_rfc3339(),
                    })
                })
                .collect();
            return Some(serde_json::json!({
                "bucket": bucket_name,
                "prefix": prefix,
                "objectCount": total_all,
                "returned": objects.len(),
                "isTruncated": listed.is_truncated,
                "objects": objects,
            }));
        }
        let _ = (bucket_name, prefix, limit);
        None
    }

    /// Browse live SQS queues & depths for `GET /_rustack/browse/sqs`.
    pub(crate) async fn browse_sqs_queues(&self) -> serde_json::Value {
        #[cfg(feature = "sqs")]
        if let Some(sqs) = &self.sqs {
            let queues = sqs.browse_queues().await;
            return serde_json::json!({
                "queueCount": queues.len(),
                "queues": queues,
            });
        }
        serde_json::json!({ "queueCount": 0, "queues": [] })
    }

    /// Delete all DynamoDB tables and S3 buckets belonging to an isolated
    /// `X-Rustack-Namespace`, returning `(deleted_tables, deleted_buckets)`.
    pub(crate) fn cleanup_namespace(&self, ns: &str) -> (usize, usize) {
        let Some(norm) = rustack_core::tenant::normalize_isolated_namespace(ns) else {
            return (0, 0);
        };
        #[cfg(feature = "dynamodb")]
        let deleted_tables = self.dynamodb.as_ref().map_or(0, |d| {
            d.delete_tables_with_prefix(&rustack_core::tenant::dynamodb_namespace_prefix(norm))
        });
        #[cfg(not(feature = "dynamodb"))]
        let deleted_tables = 0usize;

        #[cfg(feature = "s3")]
        let deleted_buckets = self.s3.as_ref().map_or(0, |s| {
            s.delete_buckets_with_prefix(&rustack_core::tenant::s3_namespace_prefix(norm))
        });
        #[cfg(not(feature = "s3"))]
        let deleted_buckets = 0usize;

        (deleted_tables, deleted_buckets)
    }

    /// Collect live data-plane statistics for `GET /_rustack/admin/stats`.
    pub(crate) fn admin_stats(&self) -> serde_json::Value {
        let mut out = serde_json::Map::new();
        out.insert(
            "version".to_owned(),
            serde_json::json!(env!("CARGO_PKG_VERSION")),
        );
        #[cfg(feature = "dynamodb")]
        if let Some(dynamodb) = &self.dynamodb {
            out.insert("dynamodb".to_owned(), serde_json::json!(dynamodb.stats()));
        }
        #[cfg(feature = "dynamodbstreams")]
        if let Some(streams) = &self.dynamodb_streams {
            out.insert(
                "dynamodbStreams".to_owned(),
                serde_json::json!(streams.stats()),
            );
        }
        #[cfg(feature = "s3")]
        if let Some(s3) = &self.s3 {
            out.insert("s3".to_owned(), serde_json::json!(s3.stats()));
        }
        serde_json::Value::Object(out)
    }

    /// Reset in-memory state across enabled data-plane services for `POST /_rustack/admin/reset`.
    pub(crate) fn admin_reset(&self) -> serde_json::Value {
        let mut reset_services = Vec::<&'static str>::new();
        #[cfg(feature = "dynamodb")]
        if let Some(dynamodb) = &self.dynamodb {
            dynamodb.reset();
            reset_services.push("dynamodb");
        }
        #[cfg(feature = "dynamodbstreams")]
        if let Some(streams) = &self.dynamodb_streams {
            streams.reset();
            reset_services.push("dynamodbstreams");
        }
        #[cfg(feature = "s3")]
        if let Some(s3) = &self.s3 {
            s3.reset();
            reset_services.push("s3");
        }
        #[cfg(feature = "sqs")]
        if let Some(sqs) = &self.sqs {
            sqs.reset();
            reset_services.push("sqs");
        }
        #[cfg(feature = "ssm")]
        if let Some(ssm) = &self.ssm {
            ssm.import_snapshot(rustack_ssm_core::storage::ParameterStoreSnapshot::default());
            reset_services.push("ssm");
        }
        serde_json::json!({
            "status": "ok",
            "reset": reset_services,
        })
    }

    /// Quiesce producers before the unique workflow supervisor drains.
    #[cfg(any(feature = "events", feature = "sns", feature = "dynamodb"))]
    pub(crate) async fn quiesce_producers(&self, deadline: tokio::time::Instant) -> Result<()> {
        check_deadline(deadline)?;
        #[cfg(feature = "lambda")]
        if let Some(esm) = &self.esm_supervisor {
            tokio::time::timeout_at(deadline, esm.stop())
                .await
                .context("ESM supervisor stop deadline exceeded")?;
        }
        #[cfg(feature = "dynamodb")]
        if let Some(reaper) = &self.dynamodb_ttl_reaper {
            tokio::time::timeout_at(deadline, reaper.stop())
                .await
                .context("DynamoDB TTL reaper stop deadline exceeded")?;
        }
        #[cfg(feature = "events")]
        if let Some(sched) = &self.events_scheduler {
            tokio::time::timeout_at(deadline, sched.stop())
                .await
                .context("EventBridge scheduler stop deadline exceeded")?;
        }
        #[cfg(feature = "events")]
        if let Some(events) = &self.events {
            tokio::time::timeout_at(deadline, events.quiesce())
                .await
                .context("EventBridge quiesce deadline exceeded")??;
        }
        #[cfg(feature = "sns")]
        if let Some(sns) = &self.sns {
            tokio::time::timeout_at(deadline, sns.quiesce())
                .await
                .context("SNS quiesce deadline exceeded")?;
        }
        #[cfg(feature = "dynamodb")]
        if let Some(dynamodb) = &self.dynamodb {
            tokio::time::timeout_at(deadline, dynamodb.quiesce())
                .await
                .context("DynamoDB quiesce deadline exceeded")??;
        }
        Ok(())
    }

    /// Downstream consumers stay available until workflow cleanup joins.
    #[cfg(any(feature = "lambda", feature = "sqs"))]
    pub(crate) async fn quiesce_consumers(&self, deadline: tokio::time::Instant) -> Result<()> {
        check_deadline(deadline)?;
        #[cfg(feature = "lambda")]
        if let Some(lambda) = &self.lambda {
            lambda
                .quiesce(deadline.saturating_duration_since(tokio::time::Instant::now()))
                .await?;
        }
        #[cfg(feature = "sqs")]
        if let Some(sqs) = &self.sqs {
            tokio::time::timeout_at(deadline, sqs.quiesce())
                .await
                .context("SQS quiesce deadline exceeded")??;
        }
        Ok(())
    }

    #[cfg(not(any(feature = "events", feature = "sns", feature = "dynamodb")))]
    pub(crate) fn quiesce_producers(&self, deadline: tokio::time::Instant) -> Ready<Result<()>> {
        tracing::debug!(workers = ?self.diagnostics(), "No producer services require quiescence");
        ready(check_deadline(deadline))
    }
    #[cfg(not(any(feature = "lambda", feature = "sqs")))]
    pub(crate) fn quiesce_consumers(&self, deadline: tokio::time::Instant) -> Ready<Result<()>> {
        tracing::debug!(workers = ?self.diagnostics(), "No consumer services require quiescence");
        ready(check_deadline(deadline))
    }

    /// Final resource destruction. Call only after the snapshot decision.
    pub(crate) async fn shutdown(&self, deadline: tokio::time::Instant) -> Result<()> {
        // After the snapshot decision, stop independent resource owners together:
        // a failed queue worker must not delay killing Lambda child processes.
        let ((), events_result, (), lambda_result, ()) = tokio::join!(
            async {
                #[cfg(feature = "lambda")]
                if let Some(esm) = &self.esm_supervisor {
                    esm.stop().await;
                }
                #[cfg(feature = "dynamodb")]
                if let Some(reaper) = &self.dynamodb_ttl_reaper {
                    reaper.stop().await;
                }
                #[cfg(feature = "events")]
                if let Some(sched) = &self.events_scheduler {
                    sched.stop().await;
                }
            },
            async {
                #[cfg(feature = "events")]
                if let Some(events) = &self.events {
                    events.shutdown().await?;
                }
                Result::<()>::Ok(())
            },
            async {
                #[cfg(feature = "sns")]
                if let Some(sns) = &self.sns {
                    sns.shutdown().await;
                }
            },
            async {
                #[cfg(feature = "lambda")]
                if let Some(lambda) = &self.lambda {
                    lambda.shutdown_before(deadline).await?;
                }
                Result::<()>::Ok(())
            },
            async {
                #[cfg(feature = "sqs")]
                if let Some(sqs) = &self.sqs {
                    sqs.shutdown_all().await;
                }
            },
        );
        events_result?;
        lambda_result?;
        check_deadline(deadline)
    }
}

fn check_deadline(deadline: tokio::time::Instant) -> Result<()> {
    anyhow::ensure!(
        tokio::time::Instant::now() < deadline,
        "runtime quiescence deadline exceeded"
    );
    Ok(())
}

#[cfg(test)]
mod diagnostic_tests {
    #[cfg(feature = "lambda")]
    use rustack_lambda_core::{config::LambdaConfig, provider::RustackLambda};

    use super::*;

    #[test]
    fn test_should_omit_admission_counts_without_an_installed_lambda_provider() {
        let value = serde_json::to_value(RuntimeWorkers::default().diagnostics()).unwrap();
        assert!(value.get("lambdaAdmission").is_none());
    }

    #[cfg(feature = "lambda")]
    #[tokio::test]
    async fn test_should_project_the_actual_installed_lambda_admission_without_starting_work() {
        let provider = Arc::new(RustackLambda::new(LambdaConfig::default()));
        let workers = RuntimeWorkers {
            lambda: Some(provider.clone()),
            ..RuntimeWorkers::default()
        };
        let value = serde_json::to_value(workers.diagnostics()).unwrap();
        assert_eq!(
            value.get("lambdaAdmission"),
            Some(&serde_json::json!({"acceptedInvocations":0,
            "activeExecutions":0,"accepting":true,"limits":{"acceptedInvocations":128,
            "activeExecutions":32,"defaultFunctionExecutions":8}}))
        );
        assert_eq!(provider.work_status().active_executions, 0);
    }
}
