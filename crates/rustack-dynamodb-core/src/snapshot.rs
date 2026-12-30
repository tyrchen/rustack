//! Snapshot support for DynamoDB tables and items.

use std::collections::HashMap;

use rustack_dynamodb_model::{
    AttributeValue,
    types::{
        AttributeDefinition, BillingMode, GlobalSecondaryIndex, KeySchemaElement,
        LocalSecondaryIndex, PointInTimeRecoverySpecification, ProvisionedThroughput,
        SSESpecification, StreamSpecification, TableStatus, Tag, TimeToLiveSpecification,
    },
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    index::{SecondaryIndex, SecondaryIndexKind, TableIndexSet},
    provider::{RustackDynamoDB, parse_key_schema},
    state::{DynamoDBServiceState, DynamoDBTable},
    storage::{KeySchema, StorageError, TableStorage},
    ttl::{TtlIndex, parse_ttl_epoch},
};

/// Errors raised while exporting or importing DynamoDB snapshots.
#[derive(Debug, Error)]
pub enum DynamoDBSnapshotError {
    /// The items of a table cannot be read; an incomplete snapshot is not returned.
    #[error("failed to read the items of DynamoDB table {table}: {source}")]
    ReadItems {
        /// Table name.
        table: String,
        /// Source error.
        #[source]
        source: StorageError,
    },
    /// Stored item no longer satisfies its table key schema.
    #[error("failed to restore DynamoDB item in table {table}: {source}")]
    RestoreItem {
        /// Table name.
        table: String,
        /// Source error.
        #[source]
        source: StorageError,
    },
    /// Table insertion failed while rebuilding state.
    #[error("failed to restore DynamoDB table {table}: {source}")]
    RestoreTable {
        /// Table name.
        table: String,
        /// Source error.
        #[source]
        source: Box<rustack_dynamodb_model::error::DynamoDBError>,
    },
}

/// Serializable DynamoDB service snapshot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DynamoDBSnapshot {
    /// Table snapshots.
    pub tables: Vec<DynamoDBTableSnapshot>,
}

/// Serializable DynamoDB table snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DynamoDBTableSnapshot {
    /// Table name.
    pub name: String,
    /// Table status.
    pub status: TableStatus,
    /// Key schema elements.
    pub key_schema_elements: Vec<KeySchemaElement>,
    /// Parsed key schema used by storage.
    pub key_schema: KeySchema,
    /// Attribute definitions.
    pub attribute_definitions: Vec<AttributeDefinition>,
    /// Billing mode.
    pub billing_mode: BillingMode,
    /// Provisioned throughput.
    pub provisioned_throughput: Option<ProvisionedThroughput>,
    /// Global secondary index definitions.
    pub gsi_definitions: Vec<GlobalSecondaryIndex>,
    /// Local secondary index definitions.
    pub lsi_definitions: Vec<LocalSecondaryIndex>,
    /// Stream specification.
    pub stream_specification: Option<StreamSpecification>,
    /// SSE specification.
    pub sse_specification: Option<SSESpecification>,
    /// Tags.
    pub tags: Vec<Tag>,
    /// TTL specification.
    pub ttl: Option<TimeToLiveSpecification>,
    /// PITR specification.
    pub point_in_time_recovery: PointInTimeRecoverySpecification,
    /// Table ARN.
    pub arn: String,
    /// Stable table ID.
    pub table_id: String,
    /// Creation timestamp.
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Stored items.
    pub items: Vec<HashMap<String, AttributeValue>>,
}

impl RustackDynamoDB {
    /// Export DynamoDB tables and items into a snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if the items of a table cannot be read.
    pub fn export_snapshot(&self) -> Result<DynamoDBSnapshot, DynamoDBSnapshotError> {
        let _operation = self.operation_gate.write();
        let mut tables = Vec::new();
        for table in self.state.snapshot_tables() {
            let items = table.storage.snapshot_items().map_err(|source| {
                DynamoDBSnapshotError::ReadItems {
                    table: table.name.clone(),
                    source,
                }
            })?;
            tables.push(DynamoDBTableSnapshot {
                name: table.name.clone(),
                status: table.status.clone(),
                key_schema_elements: table.key_schema_elements.clone(),
                key_schema: table.key_schema.clone(),
                attribute_definitions: table.attribute_definitions.read().clone(),
                billing_mode: table.billing_mode.read().clone(),
                provisioned_throughput: table.provisioned_throughput.read().clone(),
                gsi_definitions: table.gsi_definitions.read().clone(),
                lsi_definitions: table.lsi_definitions.clone(),
                stream_specification: table.stream_specification.read().clone(),
                sse_specification: table.sse_specification.clone(),
                tags: table.tags.read().clone(),
                ttl: table.ttl.read().clone(),
                point_in_time_recovery: table.point_in_time_recovery.read().clone(),
                arn: table.arn.clone(),
                table_id: table.table_id.clone(),
                created_at: table.created_at,
                items,
            });
        }

        Ok(DynamoDBSnapshot { tables })
    }

    /// Import DynamoDB tables and items from a snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if a stored item cannot be restored into its table.
    pub fn import_snapshot(&self, snapshot: DynamoDBSnapshot) -> Result<(), DynamoDBSnapshotError> {
        let _operation = self.operation_gate.write();
        let replacement = DynamoDBServiceState::new();
        for table_snapshot in snapshot.tables {
            let table_name = table_snapshot.name.clone();
            let read_error = |source| DynamoDBSnapshotError::ReadItems {
                table: table_name.clone(),
                source,
            };
            let storage = TableStorage::new(table_snapshot.key_schema.clone());
            for item in table_snapshot.items {
                storage
                    .put_item(item)
                    .map_err(|source| DynamoDBSnapshotError::RestoreItem {
                        table: table_name.clone(),
                        source,
                    })?;
            }

            let ttl_index = TtlIndex::default();
            if let Some(ref spec) = table_snapshot.ttl {
                if spec.enabled && !spec.attribute_name.is_empty() {
                    storage
                        .for_each_item(|pk, item| {
                            if let Some(exp) = parse_ttl_epoch(item, &spec.attribute_name) {
                                ttl_index.upsert(pk, Some(exp));
                            }
                        })
                        .map_err(read_error)?;
                }
            }

            let indexes = TableIndexSet::default();
            for gsi in &table_snapshot.gsi_definitions {
                if let Ok(schema) =
                    parse_key_schema(&gsi.key_schema, &table_snapshot.attribute_definitions)
                {
                    let idx = SecondaryIndex::new(
                        gsi.index_name.clone(),
                        SecondaryIndexKind::Global,
                        schema,
                        gsi.projection.clone(),
                        table_snapshot.key_schema.clone(),
                    );
                    idx.backfill_from(&storage).map_err(read_error)?;
                    indexes.insert(idx);
                }
            }
            for lsi in &table_snapshot.lsi_definitions {
                if let Ok(schema) =
                    parse_key_schema(&lsi.key_schema, &table_snapshot.attribute_definitions)
                {
                    let idx = SecondaryIndex::new(
                        lsi.index_name.clone(),
                        SecondaryIndexKind::Local,
                        schema,
                        lsi.projection.clone(),
                        table_snapshot.key_schema.clone(),
                    );
                    idx.backfill_from(&storage).map_err(read_error)?;
                    indexes.insert(idx);
                }
            }

            let table = DynamoDBTable {
                name: table_snapshot.name.clone(),
                status: table_snapshot.status,
                key_schema_elements: table_snapshot.key_schema_elements,
                key_schema: table_snapshot.key_schema,
                attribute_definitions: parking_lot::RwLock::new(
                    table_snapshot.attribute_definitions,
                ),
                billing_mode: parking_lot::RwLock::new(table_snapshot.billing_mode),
                provisioned_throughput: parking_lot::RwLock::new(
                    table_snapshot.provisioned_throughput,
                ),
                gsi_definitions: parking_lot::RwLock::new(table_snapshot.gsi_definitions),
                lsi_definitions: table_snapshot.lsi_definitions,
                indexes,
                stream_specification: parking_lot::RwLock::new(table_snapshot.stream_specification),
                sse_specification: table_snapshot.sse_specification,
                tags: parking_lot::RwLock::new(table_snapshot.tags),
                ttl: parking_lot::RwLock::new(table_snapshot.ttl),
                ttl_index,
                point_in_time_recovery: parking_lot::RwLock::new(
                    table_snapshot.point_in_time_recovery,
                ),
                arn: table_snapshot.arn,
                table_id: table_snapshot.table_id,
                created_at: table_snapshot.created_at,
                storage,
            };

            replacement.create_table(table).map_err(|source| {
                DynamoDBSnapshotError::RestoreTable {
                    table: table_name,
                    source: Box::new(source),
                }
            })?;
        }

        self.state.replace_from(replacement);
        self.tokens.clear();
        Ok(())
    }
}
