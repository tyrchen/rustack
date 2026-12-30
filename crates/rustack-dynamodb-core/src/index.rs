//! Real in-memory sparse secondary indexes (GSI & LSI) for DynamoDB tables.
//!
//! Each index stores `(index_sort_key, table_primary_key)` tuples in a
//! per-index-partition [`BTreeSet`] inside a [`DashMap`], yielding:
//! - `O(log N + K)` index `Query` (replacing full-table scans),
//! - Sparse-index semantics (items missing index key attributes or with mismatched scalar types are
//!   excluded from the index),
//! - Accurate `KEYS_ONLY` / `INCLUDE` / `ALL` attribute projection,
//! - Live `item_count` and `index_size_bytes` statistics,
//! - Incremental maintenance on every table mutation and dynamic GSI creation/deletion via
//!   `UpdateTable`.

use std::{
    cmp::Ordering,
    collections::{BTreeSet, HashMap},
    ops::Bound,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering as AtomicOrdering},
    },
};

use dashmap::DashMap;
use rustack_dynamodb_model::{
    AttributeValue,
    types::{Projection, ProjectionType, ScalarAttributeType},
};

use crate::{
    capacity::write_units,
    storage::{
        KeySchema, PrimaryKey, SortKeyCondition, SortableAttributeValue, StorageError,
        TableStorage, calculate_item_size, partition_key_segment,
    },
};

/// Distinguishes Global Secondary Indexes from Local Secondary Indexes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecondaryIndexKind {
    /// Global Secondary Index (eventually consistent reads only).
    Global,
    /// Local Secondary Index (supports strongly consistent reads).
    Local,
}

/// Ordered representation of a base table's primary key for deterministic
/// tie-breaking inside a secondary index partition.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct OrderedPrimaryKey {
    partition_key: SortableAttributeValue,
    sort_key: SortableAttributeValue,
}

impl OrderedPrimaryKey {
    fn from_primary_key(pk: &PrimaryKey) -> Option<Self> {
        let partition_key =
            SortableAttributeValue::from_attribute_value("pk", &pk.partition_key).ok()?;
        let sort_key = pk
            .sort_key
            .clone()
            .unwrap_or(SortableAttributeValue::Sentinel);
        Some(Self {
            partition_key,
            sort_key,
        })
    }

    fn to_primary_key(&self) -> Option<PrimaryKey> {
        let partition_key = self.partition_key.to_attribute_value()?;
        let sort_key = if matches!(self.sort_key, SortableAttributeValue::Sentinel) {
            None
        } else {
            Some(self.sort_key.clone())
        };
        Some(PrimaryKey {
            partition_key,
            sort_key,
        })
    }
}

/// Result tuple returned by secondary index `query` and `scan` operations:
/// `(projected_items, last_evaluated_key, total_scanned_bytes)`.
pub type IndexPageResult = (
    Vec<HashMap<String, AttributeValue>>,
    Option<HashMap<String, AttributeValue>>,
    u64,
);

/// Entry stored inside each secondary-index partition `BTreeSet`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct IndexEntryKey {
    index_sort_key: SortableAttributeValue,
    primary_key: OrderedPrimaryKey,
}

/// A single live sparse secondary index (GSI or LSI).
#[derive(Debug)]
pub struct SecondaryIndex {
    /// Index name.
    pub name: String,
    /// Global or Local secondary index.
    pub kind: SecondaryIndexKind,
    /// Parsed key schema for the index itself.
    pub key_schema: KeySchema,
    /// Projection configuration (`ALL`, `KEYS_ONLY`, `INCLUDE`).
    pub projection: Projection,
    /// Parsed key schema of the owning base table.
    table_key_schema: KeySchema,
    /// Index partition key -> sorted set of `(index_sk, table_pk)`.
    data: DashMap<AttributeValue, BTreeSet<IndexEntryKey>>,
    /// Number of sparse items currently indexed.
    item_count: AtomicU64,
    /// Approximate size of projected items in bytes.
    size_bytes: AtomicU64,
}

impl SecondaryIndex {
    /// Create a new empty secondary index.
    #[must_use]
    pub fn new(
        name: String,
        kind: SecondaryIndexKind,
        key_schema: KeySchema,
        projection: Projection,
        table_key_schema: KeySchema,
    ) -> Self {
        Self {
            name,
            kind,
            key_schema,
            projection,
            table_key_schema,
            data: DashMap::new(),
            item_count: AtomicU64::new(0),
            size_bytes: AtomicU64::new(0),
        }
    }

    /// Number of items currently present in this sparse index.
    #[must_use]
    pub fn item_count(&self) -> u64 {
        self.item_count.load(AtomicOrdering::Relaxed)
    }

    /// Approximate size of all projected items in bytes.
    #[must_use]
    pub fn size_bytes(&self) -> u64 {
        self.size_bytes.load(AtomicOrdering::Relaxed)
    }

    /// Backfill this index from all existing items in `storage`.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::SpilledPartitionUnreadable` if a partition cannot be read back.
    pub fn backfill_from(&self, storage: &TableStorage) -> Result<(), StorageError> {
        storage.for_each_item(|pk, item| {
            self.apply_mutation(pk, None, Some(item));
        })
    }

    /// Apply a base-table item mutation (`Put`, `Update`, `Delete`, TTL reap)
    /// to keep this secondary index synchronized.
    pub fn apply_mutation(
        &self,
        table_pk: &PrimaryKey,
        old_item: Option<&HashMap<String, AttributeValue>>,
        new_item: Option<&HashMap<String, AttributeValue>>,
    ) {
        let Some(ordered_pk) = OrderedPrimaryKey::from_primary_key(table_pk) else {
            return;
        };
        let old_key = old_item.and_then(|item| self.extract_index_key(item));
        let new_key = new_item.and_then(|item| self.extract_index_key(item));

        if let (Some((old_pk, old_sk)), Some(old)) = (&old_key, old_item) {
            let entry_key = IndexEntryKey {
                index_sort_key: old_sk.clone(),
                primary_key: ordered_pk.clone(),
            };
            let (removed, became_empty) = if let Some(mut partition) = self.data.get_mut(old_pk) {
                let removed = partition.remove(&entry_key);
                (removed, partition.is_empty())
            } else {
                (false, false)
            };
            if became_empty {
                let _ = self.data.remove_if(old_pk, |_, set| set.is_empty());
            }
            if removed {
                let proj_size = self.projected_item_size(old);
                self.item_count.fetch_sub(1, AtomicOrdering::Relaxed);
                self.size_bytes
                    .fetch_sub(proj_size, AtomicOrdering::Relaxed);
            }
        }

        if let (Some((new_pk, new_sk)), Some(new)) = (new_key, new_item) {
            let entry_key = IndexEntryKey {
                index_sort_key: new_sk,
                primary_key: ordered_pk,
            };
            let inserted = {
                let mut partition = self.data.entry(new_pk).or_default();
                partition.insert(entry_key)
            };
            if inserted {
                let proj_size = self.projected_item_size(new);
                self.item_count.fetch_add(1, AtomicOrdering::Relaxed);
                self.size_bytes
                    .fetch_add(proj_size, AtomicOrdering::Relaxed);
            }
        }
    }

    /// Compute the WCU delta charged to this secondary index for a write.
    #[must_use]
    pub fn write_capacity_delta(
        &self,
        old_item: Option<&HashMap<String, AttributeValue>>,
        new_item: Option<&HashMap<String, AttributeValue>>,
    ) -> f64 {
        let old_key = old_item.and_then(|i| self.extract_index_key(i));
        let new_key = new_item.and_then(|i| self.extract_index_key(i));
        match (old_key, new_key) {
            (None, None) => 0.0,
            (Some(_), None) => old_item.map_or(0.0, |i| write_units(self.projected_item_size(i))),
            (None, Some(_)) => new_item.map_or(0.0, |i| write_units(self.projected_item_size(i))),
            (Some(ok), Some(nk)) => {
                let old_size = old_item.map_or(0, |i| self.projected_item_size(i));
                let new_size = new_item.map_or(0, |i| self.projected_item_size(i));
                if ok == nk {
                    write_units(old_size.max(new_size))
                } else {
                    // Index key changed: AWS charges delete of old index item + insert of new.
                    write_units(old_size) + write_units(new_size)
                }
            }
        }
    }

    /// Project a base-table item according to this index's `Projection` setting.
    #[must_use]
    pub fn project_item(
        &self,
        item: &HashMap<String, AttributeValue>,
    ) -> HashMap<String, AttributeValue> {
        match self.projection.projection_type.as_ref() {
            None | Some(ProjectionType::All) => item.clone(),
            Some(ProjectionType::KeysOnly) => {
                let mut projected = HashMap::with_capacity(4);
                self.copy_key_attributes(item, &mut projected);
                projected
            }
            Some(ProjectionType::Include) => {
                let mut projected =
                    HashMap::with_capacity(4 + self.projection.non_key_attributes.len());
                self.copy_key_attributes(item, &mut projected);
                for attr in &self.projection.non_key_attributes {
                    if let Some(val) = item.get(attr) {
                        projected.insert(attr.clone(), val.clone());
                    }
                }
                projected
            }
        }
    }

    /// Execute an `O(log N + K)` `Query` against this secondary index.
    ///
    /// Returns `(projected_items, last_evaluated_key, total_scanned_bytes)`.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::SpilledPartitionUnreadable` if a partition cannot be read back.
    pub fn query(
        &self,
        storage: &TableStorage,
        partition_value: &AttributeValue,
        sort_condition: Option<&SortKeyCondition>,
        scan_forward: bool,
        limit: Option<usize>,
        exclusive_start_key: &HashMap<String, AttributeValue>,
    ) -> Result<IndexPageResult, StorageError> {
        let (items, lek, bytes, _) = self.query_with_lag(
            storage,
            partition_value,
            sort_condition,
            scan_forward,
            limit,
            exclusive_start_key,
            true,
            0,
            0,
        )?;
        Ok((items, lek, bytes))
    }

    /// Execute an `O(log N + K)` `Query` against this secondary index honoring
    /// optional GSI/LSI MVCC replication lag (`!consistent_read && lag_ms > 0`).
    ///
    /// Returns `(projected_items, last_evaluated_key, total_scanned_bytes, stale_reads_served)`.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::SpilledPartitionUnreadable` if a partition cannot be read back.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn query_with_lag(
        &self,
        storage: &TableStorage,
        partition_value: &AttributeValue,
        sort_condition: Option<&SortKeyCondition>,
        scan_forward: bool,
        limit: Option<usize>,
        exclusive_start_key: &HashMap<String, AttributeValue>,
        consistent_read: bool,
        lag_ms: u64,
        now_ms: i64,
    ) -> Result<
        (
            Vec<HashMap<String, AttributeValue>>,
            Option<HashMap<String, AttributeValue>>,
            u64,
            u64,
        ),
        StorageError,
    > {
        const MAX_RESPONSE_BYTES: u64 = 1_048_576;

        let Some(partition) = self.data.get(partition_value) else {
            return Ok((Vec::new(), None, 0, 0));
        };

        let start_entry = if exclusive_start_key.is_empty() {
            None
        } else {
            self.extract_start_entry(exclusive_start_key)
        };

        let effective_limit = limit.unwrap_or(usize::MAX);
        let mut selected: Vec<HashMap<String, AttributeValue>> = Vec::new();
        let mut last_key_item: Option<HashMap<String, AttributeValue>> = None;
        let mut cumulative_size = 0u64;
        let mut stale_reads = 0u64;
        let mut has_more = false;

        let iter: Box<dyn Iterator<Item = &IndexEntryKey>> = if scan_forward {
            match &start_entry {
                Some(start) => {
                    Box::new(partition.range((Bound::Excluded(start), Bound::Unbounded)))
                }
                None => Box::new(partition.iter()),
            }
        } else {
            match &start_entry {
                Some(start) => Box::new(
                    partition
                        .range((Bound::Unbounded, Bound::Excluded(start)))
                        .rev(),
                ),
                None => Box::new(partition.iter().rev()),
            }
        };

        let effective_consistent = consistent_read && self.kind != SecondaryIndexKind::Global;
        for entry in iter {
            if let Some(cond) = sort_condition {
                if !cond.matches(&entry.index_sort_key) {
                    continue;
                }
            }
            let Some(pk) = entry.primary_key.to_primary_key() else {
                continue;
            };
            let (maybe_raw, stale) =
                storage.get_item_with_lag(&pk, effective_consistent, lag_ms, now_ms)?;
            if stale {
                stale_reads += 1;
            }
            let Some(raw_item) = maybe_raw else {
                continue;
            };
            let projected = self.project_item(&raw_item);
            let item_size = calculate_item_size(&projected);

            if selected.len() >= effective_limit {
                has_more = true;
                break;
            }
            if !selected.is_empty() && cumulative_size + item_size > MAX_RESPONSE_BYTES {
                has_more = true;
                break;
            }
            cumulative_size += item_size;
            last_key_item = Some(raw_item);
            selected.push(projected);
        }

        let last_evaluated_key = if has_more {
            last_key_item.map(|item| self.build_last_evaluated_key(&item))
        } else {
            None
        };

        Ok((selected, last_evaluated_key, cumulative_size, stale_reads))
    }

    /// Scan all sparse entries in this secondary index.
    ///
    /// Returns `(projected_items, last_evaluated_key, total_scanned_bytes)`.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::SpilledPartitionUnreadable` if a partition cannot be read back.
    pub fn scan(
        &self,
        storage: &TableStorage,
        limit: Option<usize>,
        exclusive_start_key: &HashMap<String, AttributeValue>,
        segment: Option<u32>,
        total_segments: Option<u32>,
    ) -> Result<IndexPageResult, StorageError> {
        let (items, lek, bytes, _) = self.scan_with_lag(
            storage,
            limit,
            exclusive_start_key,
            segment,
            total_segments,
            true,
            0,
            0,
        )?;
        Ok((items, lek, bytes))
    }

    /// Scan all sparse entries in this secondary index honoring optional
    /// GSI/LSI MVCC replication lag (`!consistent_read && lag_ms > 0`).
    ///
    /// # Errors
    ///
    /// Returns `StorageError::SpilledPartitionUnreadable` if a partition cannot be read back.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn scan_with_lag(
        &self,
        storage: &TableStorage,
        limit: Option<usize>,
        exclusive_start_key: &HashMap<String, AttributeValue>,
        segment: Option<u32>,
        total_segments: Option<u32>,
        consistent_read: bool,
        lag_ms: u64,
        now_ms: i64,
    ) -> Result<
        (
            Vec<HashMap<String, AttributeValue>>,
            Option<HashMap<String, AttributeValue>>,
            u64,
            u64,
        ),
        StorageError,
    > {
        const MAX_RESPONSE_BYTES: u64 = 1_048_576;

        let parallel_filter = segment.zip(total_segments);
        let mut partitions: Vec<_> = self
            .data
            .iter()
            .filter(|entry| {
                parallel_filter
                    .is_none_or(|(seg, total)| partition_key_segment(entry.key(), total) == seg)
            })
            .collect();
        partitions.sort_by(|a, b| compare_av(a.key(), b.key()));

        let start_pk = exclusive_start_key.get(&self.key_schema.partition_key.name);
        let start_entry = if exclusive_start_key.is_empty() {
            None
        } else {
            self.extract_start_entry(exclusive_start_key)
        };

        let effective_limit = limit.unwrap_or(usize::MAX);
        let mut selected = Vec::new();
        let mut last_key_item: Option<HashMap<String, AttributeValue>> = None;
        let mut cumulative_size = 0u64;
        let mut stale_reads = 0u64;
        let mut has_more = false;
        let effective_consistent = consistent_read && self.kind != SecondaryIndexKind::Global;

        'outer: for partition in &partitions {
            let part_pk = partition.key();
            let iter: Box<dyn Iterator<Item = &IndexEntryKey>> = if let Some(s_pk) = start_pk {
                match compare_av(part_pk, s_pk) {
                    Ordering::Less => continue,
                    Ordering::Equal => match &start_entry {
                        Some(start) => Box::new(
                            partition
                                .value()
                                .range((Bound::Excluded(start), Bound::Unbounded)),
                        ),
                        None => continue,
                    },
                    Ordering::Greater => Box::new(partition.value().iter()),
                }
            } else {
                Box::new(partition.value().iter())
            };

            for entry in iter {
                let Some(pk) = entry.primary_key.to_primary_key() else {
                    continue;
                };
                let (maybe_raw, stale) =
                    storage.get_item_with_lag(&pk, effective_consistent, lag_ms, now_ms)?;
                if stale {
                    stale_reads += 1;
                }
                let Some(raw_item) = maybe_raw else {
                    continue;
                };
                let projected = self.project_item(&raw_item);
                let item_size = calculate_item_size(&projected);

                if selected.len() >= effective_limit {
                    has_more = true;
                    break 'outer;
                }
                if !selected.is_empty() && cumulative_size + item_size > MAX_RESPONSE_BYTES {
                    has_more = true;
                    break 'outer;
                }
                cumulative_size += item_size;
                last_key_item = Some(raw_item);
                selected.push(projected);
            }
        }

        let last_evaluated_key = if has_more {
            last_key_item.map(|item| self.build_last_evaluated_key(&item))
        } else {
            None
        };

        Ok((selected, last_evaluated_key, cumulative_size, stale_reads))
    }

    fn extract_index_key(
        &self,
        item: &HashMap<String, AttributeValue>,
    ) -> Option<(AttributeValue, SortableAttributeValue)> {
        let pk_val = item.get(&self.key_schema.partition_key.name)?;
        if !matches_scalar_type(pk_val, &self.key_schema.partition_key.attr_type) {
            return None;
        }
        let sk_val = match &self.key_schema.sort_key {
            Some(sk_def) => {
                let val = item.get(&sk_def.name)?;
                if !matches_scalar_type(val, &sk_def.attr_type) {
                    return None;
                }
                SortableAttributeValue::from_attribute_value(&sk_def.name, val).ok()?
            }
            None => SortableAttributeValue::Sentinel,
        };
        Some((pk_val.clone(), sk_val))
    }

    fn extract_start_entry(
        &self,
        start_key: &HashMap<String, AttributeValue>,
    ) -> Option<IndexEntryKey> {
        let index_sort_key = match &self.key_schema.sort_key {
            Some(sk_def) => {
                let val = start_key.get(&sk_def.name)?;
                SortableAttributeValue::from_attribute_value(&sk_def.name, val).ok()?
            }
            None => SortableAttributeValue::Sentinel,
        };
        let table_pk_val = start_key.get(&self.table_key_schema.partition_key.name)?;
        let table_partition_key = SortableAttributeValue::from_attribute_value(
            &self.table_key_schema.partition_key.name,
            table_pk_val,
        )
        .ok()?;
        let table_sort_key = match &self.table_key_schema.sort_key {
            Some(sk_def) => {
                let val = start_key.get(&sk_def.name)?;
                SortableAttributeValue::from_attribute_value(&sk_def.name, val).ok()?
            }
            None => SortableAttributeValue::Sentinel,
        };
        Some(IndexEntryKey {
            index_sort_key,
            primary_key: OrderedPrimaryKey {
                partition_key: table_partition_key,
                sort_key: table_sort_key,
            },
        })
    }

    fn build_last_evaluated_key(
        &self,
        item: &HashMap<String, AttributeValue>,
    ) -> HashMap<String, AttributeValue> {
        let mut key = HashMap::with_capacity(4);
        self.copy_key_attributes(item, &mut key);
        key
    }

    fn copy_key_attributes(
        &self,
        src: &HashMap<String, AttributeValue>,
        dst: &mut HashMap<String, AttributeValue>,
    ) {
        for name in [
            Some(self.table_key_schema.partition_key.name.as_str()),
            self.table_key_schema
                .sort_key
                .as_ref()
                .map(|k| k.name.as_str()),
            Some(self.key_schema.partition_key.name.as_str()),
            self.key_schema.sort_key.as_ref().map(|k| k.name.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(val) = src.get(name) {
                dst.insert(name.to_owned(), val.clone());
            }
        }
    }

    fn projected_item_size(&self, item: &HashMap<String, AttributeValue>) -> u64 {
        match self.projection.projection_type.as_ref() {
            None | Some(ProjectionType::All) => calculate_item_size(item),
            _ => calculate_item_size(&self.project_item(item)),
        }
    }
}

/// Collection of all live GSI and LSI secondary indexes attached to a table.
#[derive(Debug, Default)]
pub struct TableIndexSet {
    indexes: DashMap<String, Arc<SecondaryIndex>>,
}

impl TableIndexSet {
    /// Returns `true` when the table has no active secondary indexes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.indexes.is_empty()
    }

    /// Insert or replace an index by name.
    pub fn insert(&self, index: SecondaryIndex) {
        self.indexes.insert(index.name.clone(), Arc::new(index));
    }

    /// Look up an index by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<SecondaryIndex>> {
        self.indexes.get(name).map(|r| Arc::clone(r.value()))
    }

    /// Remove an index by name (e.g. `UpdateTable` GSI delete).
    #[must_use]
    pub fn remove(&self, name: &str) -> Option<Arc<SecondaryIndex>> {
        self.indexes.remove(name).map(|(_, idx)| idx)
    }

    /// Return a snapshot of all live index handles.
    #[must_use]
    pub fn snapshot_indexes(&self) -> Vec<Arc<SecondaryIndex>> {
        self.indexes.iter().map(|r| Arc::clone(r.value())).collect()
    }

    /// Propagate a base-table mutation to every attached secondary index.
    pub fn apply_mutation(
        &self,
        table_pk: &PrimaryKey,
        old_item: Option<&HashMap<String, AttributeValue>>,
        new_item: Option<&HashMap<String, AttributeValue>>,
    ) {
        if self.indexes.is_empty() {
            return;
        }
        for entry in &self.indexes {
            entry.value().apply_mutation(table_pk, old_item, new_item);
        }
    }
}

fn matches_scalar_type(val: &AttributeValue, expected: &ScalarAttributeType) -> bool {
    match expected {
        ScalarAttributeType::S => matches!(val, AttributeValue::S(_)),
        ScalarAttributeType::N => matches!(val, AttributeValue::N(_)),
        ScalarAttributeType::B => matches!(val, AttributeValue::B(_)),
        ScalarAttributeType::Unknown(_) => false,
    }
}

fn compare_av(a: &AttributeValue, b: &AttributeValue) -> Ordering {
    let sa = SortableAttributeValue::from_attribute_value("pk", a);
    let sb = SortableAttributeValue::from_attribute_value("pk", b);
    match (sa, sb) {
        (Ok(x), Ok(y)) => x.cmp(&y),
        _ => Ordering::Equal,
    }
}
