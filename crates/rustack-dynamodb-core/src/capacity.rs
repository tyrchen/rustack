//! AWS DynamoDB `ReturnConsumedCapacity` calculation engine.
//!
//! Implements official DynamoDB capacity unit accounting:
//! - Write capacity units (WCU): `ceil(max(bytes, 1) / 1024)` (2x for transactions).
//! - Read capacity units (RCU): `ceil(max(bytes, 1) / 4096)` (0.5x for eventually consistent reads,
//!   1.0x for strongly consistent reads, 2.0x for transactions).
//! - `Query` / `Scan`: aggregate all scanned item bytes *before* `FilterExpression` and round up
//!   once, rather than per item.

use std::collections::{BTreeMap, HashMap};

use rustack_dynamodb_model::{
    AttributeValue,
    types::{Capacity, ConsumedCapacity, ReturnConsumedCapacity},
};

use crate::{index::SecondaryIndexKind, state::DynamoDBTable, storage::calculate_item_size};

/// DynamoDB write capacity unit granularity (1 KiB).
const WCU_BLOCK_BYTES: u64 = 1024;

/// DynamoDB read capacity unit granularity (4 KiB).
const RCU_BLOCK_BYTES: u64 = 4096;

/// Compute write capacity units for a single item of `bytes`.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn write_units(bytes: u64) -> f64 {
    bytes.max(1).div_ceil(WCU_BLOCK_BYTES) as f64
}

/// Compute read capacity units for a read covering `bytes`.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn read_units(bytes: u64, consistent: bool) -> f64 {
    let blocks = bytes.max(1).div_ceil(RCU_BLOCK_BYTES) as f64;
    if consistent { blocks } else { blocks * 0.5 }
}

/// Compute transactional write capacity units (2x standard WCU).
#[must_use]
pub fn transact_write_units(bytes: u64) -> f64 {
    write_units(bytes) * 2.0
}

/// Compute transactional read capacity units (2x strongly consistent RCU).
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn transact_read_units(bytes: u64) -> f64 {
    (bytes.max(1).div_ceil(RCU_BLOCK_BYTES) as f64) * 2.0
}

fn write_capacity_entry(wcu: f64) -> Capacity {
    Capacity {
        read_capacity_units: None,
        write_capacity_units: Some(wcu),
        capacity_units: Some(wcu),
    }
}

fn read_capacity_entry(rcu: f64) -> Capacity {
    Capacity {
        read_capacity_units: Some(rcu),
        write_capacity_units: None,
        capacity_units: Some(rcu),
    }
}

/// Build `ConsumedCapacity` for a single-item write (`PutItem`, `UpdateItem`,
/// `DeleteItem`).
#[must_use]
#[allow(clippy::implicit_hasher)]
pub fn single_write_capacity(
    mode: Option<&ReturnConsumedCapacity>,
    table: &DynamoDBTable,
    old_item: Option<&HashMap<String, AttributeValue>>,
    new_item: Option<&HashMap<String, AttributeValue>>,
) -> Option<ConsumedCapacity> {
    let mode = mode.filter(|m| m.should_report())?;
    let old_bytes = old_item.map_or(0, calculate_item_size);
    let new_bytes = new_item.map_or(0, calculate_item_size);
    let table_wcu = write_units(old_bytes.max(new_bytes));

    let mut total_wcu = table_wcu;
    let mut gsi_caps = HashMap::new();
    let mut lsi_caps = HashMap::new();

    for idx in table.indexes.snapshot_indexes() {
        let idx_wcu = idx.write_capacity_delta(old_item, new_item);
        if idx_wcu > 0.0 {
            total_wcu += idx_wcu;
            if mode.should_report_indexes() {
                match idx.kind {
                    SecondaryIndexKind::Global => {
                        gsi_caps.insert(idx.name.clone(), write_capacity_entry(idx_wcu));
                    }
                    SecondaryIndexKind::Local => {
                        lsi_caps.insert(idx.name.clone(), write_capacity_entry(idx_wcu));
                    }
                }
            }
        }
    }

    Some(ConsumedCapacity {
        table_name: Some(table.name.clone()),
        capacity_units: Some(total_wcu),
        read_capacity_units: None,
        write_capacity_units: Some(total_wcu),
        table: mode
            .should_report_indexes()
            .then(|| write_capacity_entry(table_wcu)),
        local_secondary_indexes: lsi_caps,
        global_secondary_indexes: gsi_caps,
    })
}

/// Build `ConsumedCapacity` for a single-item read (`GetItem`).
#[must_use]
pub fn single_read_capacity(
    mode: Option<&ReturnConsumedCapacity>,
    table_name: &str,
    item_bytes: u64,
    consistent: bool,
) -> Option<ConsumedCapacity> {
    let mode = mode.filter(|m| m.should_report())?;
    let rcu = read_units(item_bytes, consistent);
    Some(ConsumedCapacity {
        table_name: Some(table_name.to_owned()),
        capacity_units: Some(rcu),
        read_capacity_units: Some(rcu),
        write_capacity_units: None,
        table: mode
            .should_report_indexes()
            .then(|| read_capacity_entry(rcu)),
        local_secondary_indexes: HashMap::new(),
        global_secondary_indexes: HashMap::new(),
    })
}

/// Build `ConsumedCapacity` for a `Query` or `Scan` over a base table or
/// secondary index.
#[must_use]
pub fn range_read_capacity(
    mode: Option<&ReturnConsumedCapacity>,
    table_name: &str,
    index: Option<(&str, SecondaryIndexKind)>,
    total_scanned_bytes: u64,
    consistent: bool,
) -> Option<ConsumedCapacity> {
    let mode = mode.filter(|m| m.should_report())?;
    let effective_consistent =
        consistent && !matches!(index, Some((_, SecondaryIndexKind::Global)));
    let rcu = read_units(total_scanned_bytes, effective_consistent);

    let mut gsi_caps = HashMap::new();
    let mut lsi_caps = HashMap::new();
    let table_cap = if mode.should_report_indexes() {
        match index {
            Some((idx_name, SecondaryIndexKind::Global)) => {
                gsi_caps.insert(idx_name.to_owned(), read_capacity_entry(rcu));
                Some(read_capacity_entry(0.0))
            }
            Some((idx_name, SecondaryIndexKind::Local)) => {
                lsi_caps.insert(idx_name.to_owned(), read_capacity_entry(rcu));
                Some(read_capacity_entry(0.0))
            }
            None => Some(read_capacity_entry(rcu)),
        }
    } else {
        None
    };

    Some(ConsumedCapacity {
        table_name: Some(table_name.to_owned()),
        capacity_units: Some(rcu),
        read_capacity_units: Some(rcu),
        write_capacity_units: None,
        table: table_cap,
        local_secondary_indexes: lsi_caps,
        global_secondary_indexes: gsi_caps,
    })
}

#[derive(Debug, Default)]
struct TableBucket {
    table_units: f64,
    gsi_units: HashMap<String, f64>,
    lsi_units: HashMap<String, f64>,
    is_write: bool,
}

/// Per-table accumulator for batch and transaction capacity reporting.
#[derive(Debug, Default)]
pub struct BatchCapacityAccumulator {
    mode: ReturnConsumedCapacity,
    buckets: BTreeMap<String, TableBucket>,
}

impl BatchCapacityAccumulator {
    /// Create a new accumulator for the requested reporting mode.
    #[must_use]
    pub fn new(mode: Option<&ReturnConsumedCapacity>) -> Self {
        Self {
            mode: mode.cloned().unwrap_or(ReturnConsumedCapacity::None),
            buckets: BTreeMap::new(),
        }
    }

    /// Whether capacity accounting is enabled for this request.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.mode.should_report()
    }

    /// Record a read operation against `table_name`.
    pub fn add_read(&mut self, table_name: &str, rcu: f64) {
        if !self.is_enabled() {
            return;
        }
        let bucket = self.buckets.entry(table_name.to_owned()).or_default();
        bucket.table_units += rcu;
        bucket.is_write = false;
    }

    /// Record a write (or transactional write/condition check) against `table`.
    pub fn add_write(
        &mut self,
        table: &DynamoDBTable,
        old_item: Option<&HashMap<String, AttributeValue>>,
        new_item: Option<&HashMap<String, AttributeValue>>,
        multiplier: f64,
    ) {
        if !self.is_enabled() {
            return;
        }
        let old_bytes = old_item.map_or(0, calculate_item_size);
        let new_bytes = new_item.map_or(0, calculate_item_size);
        let table_wcu = write_units(old_bytes.max(new_bytes)) * multiplier;
        let bucket = self.buckets.entry(table.name.clone()).or_default();
        bucket.table_units += table_wcu;
        bucket.is_write = true;

        for idx in table.indexes.snapshot_indexes() {
            let idx_wcu = idx.write_capacity_delta(old_item, new_item) * multiplier;
            if idx_wcu > 0.0 {
                match idx.kind {
                    SecondaryIndexKind::Global => {
                        *bucket.gsi_units.entry(idx.name.clone()).or_insert(0.0) += idx_wcu;
                    }
                    SecondaryIndexKind::Local => {
                        *bucket.lsi_units.entry(idx.name.clone()).or_insert(0.0) += idx_wcu;
                    }
                }
            }
        }
    }

    /// Finalize into DynamoDB `Vec<ConsumedCapacity>`.
    #[must_use]
    pub fn finish(self) -> Vec<ConsumedCapacity> {
        if !self.mode.should_report() {
            return Vec::new();
        }
        let include_indexes = self.mode.should_report_indexes();
        self.buckets
            .into_iter()
            .map(|(table_name, bucket)| {
                let gsi_total: f64 = bucket.gsi_units.values().sum();
                let lsi_total: f64 = bucket.lsi_units.values().sum();
                let total = bucket.table_units + gsi_total + lsi_total;

                let (read_cu, write_cu, table_cap) = if bucket.is_write {
                    (
                        None,
                        Some(total),
                        include_indexes.then(|| write_capacity_entry(bucket.table_units)),
                    )
                } else {
                    (
                        Some(total),
                        None,
                        include_indexes.then(|| read_capacity_entry(bucket.table_units)),
                    )
                };

                let global_secondary_indexes = if include_indexes {
                    bucket
                        .gsi_units
                        .into_iter()
                        .map(|(k, v)| (k, write_capacity_entry(v)))
                        .collect()
                } else {
                    HashMap::new()
                };
                let local_secondary_indexes = if include_indexes {
                    bucket
                        .lsi_units
                        .into_iter()
                        .map(|(k, v)| (k, write_capacity_entry(v)))
                        .collect()
                } else {
                    HashMap::new()
                };

                ConsumedCapacity {
                    table_name: Some(table_name),
                    capacity_units: Some(total),
                    read_capacity_units: read_cu,
                    write_capacity_units: write_cu,
                    table: table_cap,
                    local_secondary_indexes,
                    global_secondary_indexes,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_compute_aws_rcu_and_wcu_formulas() {
        assert!((write_units(0) - 1.0).abs() < f64::EPSILON);
        assert!((write_units(1024) - 1.0).abs() < f64::EPSILON);
        assert!((write_units(1025) - 2.0).abs() < f64::EPSILON);
        assert!((write_units(2048) - 2.0).abs() < f64::EPSILON);

        assert!((read_units(0, false) - 0.5).abs() < f64::EPSILON);
        assert!((read_units(4096, false) - 0.5).abs() < f64::EPSILON);
        assert!((read_units(4096, true) - 1.0).abs() < f64::EPSILON);
        assert!((read_units(4097, false) - 1.0).abs() < f64::EPSILON);
        assert!((read_units(4097, true) - 2.0).abs() < f64::EPSILON);

        assert!((transact_write_units(1024) - 2.0).abs() < f64::EPSILON);
        assert!((transact_write_units(2048) - 4.0).abs() < f64::EPSILON);
        assert!((transact_read_units(4096) - 2.0).abs() < f64::EPSILON);
    }
}
