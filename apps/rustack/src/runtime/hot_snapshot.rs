//! In-memory named hot snapshots (`/_rustack/snapshots/hot`) and structural diffing.

#[cfg(any(feature = "dynamodb", feature = "s3"))]
use std::collections::BTreeMap;

use anyhow::Result;
use serde::Serialize;

use super::{RuntimeWorkers, SnapshotBlob};

/// In-memory named hot snapshot for instant rollback between chaos / benchmark runs.
///
/// DynamoDB and S3 snapshots remain strongly typed to power structural diffing
/// (`/_rustack/snapshots/hot/{a}/diff/{b}`), while all other stateful services
/// participate uniformly through `RuntimeWorkers::hot_snapshot_participants`.
pub(crate) struct HotSnapshotEntry {
    pub(crate) created_at_ms: i64,
    pub(crate) services_captured: Vec<&'static str>,
    #[cfg(feature = "dynamodb")]
    pub(crate) dynamodb: Option<rustack_dynamodb_core::snapshot::DynamoDBSnapshot>,
    #[cfg(feature = "s3")]
    pub(crate) s3: Option<(rustack_s3_core::snapshot::S3Snapshot, tempfile::TempDir)>,
    #[cfg(feature = "sqs")]
    pub(crate) sqs: Option<rustack_sqs_core::provider::SqsSnapshot>,
    #[cfg(feature = "lambda")]
    pub(crate) lambda: Option<rustack_lambda_core::provider::LambdaSnapshot>,
    pub(crate) participants: Vec<(rustack_core::ServiceId, SnapshotBlob)>,
}

/// Summary view of one named hot snapshot.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HotSnapshotInfo {
    pub(crate) name: String,
    pub(crate) created_at_ms: i64,
    pub(crate) services_captured: Vec<&'static str>,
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

impl RuntimeWorkers {
    /// List currently stored named hot snapshots.
    pub(crate) async fn list_hot_snapshots(&self) -> Vec<HotSnapshotInfo> {
        self.hot_snapshots
            .lock()
            .await
            .iter()
            .map(|(name, entry)| HotSnapshotInfo {
                name: name.clone(),
                created_at_ms: entry.created_at_ms,
                services_captured: entry.services_captured.clone(),
            })
            .collect()
    }

    /// Capture an in-memory hot snapshot across all 31 stateful services without stopping the
    /// server.
    pub(crate) async fn take_hot_snapshot(&self, name: String) -> Result<HotSnapshotInfo> {
        let created_at_ms = rustack_core::clock::global().now_millis();
        let mut services_captured = Vec::with_capacity(self.hot_snapshot_participants.len() + 4);
        #[cfg(feature = "dynamodb")]
        let dynamodb = if let Some(dynamodb) = &self.dynamodb {
            let snap = dynamodb
                .export_snapshot()
                .map_err(|err| anyhow::anyhow!("DynamoDB hot snapshot export failed: {err}"))?;
            services_captured.push("dynamodb");
            Some(snap)
        } else {
            None
        };
        #[cfg(feature = "s3")]
        let s3 = if let Some(s3) = &self.s3 {
            let dir = tempfile::tempdir()?;
            let snap = s3
                .export_snapshot(dir.path())
                .await
                .map_err(|err| anyhow::anyhow!("S3 hot snapshot export failed: {err}"))?;
            services_captured.push("s3");
            Some((snap, dir))
        } else {
            None
        };
        #[cfg(feature = "sqs")]
        let sqs = if let Some(sqs) = &self.sqs {
            let snap = sqs
                .export_snapshot()
                .await
                .map_err(|err| anyhow::anyhow!("SQS hot snapshot export failed: {err}"))?;
            services_captured.push("sqs");
            Some(snap)
        } else {
            None
        };
        #[cfg(feature = "lambda")]
        let lambda = self.lambda.as_ref().map(|l| {
            services_captured.push("lambda");
            l.export_snapshot()
        });

        let mut participants = Vec::with_capacity(self.hot_snapshot_participants.len());
        for participant in &self.hot_snapshot_participants {
            let id = participant.service_id();
            let blob = participant.capture().await?;
            services_captured.push(id.as_str());
            participants.push((id, blob));
        }

        let info = HotSnapshotInfo {
            name: name.clone(),
            created_at_ms,
            services_captured: services_captured.clone(),
        };
        self.hot_snapshots.lock().await.insert(
            name,
            HotSnapshotEntry {
                created_at_ms,
                services_captured,
                #[cfg(feature = "dynamodb")]
                dynamodb,
                #[cfg(feature = "s3")]
                s3,
                #[cfg(feature = "sqs")]
                sqs,
                #[cfg(feature = "lambda")]
                lambda,
                participants,
            },
        );
        Ok(info)
    }

    /// Restore all stateful service stores from a previously captured hot snapshot.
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
        #[cfg(feature = "s3")]
        if let (Some(s3), Some((snap, dir))) = (&self.s3, &entry.s3) {
            s3.import_snapshot(snap.clone(), dir.path())
                .await
                .map_err(|err| anyhow::anyhow!("S3 hot snapshot restore failed: {err}"))?;
        }
        #[cfg(feature = "sqs")]
        if let (Some(sqs), Some(snap)) = (&self.sqs, &entry.sqs) {
            sqs.import_snapshot(snap.clone())
                .await
                .map_err(|err| anyhow::anyhow!("SQS hot snapshot restore failed: {err}"))?;
        }
        #[cfg(feature = "lambda")]
        if let (Some(lambda), Some(snap)) = (&self.lambda, &entry.lambda) {
            lambda
                .import_snapshot(snap.clone())
                .await
                .map_err(|err| anyhow::anyhow!("Lambda hot snapshot restore failed: {err}"))?;
        }
        for (id, blob) in &entry.participants {
            if let Some(participant) = self
                .hot_snapshot_participants
                .iter()
                .find(|p| p.service_id() == *id)
            {
                participant.restore(std::sync::Arc::clone(blob)).await?;
            }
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
        #[cfg(not(any(feature = "dynamodb", feature = "s3")))]
        let _ = (a, b);

        #[cfg_attr(not(feature = "dynamodb"), allow(unused_mut))]
        let mut ddb_added = Vec::new();
        #[cfg_attr(not(feature = "dynamodb"), allow(unused_mut))]
        let mut ddb_removed = Vec::new();
        #[cfg_attr(not(feature = "dynamodb"), allow(unused_mut))]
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

        #[cfg_attr(not(feature = "s3"), allow(unused_mut))]
        let mut s3_added = Vec::new();
        #[cfg_attr(not(feature = "s3"), allow(unused_mut))]
        let mut s3_removed = Vec::new();
        #[cfg_attr(not(feature = "s3"), allow(unused_mut))]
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
}
