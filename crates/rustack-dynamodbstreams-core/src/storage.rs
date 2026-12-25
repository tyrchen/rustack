//! DynamoDB Streams storage engine.
//!
//! Manages per-table change logs and serves the 4 Streams API operations.

use std::collections::{HashMap, VecDeque};

use dashmap::DashMap;
use parking_lot::RwLock;
use rustack_dynamodb_core::stream::ChangeEvent;
use rustack_dynamodb_model::AttributeValue;
use rustack_dynamodbstreams_model::types::{
    KeySchemaElement, KeyType, StreamStatus, StreamViewType,
};
use serde::{Deserialize, Serialize};

use crate::config::{DEFAULT_MAX_RECORD_AGE_SECONDS, DEFAULT_MAX_RECORDS_PER_SHARD};

/// Runtime statistics for [`StreamStore`].
#[derive(Debug, Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamStoreStats {
    /// Total number of streams currently tracked (enabled + disabled).
    pub stream_count: usize,
    /// Number of currently enabled streams.
    pub enabled_stream_count: usize,
    /// Total buffered change records across all shards.
    pub total_buffered_records: usize,
}

/// Top-level stream store managing all DynamoDB Streams.
///
/// Streams are indexed by ARN for `O(1)` lookup, with a secondary table-name
/// index pointing to each table's latest active stream ARN.
#[derive(Debug)]
pub struct StreamStore {
    /// Streams keyed by stream ARN.
    streams: DashMap<String, TableStream>,
    /// Latest stream ARN keyed by table name.
    table_streams: DashMap<String, String>,
    /// Maximum buffered records per shard (`0` = unlimited).
    max_records_per_shard: usize,
    /// Maximum record age in seconds (`0` = unlimited).
    max_record_age_seconds: u64,
}

/// A single DynamoDB Stream associated with a table.
///
/// Contains the stream metadata and the change log (shards).
#[derive(Debug)]
pub struct TableStream {
    /// Stream ARN.
    pub stream_arn: String,
    /// Table name this stream belongs to.
    pub table_name: String,
    /// Stream label (ISO 8601 timestamp when the stream was created).
    pub stream_label: String,
    /// What information is captured in stream records.
    pub stream_view_type: StreamViewType,
    /// Stream status.
    pub stream_status: StreamStatus,
    /// Table's key schema (needed for DescribeStream response).
    pub key_schema: Vec<KeySchemaElement>,
    /// Table ARN (for DescribeStream response).
    pub table_arn: String,
    /// The single shard for this stream (MVP: one shard per table).
    pub shard: RwLock<ShardRecord>,
}

/// A shard within a DynamoDB Stream.
///
/// For MVP, each table has exactly one shard. The shard is an append-only
/// log of change records with monotonically increasing sequence numbers.
#[derive(Debug)]
pub struct ShardRecord {
    /// Shard ID in DynamoDB Streams format.
    pub shard_id: String,
    /// Parent shard ID (None for the first shard).
    pub parent_shard_id: Option<String>,
    /// Starting sequence number (first record in this shard).
    pub starting_sequence_number: Option<String>,
    /// Ending sequence number (last record; None if shard is open).
    pub ending_sequence_number: Option<String>,
    /// Change records in chronological order (bounded ring buffer).
    pub records: VecDeque<StreamChangeRecord>,
    /// Logical sequence number of the first record currently in `records`
    /// (equals `next_sequence_number` when `records` is empty).
    pub base_sequence_number: u64,
    /// Next sequence number to assign.
    pub next_sequence_number: u64,
}

impl ShardRecord {
    /// Create a new open shard with the given ID.
    #[must_use]
    pub fn new(shard_id: String) -> Self {
        Self {
            shard_id,
            parent_shard_id: None,
            starting_sequence_number: None,
            ending_sequence_number: None,
            records: VecDeque::new(),
            base_sequence_number: 1,
            next_sequence_number: 1,
        }
    }

    /// Append a change record to this shard, trimming expired or excess records
    /// to enforce bounded memory.
    ///
    /// Assigns a monotonically increasing sequence number and returns it.
    pub fn append(
        &mut self,
        mut record: StreamChangeRecord,
        max_records: usize,
        max_age_seconds: u64,
    ) -> String {
        let now = record.dynamodb.approximate_creation_date_time;
        let seq = self.next_sequence_number;
        self.next_sequence_number += 1;
        let seq_str = format!("{seq:021}");

        record.dynamodb.sequence_number = Some(seq_str.clone());

        if self.starting_sequence_number.is_none() {
            self.starting_sequence_number = Some(seq_str.clone());
        }

        self.records.push_back(record);
        self.trim(max_records, max_age_seconds, now);
        seq_str
    }

    /// Evict records older than `max_age_seconds` or exceeding `max_records`,
    /// advancing `base_sequence_number` so existing iterators detect trimmed data.
    pub fn trim(&mut self, max_records: usize, max_age_seconds: u64, now_epoch_secs: f64) {
        if max_age_seconds > 0 {
            #[allow(clippy::cast_precision_loss)]
            let cutoff = now_epoch_secs - max_age_seconds as f64;
            while let Some(front) = self.records.front() {
                if front.dynamodb.approximate_creation_date_time < cutoff {
                    self.records.pop_front();
                    self.base_sequence_number += 1;
                } else {
                    break;
                }
            }
        }
        if max_records > 0 {
            while self.records.len() > max_records {
                self.records.pop_front();
                self.base_sequence_number += 1;
            }
        }
        if let Some(first) = self.records.front() {
            self.starting_sequence_number = first.dynamodb.sequence_number.clone();
        }
    }

    /// Close this shard, setting the ending sequence number.
    pub fn close(&mut self) {
        if let Some(last) = self.records.back() {
            self.ending_sequence_number = last.dynamodb.sequence_number.clone();
        }
    }
}

/// Optional service identity attached to a stream record (e.g. TTL deletions).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamRecordIdentity {
    /// Identity type (e.g., `"Service"`).
    pub r#type: String,
    /// Principal identifier (e.g., `"dynamodb.amazonaws.com"`).
    pub principal_id: String,
}

/// A single change record in a DynamoDB Stream.
///
/// Matches the `Record` structure in the DynamoDB Streams API response.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamChangeRecord {
    /// Unique identifier for this event.
    pub event_id: String,
    /// Type of change: INSERT, MODIFY, or REMOVE.
    pub event_name: String,
    /// Event version (always "1.1").
    pub event_version: String,
    /// Event source (always "aws:dynamodb").
    pub event_source: String,
    /// AWS region.
    pub aws_region: String,
    /// The DynamoDB-specific portion of the record.
    pub dynamodb: StreamRecordData,
    /// Optional service identity (populated for TTL-initiated removals).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_identity: Option<StreamRecordIdentity>,
}

/// The `dynamodb` field within a stream record.
///
/// Contains the actual item data (keys, images) and metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamRecordData {
    /// The primary key attributes for the affected item.
    pub keys: HashMap<String, AttributeValue>,
    /// The item as it appeared after the modification (for INSERT/MODIFY).
    pub new_image: Option<HashMap<String, AttributeValue>>,
    /// The item as it appeared before the modification (for MODIFY/REMOVE).
    pub old_image: Option<HashMap<String, AttributeValue>>,
    /// Monotonically increasing sequence number within the shard.
    pub sequence_number: Option<String>,
    /// Approximate size of the stream record in bytes.
    pub size_bytes: u64,
    /// The StreamViewType for this record.
    pub stream_view_type: StreamViewType,
    /// Approximate creation date/time (epoch seconds).
    pub approximate_creation_date_time: f64,
}

/// Summary information about a stream for ListStreams.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamSummary {
    /// Stream ARN.
    pub stream_arn: String,
    /// Table name.
    pub table_name: String,
    /// Stream label.
    pub stream_label: String,
}

impl StreamStore {
    /// Create a new empty stream store with default bounded retention limits.
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(
            DEFAULT_MAX_RECORDS_PER_SHARD,
            DEFAULT_MAX_RECORD_AGE_SECONDS,
        )
    }

    /// Create a new empty stream store with explicit retention limits
    /// (`0` disables the corresponding limit).
    #[must_use]
    pub fn with_limits(max_records_per_shard: usize, max_record_age_seconds: u64) -> Self {
        Self {
            streams: DashMap::new(),
            table_streams: DashMap::new(),
            max_records_per_shard,
            max_record_age_seconds,
        }
    }

    /// Maximum buffered records retained per shard (`0` = unlimited).
    #[must_use]
    pub fn max_records_per_shard(&self) -> usize {
        self.max_records_per_shard
    }

    /// Maximum record age in seconds (`0` = unlimited).
    #[must_use]
    pub fn max_record_age_seconds(&self) -> u64 {
        self.max_record_age_seconds
    }

    /// Reset all stream state (administrative operation).
    pub fn reset(&self) {
        self.table_streams.clear();
        self.streams.clear();
    }

    /// Collect stream store runtime statistics.
    #[must_use]
    pub fn stats(&self) -> StreamStoreStats {
        let mut stats = StreamStoreStats::default();
        for entry in &self.streams {
            let stream = entry.value();
            stats.stream_count += 1;
            if stream.stream_status == StreamStatus::Enabled {
                stats.enabled_stream_count += 1;
            }
            stats.total_buffered_records += stream.shard.read().records.len();
        }
        stats
    }

    /// Create a stream for a table.
    ///
    /// Called when `CreateTable` or `UpdateTable` specifies
    /// `StreamSpecification.StreamEnabled = true`.
    #[must_use]
    #[allow(clippy::needless_pass_by_value)]
    pub fn create_stream(
        &self,
        table_name: &str,
        table_arn: &str,
        key_schema: Vec<rustack_dynamodb_model::types::KeySchemaElement>,
        stream_view_type: rustack_dynamodb_model::types::StreamViewType,
        region: &str,
        account_id: &str,
    ) -> String {
        let stream_label = generate_stream_label();
        let arn = stream_arn(region, account_id, table_name, &stream_label);
        let shard_id = generate_shard_id();

        // Convert DynamoDB model KeySchemaElement to Streams model KeySchemaElement.
        let streams_key_schema: Vec<KeySchemaElement> = key_schema
            .iter()
            .map(|k| KeySchemaElement {
                attribute_name: k.attribute_name.clone(),
                key_type: match k.key_type {
                    rustack_dynamodb_model::types::KeyType::Hash => KeyType::Hash,
                    rustack_dynamodb_model::types::KeyType::Range => KeyType::Range,
                },
            })
            .collect();

        // Convert DynamoDB model StreamViewType to Streams model StreamViewType.
        let converted_view_type = convert_stream_view_type(&stream_view_type);

        let shard = ShardRecord::new(shard_id);

        let stream = TableStream {
            stream_arn: arn.clone(),
            table_name: table_name.to_string(),
            stream_label,
            stream_view_type: converted_view_type,
            stream_status: StreamStatus::Enabled,
            key_schema: streams_key_schema,
            table_arn: table_arn.to_string(),
            shard: RwLock::new(shard),
        };

        self.streams.insert(arn.clone(), stream);
        self.table_streams
            .insert(table_name.to_string(), arn.clone());
        arn
    }

    /// Disable a stream for a table.
    ///
    /// The stream remains readable by ARN until trimmed or removed, but no new
    /// records are accepted.
    pub fn disable_stream(&self, table_name: &str) {
        let arn = self
            .table_streams
            .get(table_name)
            .map(|r| r.value().clone());
        if let Some(arn) = arn {
            if let Some(mut stream) = self.streams.get_mut(&arn) {
                stream.stream_status = StreamStatus::Disabled;
                stream.shard.write().close();
            }
        }
    }

    /// Detach a table's active stream mapping after `DeleteTable` while keeping
    /// the closed stream readable by ARN (matching AWS 24h drain semantics).
    pub fn detach_table_stream(&self, table_name: &str) {
        if let Some((_, arn)) = self.table_streams.remove(table_name) {
            if let Some(mut stream) = self.streams.get_mut(&arn) {
                stream.stream_status = StreamStatus::Disabled;
                stream.shard.write().close();
            }
        }
    }

    /// Remove a table's active stream entirely.
    pub fn remove_stream(&self, table_name: &str) {
        if let Some((_, arn)) = self.table_streams.remove(table_name) {
            self.streams.remove(&arn);
        }
    }

    /// Append a change event to a table's active stream.
    ///
    /// Silently discards the event if the table has no enabled stream.
    pub fn append_change_event(&self, event: &ChangeEvent, region: &str) {
        let Some(arn) = self
            .table_streams
            .get(&event.table_name)
            .map(|r| r.value().clone())
        else {
            return;
        };
        if let Some(stream) = self.streams.get(&arn) {
            if stream.stream_status != StreamStatus::Enabled {
                return;
            }

            let record = create_record(&stream, event, region);
            stream.shard.write().append(
                record,
                self.max_records_per_shard,
                self.max_record_age_seconds,
            );
        }
    }

    /// Get stream info by ARN in `O(1)`.
    #[must_use]
    pub fn get_stream_by_arn(
        &self,
        stream_arn: &str,
    ) -> Option<dashmap::mapref::one::Ref<'_, String, TableStream>> {
        self.streams.get(stream_arn)
    }

    /// Return the next sequence number (exclusive upper bound) for shard 0 of `stream_arn`.
    #[must_use]
    pub fn latest_sequence(&self, stream_arn: &str) -> Option<u64> {
        let stream = self.streams.get(stream_arn)?;
        let shard = stream.shard.read();
        Some(shard.base_sequence_number + shard.records.len() as u64)
    }

    /// Read up to `limit` records from shard 0 starting at `from_seq` (inclusive),
    /// returning the records and the next sequence cursor to resume from.
    #[must_use]
    pub fn read_records_from(
        &self,
        stream_arn: &str,
        from_seq: u64,
        limit: usize,
    ) -> Option<(Vec<StreamChangeRecord>, u64)> {
        let stream = self.streams.get(stream_arn)?;
        let shard = stream.shard.read();
        let effective_seq = from_seq.max(shard.base_sequence_number);
        let offset =
            usize::try_from(effective_seq - shard.base_sequence_number).unwrap_or(usize::MAX);
        if offset >= shard.records.len() {
            return Some((
                Vec::new(),
                shard.base_sequence_number + shard.records.len() as u64,
            ));
        }
        let end = (offset + limit.max(1)).min(shard.records.len());
        let records = shard.records.range(offset..end).cloned().collect();
        let next_seq = shard.base_sequence_number + end as u64;
        Some((records, next_seq))
    }

    /// List all streams, optionally filtered by table name.
    #[must_use]
    pub fn list_streams(&self, table_name: Option<&str>) -> Vec<StreamSummary> {
        self.streams
            .iter()
            .filter(|entry| table_name.is_none_or(|tn| entry.value().table_name == tn))
            .map(|entry| {
                let stream = entry.value();
                StreamSummary {
                    stream_arn: stream.stream_arn.clone(),
                    table_name: stream.table_name.clone(),
                    stream_label: stream.stream_label.clone(),
                }
            })
            .collect()
    }

    /// Get the active stream ARN for a table, if one exists.
    #[must_use]
    pub fn get_stream_arn(&self, table_name: &str) -> Option<String> {
        self.table_streams
            .get(table_name)
            .map(|r| r.value().clone())
    }

    /// Get the active stream label for a table, if one exists.
    #[must_use]
    pub fn get_stream_label(&self, table_name: &str) -> Option<String> {
        let arn = self
            .table_streams
            .get(table_name)
            .map(|r| r.value().clone())?;
        self.streams.get(&arn).map(|s| s.stream_label.clone())
    }

    /// Export all stream state into a snapshot.
    #[must_use]
    pub fn export_snapshot(&self) -> StreamStoreSnapshot {
        let mut streams: Vec<TableStreamSnapshot> = self
            .streams
            .iter()
            .map(|entry| {
                let stream = entry.value();
                let shard = stream.shard.read();
                TableStreamSnapshot {
                    stream_arn: stream.stream_arn.clone(),
                    table_name: stream.table_name.clone(),
                    stream_label: stream.stream_label.clone(),
                    stream_view_type: stream.stream_view_type.clone(),
                    stream_status: stream.stream_status.clone(),
                    key_schema: stream.key_schema.clone(),
                    table_arn: stream.table_arn.clone(),
                    shard: ShardRecordSnapshot {
                        shard_id: shard.shard_id.clone(),
                        parent_shard_id: shard.parent_shard_id.clone(),
                        starting_sequence_number: shard.starting_sequence_number.clone(),
                        ending_sequence_number: shard.ending_sequence_number.clone(),
                        records: shard.records.iter().cloned().collect(),
                        base_sequence_number: Some(shard.base_sequence_number),
                        next_sequence_number: shard.next_sequence_number,
                    },
                }
            })
            .collect();
        streams.sort_by(|a, b| a.stream_arn.cmp(&b.stream_arn));
        StreamStoreSnapshot { streams }
    }

    /// Import stream state from a snapshot, replacing existing streams.
    pub fn import_snapshot(&self, snapshot: StreamStoreSnapshot) {
        self.reset();
        for stream in snapshot.streams {
            let base_seq = stream.shard.base_sequence_number.unwrap_or_else(|| {
                stream
                    .shard
                    .next_sequence_number
                    .saturating_sub(stream.shard.records.len() as u64)
                    .max(1)
            });
            let shard = ShardRecord {
                shard_id: stream.shard.shard_id,
                parent_shard_id: stream.shard.parent_shard_id,
                starting_sequence_number: stream.shard.starting_sequence_number,
                ending_sequence_number: stream.shard.ending_sequence_number,
                records: VecDeque::from(stream.shard.records),
                base_sequence_number: base_seq,
                next_sequence_number: stream.shard.next_sequence_number,
            };
            let is_enabled = stream.stream_status == StreamStatus::Enabled;
            let table_name = stream.table_name.clone();
            let arn = stream.stream_arn.clone();
            self.streams.insert(
                arn.clone(),
                TableStream {
                    stream_arn: stream.stream_arn,
                    table_name: stream.table_name,
                    stream_label: stream.stream_label,
                    stream_view_type: stream.stream_view_type,
                    stream_status: stream.stream_status,
                    key_schema: stream.key_schema,
                    table_arn: stream.table_arn,
                    shard: RwLock::new(shard),
                },
            );
            if is_enabled || !self.table_streams.contains_key(&table_name) {
                self.table_streams.insert(table_name, arn);
            }
        }
    }
}

impl Default for StreamStore {
    fn default() -> Self {
        Self::new()
    }
}

/// Serializable DynamoDB Streams snapshot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamStoreSnapshot {
    /// Table stream snapshots.
    pub streams: Vec<TableStreamSnapshot>,
}

/// Serializable table stream snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableStreamSnapshot {
    /// Stream ARN.
    pub stream_arn: String,
    /// Table name.
    pub table_name: String,
    /// Stream label.
    pub stream_label: String,
    /// Stream view type.
    pub stream_view_type: StreamViewType,
    /// Stream status.
    pub stream_status: StreamStatus,
    /// Key schema.
    pub key_schema: Vec<KeySchemaElement>,
    /// Table ARN.
    pub table_arn: String,
    /// Shard snapshot.
    pub shard: ShardRecordSnapshot,
}

/// Serializable stream shard snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShardRecordSnapshot {
    /// Shard ID.
    pub shard_id: String,
    /// Parent shard ID.
    pub parent_shard_id: Option<String>,
    /// Starting sequence number.
    pub starting_sequence_number: Option<String>,
    /// Ending sequence number.
    pub ending_sequence_number: Option<String>,
    /// Change records.
    pub records: Vec<StreamChangeRecord>,
    /// Logical sequence number of the first buffered record (optional for legacy snapshots).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sequence_number: Option<u64>,
    /// Next sequence number to assign.
    pub next_sequence_number: u64,
}

/// Convert a `ChangeEvent` from DynamoDB core into a `StreamChangeRecord`,
/// applying the `StreamViewType` filter.
fn create_record(stream: &TableStream, event: &ChangeEvent, region: &str) -> StreamChangeRecord {
    let (new_image, old_image) = match stream.stream_view_type {
        StreamViewType::KeysOnly => (None, None),
        StreamViewType::NewImage => (event.new_image.clone(), None),
        StreamViewType::OldImage => (None, event.old_image.clone()),
        StreamViewType::NewAndOldImages => (event.new_image.clone(), event.old_image.clone()),
    };

    #[allow(clippy::cast_precision_loss)]
    let approx_time = rustack_core::clock::global().now_secs() as f64;

    StreamChangeRecord {
        event_id: uuid::Uuid::new_v4().to_string(),
        event_name: event.event_name.as_str().to_string(),
        event_version: "1.1".to_string(),
        event_source: "aws:dynamodb".to_string(),
        aws_region: region.to_string(),
        dynamodb: StreamRecordData {
            keys: event.keys.clone(),
            new_image,
            old_image,
            sequence_number: None, // Assigned by ShardRecord::append.
            size_bytes: event.size_bytes,
            stream_view_type: stream.stream_view_type.clone(),
            approximate_creation_date_time: approx_time,
        },
        user_identity: event.user_identity.as_ref().map(|id| StreamRecordIdentity {
            r#type: id.r#type.clone(),
            principal_id: id.principal_id.clone(),
        }),
    }
}

/// Construct a DynamoDB Streams ARN.
fn stream_arn(region: &str, account_id: &str, table_name: &str, stream_label: &str) -> String {
    format!("arn:aws:dynamodb:{region}:{account_id}:table/{table_name}/stream/{stream_label}")
}

/// Generate a stream label from the current timestamp.
fn generate_stream_label() -> String {
    rustack_core::clock::global()
        .now_utc()
        .format("%Y-%m-%dT%H:%M:%S%.3f")
        .to_string()
}

/// Generate a shard ID in DynamoDB Streams format.
fn generate_shard_id() -> String {
    let id = uuid::Uuid::new_v4().to_string();
    format!("shardId-{id}")
}

/// Convert DynamoDB model `StreamViewType` to Streams model `StreamViewType`.
fn convert_stream_view_type(svt: &rustack_dynamodb_model::types::StreamViewType) -> StreamViewType {
    match svt {
        rustack_dynamodb_model::types::StreamViewType::KeysOnly => StreamViewType::KeysOnly,
        rustack_dynamodb_model::types::StreamViewType::NewImage => StreamViewType::NewImage,
        rustack_dynamodb_model::types::StreamViewType::OldImage => StreamViewType::OldImage,
        rustack_dynamodb_model::types::StreamViewType::NewAndOldImages => {
            StreamViewType::NewAndOldImages
        }
    }
}

#[cfg(test)]
mod tests {
    use rustack_dynamodb_core::stream::ChangeEventName;

    use super::*;

    #[test]
    fn test_should_create_and_list_streams() {
        let store = StreamStore::new();
        let arn = store.create_stream(
            "TestTable",
            "arn:aws:dynamodb:us-east-1:000000000000:table/TestTable",
            vec![rustack_dynamodb_model::types::KeySchemaElement {
                attribute_name: "pk".to_string(),
                key_type: rustack_dynamodb_model::types::KeyType::Hash,
            }],
            rustack_dynamodb_model::types::StreamViewType::NewAndOldImages,
            "us-east-1",
            "000000000000",
        );

        assert!(arn.contains("TestTable"));
        let streams = store.list_streams(None);
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].table_name, "TestTable");
    }

    #[test]
    fn test_should_append_and_read_records() {
        let store = StreamStore::new();
        let _ = store.create_stream(
            "TestTable",
            "arn:aws:dynamodb:us-east-1:000000000000:table/TestTable",
            vec![],
            rustack_dynamodb_model::types::StreamViewType::NewAndOldImages,
            "us-east-1",
            "000000000000",
        );

        let event = ChangeEvent {
            table_name: "TestTable".to_string(),
            event_name: ChangeEventName::Insert,
            keys: HashMap::from([("pk".to_string(), AttributeValue::S("val".to_string()))]),
            old_image: None,
            new_image: Some(HashMap::from([(
                "pk".to_string(),
                AttributeValue::S("val".to_string()),
            )])),
            size_bytes: 10,
            user_identity: None,
        };

        store.append_change_event(&event, "us-east-1");

        let stream = store
            .get_stream_by_arn(&store.list_streams(None)[0].stream_arn)
            .unwrap();
        let shard = stream.shard.read();
        assert_eq!(shard.records.len(), 1);
        assert_eq!(shard.records[0].event_name, "INSERT");
        assert_eq!(
            shard.records[0].dynamodb.sequence_number,
            Some("000000000000000000001".to_string()),
        );
    }

    #[test]
    fn test_should_filter_images_keys_only() {
        let store = StreamStore::new();
        let _ = store.create_stream(
            "T",
            "arn:aws:dynamodb:us-east-1:0:table/T",
            vec![],
            rustack_dynamodb_model::types::StreamViewType::KeysOnly,
            "us-east-1",
            "0",
        );

        let event = ChangeEvent {
            table_name: "T".to_string(),
            event_name: ChangeEventName::Insert,
            keys: HashMap::from([("pk".to_string(), AttributeValue::S("v".to_string()))]),
            old_image: Some(HashMap::new()),
            new_image: Some(HashMap::from([(
                "pk".to_string(),
                AttributeValue::S("v".to_string()),
            )])),
            size_bytes: 5,
            user_identity: None,
        };

        store.append_change_event(&event, "us-east-1");

        let stream = store
            .get_stream_by_arn(&store.list_streams(None)[0].stream_arn)
            .unwrap();
        let shard = stream.shard.read();
        assert!(shard.records[0].dynamodb.new_image.is_none());
        assert!(shard.records[0].dynamodb.old_image.is_none());
    }

    #[test]
    fn test_should_disable_stream() {
        let store = StreamStore::new();
        let _ = store.create_stream(
            "T",
            "arn:aws:dynamodb:us-east-1:0:table/T",
            vec![],
            rustack_dynamodb_model::types::StreamViewType::NewAndOldImages,
            "us-east-1",
            "0",
        );

        store.disable_stream("T");

        let event = ChangeEvent {
            table_name: "T".to_string(),
            event_name: ChangeEventName::Insert,
            keys: HashMap::new(),
            old_image: None,
            new_image: None,
            size_bytes: 0,
            user_identity: None,
        };

        // Should be silently discarded.
        store.append_change_event(&event, "us-east-1");

        let stream = store
            .get_stream_by_arn(&store.list_streams(None)[0].stream_arn)
            .unwrap();
        let shard = stream.shard.read();
        assert!(shard.records.is_empty());
    }

    #[test]
    fn test_should_bound_ring_buffer_and_advance_base_sequence() {
        let store = StreamStore::with_limits(3, 0);
        let arn = store.create_stream(
            "Bounded",
            "arn:aws:dynamodb:us-east-1:0:table/Bounded",
            vec![],
            rustack_dynamodb_model::types::StreamViewType::NewAndOldImages,
            "us-east-1",
            "0",
        );

        for i in 1..=5 {
            let event = ChangeEvent {
                table_name: "Bounded".to_string(),
                event_name: ChangeEventName::Insert,
                keys: HashMap::from([("pk".to_string(), AttributeValue::S(format!("k{i}")))]),
                old_image: None,
                new_image: Some(HashMap::from([(
                    "pk".to_string(),
                    AttributeValue::S(format!("k{i}")),
                )])),
                size_bytes: 10,
                user_identity: Some(
                    rustack_dynamodb_core::stream::StreamUserIdentity::dynamodb_ttl(),
                ),
            };
            store.append_change_event(&event, "us-east-1");
        }

        let stream = store.get_stream_by_arn(&arn).unwrap();
        let shard = stream.shard.read();
        assert_eq!(shard.records.len(), 3);
        assert_eq!(shard.base_sequence_number, 3);
        assert_eq!(shard.next_sequence_number, 6);
        assert_eq!(
            shard.records[0].dynamodb.sequence_number.as_deref(),
            Some("000000000000000000003"),
        );
        assert_eq!(
            shard.records[0]
                .user_identity
                .as_ref()
                .map(|id| id.principal_id.as_str()),
            Some("dynamodb.amazonaws.com"),
        );
    }

    #[test]
    fn test_should_return_trimmed_data_access_when_iterator_falls_behind() {
        use rustack_dynamodbstreams_model::{
            error::DynamoDBStreamsErrorCode,
            input::{GetRecordsInput, GetShardIteratorInput},
            types::ShardIteratorType,
        };

        use crate::{config::DynamoDBStreamsConfig, provider::RustackDynamoDBStreams};

        let store = std::sync::Arc::new(StreamStore::with_limits(2, 0));
        let arn = store.create_stream(
            "TrimTest",
            "arn:aws:dynamodb:us-east-1:0:table/TrimTest",
            vec![],
            rustack_dynamodb_model::types::StreamViewType::NewImage,
            "us-east-1",
            "0",
        );
        let provider = RustackDynamoDBStreams::new(
            std::sync::Arc::clone(&store),
            DynamoDBStreamsConfig::default(),
        );
        let shard_id = store
            .get_stream_by_arn(&arn)
            .unwrap()
            .shard
            .read()
            .shard_id
            .clone();

        // Capture iterator at TRIM_HORIZON (seq 1) before overflow.
        let stale_iter = provider
            .handle_get_shard_iterator(GetShardIteratorInput {
                stream_arn: arn.clone(),
                shard_id: shard_id.clone(),
                shard_iterator_type: ShardIteratorType::TrimHorizon,
                sequence_number: None,
            })
            .unwrap()
            .shard_iterator
            .unwrap();

        for i in 1..=4 {
            let event = ChangeEvent {
                table_name: "TrimTest".to_string(),
                event_name: ChangeEventName::Remove,
                keys: HashMap::from([("pk".to_string(), AttributeValue::S(format!("k{i}")))]),
                old_image: None,
                new_image: None,
                size_bytes: 8,
                user_identity: Some(
                    rustack_dynamodb_core::stream::StreamUserIdentity::dynamodb_ttl(),
                ),
            };
            store.append_change_event(&event, "us-east-1");
        }

        // Old iterator at seq 1 is behind base_seq=3 -> TrimmedDataAccessException.
        let err = provider
            .handle_get_records(GetRecordsInput {
                shard_iterator: stale_iter,
                limit: None,
            })
            .unwrap_err();
        assert_eq!(
            err.code,
            DynamoDBStreamsErrorCode::TrimmedDataAccessException
        );

        // Fresh TRIM_HORIZON starts at seq 3 and returns records 3 and 4 with userIdentity.
        let fresh_iter = provider
            .handle_get_shard_iterator(GetShardIteratorInput {
                stream_arn: arn,
                shard_id,
                shard_iterator_type: ShardIteratorType::TrimHorizon,
                sequence_number: None,
            })
            .unwrap()
            .shard_iterator
            .unwrap();
        let out = provider
            .handle_get_records(GetRecordsInput {
                shard_iterator: fresh_iter,
                limit: None,
            })
            .unwrap();
        assert_eq!(out.records.len(), 2);
        assert_eq!(
            out.records[0]
                .dynamodb
                .as_ref()
                .and_then(|d| d.sequence_number.as_deref()),
            Some("000000000000000000003"),
        );
        assert_eq!(
            out.records[0]
                .user_identity
                .as_ref()
                .and_then(|u| u.principal_id.as_deref()),
            Some("dynamodb.amazonaws.com"),
        );
    }
}
