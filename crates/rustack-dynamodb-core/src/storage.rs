//! In-memory storage engine for DynamoDB tables.
//!
//! Provides B-Tree indexed storage with concurrent partition-level access via
//! [`DashMap`]. Each partition key maps to a [`BTreeMap`] of sort keys to items,
//! enabling efficient range queries and ordered scans within a partition.
//!
//! # Architecture
//!
//! ```text
//! DashMap<PartitionKey, Partition>
//! Partition = Hot(BTreeMap<SortableAttributeValue, StoredItem>) | Spilled(file)
//! ```
//!
//! - Partition-level concurrency: different partitions can be read/written concurrently without
//!   contention.
//! - Sort key ordering: within each partition, items are stored in a `BTreeMap` keyed by
//!   [`SortableAttributeValue`], which implements [`Ord`] following DynamoDB comparison rules.
//! - For tables without a sort key, a sentinel value is used as the single BTreeMap key per
//!   partition.
//! - Memory pressure: a partition moves to a file and back in place, under the exclusive lock of
//!   its map entry (see the `partition` module). Counters change under the same lock as the items
//!   that they count.

use std::{
    cmp::Ordering,
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    ops::Bound,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering},
};

use dashmap::{DashMap, mapref::one::MappedRef};
use parking_lot::{Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use rustack_core::memory_governor::GlobalMemoryGovernor;
use rustack_dynamodb_model::{AttributeValue, types::ScalarAttributeType};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::{debug, warn};

use crate::partition::{Partition, PartitionItems, PreviousRevision, SpillError, StoredItem};

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors that can occur during storage operations.
#[derive(Debug, Error)]
pub enum StorageError {
    /// A required key attribute was not found in the item.
    #[error("missing required key attribute: {attr}")]
    MissingKeyAttribute {
        /// The name of the missing attribute.
        attr: String,
    },
    /// A key attribute has the wrong type.
    #[error("key attribute '{attr}' has wrong type: expected {expected}, got {actual}")]
    InvalidKeyType {
        /// The name of the attribute.
        attr: String,
        /// The expected type descriptor.
        expected: String,
        /// The actual type descriptor.
        actual: String,
    },
    /// A partition was moved to a file under memory pressure and the file cannot be read back.
    #[error("a partition spilled to disk cannot be read back: {source}")]
    SpilledPartitionUnreadable {
        /// Why the file cannot be read.
        #[source]
        source: SpillError,
    },
}

// ---------------------------------------------------------------------------
// Key types
// ---------------------------------------------------------------------------

/// Parsed key schema for a table, containing the partition key definition
/// and an optional sort key definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeySchema {
    /// Partition (HASH) key name and type.
    pub partition_key: KeyAttribute,
    /// Optional sort (RANGE) key name and type.
    pub sort_key: Option<KeyAttribute>,
}

/// A single key attribute definition with its name and scalar type.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyAttribute {
    /// The attribute name.
    pub name: String,
    /// The scalar type (S, N, or B).
    pub attr_type: ScalarAttributeType,
}

/// A primary key consisting of a partition key and an optional sort key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PrimaryKey {
    /// The partition (HASH) key value.
    pub partition_key: AttributeValue,
    /// The optional sort (RANGE) key value.
    pub sort_key: Option<SortableAttributeValue>,
}

// ---------------------------------------------------------------------------
// SortableAttributeValue
// ---------------------------------------------------------------------------

/// A wrapper around key-eligible [`AttributeValue`] variants that implements
/// [`Ord`] for use as `BTreeMap` keys.
///
/// Ordering rules follow DynamoDB semantics:
/// - **Strings (S)**: UTF-8 byte ordering.
/// - **Numbers (N)**: Numeric ordering (parsed as `f64`). Full 38-digit precision would require
///   `bigdecimal`, but `f64` is sufficient for local development use cases.
/// - **Binary (B)**: Byte-by-byte unsigned ordering.
/// - **Sentinel**: A special value used when the table has no sort key. It always compares equal to
///   itself.
#[derive(Debug, Clone)]
pub enum SortableAttributeValue {
    /// String sort key.
    S(String),
    /// Number sort key (stored as the original string representation).
    N(String),
    /// Binary sort key.
    B(bytes::Bytes),
    /// Sentinel value for tables without a sort key.
    Sentinel,
}

impl SortableAttributeValue {
    /// Converts this sortable value back into an [`AttributeValue`].
    ///
    /// Returns `None` for the `Sentinel` variant.
    #[must_use]
    pub fn to_attribute_value(&self) -> Option<AttributeValue> {
        match self {
            Self::S(s) => Some(AttributeValue::S(s.clone())),
            Self::N(n) => Some(AttributeValue::N(n.clone())),
            Self::B(b) => Some(AttributeValue::B(b.clone())),
            Self::Sentinel => None,
        }
    }

    /// Creates a `SortableAttributeValue` from an `AttributeValue`.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::InvalidKeyType` if the attribute value is not
    /// a valid sort key type (S, N, or B).
    pub fn from_attribute_value(
        attr_name: &str,
        value: &AttributeValue,
    ) -> Result<Self, StorageError> {
        match value {
            AttributeValue::S(s) => Ok(Self::S(s.clone())),
            AttributeValue::N(n) => Ok(Self::N(n.clone())),
            AttributeValue::B(b) => Ok(Self::B(b.clone())),
            other => Err(StorageError::InvalidKeyType {
                attr: attr_name.to_owned(),
                expected: "S, N, or B".to_owned(),
                actual: other.type_descriptor().to_owned(),
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// Arbitrary-precision decimal number comparison
// ---------------------------------------------------------------------------

/// Maximum decimal digits stored inline on the stack during number
/// normalization (DynamoDB allows up to 38 significant digits).
const MAX_NORMALIZED_DIGITS: usize = 64;

/// A zero-allocation, stack-resident normalized representation of a decimal
/// number for comparison and hashing.
///
/// The number is represented as `sign * 0.{digits[..len]} * 10^exponent`, where
/// `digits[..len]` contains significant digits with no leading or trailing
/// zeros. Zero is represented as `(false, len = 0, 0)`.
#[derive(Debug, Clone, Copy)]
struct NormalizedNumber {
    /// `true` if the number is negative.
    negative: bool,
    /// Number of significant digits stored in `digits[..len]`.
    len: u8,
    /// Significant base-10 digits (0..=9), stored inline with zero heap allocation.
    digits: [u8; MAX_NORMALIZED_DIGITS],
    /// The base-10 exponent such that the value is `0.{digits} * 10^exponent`.
    exponent: i64,
}

impl NormalizedNumber {
    #[inline]
    fn as_digits(&self) -> &[u8] {
        &self.digits[..usize::from(self.len)]
    }
}

/// Parse a DynamoDB number string into a stack-resident normalized form for
/// comparison with zero heap allocations.
///
/// Handles integers, decimals, and scientific notation (e.g., "1.5e10", "-3.14", "0.001").
fn normalize_number(s: &str) -> NormalizedNumber {
    let s = s.trim();
    let (negative, s) = if let Some(rest) = s.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = s.strip_prefix('+') {
        (false, rest)
    } else {
        (false, s)
    };

    // Split on 'e' or 'E' for scientific notation.
    let (mantissa_str, explicit_exp) = if let Some(pos) = s.find(['e', 'E']) {
        let exp: i64 = s[pos + 1..].parse().unwrap_or(0);
        (&s[..pos], exp)
    } else {
        (s, 0_i64)
    };

    // Split mantissa into integer and fractional parts.
    let (int_part, frac_part) = if let Some(dot_pos) = mantissa_str.find('.') {
        (&mantissa_str[..dot_pos], &mantissa_str[dot_pos + 1..])
    } else {
        (mantissa_str, "")
    };

    let mut digits = [0u8; MAX_NORMALIZED_DIGITS];
    let mut len: usize = 0;
    let mut int_digits_len: i64 = 0;
    let mut leading_zeros: i64 = 0;
    let mut seen_nonzero = false;

    for b in int_part.bytes() {
        if b.is_ascii_digit() {
            int_digits_len += 1;
            let d = b - b'0';
            if !seen_nonzero {
                if d == 0 {
                    leading_zeros += 1;
                    continue;
                }
                seen_nonzero = true;
            }
            if len < MAX_NORMALIZED_DIGITS {
                digits[len] = d;
                len += 1;
            }
        }
    }

    for b in frac_part.bytes() {
        if b.is_ascii_digit() {
            let d = b - b'0';
            if !seen_nonzero {
                if d == 0 {
                    leading_zeros += 1;
                    continue;
                }
                seen_nonzero = true;
            }
            if len < MAX_NORMALIZED_DIGITS {
                digits[len] = d;
                len += 1;
            }
        }
    }

    // Strip trailing zeros.
    while len > 0 && digits[len - 1] == 0 {
        len -= 1;
    }

    if len == 0 {
        return NormalizedNumber {
            negative: false,
            len: 0,
            digits,
            exponent: 0,
        };
    }

    let exponent = int_digits_len
        .saturating_add(explicit_exp)
        .saturating_sub(leading_zeros);

    #[allow(clippy::cast_possible_truncation)]
    NormalizedNumber {
        negative,
        len: len as u8,
        digits,
        exponent,
    }
}

/// Compare two DynamoDB number strings with arbitrary precision and zero heap
/// allocations.
pub(crate) fn compare_number_strings(a: &str, b: &str) -> Ordering {
    let na = normalize_number(a);
    let nb = normalize_number(b);

    let a_zero = na.len == 0;
    let b_zero = nb.len == 0;

    // Handle zeros.
    if a_zero && b_zero {
        return Ordering::Equal;
    }
    if a_zero {
        return if nb.negative {
            Ordering::Greater
        } else {
            Ordering::Less
        };
    }
    if b_zero {
        return if na.negative {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }

    // Compare signs.
    match (na.negative, nb.negative) {
        (true, false) => return Ordering::Less,
        (false, true) => return Ordering::Greater,
        _ => {}
    }

    // Both same sign. Compare magnitude, then flip if negative.
    let mag_cmp = compare_magnitude(&na, &nb);
    if na.negative {
        mag_cmp.reverse()
    } else {
        mag_cmp
    }
}

/// Compare the magnitude (absolute value) of two normalized numbers.
fn compare_magnitude(a: &NormalizedNumber, b: &NormalizedNumber) -> Ordering {
    // First compare exponents (which represent the order of magnitude).
    match a.exponent.cmp(&b.exponent) {
        Ordering::Less => return Ordering::Less,
        Ordering::Greater => return Ordering::Greater,
        Ordering::Equal => {}
    }

    // Same exponent: compare digit-by-digit.
    a.as_digits().cmp(b.as_digits())
}

impl PartialEq for SortableAttributeValue {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for SortableAttributeValue {}

impl PartialOrd for SortableAttributeValue {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SortableAttributeValue {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::S(a), Self::S(b)) => a.as_bytes().cmp(b.as_bytes()),
            (Self::N(a), Self::N(b)) => compare_number_strings(a, b),
            (Self::B(a), Self::B(b)) => a.as_ref().cmp(b.as_ref()),
            (Self::Sentinel, Self::Sentinel) => Ordering::Equal,
            // Different variant types should not appear in the same BTreeMap,
            // but we define a deterministic ordering just in case.
            (Self::S(_), _) => Ordering::Less,
            (_, Self::S(_)) => Ordering::Greater,
            (Self::N(_), _) => Ordering::Less,
            (_, Self::N(_)) => Ordering::Greater,
            (Self::B(_), _) => Ordering::Less,
            (_, Self::B(_)) => Ordering::Greater,
        }
    }
}

impl std::hash::Hash for SortableAttributeValue {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        core::mem::discriminant(self).hash(state);
        match self {
            Self::S(s) => s.hash(state),
            Self::N(n) => {
                // Hash using the normalized form so that equivalent numbers
                // (e.g., "1e2" and "100") produce the same hash.
                let norm = normalize_number(n);
                norm.negative.hash(state);
                norm.as_digits().hash(state);
                norm.exponent.hash(state);
            }
            Self::B(b) => b.hash(state),
            Self::Sentinel => {}
        }
    }
}

// ---------------------------------------------------------------------------
// SortKeyCondition
// ---------------------------------------------------------------------------

/// Conditions that can be applied to sort keys during query operations.
#[derive(Debug, Clone)]
pub enum SortKeyCondition {
    /// Sort key equals the given value.
    Eq(SortableAttributeValue),
    /// Sort key is less than the given value.
    Lt(SortableAttributeValue),
    /// Sort key is less than or equal to the given value.
    Le(SortableAttributeValue),
    /// Sort key is greater than the given value.
    Gt(SortableAttributeValue),
    /// Sort key is greater than or equal to the given value.
    Ge(SortableAttributeValue),
    /// Sort key is between the two given values (inclusive).
    Between(SortableAttributeValue, SortableAttributeValue),
    /// Sort key begins with the given string prefix.
    BeginsWithStr(String),
    /// Sort key begins with the given binary prefix.
    BeginsWithBytes(bytes::Bytes),
}

impl SortKeyCondition {
    /// Tests whether the given [`SortableAttributeValue`] satisfies this condition.
    ///
    /// Used for in-memory filtering when querying items by a secondary index
    /// (where items are not stored in a dedicated B-Tree ordered by the index
    /// sort key).
    #[must_use]
    pub fn matches(&self, value: &SortableAttributeValue) -> bool {
        match self {
            Self::Eq(v) => value.cmp(v) == Ordering::Equal,
            Self::Lt(v) => value.cmp(v) == Ordering::Less,
            Self::Le(v) => value.cmp(v) != Ordering::Greater,
            Self::Gt(v) => value.cmp(v) == Ordering::Greater,
            Self::Ge(v) => value.cmp(v) != Ordering::Less,
            Self::Between(low, high) => {
                value.cmp(low) != Ordering::Less && value.cmp(high) != Ordering::Greater
            }
            Self::BeginsWithStr(prefix) => {
                if let SortableAttributeValue::S(s) = value {
                    s.starts_with(prefix.as_str())
                } else {
                    false
                }
            }
            Self::BeginsWithBytes(prefix) => {
                if let SortableAttributeValue::B(b) = value {
                    b.starts_with(prefix.as_ref())
                } else {
                    false
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// TableStorage
// ---------------------------------------------------------------------------

/// Items of one `Query` or `Scan` page and the key to continue after, if there are more.
pub type ItemsPage = (Vec<HashMap<String, AttributeValue>>, Option<PrimaryKey>);

/// The items of a partition that is in memory, locked for reading.
type HotPartitionRef<'a> = MappedRef<'a, AttributeValue, Partition, PartitionItems>;

/// Change of the bytes in memory below which the memory governor is not told.
const GOVERNOR_STRIDE_BYTES: u64 = 64 * 1024;

/// Further partitions that a spill tries when one has content that a file cannot hold.
const SPARE_SPILL_CANDIDATES: usize = 8;

/// Partitions that a table keeps in memory even when the budget is exceeded.
const MIN_HOT_PARTITIONS: usize = 16;

/// Hybrid in-memory + cold-disk-spill storage for a single DynamoDB table.
///
/// Uses [`DashMap`] for concurrent partition-level access and
/// [`BTreeMap`](std::collections::BTreeMap) for sort key ordering within each partition. Under
/// memory pressure ([`GlobalMemoryGovernor`]), cold partitions can be spilled to private temporary
/// files and rehydrated transparently on demand.
///
/// # Locks
///
/// No method takes a second entry of `data` while it holds one exclusively, and none asks for an
/// exclusive entry while it holds any other. Iterations therefore never bring a partition back
/// into memory; they read the file of a spilled one ([`Partition::view`]).
#[derive(Debug)]
pub struct TableStorage {
    /// All partitions, in memory or spilled: partition key -> sorted items.
    data: DashMap<AttributeValue, Partition>,
    /// Number of partitions in `data` that are spilled.
    spilled_count: AtomicUsize,
    /// Item bytes of the partitions in `data` that are spilled.
    spilled_bytes: AtomicU64,
    /// Held shared by [`Self::hold_hot`] and exclusively by a spill, which does not wait for it.
    spill_gate: RwLock<()>,
    /// The budget was exceeded and no partition has been spilled for it yet.
    spill_due: AtomicBool,
    /// The key schema for this table.
    key_schema: KeySchema,
    /// Total number of items in the table (hot + spilled).
    item_count: AtomicU64,
    /// Total size of all items in bytes (approximate, following DynamoDB rules).
    total_size: AtomicU64,
    /// The budget that this table's memory counts against.
    governor: &'static GlobalMemoryGovernor,
    /// Bytes that `governor` counts for this table; follows the bytes in memory in strides.
    accounted_bytes: AtomicU64,
    /// Serializes changes of `accounted_bytes` and of the governor's counter.
    accounting: Mutex<()>,
}

/// Partitions stay in memory while this value lives; see [`TableStorage::hold_hot`].
#[derive(Debug)]
pub(crate) struct HotHold<'a> {
    _no_spill: RwLockReadGuard<'a, ()>,
}

impl Drop for TableStorage {
    fn drop(&mut self) {
        self.governor.release(*self.accounted_bytes.get_mut());
    }
}

impl TableStorage {
    /// Creates a new empty `TableStorage` with the given key schema.
    #[must_use]
    pub fn new(key_schema: KeySchema) -> Self {
        Self::with_governor(key_schema, GlobalMemoryGovernor::global())
    }

    /// Creates a new empty `TableStorage` whose memory counts against `governor`.
    #[must_use]
    pub fn with_governor(key_schema: KeySchema, governor: &'static GlobalMemoryGovernor) -> Self {
        Self {
            data: DashMap::new(),
            spilled_count: AtomicUsize::new(0),
            spilled_bytes: AtomicU64::new(0),
            spill_gate: RwLock::new(()),
            spill_due: AtomicBool::new(false),
            key_schema,
            item_count: AtomicU64::new(0),
            total_size: AtomicU64::new(0),
            governor,
            accounted_bytes: AtomicU64::new(0),
            accounting: Mutex::new(()),
        }
    }

    /// Returns the number of cold partitions currently spilled to disk.
    #[must_use]
    pub fn spilled_partition_count(&self) -> usize {
        self.spilled_count.load(AtomicOrdering::Relaxed)
    }

    /// Item bytes that are in memory, not in spill files.
    fn hot_bytes(&self) -> u64 {
        self.total_size
            .load(AtomicOrdering::Relaxed)
            .saturating_sub(self.spilled_bytes.load(AtomicOrdering::Relaxed))
    }

    /// Tell the governor how much memory this table uses, if that changed by a stride, and note
    /// that a spill is due if the table grew and the budget is exceeded.
    fn sync_memory_governor(&self) {
        let accounted = self.accounted_bytes.load(AtomicOrdering::Relaxed);
        if self.hot_bytes().abs_diff(accounted) < GOVERNOR_STRIDE_BYTES {
            return;
        }
        // Another thread that is here already accounts for this change too, or the next one does.
        let Some(_accounting) = self.accounting.try_lock() else {
            return;
        };
        let hot = self.hot_bytes();
        let accounted = self.accounted_bytes.swap(hot, AtomicOrdering::Relaxed);
        if hot < accounted {
            self.governor.release(accounted - hot);
        } else if !self.governor.try_account(hot - accounted) {
            self.spill_due.store(true, AtomicOrdering::Relaxed);
        }
    }

    /// Spill a partition if one is due and the table has more than it may always keep.
    ///
    /// If the partitions are held in memory right now, the spill stays due for a later call.
    pub(crate) fn relieve_memory_pressure(&self) {
        if !self.spill_due.load(AtomicOrdering::Relaxed) {
            return;
        }
        let hot_partitions = self
            .data
            .len()
            .saturating_sub(self.spilled_partition_count());
        if hot_partitions <= MIN_HOT_PARTITIONS {
            self.spill_due.store(false, AtomicOrdering::Relaxed);
        } else if let Some(gate) = self.spill_gate.try_write() {
            self.spill_due.store(false, AtomicOrdering::Relaxed);
            self.spill_behind_gate(1, &gate);
        }
    }

    /// Spill up to `max_partitions` hot partitions to private temporary files to
    /// reclaim RAM under [`GlobalMemoryGovernor`] pressure.
    ///
    /// A partition that cannot be written to a file stays in memory. Nothing is spilled while
    /// another thread spills or needs the partitions of this table in memory.
    pub fn spill_cold_partitions(&self, max_partitions: usize) -> usize {
        self.spill_gate
            .try_write()
            .map_or(0, |gate| self.spill_behind_gate(max_partitions, &gate))
    }

    fn spill_behind_gate(&self, max_partitions: usize, _gate: &RwLockWriteGuard<'_, ()>) -> usize {
        let candidates: Vec<AttributeValue> = self
            .data
            .iter()
            .filter(|entry| entry.value().hot().is_some())
            .take(max_partitions.saturating_add(SPARE_SPILL_CANDIDATES))
            .map(|entry| entry.key().clone())
            .collect();

        let mut spilled = 0usize;
        for partition_key in candidates {
            if spilled == max_partitions {
                break;
            }
            let Some(mut partition) = self.data.get_mut(&partition_key) else {
                continue;
            };
            match partition.spill(&self.key_schema) {
                Ok(Some(bytes)) => {
                    self.spilled_count.fetch_add(1, AtomicOrdering::Relaxed);
                    self.spilled_bytes.fetch_add(bytes, AtomicOrdering::Relaxed);
                    spilled += 1;
                }
                Ok(None) => {}
                Err(error) => {
                    warn!(%error, "a DynamoDB partition cannot be spilled and stays in memory");
                    if matches!(error, SpillError::Io(_)) {
                        break; // The disk, not the partition: the next one would fail as well.
                    }
                }
            }
        }
        self.sync_memory_governor();
        spilled
    }

    /// Make the file of every spilled partition unreadable.
    #[cfg(test)]
    pub(crate) fn truncate_spill_files(&self) {
        for partition in &self.data {
            partition.value().truncate_spill_file();
        }
    }

    /// Bring `partition` into memory and apply `f` to its items, under its exclusive lock.
    fn with_hot<R>(
        &self,
        partition: &mut Partition,
        f: impl FnOnce(&mut PartitionItems) -> R,
    ) -> Result<R, StorageError> {
        let spilled_bytes = partition.spilled_bytes();
        let result = partition.with_hot(&self.key_schema, f)?;
        if let Some(bytes) = spilled_bytes {
            self.spilled_count.fetch_sub(1, AtomicOrdering::Relaxed);
            self.spilled_bytes.fetch_sub(bytes, AtomicOrdering::Relaxed);
        }
        Ok(result)
    }

    /// The items of a partition, in memory and locked for reading, or `None` if it has none.
    fn read_partition(
        &self,
        partition_key: &AttributeValue,
    ) -> Result<Option<HotPartitionRef<'_>>, StorageError> {
        loop {
            let Some(entry) = self.data.get(partition_key) else {
                return Ok(None);
            };
            // The shared lock has to go before the exclusive one is taken.
            match entry.try_map(Partition::hot) {
                Ok(items) => return Ok(Some(items)),
                Err(spilled) => drop(spilled),
            }
            let Some(mut entry) = self.data.get_mut(partition_key) else {
                return Ok(None);
            };
            self.with_hot(entry.value_mut(), |_| ())?;
            if let Ok(items) = entry.downgrade().try_map(Partition::hot) {
                return Ok(Some(items));
            }
        }
    }

    /// Bring the given partitions into memory and keep every partition of this table that is in
    /// memory there for as long as the returned value lives.
    ///
    /// Reads and writes of these partitions need no file until then, so they cannot fail. A
    /// request with several writes calls this before the first one.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::SpilledPartitionUnreadable` if a partition cannot be read back.
    pub(crate) fn hold_hot<'a>(
        &self,
        partition_keys: impl IntoIterator<Item = &'a AttributeValue>,
    ) -> Result<HotHold<'_>, StorageError> {
        let hold = HotHold {
            _no_spill: self.spill_gate.read(),
        };
        if self.spilled_partition_count() > 0 {
            for partition_key in partition_keys {
                let _ = self.read_partition(partition_key)?;
            }
        }
        Ok(hold)
    }

    /// Returns a reference to the key schema.
    #[must_use]
    pub fn key_schema(&self) -> &KeySchema {
        &self.key_schema
    }

    /// Returns the current item count.
    #[must_use]
    pub fn item_count(&self) -> u64 {
        self.item_count.load(AtomicOrdering::Relaxed)
    }

    /// Returns the total size of all items in bytes.
    #[must_use]
    pub fn total_size_bytes(&self) -> u64 {
        self.total_size.load(AtomicOrdering::Relaxed)
    }

    /// Returns the number of live partition buckets currently allocated (hot + spilled).
    #[must_use]
    pub fn partition_count(&self) -> usize {
        self.data.len()
    }

    /// Visit every stored item with its primary key without cloning item payloads.
    ///
    /// `f` runs under the shared lock of the visited partition.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::SpilledPartitionUnreadable` if a partition cannot be read back;
    /// `f` has then not seen every item.
    pub fn for_each_item(
        &self,
        mut f: impl FnMut(&PrimaryKey, &HashMap<String, AttributeValue>),
    ) -> Result<(), StorageError> {
        for entry in &self.data {
            let pk = entry.key();
            for (sk, stored) in entry.value().view(&self.key_schema)?.iter() {
                let primary_key = PrimaryKey {
                    partition_key: pk.clone(),
                    sort_key: if matches!(sk, SortableAttributeValue::Sentinel) {
                        None
                    } else {
                        Some(sk.clone())
                    },
                };
                f(&primary_key, &stored.attributes);
            }
        }
        Ok(())
    }

    /// Return all items in deterministic scan order, without the size limit of a scan page.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::SpilledPartitionUnreadable` if a partition cannot be read back.
    pub fn snapshot_items(&self) -> Result<Vec<HashMap<String, AttributeValue>>, StorageError> {
        let mut partitions: Vec<_> = self.data.iter().collect();
        partitions.sort_by(|a, b| compare_partition_keys(a.key(), b.key()));
        let mut items = Vec::new();
        for partition in &partitions {
            let view = partition.value().view(&self.key_schema)?;
            items.extend(view.values().map(|stored| stored.attributes.clone()));
        }
        Ok(items)
    }

    /// Inserts or replaces an item in the table.
    ///
    /// Returns the previously stored item if one existed with the same key.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::MissingKeyAttribute` if a required key attribute
    /// is missing from the item, or `StorageError::InvalidKeyType` if a key
    /// attribute has the wrong type. Returns `StorageError::SpilledPartitionUnreadable`
    /// if the partition of the item cannot be read back; nothing is written then.
    pub fn put_item(
        &self,
        item: HashMap<String, AttributeValue>,
    ) -> Result<Option<HashMap<String, AttributeValue>>, StorageError> {
        let primary_key = extract_primary_key(&self.key_schema, &item)?;
        self.put_prepared(primary_key, item)
    }

    /// Commit an item whose key and value were validated during prepare.
    pub(crate) fn put_prepared(
        &self,
        primary_key: PrimaryKey,
        item: HashMap<String, AttributeValue>,
    ) -> Result<Option<HashMap<String, AttributeValue>>, StorageError> {
        let new_size = calculate_item_size(&item);
        self.put_prepared_with_lag(primary_key, item, new_size, 0)
    }

    /// Commit an item with optional eventual-consistency revision tracking (`lag_ms > 0`).
    pub(crate) fn put_prepared_with_lag(
        &self,
        primary_key: PrimaryKey,
        item: HashMap<String, AttributeValue>,
        new_size: u64,
        lag_ms: u64,
    ) -> Result<Option<HashMap<String, AttributeValue>>, StorageError> {
        let sort_key = primary_key
            .sort_key
            .unwrap_or(SortableAttributeValue::Sentinel);

        let old_item = {
            let mut partition = self.data.entry(primary_key.partition_key).or_default();
            let old_item = self.with_hot(partition.value_mut(), |items| {
                let previous = (lag_ms > 0).then(|| {
                    Box::new(PreviousRevision {
                        written_at_ms: rustack_core::clock::global().now_millis(),
                        previous_attributes: items
                            .get(&sort_key)
                            .map(|current| current.attributes.clone()),
                    })
                });
                let stored = StoredItem {
                    attributes: item,
                    size_bytes: new_size,
                    previous,
                };
                items.insert(sort_key, stored)
            })?;
            self.total_size.fetch_add(new_size, AtomicOrdering::Relaxed);
            if let Some(old) = &old_item {
                self.total_size
                    .fetch_sub(old.size_bytes, AtomicOrdering::Relaxed);
            } else {
                self.item_count.fetch_add(1, AtomicOrdering::Relaxed);
            }
            old_item
        };

        self.sync_memory_governor();
        self.relieve_memory_pressure();
        if let Some(old) = old_item {
            debug!(
                old_size = old.size_bytes,
                new_size, "replaced existing item"
            );
            Ok(Some(old.attributes))
        } else {
            debug!(new_size, "inserted new item");
            Ok(None)
        }
    }

    /// Retrieves an item by its primary key.
    ///
    /// Returns `None` if the item does not exist.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::SpilledPartitionUnreadable` if the partition cannot be read back.
    pub fn get_item(
        &self,
        key: &PrimaryKey,
    ) -> Result<Option<HashMap<String, AttributeValue>>, StorageError> {
        let sort_key = key
            .sort_key
            .as_ref()
            .unwrap_or(&SortableAttributeValue::Sentinel);

        Ok(self
            .read_partition(&key.partition_key)?
            .and_then(|partition| partition.get(sort_key).map(|item| item.attributes.clone())))
    }

    /// Retrieves an item honoring DynamoDB eventual consistency lag when
    /// `consistent_read` is `false` and `lag_ms > 0`.
    ///
    /// Returns `(item, stale_read_served)`.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::SpilledPartitionUnreadable` if the partition cannot be read back.
    #[allow(clippy::type_complexity)]
    pub fn get_item_with_lag(
        &self,
        key: &PrimaryKey,
        consistent_read: bool,
        lag_ms: u64,
        now_ms: i64,
    ) -> Result<(Option<HashMap<String, AttributeValue>>, bool), StorageError> {
        let sort_key = key
            .sort_key
            .as_ref()
            .unwrap_or(&SortableAttributeValue::Sentinel);

        let Some(partition) = self.read_partition(&key.partition_key)? else {
            return Ok((None, false));
        };
        let Some(item) = partition.get(sort_key) else {
            return Ok((None, false));
        };
        if !consistent_read
            && lag_ms > 0
            && let Some(ref prev) = item.previous
        {
            let elapsed = now_ms.saturating_sub(prev.written_at_ms);
            if elapsed >= 0 && u64::try_from(elapsed).unwrap_or(u64::MAX) < lag_ms {
                return Ok((prev.previous_attributes.clone(), true));
            }
        }
        Ok((Some(item.attributes.clone()), false))
    }

    /// Deletes an item by its primary key.
    ///
    /// Returns the deleted item if it existed. Empty partitions are atomically
    /// reclaimed from the underlying [`DashMap`] so unique-partition deletes do
    /// not leak empty maps.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::SpilledPartitionUnreadable` if the partition cannot be read back;
    /// nothing is deleted then.
    pub fn delete_item(
        &self,
        key: &PrimaryKey,
    ) -> Result<Option<HashMap<String, AttributeValue>>, StorageError> {
        let sort_key = key
            .sort_key
            .as_ref()
            .unwrap_or(&SortableAttributeValue::Sentinel);

        let (removed, became_empty) = {
            let Some(mut partition) = self.data.get_mut(&key.partition_key) else {
                return Ok(None);
            };
            let (removed, became_empty) = self.with_hot(partition.value_mut(), |items| {
                (items.remove(sort_key), items.is_empty())
            })?;
            let Some(removed) = removed else {
                return Ok(None);
            };
            self.item_count.fetch_sub(1, AtomicOrdering::Relaxed);
            self.total_size
                .fetch_sub(removed.size_bytes, AtomicOrdering::Relaxed);
            (removed, became_empty)
        };

        if became_empty {
            // An empty partition is never spilled, and one with a new item stays.
            let _ = self.data.remove_if(&key.partition_key, |_, partition| {
                partition.hot().is_some_and(PartitionItems::is_empty)
            });
        }

        self.sync_memory_governor();
        debug!(size = removed.size_bytes, "deleted item");
        Ok(Some(removed.attributes))
    }

    /// Queries items in a single partition with optional sort key conditions.
    ///
    /// Returns a tuple of (items, last_evaluated_key). The last evaluated key
    /// is `Some` when the result was truncated by the count limit or the 1 MB
    /// response size cap, indicating that more items are available for pagination.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::SpilledPartitionUnreadable` if a partition cannot be read back.
    pub fn query(
        &self,
        partition_key: &AttributeValue,
        sort_condition: Option<&SortKeyCondition>,
        scan_forward: bool,
        limit: Option<usize>,
        exclusive_start_key: Option<&SortableAttributeValue>,
    ) -> Result<ItemsPage, StorageError> {
        let (items, last_key, _, _) = self.query_with_lag(
            partition_key,
            sort_condition,
            scan_forward,
            limit,
            exclusive_start_key,
            true,
            0,
            0,
        )?;
        Ok((items, last_key))
    }

    /// Queries items in a single partition honoring optional MVCC eventual-consistency
    /// lag and applying a borrowing `visit` callback (TTL + filter + projection)
    /// directly on each stored item without cloning unmatched or `Select=COUNT` rows.
    ///
    /// Returns `(items, last_evaluated_key, total_scanned_bytes, stale_reads_served)`.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `visit`.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn query_projected_with_lag<E: From<StorageError>>(
        &self,
        partition_key: &AttributeValue,
        sort_condition: Option<&SortKeyCondition>,
        scan_forward: bool,
        limit: Option<usize>,
        exclusive_start_key: Option<&SortableAttributeValue>,
        consistent_read: bool,
        lag_ms: u64,
        now_ms: i64,
        mut visit: impl FnMut(
            &HashMap<String, AttributeValue>,
        ) -> Result<Option<HashMap<String, AttributeValue>>, E>,
    ) -> Result<
        (
            Vec<HashMap<String, AttributeValue>>,
            Option<PrimaryKey>,
            u64,
            u64,
        ),
        E,
    > {
        /// DynamoDB caps a single Query response at 1 MB.
        const MAX_RESPONSE_BYTES: u64 = 1_048_576;

        let Some(partition) = self.read_partition(partition_key)? else {
            return Ok((Vec::new(), None, 0, 0));
        };

        let effective_limit = limit.unwrap_or(usize::MAX);
        let probe_limit = limit.map(|l| l.saturating_add(1));

        let matching = collect_matching_items(
            &partition,
            sort_condition,
            scan_forward,
            probe_limit,
            exclusive_start_key,
        );

        let mut selected: Vec<&StoredItem> =
            Vec::with_capacity(matching.len().min(effective_limit));
        let mut cumulative_size: u64 = 0;
        let mut size_limited = false;

        for item in matching.iter().take(effective_limit) {
            let item_size = item.size_bytes;
            if !selected.is_empty() && cumulative_size + item_size > MAX_RESPONSE_BYTES {
                size_limited = true;
                break;
            }
            cumulative_size += item_size;
            selected.push(item);
        }

        let count_limited =
            !size_limited && selected.len() == effective_limit && matching.len() > effective_limit;
        let has_more = size_limited || count_limited;

        let last_key = if has_more {
            build_last_evaluated_key(
                &selected,
                Some(selected.len()),
                partition_key,
                &self.key_schema,
            )
        } else {
            None
        };

        let mut stale_reads = 0u64;
        let mut result = Vec::with_capacity(selected.len());
        for stored in selected {
            let visible_ref: Option<&HashMap<String, AttributeValue>> = if !consistent_read
                && lag_ms > 0
                && let Some(ref prev) = stored.previous
            {
                let elapsed = now_ms.saturating_sub(prev.written_at_ms);
                if elapsed >= 0 && u64::try_from(elapsed).unwrap_or(u64::MAX) < lag_ms {
                    stale_reads += 1;
                    prev.previous_attributes.as_ref()
                } else {
                    Some(&stored.attributes)
                }
            } else {
                Some(&stored.attributes)
            };
            if let Some(item_ref) = visible_ref
                && let Some(projected) = visit(item_ref)?
            {
                result.push(projected);
            }
        }

        Ok((result, last_key, cumulative_size, stale_reads))
    }

    /// Queries items in a single partition honoring optional MVCC eventual-consistency
    /// lag (`!consistent_read && lag_ms > 0`).
    ///
    /// Returns `(items, last_evaluated_key, total_scanned_bytes, stale_reads_served)`.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::SpilledPartitionUnreadable` if a partition cannot be read back.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn query_with_lag(
        &self,
        partition_key: &AttributeValue,
        sort_condition: Option<&SortKeyCondition>,
        scan_forward: bool,
        limit: Option<usize>,
        exclusive_start_key: Option<&SortableAttributeValue>,
        consistent_read: bool,
        lag_ms: u64,
        now_ms: i64,
    ) -> Result<
        (
            Vec<HashMap<String, AttributeValue>>,
            Option<PrimaryKey>,
            u64,
            u64,
        ),
        StorageError,
    > {
        self.query_projected_with_lag(
            partition_key,
            sort_condition,
            scan_forward,
            limit,
            exclusive_start_key,
            consistent_read,
            lag_ms,
            now_ms,
            |item| Ok(Some(item.clone())),
        )
    }

    /// Scans all items in the table.
    ///
    /// Returns a tuple of (items, last_evaluated_key). The last evaluated key
    /// is `Some` when the result was truncated by the limit or by the 1 MB
    /// response size cap.
    ///
    /// When `segment` and `total_segments` are provided, only items whose
    /// partition key hashes into the given segment are included (parallel scan).
    ///
    /// # Errors
    ///
    /// Returns `StorageError::SpilledPartitionUnreadable` if a partition cannot be read back.
    pub fn scan(
        &self,
        limit: Option<usize>,
        exclusive_start_key: Option<&PrimaryKey>,
        segment: Option<u32>,
        total_segments: Option<u32>,
    ) -> Result<ItemsPage, StorageError> {
        let (items, last_key, _, _) = self.scan_with_lag(
            limit,
            exclusive_start_key,
            segment,
            total_segments,
            true,
            0,
            0,
        )?;
        Ok((items, last_key))
    }

    /// Scans all items in the table honoring MVCC eventual-consistency lag and
    /// applying a borrowing `visit` callback (TTL + filter + projection)
    /// without cloning filtered-out or `Select=COUNT` rows.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `visit`.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn scan_projected_with_lag<E: From<StorageError>>(
        &self,
        limit: Option<usize>,
        exclusive_start_key: Option<&PrimaryKey>,
        segment: Option<u32>,
        total_segments: Option<u32>,
        consistent_read: bool,
        lag_ms: u64,
        now_ms: i64,
        mut visit: impl FnMut(
            &HashMap<String, AttributeValue>,
        ) -> Result<Option<HashMap<String, AttributeValue>>, E>,
    ) -> Result<
        (
            Vec<HashMap<String, AttributeValue>>,
            Option<PrimaryKey>,
            u64,
            u64,
        ),
        E,
    > {
        /// DynamoDB caps a single Scan/Query response at 1 MB.
        const MAX_RESPONSE_BYTES: u64 = 1_048_576;

        let parallel_filter = segment.zip(total_segments);
        let mut partition_entries: Vec<_> = self
            .data
            .iter()
            .filter(|entry| {
                parallel_filter
                    .is_none_or(|(seg, total)| partition_key_segment(entry.key(), total) == seg)
            })
            .collect();
        partition_entries.sort_by(|a, b| compare_partition_keys(a.key(), b.key()));

        let effective_limit = limit.unwrap_or(usize::MAX);
        let mut selected: Vec<HashMap<String, AttributeValue>> = Vec::new();
        let mut last_selected_key: Option<(AttributeValue, SortableAttributeValue)> = None;
        let mut cumulative_size: u64 = 0;
        let mut stale_reads: u64 = 0;
        let mut evaluated_count: usize = 0;
        let mut has_more = false;

        let start_sk = exclusive_start_key.map(|k| {
            k.sort_key
                .as_ref()
                .unwrap_or(&SortableAttributeValue::Sentinel)
        });

        let mut push_stored = |pk: &AttributeValue,
                               sk: &SortableAttributeValue,
                               item: &StoredItem|
         -> Result<bool, E> {
            if evaluated_count >= effective_limit {
                has_more = true;
                return Ok(false);
            }
            if evaluated_count > 0 && cumulative_size + item.size_bytes > MAX_RESPONSE_BYTES {
                has_more = true;
                return Ok(false);
            }
            cumulative_size += item.size_bytes;
            evaluated_count += 1;
            last_selected_key = Some((pk.clone(), sk.clone()));
            let visible_ref: Option<&HashMap<String, AttributeValue>> = if !consistent_read
                && lag_ms > 0
                && let Some(ref prev) = item.previous
            {
                let elapsed = now_ms.saturating_sub(prev.written_at_ms);
                if elapsed >= 0 && u64::try_from(elapsed).unwrap_or(u64::MAX) < lag_ms {
                    stale_reads += 1;
                    prev.previous_attributes.as_ref()
                } else {
                    Some(&item.attributes)
                }
            } else {
                Some(&item.attributes)
            };
            if let Some(item_ref) = visible_ref
                && let Some(projected) = visit(item_ref)?
            {
                selected.push(projected);
            }
            Ok(true)
        };

        'outer: for entry in &partition_entries {
            let pk = entry.key();
            if let Some(start_key) = exclusive_start_key {
                match compare_partition_keys(pk, &start_key.partition_key) {
                    Ordering::Less => continue,
                    Ordering::Equal => {
                        let start = start_sk.unwrap_or(&SortableAttributeValue::Sentinel);
                        for (sk, item) in entry
                            .value()
                            .view(&self.key_schema)?
                            .range((Bound::Excluded(start.clone()), Bound::Unbounded))
                        {
                            if !push_stored(pk, sk, item)? {
                                break 'outer;
                            }
                        }
                        continue;
                    }
                    Ordering::Greater => {}
                }
            }

            for (sk, item) in entry.value().view(&self.key_schema)?.iter() {
                if !push_stored(pk, sk, item)? {
                    break 'outer;
                }
            }
        }

        let last_key = if has_more {
            last_selected_key.map(|(pk, sk)| PrimaryKey {
                partition_key: pk,
                sort_key: if matches!(sk, SortableAttributeValue::Sentinel) {
                    None
                } else {
                    Some(sk)
                },
            })
        } else {
            None
        };

        Ok((selected, last_key, cumulative_size, stale_reads))
    }

    /// Scans all items in the table honoring optional MVCC eventual-consistency
    /// lag (`!consistent_read && lag_ms > 0`).
    ///
    /// Returns `(items, last_evaluated_key, total_scanned_bytes, stale_reads_served)`.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::SpilledPartitionUnreadable` if a partition cannot be read back.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn scan_with_lag(
        &self,
        limit: Option<usize>,
        exclusive_start_key: Option<&PrimaryKey>,
        segment: Option<u32>,
        total_segments: Option<u32>,
        consistent_read: bool,
        lag_ms: u64,
        now_ms: i64,
    ) -> Result<
        (
            Vec<HashMap<String, AttributeValue>>,
            Option<PrimaryKey>,
            u64,
            u64,
        ),
        StorageError,
    > {
        self.scan_projected_with_lag(
            limit,
            exclusive_start_key,
            segment,
            total_segments,
            consistent_read,
            lag_ms,
            now_ms,
            |item| Ok(Some(item.clone())),
        )
    }
}

/// Deterministic zero-allocation ordering for partition keys (`S`, `N`, `B`).
fn compare_partition_keys(a: &AttributeValue, b: &AttributeValue) -> Ordering {
    match (a, b) {
        (AttributeValue::S(x), AttributeValue::S(y)) => x.as_bytes().cmp(y.as_bytes()),
        (AttributeValue::N(x), AttributeValue::N(y)) => compare_number_strings(x, y),
        (AttributeValue::B(x), AttributeValue::B(y)) => x.as_ref().cmp(y.as_ref()),
        (AttributeValue::S(_), _) => Ordering::Less,
        (_, AttributeValue::S(_)) => Ordering::Greater,
        (AttributeValue::N(_), _) => Ordering::Less,
        (_, AttributeValue::N(_)) => Ordering::Greater,
        (AttributeValue::B(_), _) => Ordering::Less,
        (_, AttributeValue::B(_)) => Ordering::Greater,
        _ => Ordering::Equal,
    }
}

// ---------------------------------------------------------------------------
// Parallel scan helpers
// ---------------------------------------------------------------------------

/// Compute which segment a partition key belongs to by hashing the key's
/// display representation and taking the modulus with the total segment count.
pub fn partition_key_segment(pk: &AttributeValue, total_segments: u32) -> u32 {
    let mut hasher = DefaultHasher::new();
    // Use the Display representation for a stable, deterministic hash.
    format!("{pk}").hash(&mut hasher);
    let h = hasher.finish();
    #[allow(clippy::cast_possible_truncation)]
    {
        (h % u64::from(total_segments)) as u32
    }
}

// ---------------------------------------------------------------------------
// Query helpers
// ---------------------------------------------------------------------------

/// Collects items from a partition that match the sort key condition.
fn collect_matching_items<'a>(
    partition: &'a PartitionItems,
    sort_condition: Option<&SortKeyCondition>,
    scan_forward: bool,
    limit: Option<usize>,
    exclusive_start_key: Option<&SortableAttributeValue>,
) -> Vec<&'a StoredItem> {
    let effective_limit = limit.unwrap_or(usize::MAX);

    match sort_condition {
        None => collect_all_in_order(
            partition,
            scan_forward,
            effective_limit,
            exclusive_start_key,
        ),
        Some(condition) => collect_with_condition(
            partition,
            condition,
            scan_forward,
            effective_limit,
            exclusive_start_key,
        ),
    }
}

/// Collects all items in a partition, respecting direction and limit.
fn collect_all_in_order<'a>(
    partition: &'a PartitionItems,
    scan_forward: bool,
    limit: usize,
    exclusive_start_key: Option<&SortableAttributeValue>,
) -> Vec<&'a StoredItem> {
    if scan_forward {
        let iter: Box<dyn Iterator<Item = (_, _)>> = match exclusive_start_key {
            Some(start) => {
                Box::new(partition.range((Bound::Excluded(start.clone()), Bound::Unbounded)))
            }
            None => Box::new(partition.iter()),
        };
        iter.take(limit).map(|(_, item)| item).collect()
    } else {
        let iter: Box<dyn Iterator<Item = (_, _)>> = match exclusive_start_key {
            Some(start) => Box::new(
                partition
                    .range((Bound::Unbounded, Bound::Excluded(start.clone())))
                    .rev(),
            ),
            None => Box::new(partition.iter().rev()),
        };
        iter.take(limit).map(|(_, item)| item).collect()
    }
}

/// Collects items matching a sort key condition.
fn collect_with_condition<'a>(
    partition: &'a PartitionItems,
    condition: &SortKeyCondition,
    scan_forward: bool,
    limit: usize,
    exclusive_start_key: Option<&SortableAttributeValue>,
) -> Vec<&'a StoredItem> {
    match condition {
        SortKeyCondition::Eq(val) => {
            // Exact match - at most one item.
            partition.get(val).into_iter().collect()
        }
        SortKeyCondition::Lt(val) => collect_range(
            partition,
            Bound::Unbounded,
            Bound::Excluded(val.clone()),
            scan_forward,
            limit,
            exclusive_start_key,
        ),
        SortKeyCondition::Le(val) => collect_range(
            partition,
            Bound::Unbounded,
            Bound::Included(val.clone()),
            scan_forward,
            limit,
            exclusive_start_key,
        ),
        SortKeyCondition::Gt(val) => collect_range(
            partition,
            Bound::Excluded(val.clone()),
            Bound::Unbounded,
            scan_forward,
            limit,
            exclusive_start_key,
        ),
        SortKeyCondition::Ge(val) => collect_range(
            partition,
            Bound::Included(val.clone()),
            Bound::Unbounded,
            scan_forward,
            limit,
            exclusive_start_key,
        ),
        SortKeyCondition::Between(low, high) => collect_range(
            partition,
            Bound::Included(low.clone()),
            Bound::Included(high.clone()),
            scan_forward,
            limit,
            exclusive_start_key,
        ),
        SortKeyCondition::BeginsWithStr(prefix) => {
            collect_begins_with_str(partition, prefix, scan_forward, limit, exclusive_start_key)
        }
        SortKeyCondition::BeginsWithBytes(prefix) => {
            collect_begins_with_bytes(partition, prefix, scan_forward, limit, exclusive_start_key)
        }
    }
}

/// Collects items within a BTreeMap range, respecting direction and pagination.
fn collect_range<'a>(
    partition: &'a PartitionItems,
    lower: Bound<SortableAttributeValue>,
    upper: Bound<SortableAttributeValue>,
    scan_forward: bool,
    limit: usize,
    exclusive_start_key: Option<&SortableAttributeValue>,
) -> Vec<&'a StoredItem> {
    if scan_forward {
        let effective_lower = match exclusive_start_key {
            Some(start) => {
                // The exclusive start key takes precedence if it's within bounds.
                match &lower {
                    Bound::Unbounded => Bound::Excluded(start.clone()),
                    Bound::Included(l) | Bound::Excluded(l) => {
                        if start >= l {
                            Bound::Excluded(start.clone())
                        } else {
                            lower
                        }
                    }
                }
            }
            None => lower,
        };
        partition
            .range((effective_lower, upper))
            .take(limit)
            .map(|(_, item)| item)
            .collect()
    } else {
        let effective_upper = match exclusive_start_key {
            Some(start) => match &upper {
                Bound::Unbounded => Bound::Excluded(start.clone()),
                Bound::Included(u) | Bound::Excluded(u) => {
                    if start <= u {
                        Bound::Excluded(start.clone())
                    } else {
                        upper
                    }
                }
            },
            None => upper,
        };
        partition
            .range((lower, effective_upper))
            .rev()
            .take(limit)
            .map(|(_, item)| item)
            .collect()
    }
}

/// Collects items whose string sort key begins with the given prefix.
fn collect_begins_with_str<'a>(
    partition: &'a PartitionItems,
    prefix: &str,
    scan_forward: bool,
    limit: usize,
    exclusive_start_key: Option<&SortableAttributeValue>,
) -> Vec<&'a StoredItem> {
    // Use range starting from the prefix to the prefix with last byte incremented.
    let start = SortableAttributeValue::S(prefix.to_owned());

    // Compute the upper bound: prefix with the last byte incremented.
    let upper = compute_str_prefix_upper_bound(prefix);

    let lower_bound = match exclusive_start_key {
        Some(esk) if scan_forward && *esk >= start => Bound::Excluded(esk.clone()),
        _ => Bound::Included(start),
    };

    let upper_bound = match &upper {
        Some(ub) => match exclusive_start_key {
            Some(esk) if !scan_forward && *esk <= *ub => Bound::Excluded(esk.clone()),
            _ => Bound::Excluded(ub.clone()),
        },
        None => match exclusive_start_key {
            Some(esk) if !scan_forward => Bound::Excluded(esk.clone()),
            _ => Bound::Unbounded,
        },
    };

    if scan_forward {
        partition
            .range((lower_bound, upper_bound))
            .filter(|(k, _)| matches!(k, SortableAttributeValue::S(s) if s.starts_with(prefix)))
            .take(limit)
            .map(|(_, item)| item)
            .collect()
    } else {
        partition
            .range((lower_bound, upper_bound))
            .rev()
            .filter(|(k, _)| matches!(k, SortableAttributeValue::S(s) if s.starts_with(prefix)))
            .take(limit)
            .map(|(_, item)| item)
            .collect()
    }
}

/// Collects items whose binary sort key begins with the given byte prefix.
fn collect_begins_with_bytes<'a>(
    partition: &'a PartitionItems,
    prefix: &[u8],
    scan_forward: bool,
    limit: usize,
    exclusive_start_key: Option<&SortableAttributeValue>,
) -> Vec<&'a StoredItem> {
    let start = SortableAttributeValue::B(bytes::Bytes::copy_from_slice(prefix));

    // Compute the upper bound: prefix with the last byte incremented.
    let upper = compute_bytes_prefix_upper_bound(prefix);

    let lower_bound = match exclusive_start_key {
        Some(esk) if scan_forward && *esk >= start => Bound::Excluded(esk.clone()),
        _ => Bound::Included(start),
    };

    let upper_bound = match &upper {
        Some(ub) => match exclusive_start_key {
            Some(esk) if !scan_forward && *esk <= *ub => Bound::Excluded(esk.clone()),
            _ => Bound::Excluded(ub.clone()),
        },
        None => match exclusive_start_key {
            Some(esk) if !scan_forward => Bound::Excluded(esk.clone()),
            _ => Bound::Unbounded,
        },
    };

    if scan_forward {
        partition
            .range((lower_bound, upper_bound))
            .filter(|(k, _)| matches!(k, SortableAttributeValue::B(b) if b.starts_with(prefix)))
            .take(limit)
            .map(|(_, item)| item)
            .collect()
    } else {
        partition
            .range((lower_bound, upper_bound))
            .rev()
            .filter(|(k, _)| matches!(k, SortableAttributeValue::B(b) if b.starts_with(prefix)))
            .take(limit)
            .map(|(_, item)| item)
            .collect()
    }
}

/// Computes the exclusive upper bound for a string prefix scan.
///
/// Increments the last byte of the prefix string. Returns `None` if the
/// prefix is empty or all bytes are `0xFF`.
fn compute_str_prefix_upper_bound(prefix: &str) -> Option<SortableAttributeValue> {
    let mut bytes = prefix.as_bytes().to_vec();
    // Pop trailing 0xFF bytes since they cannot be incremented.
    while bytes.last() == Some(&0xFF) {
        bytes.pop();
    }
    if bytes.is_empty() {
        return None;
    }
    if let Some(last) = bytes.last_mut() {
        *last += 1;
    }
    // The resulting bytes may not be valid UTF-8 after incrementing,
    // but since we use byte ordering for strings, we create a string
    // from lossy conversion. This is acceptable because it is only
    // used as a range bound for the BTreeMap.
    Some(SortableAttributeValue::S(
        String::from_utf8_lossy(&bytes).into_owned(),
    ))
}

/// Computes the exclusive upper bound for a binary prefix scan.
///
/// Increments the last byte of the prefix. Returns `None` if the
/// prefix is empty or all bytes are `0xFF`.
fn compute_bytes_prefix_upper_bound(prefix: &[u8]) -> Option<SortableAttributeValue> {
    let mut bytes = prefix.to_vec();
    // Pop trailing 0xFF bytes since they cannot be incremented.
    while bytes.last() == Some(&0xFF) {
        bytes.pop();
    }
    if bytes.is_empty() {
        return None;
    }
    if let Some(last) = bytes.last_mut() {
        *last += 1;
    }
    Some(SortableAttributeValue::B(bytes::Bytes::from(bytes)))
}

/// Builds the last evaluated key for pagination when a limit was hit.
fn build_last_evaluated_key(
    items: &[&StoredItem],
    limit: Option<usize>,
    partition_key: &AttributeValue,
    key_schema: &KeySchema,
) -> Option<PrimaryKey> {
    let effective_limit = limit?;

    if items.len() < effective_limit {
        return None;
    }

    let last_item = items.last()?;
    let sort_key = key_schema.sort_key.as_ref().and_then(|sk_def| {
        last_item
            .attributes
            .get(&sk_def.name)
            .and_then(|av| SortableAttributeValue::from_attribute_value(&sk_def.name, av).ok())
    });

    Some(PrimaryKey {
        partition_key: partition_key.clone(),
        sort_key,
    })
}

// ---------------------------------------------------------------------------
// Key extraction
// ---------------------------------------------------------------------------

/// Extracts the primary key from an item according to the key schema.
///
/// # Errors
///
/// Returns `StorageError::MissingKeyAttribute` if a required key attribute
/// is missing, or `StorageError::InvalidKeyType` if a key attribute has
/// the wrong type.
#[allow(clippy::implicit_hasher)]
pub fn extract_primary_key(
    key_schema: &KeySchema,
    item: &HashMap<String, AttributeValue>,
) -> Result<PrimaryKey, StorageError> {
    let pk_value = item.get(&key_schema.partition_key.name).ok_or_else(|| {
        StorageError::MissingKeyAttribute {
            attr: key_schema.partition_key.name.clone(),
        }
    })?;

    validate_key_type(
        &key_schema.partition_key.name,
        &key_schema.partition_key.attr_type,
        pk_value,
    )?;

    let sort_key = match &key_schema.sort_key {
        Some(sk_def) => {
            let sk_value =
                item.get(&sk_def.name)
                    .ok_or_else(|| StorageError::MissingKeyAttribute {
                        attr: sk_def.name.clone(),
                    })?;

            validate_key_type(&sk_def.name, &sk_def.attr_type, sk_value)?;

            Some(SortableAttributeValue::from_attribute_value(
                &sk_def.name,
                sk_value,
            )?)
        }
        None => None,
    };

    Ok(PrimaryKey {
        partition_key: pk_value.clone(),
        sort_key,
    })
}

/// Validates that an attribute value matches the expected scalar type.
fn validate_key_type(
    attr_name: &str,
    expected: &ScalarAttributeType,
    value: &AttributeValue,
) -> Result<(), StorageError> {
    if matches!(
        (expected, value),
        (ScalarAttributeType::S, AttributeValue::S(_))
            | (ScalarAttributeType::N, AttributeValue::N(_))
            | (ScalarAttributeType::B, AttributeValue::B(_))
    ) {
        Ok(())
    } else {
        Err(StorageError::InvalidKeyType {
            attr: attr_name.to_owned(),
            expected: expected.as_str().to_owned(),
            actual: value.type_descriptor().to_owned(),
        })
    }
}

// ---------------------------------------------------------------------------
// Item size calculation
// ---------------------------------------------------------------------------

/// Calculates the size of a DynamoDB item in bytes, following DynamoDB's
/// item size calculation rules.
///
/// Each attribute contributes: `len(attribute_name) + size(attribute_value)`.
///
/// Value sizes:
/// - **S**: length of the UTF-8 string
/// - **N**: `(len + 1) / 2 + 1` (compact decimal encoding)
/// - **B**: byte length
/// - **Bool / Null**: 1 byte
/// - **SS / NS / BS**: sum of element sizes
/// - **L**: `3 + sum(1 + element_size)` for each element
/// - **M**: `3 + sum(key_len + 1 + value_size)` for each entry
#[must_use]
#[allow(clippy::implicit_hasher)]
pub fn calculate_item_size(item: &HashMap<String, AttributeValue>) -> u64 {
    item.iter()
        .map(|(name, value)| name.len() as u64 + calculate_value_size(value))
        .sum()
}

/// Calculates the size of a single attribute value.
#[must_use]
fn calculate_value_size(value: &AttributeValue) -> u64 {
    match value {
        AttributeValue::S(s) => s.len() as u64,
        AttributeValue::N(n) => (n.len().div_ceil(2) + 1) as u64,
        AttributeValue::B(b) => b.len() as u64,
        AttributeValue::Bool(_) | AttributeValue::Null(_) => 1,
        AttributeValue::Ss(v) => v.iter().map(|s| s.len() as u64).sum(),
        AttributeValue::Ns(v) => v.iter().map(|n| (n.len().div_ceil(2) + 1) as u64).sum(),
        AttributeValue::Bs(v) => v.iter().map(|b| b.len() as u64).sum(),
        AttributeValue::L(list) => {
            3 + list
                .iter()
                .map(|elem| 1 + calculate_value_size(elem))
                .sum::<u64>()
        }
        AttributeValue::M(map) => {
            3 + map
                .iter()
                .map(|(k, v)| k.len() as u64 + 1 + calculate_value_size(v))
                .sum::<u64>()
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn string_key_schema() -> KeySchema {
        KeySchema {
            partition_key: KeyAttribute {
                name: "pk".to_owned(),
                attr_type: ScalarAttributeType::S,
            },
            sort_key: None,
        }
    }

    fn composite_key_schema() -> KeySchema {
        KeySchema {
            partition_key: KeyAttribute {
                name: "pk".to_owned(),
                attr_type: ScalarAttributeType::S,
            },
            sort_key: Some(KeyAttribute {
                name: "sk".to_owned(),
                attr_type: ScalarAttributeType::S,
            }),
        }
    }

    fn numeric_sort_key_schema() -> KeySchema {
        KeySchema {
            partition_key: KeyAttribute {
                name: "pk".to_owned(),
                attr_type: ScalarAttributeType::S,
            },
            sort_key: Some(KeyAttribute {
                name: "sk".to_owned(),
                attr_type: ScalarAttributeType::N,
            }),
        }
    }

    fn make_item(pairs: &[(&str, AttributeValue)]) -> HashMap<String, AttributeValue> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect()
    }

    #[test]
    fn test_should_put_and_get_item() {
        let storage = TableStorage::new(string_key_schema());
        let item = make_item(&[
            ("pk", AttributeValue::S("user1".to_owned())),
            ("name", AttributeValue::S("Alice".to_owned())),
        ]);

        let result = storage.put_item(item.clone());
        assert!(result.is_ok());
        assert!(result.as_ref().ok().and_then(|r| r.as_ref()).is_none());

        let key = PrimaryKey {
            partition_key: AttributeValue::S("user1".to_owned()),
            sort_key: None,
        };
        let retrieved = storage.get_item(&key).unwrap();
        assert!(retrieved.is_some());
        assert_eq!(
            retrieved.as_ref().and_then(|i| i.get("name")),
            item.get("name")
        );
        assert_eq!(storage.item_count(), 1);
    }

    #[test]
    fn test_should_delete_item() {
        let storage = TableStorage::new(string_key_schema());
        let item = make_item(&[
            ("pk", AttributeValue::S("user1".to_owned())),
            ("name", AttributeValue::S("Alice".to_owned())),
        ]);

        storage.put_item(item.clone()).ok();

        let key = PrimaryKey {
            partition_key: AttributeValue::S("user1".to_owned()),
            sort_key: None,
        };
        let deleted = storage.delete_item(&key).unwrap();
        assert!(deleted.is_some());
        assert_eq!(
            deleted.as_ref().and_then(|i| i.get("name")),
            item.get("name")
        );

        // Item should no longer exist.
        assert!(storage.get_item(&key).unwrap().is_none());
        assert_eq!(storage.item_count(), 0);
    }

    #[test]
    fn test_should_replace_existing_item() {
        let storage = TableStorage::new(string_key_schema());
        let item1 = make_item(&[
            ("pk", AttributeValue::S("user1".to_owned())),
            ("name", AttributeValue::S("Alice".to_owned())),
        ]);
        let item2 = make_item(&[
            ("pk", AttributeValue::S("user1".to_owned())),
            ("name", AttributeValue::S("Bob".to_owned())),
        ]);

        storage.put_item(item1.clone()).ok();
        let old = storage.put_item(item2).ok().flatten();

        assert!(old.is_some());
        assert_eq!(
            old.as_ref().and_then(|i| i.get("name")),
            Some(&AttributeValue::S("Alice".to_owned()))
        );
        assert_eq!(storage.item_count(), 1);
    }

    #[test]
    fn test_should_query_with_sort_key_range() {
        let storage = TableStorage::new(numeric_sort_key_schema());

        for i in 1..=10 {
            let item = make_item(&[
                ("pk", AttributeValue::S("partition1".to_owned())),
                ("sk", AttributeValue::N(i.to_string())),
                ("data", AttributeValue::S(format!("item{i}"))),
            ]);
            storage.put_item(item).ok();
        }

        // Between 3 and 7 inclusive.
        let condition = SortKeyCondition::Between(
            SortableAttributeValue::N("3".to_owned()),
            SortableAttributeValue::N("7".to_owned()),
        );
        let pk = AttributeValue::S("partition1".to_owned());
        let (items, _) = storage
            .query(&pk, Some(&condition), true, None, None)
            .unwrap();
        assert_eq!(items.len(), 5);

        // Gt 8.
        let condition = SortKeyCondition::Gt(SortableAttributeValue::N("8".to_owned()));
        let (items, _) = storage
            .query(&pk, Some(&condition), true, None, None)
            .unwrap();
        assert_eq!(items.len(), 2);

        // Lt 3.
        let condition = SortKeyCondition::Lt(SortableAttributeValue::N("3".to_owned()));
        let (items, _) = storage
            .query(&pk, Some(&condition), true, None, None)
            .unwrap();
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn test_should_query_begins_with() {
        let storage = TableStorage::new(composite_key_schema());

        let prefixes = ["user#1", "user#2", "user#10", "order#1", "order#2"];
        for prefix in &prefixes {
            let item = make_item(&[
                ("pk", AttributeValue::S("partition1".to_owned())),
                ("sk", AttributeValue::S((*prefix).to_owned())),
            ]);
            storage.put_item(item).ok();
        }

        let pk = AttributeValue::S("partition1".to_owned());
        let condition = SortKeyCondition::BeginsWithStr("user#".to_owned());
        let (items, _) = storage
            .query(&pk, Some(&condition), true, None, None)
            .unwrap();
        assert_eq!(items.len(), 3);

        let condition = SortKeyCondition::BeginsWithStr("order#".to_owned());
        let (items, _) = storage
            .query(&pk, Some(&condition), true, None, None)
            .unwrap();
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn test_should_scan_all_items() {
        let storage = TableStorage::new(string_key_schema());

        for i in 1..=5 {
            let item = make_item(&[
                ("pk", AttributeValue::S(format!("user{i}"))),
                ("name", AttributeValue::S(format!("Name{i}"))),
            ]);
            storage.put_item(item).ok();
        }

        let (items, last_key) = storage.scan(None, None, None, None).unwrap();
        assert_eq!(items.len(), 5);
        assert!(last_key.is_none());
    }

    #[test]
    fn test_should_scan_with_limit() {
        let storage = TableStorage::new(string_key_schema());

        for i in 1..=5 {
            let item = make_item(&[
                ("pk", AttributeValue::S(format!("user{i}"))),
                ("name", AttributeValue::S(format!("Name{i}"))),
            ]);
            storage.put_item(item).ok();
        }

        let (items, last_key) = storage.scan(Some(3), None, None, None).unwrap();
        assert_eq!(items.len(), 3);
        assert!(last_key.is_some());

        // Continue scanning from the last key.
        let (items2, last_key2) = storage
            .scan(Some(3), last_key.as_ref(), None, None)
            .unwrap();
        assert_eq!(items2.len(), 2);
        assert!(last_key2.is_none());
    }

    #[test]
    fn test_should_error_on_missing_key() {
        let storage = TableStorage::new(string_key_schema());
        let item = make_item(&[("name", AttributeValue::S("Alice".to_owned()))]);

        let result = storage.put_item(item);
        assert!(result.is_err());
        let err = result.err();
        assert!(matches!(
            err,
            Some(StorageError::MissingKeyAttribute { ref attr }) if attr == "pk"
        ));
    }

    #[test]
    fn test_should_error_on_invalid_key_type() {
        let storage = TableStorage::new(string_key_schema());
        // Provide a number where a string is expected.
        let item = make_item(&[("pk", AttributeValue::N("123".to_owned()))]);

        let result = storage.put_item(item);
        assert!(result.is_err());
        assert!(matches!(
            result.err(),
            Some(StorageError::InvalidKeyType { ref attr, ref expected, ref actual })
                if attr == "pk" && expected == "S" && actual == "N"
        ));
    }

    #[test]
    fn test_should_calculate_item_size() {
        // Simple item with string and number.
        let item = make_item(&[
            ("pk", AttributeValue::S("hello".to_owned())), // name=2 + value=5 = 7
            ("age", AttributeValue::N("25".to_owned())),   // name=3 + value=(2+1)/2+1=2 = 5
        ]);
        let size = calculate_item_size(&item);
        assert_eq!(size, 12);

        // Item with bool and null.
        let item = make_item(&[
            ("a", AttributeValue::Bool(true)), // name=1 + value=1 = 2
            ("b", AttributeValue::Null(true)), // name=1 + value=1 = 2
        ]);
        let size = calculate_item_size(&item);
        assert_eq!(size, 4);

        // Item with a list.
        let item = make_item(&[
            (
                "l",
                AttributeValue::L(vec![
                    AttributeValue::S("ab".to_owned()), // 1 + 2 = 3
                    AttributeValue::N("1".to_owned()),  // 1 + (1+1)/2+1 = 1+2 = 3
                ]),
            ),
            // name=1 + value = 3 + 3 + 3 = 9 => total 10
        ]);
        let size = calculate_item_size(&item);
        assert_eq!(size, 10);

        // Item with a map.
        let mut inner = HashMap::new();
        inner.insert("x".to_owned(), AttributeValue::S("y".to_owned()));
        let item = make_item(&[
            ("m", AttributeValue::M(inner)),
            // name=1 + value = 3 + (1 + 1 + 1) = 6 => total 7
        ]);
        let size = calculate_item_size(&item);
        assert_eq!(size, 7);
    }

    #[test]
    fn test_should_query_reverse_order() {
        let storage = TableStorage::new(numeric_sort_key_schema());

        for i in 1..=5 {
            let item = make_item(&[
                ("pk", AttributeValue::S("p1".to_owned())),
                ("sk", AttributeValue::N(i.to_string())),
                ("val", AttributeValue::S(format!("v{i}"))),
            ]);
            storage.put_item(item).ok();
        }

        let pk = AttributeValue::S("p1".to_owned());
        let (items, _) = storage.query(&pk, None, false, None, None).unwrap();
        assert_eq!(items.len(), 5);

        // First item in reverse should be the one with sk=5.
        let first_sk = items[0].get("sk");
        assert_eq!(first_sk, Some(&AttributeValue::N("5".to_owned())));
    }

    #[test]
    fn test_should_query_with_limit_and_pagination() {
        let storage = TableStorage::new(numeric_sort_key_schema());

        for i in 1..=10 {
            let item = make_item(&[
                ("pk", AttributeValue::S("p1".to_owned())),
                ("sk", AttributeValue::N(i.to_string())),
            ]);
            storage.put_item(item).ok();
        }

        let pk = AttributeValue::S("p1".to_owned());

        // First page.
        let (items, last_key) = storage.query(&pk, None, true, Some(3), None).unwrap();
        assert_eq!(items.len(), 3);
        assert!(last_key.is_some());

        // Second page using exclusive start key.
        let start_sk = last_key.as_ref().and_then(|k| k.sort_key.as_ref());
        let (items2, _) = storage.query(&pk, None, true, Some(3), start_sk).unwrap();
        assert_eq!(items2.len(), 3);

        // Verify no overlap between pages.
        let first_page_sks: Vec<_> = items
            .iter()
            .filter_map(|i| i.get("sk").and_then(|v| v.as_n()))
            .collect();
        let second_page_sks: Vec<_> = items2
            .iter()
            .filter_map(|i| i.get("sk").and_then(|v| v.as_n()))
            .collect();
        for sk in &second_page_sks {
            assert!(!first_page_sks.contains(sk));
        }
    }

    #[test]
    fn test_should_handle_composite_key_put_get_delete() {
        let storage = TableStorage::new(composite_key_schema());
        let item = make_item(&[
            ("pk", AttributeValue::S("user1".to_owned())),
            ("sk", AttributeValue::S("profile".to_owned())),
            ("name", AttributeValue::S("Alice".to_owned())),
        ]);

        storage.put_item(item.clone()).ok();

        let key = PrimaryKey {
            partition_key: AttributeValue::S("user1".to_owned()),
            sort_key: Some(SortableAttributeValue::S("profile".to_owned())),
        };
        let retrieved = storage.get_item(&key).unwrap();
        assert!(retrieved.is_some());

        let deleted = storage.delete_item(&key).unwrap();
        assert!(deleted.is_some());
        assert!(storage.get_item(&key).unwrap().is_none());
    }

    #[test]
    fn test_should_track_total_size() {
        let storage = TableStorage::new(string_key_schema());
        let item = make_item(&[("pk", AttributeValue::S("a".to_owned()))]);
        let expected_size = calculate_item_size(&item);

        storage.put_item(item).ok();
        assert_eq!(storage.total_size_bytes(), expected_size);

        let key = PrimaryKey {
            partition_key: AttributeValue::S("a".to_owned()),
            sort_key: None,
        };
        storage.delete_item(&key).unwrap();
        assert_eq!(storage.total_size_bytes(), 0);
    }

    #[test]
    fn test_should_sort_numbers_numerically() {
        let a = SortableAttributeValue::N("2".to_owned());
        let b = SortableAttributeValue::N("10".to_owned());
        // Numeric ordering: 2 < 10.
        assert!(a < b);

        let c = SortableAttributeValue::N("-5".to_owned());
        let d = SortableAttributeValue::N("3".to_owned());
        assert!(c < d);
    }

    #[test]
    fn test_should_sort_strings_by_bytes() {
        let a = SortableAttributeValue::S("abc".to_owned());
        let b = SortableAttributeValue::S("abe".to_owned());
        assert!(a < b);

        let c = SortableAttributeValue::S("a".to_owned());
        let d = SortableAttributeValue::S("aa".to_owned());
        assert!(c < d);
    }

    #[test]
    fn test_should_sort_binary_by_bytes() {
        let a = SortableAttributeValue::B(bytes::Bytes::from_static(&[0x00, 0x01]));
        let b = SortableAttributeValue::B(bytes::Bytes::from_static(&[0x00, 0x02]));
        assert!(a < b);
    }

    #[test]
    fn test_should_query_empty_partition() {
        let storage = TableStorage::new(string_key_schema());
        let pk = AttributeValue::S("nonexistent".to_owned());
        let (items, last_key) = storage.query(&pk, None, true, None, None).unwrap();
        assert_eq!(items.len(), 0);
        assert!(last_key.is_none());
    }

    #[test]
    fn test_should_query_eq_condition() {
        let storage = TableStorage::new(composite_key_schema());

        for suffix in &["a", "b", "c"] {
            let item = make_item(&[
                ("pk", AttributeValue::S("p1".to_owned())),
                ("sk", AttributeValue::S((*suffix).to_owned())),
            ]);
            storage.put_item(item).ok();
        }

        let pk = AttributeValue::S("p1".to_owned());
        let condition = SortKeyCondition::Eq(SortableAttributeValue::S("b".to_owned()));
        let (items, _) = storage
            .query(&pk, Some(&condition), true, None, None)
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].get("sk"), Some(&AttributeValue::S("b".to_owned())));
    }

    #[test]
    fn test_should_spill_cold_partition_to_disk_and_rehydrate_transparently() {
        let storage = TableStorage::new(composite_key_schema());
        for p in 0..4 {
            let item = make_item(&[
                ("pk", AttributeValue::S(format!("part#{p}"))),
                ("sk", AttributeValue::S("s1".to_owned())),
                ("payload", AttributeValue::S(format!("val-{p}"))),
            ]);
            storage.put_item(item).unwrap();
        }
        assert_eq!(storage.spilled_partition_count(), 0);
        let spilled = storage.spill_cold_partitions(2);
        assert_eq!(spilled, 2);
        assert_eq!(storage.spilled_partition_count(), 2);
        assert_eq!(storage.partition_count(), 4);

        // Reading every partition transparently rehydrates spilled partitions.
        for p in 0..4 {
            let key = PrimaryKey {
                partition_key: AttributeValue::S(format!("part#{p}")),
                sort_key: Some(SortableAttributeValue::S("s1".to_owned())),
            };
            let got = storage.get_item(&key).unwrap().expect("rehydrated item");
            assert_eq!(
                got.get("payload"),
                Some(&AttributeValue::S(format!("val-{p}")))
            );
        }
        assert_eq!(storage.spilled_partition_count(), 0);
    }

    fn item_in(
        partition: usize,
        sort_key: &str,
        version: usize,
    ) -> HashMap<String, AttributeValue> {
        make_item(&[
            ("pk", AttributeValue::S(format!("p{partition}"))),
            ("sk", AttributeValue::S(sort_key.to_owned())),
            ("version", AttributeValue::N(version.to_string())),
        ])
    }

    fn key_of(partition: usize, sort_key: &str) -> PrimaryKey {
        PrimaryKey {
            partition_key: AttributeValue::S(format!("p{partition}")),
            sort_key: Some(SortableAttributeValue::S(sort_key.to_owned())),
        }
    }

    #[test]
    fn test_should_not_bring_partitions_into_memory_to_iterate() {
        let storage = TableStorage::new(composite_key_schema());
        for partition in 0..4 {
            storage.put_item(item_in(partition, "s", 0)).unwrap();
        }
        assert_eq!(storage.spill_cold_partitions(3), 3);

        assert_eq!(storage.scan(None, None, None, None).unwrap().0.len(), 4);
        assert_eq!(storage.snapshot_items().unwrap().len(), 4);
        let mut visited = 0;
        storage.for_each_item(|_, _| visited += 1).unwrap();
        assert_eq!(visited, 4);
        assert_eq!(storage.spilled_partition_count(), 3);
    }

    #[test]
    fn test_should_spill_another_partition_when_one_cannot_be_spilled() {
        let mut deep = AttributeValue::Null(true);
        for _ in 0..200 {
            deep = AttributeValue::L(vec![deep]);
        }
        let storage = TableStorage::new(composite_key_schema());
        for partition in 0..4 {
            let mut item = item_in(partition, "s", 0);
            if partition < 3 {
                item.insert("deep".to_owned(), deep.clone());
            }
            storage.put_item(item).unwrap();
        }
        assert_eq!(storage.spill_cold_partitions(1), 1);
        assert_eq!(storage.spilled_partition_count(), 1);
        for partition in 0..4 {
            assert!(storage.get_item(&key_of(partition, "s")).unwrap().is_some());
        }
    }

    #[test]
    fn test_should_keep_held_partitions_in_memory() {
        let storage = TableStorage::new(composite_key_schema());
        storage.put_item(item_in(0, "s", 0)).unwrap();
        storage.put_item(item_in(1, "s", 0)).unwrap();
        assert_eq!(storage.spill_cold_partitions(2), 2);

        let key = AttributeValue::S("p0".to_owned());
        let hold = storage.hold_hot([&key]).unwrap();
        assert_eq!(storage.spilled_partition_count(), 1);
        assert_eq!(storage.spill_cold_partitions(2), 0);
        drop(hold);
        assert_eq!(storage.spill_cold_partitions(2), 1);
    }

    #[test]
    fn test_should_fail_and_change_nothing_when_a_partition_cannot_be_read_back() {
        let storage = TableStorage::new(composite_key_schema());
        storage.put_item(item_in(0, "s", 0)).unwrap();
        storage.spill_cold_partitions(1);
        let size = storage.total_size_bytes();
        storage.truncate_spill_files();

        let unreadable = |result: Result<(), StorageError>| {
            matches!(result, Err(StorageError::SpilledPartitionUnreadable { .. }))
        };
        let key = key_of(0, "s");
        let partition_key = &key.partition_key;
        assert!(unreadable(storage.get_item(&key).map(drop)));
        assert!(unreadable(storage.put_item(item_in(0, "t", 1)).map(drop)));
        assert!(unreadable(storage.delete_item(&key).map(drop)));
        assert!(unreadable(
            storage
                .query(partition_key, None, true, None, None)
                .map(drop)
        ));
        assert!(unreadable(storage.scan(None, None, None, None).map(drop)));
        assert!(unreadable(storage.snapshot_items().map(drop)));
        assert!(unreadable(storage.for_each_item(|_, _| ())));
        assert!(unreadable(storage.hold_hot([partition_key]).map(drop)));
        assert_eq!(storage.item_count(), 1);
        assert_eq!(storage.total_size_bytes(), size);

        // The rest of the table still works.
        storage.put_item(item_in(1, "s", 0)).unwrap();
        assert!(storage.get_item(&key_of(1, "s")).unwrap().is_some());
    }

    #[test]
    fn test_should_account_only_for_the_memory_in_use() {
        static GOVERNOR: GlobalMemoryGovernor = GlobalMemoryGovernor::new(0);
        let storage = TableStorage::with_governor(composite_key_schema(), &GOVERNOR);
        let payload = AttributeValue::S("x".repeat(100 * 1024));
        for partition in 0..10 {
            let mut item = item_in(partition, "s", 0);
            item.insert("payload".to_owned(), payload.clone());
            storage.put_item(item).unwrap();
        }
        let in_use = |partitions: u64| {
            let expected = partitions * 100 * 1024;
            GOVERNOR.used_bytes().abs_diff(expected) < 2 * GOVERNOR_STRIDE_BYTES
        };
        assert!(in_use(10));
        for _ in 0..20 {
            assert_eq!(storage.spill_cold_partitions(8), 8);
            assert!(in_use(2));
            for partition in 0..10 {
                storage.put_item(item_in(partition, "small", 0)).unwrap();
            }
            assert!(in_use(10));
        }
        storage.spill_cold_partitions(5);
        drop(storage);
        assert_eq!(GOVERNOR.used_bytes(), 0);
    }

    #[test]
    fn test_should_keep_every_write_while_all_partitions_are_spilled_all_the_time() {
        const PARTITIONS: usize = 3;
        const THREADS: usize = 4;
        let storage = TableStorage::new(composite_key_schema());
        for partition in 0..PARTITIONS {
            for thread in 0..THREADS {
                storage
                    .put_item(item_in(partition, &format!("kept{thread}"), 0))
                    .unwrap();
            }
        }
        let running = AtomicUsize::new(THREADS);
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let (storage, running) = (&storage, &running);
                scope.spawn(move || {
                    for version in 1..=500 {
                        let partition = version % PARTITIONS;
                        let kept = item_in(partition, &format!("kept{thread}"), version);
                        let passing = item_in(partition, &format!("passing{thread}"), version);
                        let key = key_of(partition, &format!("passing{thread}"));
                        assert!(storage.put_item(kept).unwrap().is_some());
                        assert!(storage.put_item(passing.clone()).unwrap().is_none());
                        assert_eq!(storage.get_item(&key).unwrap().as_ref(), Some(&passing));
                        let condition = SortKeyCondition::BeginsWithStr("kept".to_owned());
                        let (items, _) = storage
                            .query(&key.partition_key, Some(&condition), true, None, None)
                            .unwrap();
                        assert_eq!(items.len(), THREADS);
                        assert_eq!(storage.delete_item(&key).unwrap().as_ref(), Some(&passing));
                    }
                    running.fetch_sub(1, AtomicOrdering::Relaxed);
                });
            }
            scope.spawn(|| {
                while running.load(AtomicOrdering::Relaxed) > 0 {
                    storage.spill_cold_partitions(PARTITIONS);
                }
            });
        });
        let items = storage.snapshot_items().unwrap();
        assert_eq!(items.len(), PARTITIONS * THREADS);
        assert_eq!(storage.item_count(), items.len() as u64);
        let size: u64 = items.iter().map(calculate_item_size).sum();
        assert_eq!(storage.total_size_bytes(), size);
    }
}
