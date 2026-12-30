//! Read-only data browser projections, Prometheus storage gauges, and
//! multi-tenant namespace cleanup for [`RuntimeWorkers`].

use rustack_core::NamespaceName;

use super::RuntimeWorkers;

impl RuntimeWorkers {
    /// Return `(dynamodb_bytes, s3_bytes)` storage footprint for FinOps and Prometheus gauges.
    #[cfg_attr(
        not(any(feature = "dynamodb", feature = "s3")),
        allow(clippy::unused_self)
    )]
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
    #[cfg_attr(
        not(any(feature = "dynamodb", feature = "dynamodbstreams", feature = "s3")),
        allow(clippy::unused_self, unused_mut)
    )]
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

    /// Browse DynamoDB tables summary for `GET /_rustack/browse/dynamodb`.
    #[cfg_attr(not(feature = "dynamodb"), allow(clippy::unused_self))]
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
    ///
    /// Returns `Ok(None)` if the table does not exist, and an error message if its items cannot
    /// be read.
    #[cfg_attr(
        not(feature = "dynamodb"),
        allow(clippy::unused_self, clippy::unnecessary_wraps)
    )]
    pub(crate) fn browse_dynamodb_table(
        &self,
        table_name: &str,
        limit: usize,
    ) -> Result<Option<serde_json::Value>, String> {
        #[cfg(feature = "dynamodb")]
        if let Some(ddb) = &self.dynamodb {
            return ddb
                .browse_table(table_name, limit)
                .map_err(|error| error.message);
        }
        let _ = (table_name, limit);
        Ok(None)
    }

    /// Browse S3 buckets summary for `GET /_rustack/browse/s3`.
    #[cfg_attr(not(feature = "s3"), allow(clippy::unused_self))]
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
    #[cfg_attr(not(feature = "s3"), allow(clippy::unused_self))]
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
    #[cfg_attr(
        not(feature = "sqs"),
        allow(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            clippy::unused_self
        )
    )]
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

    /// Delete all DynamoDB tables, S3 buckets, SSM parameters, Secrets Manager
    /// secrets, and SQS queues belonging to a validated isolated `X-Rustack-Namespace`,
    /// returning `(deleted_tables, deleted_buckets)`.
    #[cfg_attr(
        not(any(
            feature = "dynamodb",
            feature = "s3",
            feature = "ssm",
            feature = "secretsmanager",
            feature = "sqs"
        )),
        allow(clippy::unused_self)
    )]
    pub(crate) fn cleanup_namespace(&self, ns: &str) -> (usize, usize) {
        let Ok(validated) = NamespaceName::parse(ns) else {
            return (0, 0);
        };
        #[cfg(not(any(
            feature = "dynamodb",
            feature = "s3",
            feature = "ssm",
            feature = "secretsmanager",
            feature = "sqs"
        )))]
        let _ = validated;
        #[cfg(feature = "dynamodb")]
        let deleted_tables = self.dynamodb.as_ref().map_or(0, |d| {
            d.delete_tables_with_prefix(&validated.dynamodb_prefix())
        });
        #[cfg(not(feature = "dynamodb"))]
        let deleted_tables = 0usize;

        #[cfg(feature = "s3")]
        let deleted_buckets = self
            .s3
            .as_ref()
            .map_or(0, |s| s.delete_buckets_with_prefix(&validated.s3_prefix()));
        #[cfg(not(feature = "s3"))]
        let deleted_buckets = 0usize;

        #[cfg(feature = "ssm")]
        if let Some(ssm) = &self.ssm {
            let _ = ssm.delete_namespace_prefix(&validated.ssm_prefix());
        }
        #[cfg(feature = "secretsmanager")]
        if let Some(sm) = &self.secretsmanager {
            let _ = sm.delete_namespace_prefix(&validated.secret_prefix());
        }
        #[cfg(feature = "sqs")]
        if let Some(sqs) = &self.sqs {
            let _ = sqs.delete_namespace_prefix(&validated.sqs_prefix());
        }

        (deleted_tables, deleted_buckets)
    }
}
