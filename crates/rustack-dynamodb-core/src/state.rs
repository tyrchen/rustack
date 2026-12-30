//! DynamoDB service state management.

use std::sync::Arc;

use dashmap::DashMap;
use rustack_dynamodb_model::{
    error::DynamoDBError,
    types::{
        AttributeDefinition, BillingMode, BillingModeSummary, GlobalSecondaryIndex,
        GlobalSecondaryIndexDescription, GlobalSecondaryIndexWarmThroughputDescription,
        IndexStatus, KeySchemaElement, LocalSecondaryIndex, LocalSecondaryIndexDescription,
        PointInTimeRecoverySpecification, ProvisionedThroughput, ProvisionedThroughputDescription,
        SSEDescription, SSESpecification, SseStatus, SseType, StreamSpecification,
        TableDescription, TableStatus, TableWarmThroughputDescription, Tag,
        TimeToLiveSpecification,
    },
};
use serde::Serialize;

use crate::{
    index::TableIndexSet,
    storage::{KeySchema, TableStorage},
    ttl::TtlIndex,
};

/// Runtime statistics for a single DynamoDB table.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DynamoDBTableStats {
    /// Table name.
    pub name: String,
    /// Number of stored items.
    pub item_count: u64,
    /// Estimated total item bytes.
    pub total_size_bytes: u64,
    /// Number of live partitions, in memory and spilled to disk.
    pub partition_count: usize,
    /// Number of those partitions that memory pressure has moved to disk.
    pub spilled_partition_count: usize,
    /// Whether TTL is enabled on this table.
    pub ttl_enabled: bool,
    /// Number of entries currently tracked in the TTL expiration index.
    pub ttl_index_len: usize,
}

/// Aggregated runtime statistics for the DynamoDB service.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DynamoDBStats {
    /// Total number of tables.
    pub table_count: usize,
    /// Sum of items across all tables.
    pub total_items: u64,
    /// Sum of estimated item bytes across all tables.
    pub total_size_bytes: u64,
    /// Sum of allocated partition maps across all tables.
    pub total_partitions: usize,
    /// Sum of tracked TTL entries across all tables.
    pub total_ttl_indexed: usize,
    /// Number of remembered transaction idempotency tokens.
    pub active_tokens: usize,
    /// Per-table breakdown.
    pub tables: Vec<DynamoDBTableStats>,
}

/// Top-level DynamoDB service state.
#[derive(Debug)]
pub struct DynamoDBServiceState {
    /// All tables keyed by name.
    tables: DashMap<String, Arc<DynamoDBTable>>,
}

impl DynamoDBServiceState {
    /// Create a new empty service state.
    #[must_use]
    pub fn new() -> Self {
        Self {
            tables: DashMap::new(),
        }
    }

    /// Get a table by name.
    #[must_use]
    pub fn get_table(&self, name: &str) -> Option<Arc<DynamoDBTable>> {
        self.tables.get(name).map(|r| Arc::clone(r.value()))
    }

    /// Get a table or return `ResourceNotFoundException`.
    pub fn require_table(&self, name: &str) -> Result<Arc<DynamoDBTable>, DynamoDBError> {
        self.get_table(name).ok_or_else(|| {
            DynamoDBError::resource_not_found(format!(
                "Requested resource not found: Table: {name} not found"
            ))
        })
    }

    /// Insert a new table. Returns error if table already exists.
    pub fn create_table(&self, table: DynamoDBTable) -> Result<Arc<DynamoDBTable>, DynamoDBError> {
        let name = table.name.clone();
        let table = Arc::new(table);
        // Use entry API to atomically check + insert.
        match self.tables.entry(name) {
            dashmap::mapref::entry::Entry::Occupied(e) => Err(DynamoDBError::resource_in_use(
                format!("Table already exists: {}", e.key()),
            )),
            dashmap::mapref::entry::Entry::Vacant(e) => {
                let table = Arc::clone(&table);
                e.insert(table.clone());
                Ok(table)
            }
        }
    }

    /// Remove a table by name. Returns the removed table.
    pub fn delete_table(&self, name: &str) -> Result<Arc<DynamoDBTable>, DynamoDBError> {
        self.tables.remove(name).map(|(_, t)| t).ok_or_else(|| {
            DynamoDBError::resource_not_found(format!(
                "Requested resource not found: Table: {name} not found"
            ))
        })
    }

    /// List all table names (sorted).
    #[must_use]
    pub fn list_table_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.tables.iter().map(|r| r.key().clone()).collect();
        names.sort();
        names
    }

    /// Publish a validated replacement while the provider operation gate is held.
    pub(crate) fn replace_from(&self, replacement: Self) {
        self.tables.clear();
        for (name, table) in replacement.tables {
            self.tables.insert(name, table);
        }
    }

    /// Reset all state (remove all tables).
    pub fn reset(&self) {
        self.tables.clear();
    }

    /// Return all table handles sorted by table name for deterministic snapshot export.
    #[must_use]
    pub(crate) fn snapshot_tables(&self) -> Vec<Arc<DynamoDBTable>> {
        let mut tables: Vec<Arc<DynamoDBTable>> = self
            .tables
            .iter()
            .map(|entry| Arc::clone(entry.value()))
            .collect();
        tables.sort_by(|a, b| a.name.cmp(&b.name));
        tables
    }
}

impl Default for DynamoDBServiceState {
    fn default() -> Self {
        Self::new()
    }
}

/// A single DynamoDB table with metadata and storage.
#[derive(Debug)]
pub struct DynamoDBTable {
    /// Table name.
    pub name: String,
    /// Table status.
    pub status: TableStatus,
    /// Key schema elements.
    pub key_schema_elements: Vec<KeySchemaElement>,
    /// Parsed key schema for storage operations.
    pub key_schema: KeySchema,
    /// Attribute definitions.
    pub attribute_definitions: parking_lot::RwLock<Vec<AttributeDefinition>>,
    /// Billing mode.
    pub billing_mode: parking_lot::RwLock<BillingMode>,
    /// Provisioned throughput (metadata).
    pub provisioned_throughput: parking_lot::RwLock<Option<ProvisionedThroughput>>,
    /// Global secondary index definitions.
    pub gsi_definitions: parking_lot::RwLock<Vec<GlobalSecondaryIndex>>,
    /// Local secondary index definitions.
    pub lsi_definitions: Vec<LocalSecondaryIndex>,
    /// Live sparse secondary indexes (GSIs and LSIs).
    pub indexes: TableIndexSet,
    /// Stream specification.
    pub stream_specification: parking_lot::RwLock<Option<StreamSpecification>>,
    /// SSE specification.
    pub sse_specification: Option<SSESpecification>,
    /// Tags.
    pub tags: parking_lot::RwLock<Vec<Tag>>,
    /// Time-to-Live specification.
    pub ttl: parking_lot::RwLock<Option<TimeToLiveSpecification>>,
    /// Per-table ordered expiration index maintained when TTL is enabled.
    pub ttl_index: TtlIndex,
    /// Point-in-time recovery specification.
    pub point_in_time_recovery: parking_lot::RwLock<PointInTimeRecoverySpecification>,
    /// Table ARN.
    pub arn: String,
    /// Stable table ID (UUID v4), assigned at creation time.
    pub table_id: String,
    /// Creation timestamp.
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Item storage engine.
    pub storage: TableStorage,
}

impl DynamoDBTable {
    /// Returns the active TTL attribute name if TTL is currently enabled.
    #[must_use]
    pub fn active_ttl_attribute(&self) -> Option<String> {
        let guard = self.ttl.read();
        guard
            .as_ref()
            .filter(|spec| spec.enabled && !spec.attribute_name.is_empty())
            .map(|spec| spec.attribute_name.clone())
    }

    /// Build a `TableDescription` from this table's metadata.
    #[must_use]
    pub fn to_description(&self) -> TableDescription {
        #[allow(clippy::cast_precision_loss)] // Acceptable: DynamoDB returns epoch seconds as f64
        let creation_time = self.created_at.timestamp_millis() as f64 / 1000.0;
        TableDescription {
            table_name: Some(self.name.clone()),
            table_status: Some(self.status.clone()),
            key_schema: self.key_schema_elements.clone(),
            attribute_definitions: self.attribute_definitions.read().clone(),
            table_arn: Some(self.arn.clone()),
            table_id: Some(self.table_id.clone()),
            creation_date_time: Some(creation_time),
            item_count: Some(i64::try_from(self.storage.item_count()).unwrap_or(i64::MAX)),
            table_size_bytes: Some(
                i64::try_from(self.storage.total_size_bytes()).unwrap_or(i64::MAX),
            ),
            billing_mode_summary: Some(BillingModeSummary {
                billing_mode: Some(self.billing_mode.read().clone()),
                last_update_to_pay_per_request_date_time: Some(creation_time),
            }),
            provisioned_throughput: Some(self.provisioned_throughput_description()),
            warm_throughput: Some(default_table_warm_throughput()),
            global_secondary_indexes: self
                .gsi_definitions
                .read()
                .iter()
                .map(|gsi| {
                    let live = self.indexes.get(&gsi.index_name);
                    let idx_items = live
                        .as_ref()
                        .map_or(0, |i| i64::try_from(i.item_count()).unwrap_or(i64::MAX));
                    let idx_bytes = live
                        .as_ref()
                        .map_or(0, |i| i64::try_from(i.size_bytes()).unwrap_or(i64::MAX));
                    GlobalSecondaryIndexDescription {
                        index_name: Some(gsi.index_name.clone()),
                        key_schema: gsi.key_schema.clone(),
                        projection: Some(gsi.projection.clone()),
                        index_status: Some(IndexStatus::Active),
                        provisioned_throughput: gsi.provisioned_throughput.as_ref().map(|pt| {
                            ProvisionedThroughputDescription {
                                read_capacity_units: pt.read_capacity_units,
                                write_capacity_units: pt.write_capacity_units,
                                ..Default::default()
                            }
                        }),
                        index_size_bytes: Some(idx_bytes),
                        warm_throughput: Some(default_gsi_warm_throughput()),
                        item_count: Some(idx_items),
                        index_arn: Some(format!("{}/index/{}", self.arn, gsi.index_name)),
                        ..Default::default()
                    }
                })
                .collect(),
            local_secondary_indexes: self
                .lsi_definitions
                .iter()
                .map(|lsi| {
                    let live = self.indexes.get(&lsi.index_name);
                    let idx_items = live
                        .as_ref()
                        .map_or(0, |i| i64::try_from(i.item_count()).unwrap_or(i64::MAX));
                    let idx_bytes = live
                        .as_ref()
                        .map_or(0, |i| i64::try_from(i.size_bytes()).unwrap_or(i64::MAX));
                    LocalSecondaryIndexDescription {
                        index_name: Some(lsi.index_name.clone()),
                        key_schema: lsi.key_schema.clone(),
                        projection: Some(lsi.projection.clone()),
                        index_size_bytes: Some(idx_bytes),
                        item_count: Some(idx_items),
                        index_arn: Some(format!("{}/index/{}", self.arn, lsi.index_name)),
                    }
                })
                .collect(),
            stream_specification: self.stream_specification.read().clone(),
            sse_description: self.sse_specification.as_ref().map(|_| SSEDescription {
                status: Some(SseStatus::Enabled),
                sse_type: Some(SseType::Aes256),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// Build a stripped `TableDescription` for the `DeleteTable` response.
    ///
    /// Per DynamoDB specification, `DeleteTable` does not include `KeySchema`,
    /// `AttributeDefinitions`, `CreationDateTime`, `GlobalSecondaryIndexes`,
    /// or `LocalSecondaryIndexes` in its response.
    #[must_use]
    pub fn to_delete_description(&self) -> TableDescription {
        #[allow(clippy::cast_precision_loss)]
        let creation_time = self.created_at.timestamp_millis() as f64 / 1000.0;
        TableDescription {
            table_name: Some(self.name.clone()),
            table_status: Some(TableStatus::Deleting),
            table_arn: Some(self.arn.clone()),
            table_id: Some(self.table_id.clone()),
            item_count: Some(i64::try_from(self.storage.item_count()).unwrap_or(i64::MAX)),
            table_size_bytes: Some(
                i64::try_from(self.storage.total_size_bytes()).unwrap_or(i64::MAX),
            ),
            billing_mode_summary: Some(BillingModeSummary {
                billing_mode: Some(self.billing_mode.read().clone()),
                last_update_to_pay_per_request_date_time: Some(creation_time),
            }),
            provisioned_throughput: Some(self.provisioned_throughput_description()),
            warm_throughput: Some(default_table_warm_throughput()),
            ..Default::default()
        }
    }

    /// Build the `ProvisionedThroughputDescription` for this table.
    fn provisioned_throughput_description(&self) -> ProvisionedThroughputDescription {
        self.provisioned_throughput.read().as_ref().map_or_else(
            || ProvisionedThroughputDescription {
                read_capacity_units: 0,
                write_capacity_units: 0,
                number_of_decreases_today: Some(0),
                ..Default::default()
            },
            |pt| ProvisionedThroughputDescription {
                read_capacity_units: pt.read_capacity_units,
                write_capacity_units: pt.write_capacity_units,
                number_of_decreases_today: Some(0),
                ..Default::default()
            },
        )
    }
}

fn default_table_warm_throughput() -> TableWarmThroughputDescription {
    TableWarmThroughputDescription {
        read_units_per_second: Some(12_000),
        write_units_per_second: Some(4_000),
        status: Some(TableStatus::Active),
    }
}

fn default_gsi_warm_throughput() -> GlobalSecondaryIndexWarmThroughputDescription {
    GlobalSecondaryIndexWarmThroughputDescription {
        read_units_per_second: Some(12_000),
        write_units_per_second: Some(4_000),
        status: Some(IndexStatus::Active),
    }
}
