//! DynamoDB Time-to-Live (TTL) expiration index and evaluation helpers.
//!
//! Each table maintains a [`TtlIndex`] ordered by expiration epoch timestamp so
//! the background reaper only visits genuinely expired items (`O(expired)` per
//! tick) instead of scanning the entire table.

use std::{
    collections::{BTreeSet, HashMap},
    hash::BuildHasher,
};

use parking_lot::Mutex;
use rustack_dynamodb_model::AttributeValue;

use crate::storage::{PrimaryKey, SortableAttributeValue};

/// Runtime policy for DynamoDB Time-to-Live expiration visibility.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TtlMode {
    /// AWS-faithful delayed deletion (default): items remain readable until
    /// physically removed by the background TTL reaper.
    #[default]
    AwsDelayed,
    /// Eager expiration: read/query/scan and condition checks treat expired
    /// items as non-existent immediately, while the reaper frees memory in the
    /// background.
    Eager,
}

impl TtlMode {
    /// Parse a `RUSTACK_TTL_MODE` value (`"aws_delayed"` or `"eager"`).
    #[must_use]
    pub fn from_env_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "eager" => Self::Eager,
            _ => Self::AwsDelayed,
        }
    }
}

/// Ordered key representation used inside [`TtlIndex`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct TtlKey {
    partition_key: SortableAttributeValue,
    sort_key: Option<SortableAttributeValue>,
}

impl TtlKey {
    fn from_primary_key(pk: &PrimaryKey) -> Option<Self> {
        let partition_key =
            SortableAttributeValue::from_attribute_value("pk", &pk.partition_key).ok()?;
        Some(Self {
            partition_key,
            sort_key: pk.sort_key.clone(),
        })
    }

    fn into_primary_key(self) -> Option<PrimaryKey> {
        let partition_key = self.partition_key.to_attribute_value()?;
        Some(PrimaryKey {
            partition_key,
            sort_key: self.sort_key,
        })
    }
}

/// Parse a DynamoDB TTL attribute value as Unix epoch seconds.
///
/// Follows DynamoDB's requirement that the TTL attribute must be of type `N`
/// (Number). Negative values and non-finite numbers are ignored (items with
/// invalid TTL values are never expired by DynamoDB).
#[must_use]
pub fn parse_ttl_epoch<S: BuildHasher>(
    item: &HashMap<String, AttributeValue, S>,
    attr_name: &str,
) -> Option<i64> {
    let AttributeValue::N(raw) = item.get(attr_name)? else {
        return None;
    };
    let trimmed = raw.trim();
    if let Ok(secs) = trimmed.parse::<i64>() {
        return (secs >= 0).then_some(secs);
    }
    let val = trimmed.parse::<f64>().ok()?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    if val.is_finite() && val >= 0.0 && val <= i64::MAX as f64 {
        Some(val.trunc() as i64)
    } else {
        None
    }
}

/// Returns `true` if `item` carries a valid TTL attribute at or before
/// `now_epoch_secs`.
#[must_use]
pub fn is_item_expired<S: BuildHasher>(
    item: &HashMap<String, AttributeValue, S>,
    attr_name: &str,
    now_epoch_secs: i64,
) -> bool {
    parse_ttl_epoch(item, attr_name).is_some_and(|exp| exp <= now_epoch_secs)
}

#[derive(Debug, Default)]
struct TtlIndexInner {
    by_expiry: BTreeSet<(i64, TtlKey)>,
    by_key: HashMap<TtlKey, i64>,
}

/// Per-table ordered expiration index mapping expiration timestamps to primary
/// keys.
#[derive(Debug, Default)]
pub struct TtlIndex {
    inner: Mutex<TtlIndexInner>,
}

impl TtlIndex {
    /// Insert, update, or remove a key's expiration timestamp.
    pub fn upsert(&self, key: &PrimaryKey, expire_at: Option<i64>) {
        let Some(ttl_key) = TtlKey::from_primary_key(key) else {
            return;
        };
        let mut inner = self.inner.lock();
        if let Some(old_exp) = inner.by_key.remove(&ttl_key) {
            inner.by_expiry.remove(&(old_exp, ttl_key.clone()));
        }
        if let Some(new_exp) = expire_at {
            inner.by_key.insert(ttl_key.clone(), new_exp);
            inner.by_expiry.insert((new_exp, ttl_key));
        }
    }

    /// Remove a key from the TTL index.
    pub fn remove(&self, key: &PrimaryKey) {
        self.upsert(key, None);
    }

    /// Remove all indexed TTL entries (e.g. when TTL is disabled).
    pub fn clear(&self) {
        let mut inner = self.inner.lock();
        inner.by_expiry.clear();
        inner.by_key.clear();
    }

    /// Number of items currently tracked in this TTL index.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.lock().by_key.len()
    }

    /// Whether the TTL index has no tracked entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Pop up to `limit` primary keys whose expiration timestamp is `<= now_epoch_secs`.
    #[must_use]
    pub fn pop_expired(&self, now_epoch_secs: i64, limit: usize) -> Vec<PrimaryKey> {
        if limit == 0 {
            return Vec::new();
        }
        let mut inner = self.inner.lock();
        let mut expired = Vec::new();
        while expired.len() < limit {
            let Some((first_exp, _)) = inner.by_expiry.first() else {
                break;
            };
            if *first_exp > now_epoch_secs {
                break;
            }
            if let Some((_, ttl_key)) = inner.by_expiry.pop_first() {
                inner.by_key.remove(&ttl_key);
                if let Some(pk) = ttl_key.into_primary_key() {
                    expired.push(pk);
                }
            }
        }
        expired
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pk(val: &str) -> PrimaryKey {
        PrimaryKey {
            partition_key: AttributeValue::S(val.to_owned()),
            sort_key: None,
        }
    }

    #[test]
    fn test_should_parse_valid_numeric_ttl_values() {
        let mut item = HashMap::new();
        item.insert("ttl".to_owned(), AttributeValue::N("1".to_owned()));
        assert_eq!(parse_ttl_epoch(&item, "ttl"), Some(1));
        assert!(is_item_expired(&item, "ttl", 100));

        item.insert(
            "ttl".to_owned(),
            AttributeValue::N("1700000000.9".to_owned()),
        );
        assert_eq!(parse_ttl_epoch(&item, "ttl"), Some(1_700_000_000));

        // String or negative values must not expire.
        item.insert("ttl".to_owned(), AttributeValue::S("1".to_owned()));
        assert_eq!(parse_ttl_epoch(&item, "ttl"), None);

        item.insert("ttl".to_owned(), AttributeValue::N("-5".to_owned()));
        assert_eq!(parse_ttl_epoch(&item, "ttl"), None);
    }

    #[test]
    fn test_should_pop_only_expired_keys_in_order() {
        let index = TtlIndex::default();
        index.upsert(&pk("a"), Some(10));
        index.upsert(&pk("b"), Some(5));
        index.upsert(&pk("c"), Some(200));

        // Re-upsert "a" to future timestamp -> must not pop at now=100.
        index.upsert(&pk("a"), Some(300));

        let popped = index.pop_expired(100, 10);
        assert_eq!(popped.len(), 1);
        assert_eq!(popped[0], pk("b"));
        assert_eq!(index.len(), 2);
    }
}
