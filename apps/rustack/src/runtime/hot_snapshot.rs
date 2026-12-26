//! In-memory named hot snapshots (`/_rustack/snapshots/hot`) and structural diffing.

#[cfg(any(feature = "dynamodb", feature = "s3"))]
use std::collections::BTreeMap;

use anyhow::Result;
use serde::Serialize;

use super::RuntimeWorkers;

/// In-memory named hot snapshot for instant rollback between chaos / benchmark runs.
pub(crate) struct HotSnapshotEntry {
    pub(crate) created_at_ms: i64,
    pub(crate) services_captured: Vec<&'static str>,
    #[cfg(feature = "dynamodb")]
    pub(crate) dynamodb: Option<rustack_dynamodb_core::snapshot::DynamoDBSnapshot>,
    #[cfg(feature = "dynamodbstreams")]
    pub(crate) dynamodb_streams: Option<rustack_dynamodbstreams_core::storage::StreamStoreSnapshot>,
    #[cfg(feature = "s3")]
    pub(crate) s3: Option<(rustack_s3_core::snapshot::S3Snapshot, tempfile::TempDir)>,
    #[cfg(feature = "ssm")]
    pub(crate) ssm: Option<rustack_ssm_core::storage::ParameterStoreSnapshot>,
    #[cfg(feature = "sqs")]
    pub(crate) sqs: Option<rustack_sqs_core::provider::SqsSnapshot>,
    #[cfg(feature = "iam")]
    pub(crate) iam: Option<rustack_iam_core::store::IamStoreSnapshot>,
    #[cfg(feature = "lambda")]
    pub(crate) lambda: Option<rustack_lambda_core::provider::LambdaSnapshot>,
    #[cfg(feature = "secretsmanager")]
    pub(crate) secretsmanager:
        Option<Vec<(String, rustack_secretsmanager_core::storage::SecretRecord)>>,
    pub(crate) route53: Option<crate::services::route53::Route53Snapshot>,
    pub(crate) bedrock_agent: Option<crate::services::bedrock_agent::BedrockAgentSnapshot>,
    pub(crate) cognito_identity: Option<crate::services::cognito_identity::CognitoIdentitySnapshot>,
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

    /// Capture an in-memory hot snapshot across core stateful services without stopping the
    /// server (DynamoDB, Streams, S3, SSM, SQS, IAM, Lambda, Secrets Manager, Route 53,
    /// Bedrock Agent Runtime, Cognito Identity).
    #[allow(clippy::too_many_lines)]
    pub(crate) async fn take_hot_snapshot(&self, name: String) -> Result<HotSnapshotInfo> {
        let created_at_ms = rustack_core::clock::global().now_millis();
        let mut services_captured = Vec::new();
        #[cfg(feature = "dynamodb")]
        let dynamodb = self.dynamodb.as_ref().map(|d| {
            services_captured.push("dynamodb");
            d.export_snapshot()
        });
        #[cfg(feature = "dynamodbstreams")]
        let dynamodb_streams = self.dynamodb_streams.as_ref().map(|s| {
            services_captured.push("dynamodbstreams");
            s.export_snapshot()
        });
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
        #[cfg(feature = "ssm")]
        let ssm = self.ssm.as_ref().map(|s| {
            services_captured.push("ssm");
            s.export_snapshot()
        });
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
        #[cfg(feature = "iam")]
        let iam = self.iam.as_ref().map(|i| {
            services_captured.push("iam");
            i.export_snapshot()
        });
        #[cfg(feature = "lambda")]
        let lambda = self.lambda.as_ref().map(|l| {
            services_captured.push("lambda");
            l.export_snapshot()
        });
        #[cfg(feature = "secretsmanager")]
        let secretsmanager = self.secretsmanager.as_ref().map(|sm| {
            services_captured.push("secretsmanager");
            sm.export_snapshot()
        });
        let route53 = self.route53.as_ref().map(|r| {
            services_captured.push("route53");
            r.export_snapshot()
        });
        let bedrock_agent = self.bedrock_agent.as_ref().map(|b| {
            services_captured.push("bedrock-agent-runtime");
            b.export_snapshot()
        });
        let cognito_identity = self.cognito_identity.as_ref().map(|c| {
            services_captured.push("cognito-identity");
            c.export_snapshot()
        });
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
                #[cfg(feature = "dynamodbstreams")]
                dynamodb_streams,
                #[cfg(feature = "s3")]
                s3,
                #[cfg(feature = "ssm")]
                ssm,
                #[cfg(feature = "sqs")]
                sqs,
                #[cfg(feature = "iam")]
                iam,
                #[cfg(feature = "lambda")]
                lambda,
                #[cfg(feature = "secretsmanager")]
                secretsmanager,
                route53,
                bedrock_agent,
                cognito_identity,
            },
        );
        Ok(info)
    }

    /// Restore stateful service stores from a previously captured hot snapshot.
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
        #[cfg(feature = "sqs")]
        if let (Some(sqs), Some(snap)) = (&self.sqs, &entry.sqs) {
            sqs.import_snapshot(snap.clone())
                .await
                .map_err(|err| anyhow::anyhow!("SQS hot snapshot restore failed: {err}"))?;
        }
        #[cfg(feature = "iam")]
        if let (Some(iam), Some(snap)) = (&self.iam, &entry.iam) {
            iam.import_snapshot(snap.clone());
        }
        #[cfg(feature = "lambda")]
        if let (Some(lambda), Some(snap)) = (&self.lambda, &entry.lambda) {
            lambda
                .import_snapshot(snap.clone())
                .await
                .map_err(|err| anyhow::anyhow!("Lambda hot snapshot restore failed: {err}"))?;
        }
        #[cfg(feature = "secretsmanager")]
        if let (Some(sm), Some(snap)) = (&self.secretsmanager, &entry.secretsmanager) {
            sm.import_snapshot(snap.clone());
        }
        if let (Some(r53), Some(snap)) = (&self.route53, &entry.route53) {
            r53.import_snapshot(snap.clone());
        }
        if let (Some(ba), Some(snap)) = (&self.bedrock_agent, &entry.bedrock_agent) {
            ba.import_snapshot(snap.clone());
        }
        if let (Some(ci), Some(snap)) = (&self.cognito_identity, &entry.cognito_identity) {
            ci.import_snapshot(snap.clone());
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
