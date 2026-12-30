//! One partition of a table, in memory or in a spill file.
//!
//! # The rule
//!
//! A partition stays in the map of its table for as long as it has items. Under memory pressure it
//! changes its state **in place**, from [`Partition::Hot`] to [`Partition::Spilled`] and back,
//! while the caller holds the exclusive lock of its map entry. No other thread can see it absent
//! or in both places, so none can create a second partition beside it or read an empty one.
//!
//! A partition leaves memory only after its file has been read back and found equal. A file that
//! can no longer be read is an error, never an empty partition.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    io::{BufWriter, Error as IoError, IntoInnerError, Read as _, Seek as _, SeekFrom},
};

use parking_lot::Mutex;
use rustack_dynamodb_model::AttributeValue;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::storage::{KeySchema, SortableAttributeValue, StorageError, extract_primary_key};

/// The items of one partition, ordered by sort key.
pub(crate) type PartitionItems = BTreeMap<SortableAttributeValue, StoredItem>;

/// Previous revision retained only while eventual-consistency lag simulation
/// is enabled (`rustack_core::physics::global_eventual_consistency_ms() > 0`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PreviousRevision {
    pub(crate) written_at_ms: i64,
    pub(crate) previous_attributes: Option<HashMap<String, AttributeValue>>,
}

/// An item stored in the table, containing all attributes and its cached
/// DynamoDB byte size so reads, pagination, and deletes avoid recomputation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredItem {
    /// The full set of attributes for this item, including key attributes.
    pub(crate) attributes: HashMap<String, AttributeValue>,
    /// Precomputed DynamoDB item size in bytes.
    pub(crate) size_bytes: u64,
    /// Optional previous revision for simulating AWS eventual consistency lag.
    pub(crate) previous: Option<Box<PreviousRevision>>,
}

/// Why a partition could not be written to a spill file or read back from it.
#[derive(Debug, Error)]
pub enum SpillError {
    /// The file could not be created, written or read.
    #[error("spill file I/O failed: {0}")]
    Io(#[from] IoError),
    /// The content of the file is not a list of items.
    #[error("spill file cannot be decoded: {0}")]
    Decode(#[from] serde_json::Error),
    /// The file holds other items than the partition had.
    #[error("spill file does not hold the items of the partition")]
    Mismatch,
}

/// A partition of a table; see the module documentation for the rule it follows.
#[derive(Debug)]
pub(crate) enum Partition {
    /// The items are in memory.
    Hot(PartitionItems),
    /// The items are in a private temporary file.
    Spilled(SpilledPartition),
}

impl Default for Partition {
    fn default() -> Self {
        Self::Hot(PartitionItems::new())
    }
}

impl Partition {
    /// The items, if they are in memory.
    pub(crate) fn hot(&self) -> Option<&PartitionItems> {
        match self {
            Self::Hot(items) => Some(items),
            Self::Spilled(_) => None,
        }
    }

    /// Item bytes that this partition keeps in a file instead of in memory.
    pub(crate) fn spilled_bytes(&self) -> Option<u64> {
        match self {
            Self::Hot(_) => None,
            Self::Spilled(spilled) => Some(spilled.size_bytes),
        }
    }

    /// The items without a change of state; those of a spilled partition are a copy from its file.
    pub(crate) fn view(
        &self,
        key_schema: &KeySchema,
    ) -> Result<Cow<'_, PartitionItems>, StorageError> {
        match self {
            Self::Hot(items) => Ok(Cow::Borrowed(items)),
            Self::Spilled(spilled) => spilled.load(key_schema).map(Cow::Owned),
        }
    }

    /// Bring the partition into memory and apply `f` to its items.
    ///
    /// On an error the partition stays spilled, with its file, and `f` is not called.
    pub(crate) fn with_hot<R>(
        &mut self,
        key_schema: &KeySchema,
        f: impl FnOnce(&mut PartitionItems) -> R,
    ) -> Result<R, StorageError> {
        match self {
            Self::Hot(items) => Ok(f(items)),
            Self::Spilled(spilled) => {
                let mut items = spilled.load(key_schema)?;
                let result = f(&mut items);
                *self = Self::Hot(items);
                Ok(result)
            }
        }
    }

    /// Move the items to a file and return their size, or `None` if there is nothing to move.
    ///
    /// On an error the partition stays in memory, unchanged.
    pub(crate) fn spill(&mut self, key_schema: &KeySchema) -> Result<Option<u64>, SpillError> {
        let Self::Hot(items) = self else {
            return Ok(None);
        };
        if items.is_empty() {
            return Ok(None);
        }
        let spilled = SpilledPartition::write(items)?;
        if spilled.read(key_schema)? != *items {
            return Err(SpillError::Mismatch);
        }
        let size_bytes = spilled.size_bytes;
        *self = Self::Spilled(spilled);
        Ok(Some(size_bytes))
    }
}

#[cfg(test)]
impl Partition {
    /// Make the file of a spilled partition unreadable.
    pub(crate) fn truncate_spill_file(&self) {
        if let Self::Spilled(spilled) = self {
            spilled.file.lock().set_len(10).expect("truncate");
        }
    }
}

/// The items of a partition in a private temporary file.
#[derive(Debug)]
pub(crate) struct SpilledPartition {
    /// An unnamed file: nothing can remove it while it is open, and it is gone when it is closed.
    /// The lock is for the file position, which readers of the partition share.
    #[allow(clippy::disallowed_types)] // synchronous storage engine without an async context
    file: Mutex<std::fs::File>,
    size_bytes: u64,
}

impl SpilledPartition {
    fn write(items: &PartitionItems) -> Result<Self, SpillError> {
        let mut writer = BufWriter::new(tempfile::tempfile()?);
        serde_json::to_writer(&mut writer, &items.values().collect::<Vec<_>>())
            .map_err(IoError::from)?;
        let file = writer.into_inner().map_err(IntoInnerError::into_error)?;
        Ok(Self {
            file: Mutex::new(file),
            size_bytes: items.values().map(|item| item.size_bytes).sum(),
        })
    }

    fn read(&self, key_schema: &KeySchema) -> Result<PartitionItems, SpillError> {
        let mut content = Vec::new();
        {
            let mut file = self.file.lock();
            file.seek(SeekFrom::Start(0))?;
            file.read_to_end(&mut content)?;
        }
        serde_json::from_slice::<Vec<StoredItem>>(&content)?
            .into_iter()
            .map(|item| {
                let key = extract_primary_key(key_schema, &item.attributes)
                    .map_err(|_| SpillError::Mismatch)?;
                let sort_key = key.sort_key.unwrap_or(SortableAttributeValue::Sentinel);
                Ok((sort_key, item))
            })
            .collect()
    }

    fn load(&self, key_schema: &KeySchema) -> Result<PartitionItems, StorageError> {
        self.read(key_schema).map_err(|source| {
            tracing::error!(
                error = %source,
                size_bytes = self.size_bytes,
                "a spilled DynamoDB partition cannot be read back"
            );
            StorageError::SpilledPartitionUnreadable { source }
        })
    }
}

#[cfg(test)]
mod tests {
    use rustack_dynamodb_model::types::ScalarAttributeType;

    use super::*;
    use crate::storage::KeyAttribute;

    fn key_schema() -> KeySchema {
        let key = |name: &str| KeyAttribute {
            name: name.to_owned(),
            attr_type: ScalarAttributeType::S,
        };
        KeySchema {
            partition_key: key("pk"),
            sort_key: Some(key("sk")),
        }
    }

    fn partition_with(value: AttributeValue) -> Partition {
        let attributes = HashMap::from([
            ("pk".to_owned(), AttributeValue::S("p".to_owned())),
            ("sk".to_owned(), AttributeValue::S("s".to_owned())),
            ("value".to_owned(), value),
        ]);
        let item = StoredItem {
            attributes: attributes.clone(),
            size_bytes: 7,
            previous: Some(Box::new(PreviousRevision {
                written_at_ms: 42,
                previous_attributes: Some(attributes),
            })),
        };
        Partition::Hot(BTreeMap::from([(
            SortableAttributeValue::S("s".to_owned()),
            item,
        )]))
    }

    #[test]
    fn test_should_read_back_exactly_what_was_spilled() {
        let value = AttributeValue::L(vec![
            AttributeValue::N("0.10e3".to_owned()),
            AttributeValue::B(bytes::Bytes::from_static(&[0, 255])),
            AttributeValue::Ss(vec!["b".to_owned(), "a".to_owned()]),
            AttributeValue::Null(true),
        ]);
        let mut partition = partition_with(value.clone());
        assert!(matches!(partition.spill(&key_schema()), Ok(Some(7))));
        assert_eq!(partition.spilled_bytes(), Some(7));

        // A look at the items leaves the partition in its file.
        let expected = partition_with(value);
        for _ in 0..2 {
            let view = partition.view(&key_schema()).unwrap();
            assert_eq!(Some(view.as_ref()), expected.hot());
        }
        assert_eq!(partition.spilled_bytes(), Some(7));

        partition.with_hot(&key_schema(), |_| ()).unwrap();
        assert_eq!(partition.hot(), expected.hot());
    }

    #[test]
    fn test_should_keep_a_partition_in_memory_that_its_file_cannot_hold() {
        // JSON readers refuse this depth, so the file could be written but never read again.
        let mut value = AttributeValue::Null(true);
        for _ in 0..200 {
            value = AttributeValue::L(vec![value]);
        }
        let mut partition = partition_with(value.clone());
        assert!(matches!(
            partition.spill(&key_schema()),
            Err(SpillError::Decode(_))
        ));
        assert_eq!(partition.hot(), partition_with(value).hot());
    }

    #[test]
    fn test_should_report_a_file_that_cannot_be_read_back() {
        let mut partition = partition_with(AttributeValue::Null(true));
        partition.spill(&key_schema()).unwrap();
        partition.truncate_spill_file();

        assert!(matches!(
            partition.view(&key_schema()),
            Err(StorageError::SpilledPartitionUnreadable { .. })
        ));
        assert!(matches!(
            partition.with_hot(&key_schema(), |_| ()),
            Err(StorageError::SpilledPartitionUnreadable { .. })
        ));
        assert!(partition.hot().is_none());
    }
}
