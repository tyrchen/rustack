//! DynamoDB provider implementing all MVP operations.

use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    sync::Arc,
    time::{Duration, Instant},
};

use dashmap::DashMap;
use parking_lot::{Mutex, RwLock};
use rustack_auth::hash_payload;
use rustack_core::{
    faults::FaultRegistry,
    physics::{PhysicsDecision, PhysicsEngine},
};
use rustack_dynamodb_model::{
    AttributeValue,
    error::{DynamoDBError, DynamoDBErrorCode},
    input::{
        BatchGetItemInput, BatchWriteItemInput, CreateBackupInput, CreateTableInput,
        DeleteBackupInput, DeleteItemInput, DeleteTableInput, DescribeBackupInput,
        DescribeContinuousBackupsInput, DescribeEndpointsInput, DescribeLimitsInput,
        DescribeTableInput, DescribeTimeToLiveInput, GetItemInput, ListBackupsInput,
        ListTablesInput, ListTagsOfResourceInput, PutItemInput, QueryInput,
        RestoreTableFromBackupInput, RestoreTableToPointInTimeInput, ScanInput, TagResourceInput,
        TransactGetItemsInput, TransactWriteItemsInput, UntagResourceInput,
        UpdateContinuousBackupsInput, UpdateItemInput, UpdateTableInput, UpdateTimeToLiveInput,
    },
    output::{
        BackupDescription, BackupDetails, BackupSummary, BatchGetItemOutput, BatchWriteItemOutput,
        CreateBackupOutput, CreateTableOutput, DeleteBackupOutput, DeleteItemOutput,
        DeleteTableOutput, DescribeBackupOutput, DescribeContinuousBackupsOutput,
        DescribeEndpointsOutput, DescribeLimitsOutput, DescribeTableOutput,
        DescribeTimeToLiveOutput, Endpoint, GetItemOutput, ListBackupsOutput, ListTablesOutput,
        ListTagsOfResourceOutput, PutItemOutput, QueryOutput, RestoreTableFromBackupOutput,
        RestoreTableToPointInTimeOutput, ScanOutput, SourceTableDetails, TagResourceOutput,
        TransactGetItemsOutput, TransactWriteItemsOutput, UntagResourceOutput,
        UpdateContinuousBackupsOutput, UpdateItemOutput, UpdateTableOutput, UpdateTimeToLiveOutput,
    },
    types::{
        AttributeAction, AttributeDefinition, AttributeValueUpdate, BillingMode,
        CancellationReason, ComparisonOperator, Condition, ConditionalOperator,
        ContinuousBackupsDescription, ContinuousBackupsStatus, ExpectedAttributeValue,
        ItemResponse, KeyType, KeysAndAttributes, PointInTimeRecoveryDescription,
        PointInTimeRecoverySpecification, PointInTimeRecoveryStatus, ReturnValue,
        ScalarAttributeType, Select, TableStatus, TimeToLiveDescription, TransactWriteItem,
        WriteRequest,
    },
};
use tokio::task::spawn_blocking;
use tracing::warn;

use crate::{
    capacity::{
        BatchCapacityAccumulator, range_read_capacity, read_units, single_read_capacity,
        single_write_capacity, transact_read_units, write_units,
    },
    config::DynamoDBConfig,
    coordination::{KeyLockStripes, OperationGuard, RequestTracker},
    error::{expression_error_to_dynamodb, storage_error_to_dynamodb},
    expression::{
        AttributePath, EvalContext, PathElement, UpdateExpr, collect_names_from_expr,
        collect_names_from_projection, collect_names_from_update, collect_paths_from_expr,
        collect_values_from_expr, collect_values_from_update,
        parse_condition_cached as parse_condition, parse_projection_cached as parse_projection,
        parse_update_cached as parse_update,
    },
    index::{SecondaryIndex, SecondaryIndexKind, TableIndexSet},
    state::{DynamoDBServiceState, DynamoDBStats, DynamoDBTable, DynamoDBTableStats},
    storage::{
        KeyAttribute, KeySchema, PrimaryKey, SortKeyCondition, SortableAttributeValue,
        TableStorage, calculate_item_size, extract_primary_key, partition_key_segment,
    },
    stream::{
        ChangeEvent, ChangeEventName, NoopStreamEmitter, NoopStreamLifecycle, StreamEmitter,
        StreamLifecycle, StreamUserIdentity,
    },
    ttl::{TtlIndex, TtlMode, is_item_expired, parse_ttl_epoch},
};

/// Maximum item size in bytes (400 KB).
const MAX_ITEM_SIZE_BYTES: u64 = 400 * 1024;

/// Maximum number of significant digits allowed for DynamoDB numbers.
const MAX_SIGNIFICANT_DIGITS: usize = 38;

/// Validate a DynamoDB number string for format, magnitude, and precision.
///
/// Returns `Ok(())` if the number is valid, or an error with an appropriate
/// message for invalid format, overflow, underflow, or precision violations.
pub(crate) fn validate_number_string(s: &str) -> Result<(), DynamoDBError> {
    // Reject leading/trailing spaces.
    if s != s.trim() {
        return Err(DynamoDBError::validation(
            "The parameter cannot be converted to a numeric value: numeric value is not valid",
        ));
    }
    let trimmed = s.trim();

    // Reject empty strings.
    if trimmed.is_empty() {
        return Err(DynamoDBError::validation(
            "The parameter cannot be converted to a numeric value",
        ));
    }

    // Reject NaN, Infinity, and other non-numeric strings.
    // Only allow: optional sign, digits, optional decimal point, optional exponent.
    let rest = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    if rest.is_empty() {
        return Err(DynamoDBError::validation(
            "The parameter cannot be converted to a numeric value: numeric value is not valid",
        ));
    }

    // Split into mantissa and exponent parts.
    let (mantissa, explicit_exp) = if let Some(pos) = rest.find(['e', 'E']) {
        let exp_str = &rest[pos + 1..];
        let exp: i64 = exp_str.parse().map_err(|_| {
            DynamoDBError::validation(
                "The parameter cannot be converted to a numeric value: numeric value is not valid",
            )
        })?;
        (&rest[..pos], exp)
    } else {
        (rest, 0i64)
    };

    // Validate mantissa: must be digits with optional single decimal point.
    // Reject leading/trailing spaces (already trimmed), but also reject
    // mantissa that has no digits at all.
    if mantissa.is_empty() {
        return Err(DynamoDBError::validation(
            "The parameter cannot be converted to a numeric value: numeric value is not valid",
        ));
    }

    let mut has_dot = false;
    let mut has_digit = false;
    for ch in mantissa.chars() {
        if ch == '.' {
            if has_dot {
                return Err(DynamoDBError::validation(
                    "The parameter cannot be converted to a numeric value: numeric value is not \
                     valid",
                ));
            }
            has_dot = true;
        } else if ch.is_ascii_digit() {
            has_digit = true;
        } else {
            return Err(DynamoDBError::validation(
                "The parameter cannot be converted to a numeric value: numeric value is not valid",
            ));
        }
    }
    if !has_digit {
        return Err(DynamoDBError::validation(
            "The parameter cannot be converted to a numeric value: numeric value is not valid",
        ));
    }

    // Remove the decimal point and compute significant digits.
    let all_digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let trimmed_leading = all_digits.trim_start_matches('0');
    let significant = trimmed_leading.trim_end_matches('0');

    // Check if the number is zero (all zeros).
    if significant.is_empty() {
        // Zero is always valid regardless of exponent.
        return Ok(());
    }

    // Validate precision: max 38 significant digits.
    let sig_digit_count = trimmed_leading.trim_end_matches('0').len();
    if sig_digit_count > MAX_SIGNIFICANT_DIGITS {
        return Err(DynamoDBError::validation(format!(
            "Attempting to store more than {MAX_SIGNIFICANT_DIGITS} significant digits in a Number"
        )));
    }

    // Compute the actual magnitude of the number.
    // The number is: significant_digits * 10^(explicit_exp - frac_digits +
    // trailing_zeros_in_significant)
    let dot_pos = mantissa.find('.');
    #[allow(clippy::cast_possible_wrap)]
    let frac_digits = if let Some(pos) = dot_pos {
        (mantissa.len() - pos - 1) as i64
    } else {
        0i64
    };
    // Number of leading zeros in all_digits
    #[allow(clippy::cast_possible_wrap)]
    let leading_zeros = (all_digits.len() - trimmed_leading.len()) as i64;
    // Actual magnitude = explicit_exp - frac_digits + all_digits.len() - leading_zeros - 1
    #[allow(clippy::cast_possible_wrap)]
    let magnitude = explicit_exp
        .saturating_sub(frac_digits)
        .saturating_add(all_digits.len() as i64)
        .saturating_sub(leading_zeros)
        .saturating_sub(1);

    if magnitude > 125 {
        return Err(DynamoDBError::validation(
            "Number overflow. Attempting to store a number with magnitude larger than supported \
             range",
        ));
    }
    // The smallest allowed magnitude is -130.
    // A number like 1e-130 has magnitude = -130, which is allowed.
    // A number like 1e-131 has magnitude = -131, which is NOT allowed.
    if magnitude < -130 {
        return Err(DynamoDBError::validation(
            "Number underflow. Attempting to store a number with magnitude smaller than supported \
             range",
        ));
    }

    Ok(())
}

/// Validate all number-type values in an attribute value map.
fn validate_numbers_in_item(item: &HashMap<String, AttributeValue>) -> Result<(), DynamoDBError> {
    for val in item.values() {
        validate_numbers_in_value(val)?;
    }
    Ok(())
}

/// Recursively validate number-type values in an `AttributeValue`.
pub(crate) fn validate_numbers_in_value(val: &AttributeValue) -> Result<(), DynamoDBError> {
    match val {
        AttributeValue::N(s) => validate_number_string(s),
        AttributeValue::Ns(nums) => {
            for n in nums {
                validate_number_string(n)?;
            }
            Ok(())
        }
        AttributeValue::L(list) => {
            for v in list {
                validate_numbers_in_value(v)?;
            }
            Ok(())
        }
        AttributeValue::M(map) => {
            for v in map.values() {
                validate_numbers_in_value(v)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Format a DynamoDB partition key scalar for physics hot-partition buckets.
fn format_pk_scalar(val: &AttributeValue) -> String {
    match val {
        AttributeValue::S(s) => s.clone(),
        AttributeValue::N(n) => n.clone(),
        AttributeValue::B(b) => format!("b:{}", b.len()),
        other => format!("{other:?}"),
    }
}

/// Validate a table name against DynamoDB rules: 3-255 characters, `[a-zA-Z0-9._-]+`.
fn validate_table_name(name: &str) -> Result<(), DynamoDBError> {
    if name.len() < 3 || name.len() > 255 {
        return Err(DynamoDBError::validation(format!(
            "TableName must be at least 3 characters long and at most 255 characters long, but \
             was {} characters",
            name.len()
        )));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
    {
        return Err(DynamoDBError::validation(format!(
            "1 validation error detected: Value '{name}' at 'tableName' failed to satisfy \
             constraint: Member must satisfy regular expression pattern: [a-zA-Z0-9_.-]+"
        )));
    }
    Ok(())
}

/// Validate that key attributes in the given item do not contain empty string/binary values.
fn validate_key_not_empty(
    key_schema: &KeySchema,
    item: &HashMap<String, AttributeValue>,
) -> Result<(), DynamoDBError> {
    for ka in std::iter::once(&key_schema.partition_key).chain(key_schema.sort_key.iter()) {
        if let Some(val) = item.get(&ka.name) {
            let limit = if ka.name == key_schema.partition_key.name {
                2048
            } else {
                1024
            };
            let length = match val {
                AttributeValue::S(value) => value.len(),
                AttributeValue::B(value) => value.len(),
                _ => 0,
            };
            if length > limit {
                return Err(DynamoDBError::validation("Key exceeds maximum byte length"));
            }
            match val {
                AttributeValue::S(s) if s.is_empty() => {
                    return Err(DynamoDBError::validation(format!(
                        "One or more parameter values are not valid. The AttributeValue for a key \
                         attribute cannot contain an empty string value. Key: {}",
                        ka.name
                    )));
                }
                AttributeValue::B(b) if b.is_empty() => {
                    return Err(DynamoDBError::validation(format!(
                        "One or more parameter values are not valid. The AttributeValue for a key \
                         attribute cannot contain an empty string value. Key: {}",
                        ka.name
                    )));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Validate that the `Key` map only contains the key attributes and nothing else.
fn validate_key_only_has_key_attrs(
    key_schema: &KeySchema,
    key: &HashMap<String, AttributeValue>,
) -> Result<(), DynamoDBError> {
    for attr_name in key.keys() {
        if !is_key_attribute(attr_name, key_schema) {
            return Err(DynamoDBError::validation(format!(
                "One or more parameter values are not valid. Number of user supplied keys don't \
                 match number of table schema keys. Keys provided: [{}], schema keys: [{}]",
                format_key_names(key),
                format_schema_key_names(key_schema),
            )));
        }
    }
    Ok(())
}

/// Validate that key attribute values match the expected types from the key schema.
///
/// DynamoDB only allows S, N, or B for key attributes. This function checks
/// that each provided key value has the type matching the schema definition.
fn validate_key_types(
    key_schema: &KeySchema,
    key: &HashMap<String, AttributeValue>,
) -> Result<(), DynamoDBError> {
    for ka in std::iter::once(&key_schema.partition_key).chain(key_schema.sort_key.iter()) {
        if let Some(val) = key.get(&ka.name) {
            let type_matches = match &ka.attr_type {
                ScalarAttributeType::S => matches!(val, AttributeValue::S(_)),
                ScalarAttributeType::N => matches!(val, AttributeValue::N(_)),
                ScalarAttributeType::B => matches!(val, AttributeValue::B(_)),
                ScalarAttributeType::Unknown(_) => false,
            };
            if !type_matches {
                return Err(DynamoDBError::validation(format!(
                    "The provided key element does not match the schema. Expected type {expected} \
                     for key column {name}, got type {actual}",
                    expected = ka.attr_type,
                    name = ka.name,
                    actual = val.type_descriptor(),
                )));
            }
        }
    }
    Ok(())
}

/// Validate that `AttributesToGet` does not contain duplicate attribute names.
fn validate_no_duplicate_attributes_to_get(attrs: &[String]) -> Result<(), DynamoDBError> {
    let mut seen = HashSet::new();
    for attr in attrs {
        if !seen.insert(attr.as_str()) {
            return Err(DynamoDBError::validation(format!(
                "One or more parameter values are not valid. Duplicate value in AttributesToGet: \
                 {attr}"
            )));
        }
    }
    Ok(())
}

/// Wrap an expression error with ProjectionExpression context.
#[allow(clippy::needless_pass_by_value)]
fn projection_error_to_dynamodb(e: crate::expression::ExpressionError) -> DynamoDBError {
    DynamoDBError::validation(format!("Invalid ProjectionExpression: {e}"))
}

/// Format key attribute names from a key map for error messages.
fn format_key_names(key: &HashMap<String, AttributeValue>) -> String {
    let mut names: Vec<&str> = key.keys().map(String::as_str).collect();
    names.sort_unstable();
    names.join(", ")
}

/// Format key schema attribute names for error messages.
fn format_schema_key_names(key_schema: &KeySchema) -> String {
    let mut names = vec![key_schema.partition_key.name.as_str()];
    if let Some(ref sk) = key_schema.sort_key {
        names.push(sk.name.as_str());
    }
    names.join(", ")
}

/// Validate the `Select` parameter for Query/Scan, checking conflicts with
/// `ProjectionExpression` and `AttributesToGet`.
fn validate_select(
    select: Option<&Select>,
    has_projection: bool,
    has_attributes_to_get: bool,
    has_index: bool,
) -> Result<(), DynamoDBError> {
    if let Some(sel) = select {
        match sel {
            Select::AllProjectedAttributes => {
                if !has_index {
                    return Err(DynamoDBError::validation(
                        "ALL_PROJECTED_ATTRIBUTES is only supported for queries on secondary \
                         indexes",
                    ));
                }
                if has_attributes_to_get {
                    return Err(DynamoDBError::validation(
                        "Cannot specify the AttributesToGet when choosing to get \
                         ALL_PROJECTED_ATTRIBUTES results",
                    ));
                }
                if has_projection {
                    return Err(DynamoDBError::validation(
                        "Cannot specify the ProjectionExpression when choosing to get \
                         ALL_PROJECTED_ATTRIBUTES results",
                    ));
                }
            }
            Select::SpecificAttributes => {
                if !has_projection && !has_attributes_to_get {
                    return Err(DynamoDBError::validation(
                        "SPECIFIC_ATTRIBUTES requires either ProjectionExpression or \
                         AttributesToGet",
                    ));
                }
            }
            Select::AllAttributes | Select::Count => {
                if has_attributes_to_get {
                    return Err(DynamoDBError::validation(format!(
                        "Cannot specify the AttributesToGet when choosing to get {} results",
                        sel.as_str()
                    )));
                }
                if has_projection {
                    return Err(DynamoDBError::validation(format!(
                        "Cannot specify the ProjectionExpression when choosing to get {} results",
                        sel.as_str()
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Maximum allowed value for `TotalSegments` in a parallel scan.
const MAX_TOTAL_SEGMENTS: i32 = 1_000_000;

/// Validate and extract parallel scan parameters (`Segment` / `TotalSegments`).
///
/// Returns `(Some(segment), Some(total_segments))` when parallel scan is
/// requested, or `(None, None)` when it is not.
fn validate_parallel_scan(
    input: &ScanInput,
    exclusive_start_key: Option<&PrimaryKey>,
) -> Result<(Option<u32>, Option<u32>), DynamoDBError> {
    match (input.segment, input.total_segments) {
        (Some(seg), Some(total)) => {
            // TotalSegments must be in [1, MAX_TOTAL_SEGMENTS].
            if total > MAX_TOTAL_SEGMENTS {
                return Err(DynamoDBError::validation(format!(
                    "1 validation error detected: Value '{total}' at 'totalSegments' failed to \
                     satisfy constraint: Member must have value less than or equal to \
                     {MAX_TOTAL_SEGMENTS}. The Segment parameter is required but was not present \
                     in the request when parameter TotalSegments is present"
                )));
            }
            // Segment must be in [0, TotalSegments).
            if seg >= total {
                return Err(DynamoDBError::validation(format!(
                    "The Segment parameter is zero-indexed and must be less than parameter \
                     TotalSegments. Segment: {seg}, TotalSegments: {total}"
                )));
            }
            // ExclusiveStartKey must map to the same segment.
            if let Some(start_key) = exclusive_start_key {
                #[allow(clippy::cast_sign_loss)] // Validated above
                let key_segment = partition_key_segment(&start_key.partition_key, total as u32);
                #[allow(clippy::cast_sign_loss)]
                if key_segment != seg as u32 {
                    return Err(DynamoDBError::validation(
                        "The provided Exclusive start key does not map to the provided Segment \
                         and TotalSegments values."
                            .to_owned(),
                    ));
                }
            }
            #[allow(clippy::cast_sign_loss)] // Validated: seg >= 0, total >= 1
            Ok((Some(seg as u32), Some(total as u32)))
        }
        (None, None) => Ok((None, None)),
        // If only one is provided, DynamoDB returns an error about the
        // missing one, but boto3 rejects this client-side. We still
        // handle it for raw API callers.
        (Some(_), None) => Err(DynamoDBError::validation(
            "The TotalSegments parameter is required but was not present in the request when \
             parameter Segment is present",
        )),
        (None, Some(_)) => Err(DynamoDBError::validation(
            "The Segment parameter is required but was not present in the request when parameter \
             TotalSegments is present",
        )),
    }
}

/// A successful transaction retained for the full idempotency window.
#[derive(Debug)]
pub(crate) struct CompletedTransaction {
    fingerprint: String,
    completed_at: Instant,
    output: TransactWriteItemsOutput,
}

/// Stored on-demand table backup snapshot for `CreateBackup` / `RestoreTableFromBackup`.
#[derive(Debug, Clone)]
pub(crate) struct TableBackupRecord {
    backup_arn: String,
    backup_name: String,
    table_name: String,
    table_arn: String,
    created_at_secs: f64,
    size_bytes: i64,
    attribute_definitions: Vec<AttributeDefinition>,
    key_schema: Vec<rustack_dynamodb_model::types::KeySchemaElement>,
    billing_mode: BillingMode,
    items: Vec<HashMap<String, AttributeValue>>,
}

/// Pluggable S3 storage bridge for `ExportTableToPointInTime` & `ImportTable`
/// (avoids crate coupling between `rustack-dynamodb-core` and `rustack-s3-core`).
pub trait DdbS3ExportBridge: Send + Sync {
    /// Upload a raw payload object to a local S3 bucket.
    fn put_export_object(&self, bucket: &str, key: &str, data: Vec<u8>) -> Result<(), String>;
    /// List and fetch all objects matching `(bucket, prefix)`.
    fn list_and_get_objects(
        &self,
        bucket: &str,
        prefix: &str,
    ) -> Result<Vec<(String, Vec<u8>)>, String>;
}

/// Persisted metadata for an `ExportTableToPointInTime` task.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ExportTaskRecord {
    /// Export task ARN.
    pub export_arn: String,
    /// Task status (`COMPLETED`).
    pub export_status: String,
    /// Source table ARN.
    pub table_arn: String,
    /// Destination S3 bucket name.
    pub s3_bucket: String,
    /// Destination S3 prefix.
    pub s3_prefix: String,
    /// Export format (`DYNAMODB_JSON`).
    pub export_format: String,
    /// Exported item count.
    pub item_count: u64,
    /// Exported manifest key.
    pub export_manifest: String,
    /// Start epoch seconds.
    pub start_time: i64,
    /// Completion epoch seconds.
    pub end_time: i64,
}

/// Persisted metadata for an `ImportTable` task.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ImportTaskRecord {
    /// Import task ARN.
    pub import_arn: String,
    /// Task status (`COMPLETED`).
    pub import_status: String,
    /// Created table ARN.
    pub table_arn: String,
    /// Imported item count.
    pub imported_item_count: u64,
    /// Processed item count.
    pub processed_item_count: u64,
    /// Start epoch seconds.
    pub start_time: i64,
    /// Completion epoch seconds.
    pub end_time: i64,
}

/// Main DynamoDB provider implementing all operations.
pub struct RustackDynamoDB {
    /// Service state owning all tables.
    pub(crate) state: Arc<DynamoDBServiceState>,
    /// Shared read lock for normal operations; exclusive write lock for
    /// snapshots, resets, and quiesce barriers.
    pub(crate) operation_gate: Arc<RwLock<()>>,
    /// Fine-grained striped locks serializing conflicting key writes and
    /// multi-key transactions without blocking unrelated keys or reads.
    key_locks: KeyLockStripes,
    /// Serializes `ClientRequestToken` idempotency admission and insertion.
    token_lock: Mutex<()>,
    pub(crate) requests: RequestTracker,
    /// Completed tokens; admission and mutation are protected by `token_lock`.
    pub(crate) tokens: DashMap<String, CompletedTransaction>,
    /// On-demand table backups keyed by `backup_arn`.
    pub(crate) backups: DashMap<String, TableBackupRecord>,
    /// Table S3 export tasks keyed by `export_arn`.
    pub(crate) exports: DashMap<String, ExportTaskRecord>,
    /// Table S3 import tasks keyed by `import_arn`.
    pub(crate) imports: DashMap<String, ImportTaskRecord>,
    /// Optional S3 bridge for `ExportTableToPointInTime` & `ImportTable`.
    s3_bridge: Option<Arc<dyn DdbS3ExportBridge>>,
    /// Configuration.
    pub config: Arc<DynamoDBConfig>,
    /// Stream emitter for change data capture.
    emitter: Arc<dyn StreamEmitter>,
    /// Stream lifecycle manager.
    lifecycle: Arc<dyn StreamLifecycle>,
    /// Optional chaos fault registry (zero overhead when disabled or empty).
    faults: Arc<FaultRegistry>,
    /// Optional AWS physics engine for per-(table, pk) throttling and lag.
    physics: Arc<PhysicsEngine>,
}

impl std::fmt::Debug for RustackDynamoDB {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RustackDynamoDB")
            .field("state", &self.state)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl RustackDynamoDB {
    /// Create a new DynamoDB provider.
    #[must_use]
    pub fn new(config: DynamoDBConfig) -> Self {
        Self {
            state: Arc::new(DynamoDBServiceState::new()),
            operation_gate: Arc::new(RwLock::new(())),
            key_locks: KeyLockStripes::default(),
            token_lock: Mutex::new(()),
            requests: RequestTracker::default(),
            tokens: DashMap::new(),
            backups: DashMap::new(),
            exports: DashMap::new(),
            imports: DashMap::new(),
            s3_bridge: None,
            config: Arc::new(config),
            emitter: Arc::new(NoopStreamEmitter),
            lifecycle: Arc::new(NoopStreamLifecycle),
            faults: Arc::new(FaultRegistry::default()),
            physics: Arc::new(PhysicsEngine::default()),
        }
    }

    /// Attach a local S3 bridge for `ExportTableToPointInTime` & `ImportTable`.
    pub fn set_s3_export_bridge(&mut self, bridge: Arc<dyn DdbS3ExportBridge>) {
        self.s3_bridge = Some(bridge);
    }

    /// Set the fault injection registry used for `PartialBatch` simulation.
    pub fn set_faults(&mut self, faults: Arc<FaultRegistry>) {
        self.faults = faults;
    }

    /// Set the shared AWS physics engine used for per-`(table, partition_key)`
    /// throttling and eventual-consistency lag tracking.
    pub fn set_physics(&mut self, physics: Arc<PhysicsEngine>) {
        self.physics = physics;
    }

    /// Set the stream emitter for change data capture.
    ///
    /// Called by the server binary to wire in the DynamoDB Streams
    /// implementation.
    pub fn set_emitter(&mut self, emitter: Arc<dyn StreamEmitter>) {
        self.emitter = emitter;
    }

    /// Set the stream lifecycle manager.
    ///
    /// Called by the server binary to wire in stream creation/deletion.
    pub fn set_lifecycle(&mut self, lifecycle: Arc<dyn StreamLifecycle>) {
        self.lifecycle = lifecycle;
    }

    /// Whether request admission is open and no provider operation has panicked.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.requests.is_ready()
    }

    fn begin_operation(&self) -> Result<OperationGuard<'_>, DynamoDBError> {
        self.requests.guard(self.operation_gate.read())
    }

    /// Close request admission and drain blocking work, including cancelled HTTP requests.
    ///
    /// Snapshot export remains available after this terminal consistency barrier.
    /// The runtime must apply its remaining overall shutdown deadline.
    ///
    /// # Errors
    /// Returns an error if the blocking consistency barrier cannot be joined.
    pub async fn quiesce(&self) -> Result<(), DynamoDBError> {
        self.requests.quiesce().await;
        self.requests.ensure_healthy()?;
        let gate = Arc::clone(&self.operation_gate);
        spawn_blocking(move || {
            let _operation = gate.write();
        })
        .await
        .map_err(|error| {
            DynamoDBError::internal_error(format!("DynamoDB quiesce failed: {error}"))
        })?;
        self.requests.ensure_healthy()
    }

    /// Reset all state (administrative operation).
    pub fn reset(&self) {
        let _operation = self.operation_gate.write();
        self.tokens.clear();
        self.backups.clear();
        self.exports.clear();
        self.imports.clear();
        self.state.reset();
    }

    /// Browse a bounded sample of items from a table for `GET /_rustack/browse/dynamodb/{table}`.
    ///
    /// Returns `None` if the table does not exist.
    ///
    /// # Errors
    ///
    /// Returns an error if the items of the table cannot be read.
    pub fn browse_table(
        &self,
        table_name: &str,
        limit: usize,
    ) -> Result<Option<serde_json::Value>, DynamoDBError> {
        let Some(table) = self.state.get_table(table_name) else {
            return Ok(None);
        };
        let capped = limit.clamp(1, 200);
        let (items, last_key) = table.storage.scan(Some(capped), None, None, None)?;
        Ok(Some(serde_json::json!({
            "table": table.name,
            "itemCount": table.storage.item_count(),
            "totalSizeBytes": table.storage.total_size_bytes(),
            "keySchema": table.key_schema,
            "returned": items.len(),
            "hasMore": last_key.is_some(),
            "items": items,
        })))
    }

    /// Delete all tables whose name starts with `prefix` (used for namespace
    /// cleanup), returning how many tables were deleted.
    #[must_use]
    pub fn delete_tables_with_prefix(&self, prefix: &str) -> usize {
        let _operation = self.operation_gate.write();
        let doomed: Vec<String> = self
            .state
            .list_table_names()
            .into_iter()
            .filter(|name| name.starts_with(prefix))
            .collect();
        let mut deleted = 0usize;
        for name in doomed {
            if self.state.delete_table(&name).is_ok() {
                deleted += 1;
            }
        }
        deleted
    }

    /// Collect runtime statistics across all tables for `/_rustack/admin/stats`.
    #[must_use]
    pub fn stats(&self) -> DynamoDBStats {
        let tables_snapshot = self.state.snapshot_tables();
        let mut total_items = 0u64;
        let mut total_size_bytes = 0u64;
        let mut total_partitions = 0usize;
        let mut total_ttl_indexed = 0usize;
        let mut tables = Vec::with_capacity(tables_snapshot.len());

        for table in tables_snapshot {
            let item_count = table.storage.item_count();
            let size_bytes = table.storage.total_size_bytes();
            let partition_count = table.storage.partition_count();
            let ttl_enabled = table.active_ttl_attribute().is_some();
            let ttl_index_len = table.ttl_index.len();

            total_items = total_items.saturating_add(item_count);
            total_size_bytes = total_size_bytes.saturating_add(size_bytes);
            total_partitions = total_partitions.saturating_add(partition_count);
            total_ttl_indexed = total_ttl_indexed.saturating_add(ttl_index_len);

            tables.push(DynamoDBTableStats {
                name: table.name.clone(),
                item_count,
                total_size_bytes: size_bytes,
                partition_count,
                spilled_partition_count: table.storage.spilled_partition_count(),
                ttl_enabled,
                ttl_index_len,
            });
        }

        DynamoDBStats {
            table_count: tables.len(),
            total_items,
            total_size_bytes,
            total_partitions,
            total_ttl_indexed,
            active_tokens: self.tokens.len(),
            tables,
        }
    }

    /// Physically delete up to `max_per_table` expired TTL items per table and
    /// emit DynamoDB Streams `REMOVE` events with the AWS TTL service identity.
    ///
    /// Returns the total number of items physically deleted in this sweep.
    pub fn reap_expired_ttl_items(&self, max_per_table: usize) -> usize {
        if max_per_table == 0 {
            return 0;
        }
        let Ok(_operation) = self.begin_operation() else {
            return 0;
        };
        let now = rustack_core::clock::global().now_secs();
        let tables = self.state.snapshot_tables();
        let mut reaped = 0usize;

        for table in tables {
            let Some(ttl_attr) = table.active_ttl_attribute() else {
                continue;
            };
            let candidates = table.ttl_index.pop_expired(now, max_per_table);
            if candidates.is_empty() {
                continue;
            }
            let stream_enabled = table
                .stream_specification
                .read()
                .as_ref()
                .is_some_and(|s| s.stream_enabled);

            for pk in candidates {
                let _key_lock = self.key_locks.lock_one(&table.name, &pk);
                // Re-verify against live storage to defend against stale index entries.
                let current = match table.storage.get_item(&pk) {
                    Ok(Some(current)) => current,
                    Ok(None) => continue,
                    Err(error) => {
                        warn!(table = %table.name, %error, "cannot check an expired item");
                        table.ttl_index.upsert(&pk, Some(now));
                        continue;
                    }
                };
                if !is_item_expired(&current, &ttl_attr, now) {
                    if let Some(exp) = parse_ttl_epoch(&current, &ttl_attr) {
                        table.ttl_index.upsert(&pk, Some(exp));
                    }
                    continue;
                }
                let deleted = table.storage.delete_item(&pk).unwrap_or_else(|error| {
                    warn!(table = %table.name, %error, "cannot delete an expired item");
                    table.ttl_index.upsert(&pk, Some(now));
                    None
                });
                if let Some(deleted) = deleted {
                    table.indexes.apply_mutation(&pk, Some(&deleted), None);
                    reaped += 1;
                    if stream_enabled {
                        let keys = extract_key_attributes(&deleted, &table.key_schema_elements);
                        let size = calculate_item_size(&deleted);
                        self.emitter.emit(ChangeEvent {
                            table_name: table.name.clone(),
                            event_name: ChangeEventName::Remove,
                            keys,
                            old_image: Some(deleted),
                            new_image: None,
                            size_bytes: size,
                            user_identity: Some(StreamUserIdentity::dynamodb_ttl()),
                        });
                    }
                }
            }
        }

        reaped
    }

    fn get_visible_item(
        &self,
        table: &DynamoDBTable,
        pk: &PrimaryKey,
    ) -> Result<Option<HashMap<String, AttributeValue>>, DynamoDBError> {
        let item = table.storage.get_item(pk)?;
        Ok(item.filter(|item| !self.is_eagerly_expired(table, item)))
    }

    fn effective_write_lag_ms(&self) -> u64 {
        let phys = self.physics.ddb_eventual_consistency_ms();
        if phys > 0 {
            phys
        } else {
            u64::from(self.faults.has_stale_read_rules())
        }
    }

    fn effective_read_lag_ms(&self, table_name: &str, consistent_read: bool) -> u64 {
        if consistent_read {
            return 0;
        }
        let fault_lag = self.faults.evaluate_stale_read(table_name).unwrap_or(0);
        fault_lag.max(self.physics.ddb_eventual_consistency_ms())
    }

    fn get_visible_item_with_consistency(
        &self,
        table: &DynamoDBTable,
        pk: &PrimaryKey,
        consistent_read: bool,
    ) -> Result<Option<HashMap<String, AttributeValue>>, DynamoDBError> {
        let lag_ms = self.effective_read_lag_ms(&table.name, consistent_read);
        let item = if !consistent_read && lag_ms > 0 {
            let now_ms = rustack_core::clock::global().now_millis();
            let (maybe_item, stale) =
                table
                    .storage
                    .get_item_with_lag(pk, consistent_read, lag_ms, now_ms)?;
            if stale {
                self.physics.record_stale_read();
                self.faults.record_stale_read();
            }
            maybe_item
        } else {
            table.storage.get_item(pk)?
        };
        Ok(item.filter(|item| !self.is_eagerly_expired(table, item)))
    }

    fn enforce_partition_physics(
        &self,
        operation: &str,
        table_name: &str,
        pk: &PrimaryKey,
        is_write: bool,
        units: f64,
    ) -> Result<(), DynamoDBError> {
        if !self.physics.is_active() {
            return Ok(());
        }
        let pk_label = format_pk_scalar(&pk.partition_key);
        let bucket_key = format!("{table_name}:{pk_label}");
        let now_ms = rustack_core::clock::global().now_millis();
        match self
            .physics
            .evaluate("dynamodb", operation, &bucket_key, is_write, units, now_ms)
        {
            PhysicsDecision::Allow { .. } => Ok(()),
            PhysicsDecision::Throttle { message, .. } => Err(DynamoDBError::with_message(
                DynamoDBErrorCode::ProvisionedThroughputExceededException,
                message,
            )),
        }
    }

    fn is_eagerly_expired(
        &self,
        table: &DynamoDBTable,
        item: &HashMap<String, AttributeValue>,
    ) -> bool {
        if self.config.ttl_mode != TtlMode::Eager {
            return false;
        }
        let Some(ttl_attr) = table.active_ttl_attribute() else {
            return false;
        };
        is_item_expired(item, &ttl_attr, rustack_core::clock::global().now_secs())
    }

    fn sync_ttl_index(
        table: &DynamoDBTable,
        pk: &PrimaryKey,
        item: Option<&HashMap<String, AttributeValue>>,
    ) {
        let Some(ttl_attr) = table.active_ttl_attribute() else {
            return;
        };
        let expire_at = item.and_then(|attrs| parse_ttl_epoch(attrs, &ttl_attr));
        table.ttl_index.upsert(pk, expire_at);
    }
}

// ---------------------------------------------------------------------------
// Table management
// ---------------------------------------------------------------------------

impl RustackDynamoDB {
    /// Handle `CreateTable`.
    #[allow(clippy::too_many_lines)]
    pub fn handle_create_table(
        &self,
        input: CreateTableInput,
    ) -> Result<CreateTableOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        // Validate table name.
        validate_table_name(&input.table_name)?;

        // Validate attribute definitions are present.
        if input.attribute_definitions.is_empty() {
            return Err(DynamoDBError::validation(
                "One or more parameter values were invalid: Some AttributeDefinitions are not \
                 valid. AttributeDefinitions must be provided for all key attributes",
            ));
        }

        // Validate attribute definitions: no duplicate attribute names.
        validate_attribute_definitions(&input.attribute_definitions)?;

        // Validate key schema structure: exactly 1 HASH, at most 1 RANGE.
        validate_key_schema_structure(&input.key_schema)?;

        // Validate key schema: all key attributes defined in AttributeDefinitions,
        // types are valid for keys (S, N, B only).
        let key_schema = parse_key_schema(&input.key_schema, &input.attribute_definitions)?;

        // Validate billing mode.
        let billing = validate_billing_mode(
            input.billing_mode.as_ref(),
            input.provisioned_throughput.as_ref(),
        )?;

        // Validate no spurious attribute definitions: all defined attributes
        // must be used as a key in the table or an index.
        validate_no_spurious_attribute_definitions(
            &input.attribute_definitions,
            &input.key_schema,
            &input.global_secondary_indexes,
            &input.local_secondary_indexes,
        )?;

        // Build live sparse secondary indexes for every GSI and LSI.
        let indexes = TableIndexSet::default();
        for gsi in &input.global_secondary_indexes {
            validate_key_schema_structure(&gsi.key_schema)?;
            let idx_schema = parse_key_schema(&gsi.key_schema, &input.attribute_definitions)?;
            indexes.insert(SecondaryIndex::new(
                gsi.index_name.clone(),
                SecondaryIndexKind::Global,
                idx_schema,
                gsi.projection.clone(),
                key_schema.clone(),
            ));
        }
        for lsi in &input.local_secondary_indexes {
            validate_key_schema_structure(&lsi.key_schema)?;
            let idx_schema = parse_key_schema(&lsi.key_schema, &input.attribute_definitions)?;
            indexes.insert(SecondaryIndex::new(
                lsi.index_name.clone(),
                SecondaryIndexKind::Local,
                idx_schema,
                lsi.projection.clone(),
                key_schema.clone(),
            ));
        }

        // Build storage.
        let storage = TableStorage::new(key_schema.clone());

        let table_name = input.table_name.clone();
        let arn = format!(
            "arn:aws:dynamodb:{}:000000000000:table/{}",
            self.config.default_region, table_name,
        );

        let table = DynamoDBTable {
            name: table_name,
            status: TableStatus::Active,
            key_schema_elements: input.key_schema,
            key_schema,
            attribute_definitions: RwLock::new(input.attribute_definitions),
            billing_mode: RwLock::new(billing),
            provisioned_throughput: RwLock::new(input.provisioned_throughput),
            gsi_definitions: RwLock::new(input.global_secondary_indexes),
            lsi_definitions: input.local_secondary_indexes,
            indexes,
            stream_specification: parking_lot::RwLock::new(input.stream_specification),
            sse_specification: input.sse_specification,
            tags: parking_lot::RwLock::new(input.tags),
            ttl: parking_lot::RwLock::new(None),
            ttl_index: TtlIndex::default(),
            point_in_time_recovery: parking_lot::RwLock::new(
                PointInTimeRecoverySpecification::default(),
            ),
            arn,
            table_id: rustack_core::rng::global().next_uuid_v4(),
            created_at: rustack_core::clock::global().now_utc(),
            storage,
        };

        let table = self.state.create_table(table)?;

        // Create stream if StreamSpecification is enabled.
        let mut desc = table.to_description();
        let stream_spec = table.stream_specification.read().clone();
        if let Some(spec) = stream_spec {
            if spec.stream_enabled {
                let svt = spec
                    .stream_view_type
                    .unwrap_or(rustack_dynamodb_model::types::StreamViewType::NewAndOldImages);
                let stream_arn = self.lifecycle.on_stream_enabled(
                    &table.name,
                    &table.arn,
                    table.key_schema_elements.clone(),
                    svt,
                );
                if !stream_arn.is_empty() {
                    let stream_label = self.lifecycle.get_stream_label(&table.name);
                    desc.latest_stream_arn = Some(stream_arn);
                    desc.latest_stream_label = stream_label;
                }
            }
        }

        Ok(CreateTableOutput {
            table_description: Some(desc),
        })
    }

    /// Handle `DeleteTable`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_delete_table(
        &self,
        input: DeleteTableInput,
    ) -> Result<DeleteTableOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        let table = self.state.delete_table(&input.table_name)?;
        self.lifecycle.on_table_deleted(&table.name);
        Ok(DeleteTableOutput {
            table_description: Some(table.to_delete_description()),
        })
    }

    /// Handle `DescribeTable`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_describe_table(
        &self,
        input: DescribeTableInput,
    ) -> Result<DescribeTableOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        let table = self.state.require_table(&input.table_name)?;
        let mut desc = table.to_description();

        // Add stream ARN/label if stream is enabled.
        if table
            .stream_specification
            .read()
            .as_ref()
            .is_some_and(|spec| spec.stream_enabled)
        {
            desc.latest_stream_arn = self.lifecycle.get_stream_arn(&table.name);
            desc.latest_stream_label = self.lifecycle.get_stream_label(&table.name);
        }

        Ok(DescribeTableOutput { table: Some(desc) })
    }

    /// Handle `ListTables`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_list_tables(
        &self,
        input: ListTablesInput,
    ) -> Result<ListTablesOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        // Validate limit: must be 1-100 if specified.
        if let Some(limit) = input.limit {
            if !(1..=100).contains(&limit) {
                return Err(DynamoDBError::validation(format!(
                    "1 validation error detected: Value '{limit}' at 'limit' failed to satisfy \
                     constraint: Member must have value less than or equal to 100"
                )));
            }
        }

        let all_names = self.state.list_table_names();
        let limit = usize::try_from(input.limit.unwrap_or(100).clamp(1, 100)).unwrap_or(100);

        let start_idx = if let Some(ref start) = input.exclusive_start_table_name {
            all_names
                .iter()
                .position(|n| n.as_str() > start.as_str())
                .unwrap_or(all_names.len())
        } else {
            0
        };

        let page: Vec<String> = all_names
            .into_iter()
            .skip(start_idx)
            .take(limit + 1)
            .collect();

        let (table_names, last) = if page.len() > limit {
            let last = page[limit - 1].clone();
            (page[..limit].to_vec(), Some(last))
        } else {
            (page, None)
        };

        Ok(ListTablesOutput {
            table_names,
            last_evaluated_table_name: last,
        })
    }

    /// Handle `UpdateTable`.
    #[allow(clippy::needless_pass_by_value, clippy::too_many_lines)]
    pub fn handle_update_table(
        &self,
        input: UpdateTableInput,
    ) -> Result<UpdateTableOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        let table = self.state.require_table(&input.table_name)?;

        // Merge any new attribute definitions.
        if !input.attribute_definitions.is_empty() {
            validate_attribute_definitions(&input.attribute_definitions)?;
            let mut defs = table.attribute_definitions.write();
            for new_def in input.attribute_definitions {
                if let Some(existing) = defs
                    .iter_mut()
                    .find(|d| d.attribute_name == new_def.attribute_name)
                {
                    existing.attribute_type = new_def.attribute_type;
                } else {
                    defs.push(new_def);
                }
            }
        }

        // Apply BillingMode and ProvisionedThroughput updates.
        if let Some(billing) = input.billing_mode {
            *table.billing_mode.write() = billing;
        }
        if let Some(pt) = input.provisioned_throughput {
            *table.provisioned_throughput.write() = Some(pt);
        }

        // Apply GlobalSecondaryIndexUpdates (Create / Delete / Update).
        for update in input.global_secondary_index_updates {
            if let Some(create) = update.create {
                validate_key_schema_structure(&create.key_schema)?;
                let defs = table.attribute_definitions.read();
                let idx_schema = parse_key_schema(&create.key_schema, &defs)?;
                drop(defs);

                let mut gsis = table.gsi_definitions.write();
                if gsis.iter().any(|g| g.index_name == create.index_name) {
                    return Err(DynamoDBError::validation(format!(
                        "Global Secondary Index already exists: {}",
                        create.index_name
                    )));
                }
                let index = SecondaryIndex::new(
                    create.index_name.clone(),
                    SecondaryIndexKind::Global,
                    idx_schema,
                    create.projection.clone(),
                    table.key_schema.clone(),
                );
                index.backfill_from(&table.storage)?;
                table.indexes.insert(index);
                gsis.push(rustack_dynamodb_model::types::GlobalSecondaryIndex {
                    index_name: create.index_name,
                    key_schema: create.key_schema,
                    projection: create.projection,
                    provisioned_throughput: create.provisioned_throughput,
                });
            }
            if let Some(delete) = update.delete {
                let mut gsis = table.gsi_definitions.write();
                let before = gsis.len();
                gsis.retain(|g| g.index_name != delete.index_name);
                if gsis.len() == before {
                    return Err(DynamoDBError::resource_not_found(format!(
                        "Requested resource not found: Index: {} not found",
                        delete.index_name
                    )));
                }
                let _ = table.indexes.remove(&delete.index_name);
            }
            if let Some(upd) = update.update {
                let mut gsis = table.gsi_definitions.write();
                let Some(gsi) = gsis.iter_mut().find(|g| g.index_name == upd.index_name) else {
                    return Err(DynamoDBError::resource_not_found(format!(
                        "Requested resource not found: Index: {} not found",
                        upd.index_name
                    )));
                };
                if let Some(pt) = upd.provisioned_throughput {
                    gsi.provisioned_throughput = Some(pt);
                }
            }
        }

        // Apply StreamSpecification changes (enable or disable DynamoDB Streams).
        if let Some(spec) = input.stream_specification {
            let currently_enabled = table
                .stream_specification
                .read()
                .as_ref()
                .is_some_and(|s| s.stream_enabled);

            if spec.stream_enabled {
                if currently_enabled {
                    return Err(DynamoDBError::validation(
                        "Table already has an enabled stream",
                    ));
                }
                let svt = spec
                    .stream_view_type
                    .clone()
                    .unwrap_or(rustack_dynamodb_model::types::StreamViewType::NewAndOldImages);
                self.lifecycle.on_stream_enabled(
                    &table.name,
                    &table.arn,
                    table.key_schema_elements.clone(),
                    svt,
                );
                *table.stream_specification.write() = Some(spec);
            } else {
                if currently_enabled {
                    self.lifecycle.on_stream_disabled(&table.name);
                }
                *table.stream_specification.write() = Some(spec);
            }
        }

        let mut desc = table.to_description();
        if table
            .stream_specification
            .read()
            .as_ref()
            .is_some_and(|s| s.stream_enabled)
        {
            desc.latest_stream_arn = self.lifecycle.get_stream_arn(&table.name);
            desc.latest_stream_label = self.lifecycle.get_stream_label(&table.name);
        }

        Ok(UpdateTableOutput {
            table_description: Some(desc),
        })
    }
}

// ---------------------------------------------------------------------------
// Item CRUD
// ---------------------------------------------------------------------------

impl RustackDynamoDB {
    /// Evaluate resource-scoped chaos rules targeting a specific DynamoDB table.
    fn check_table_fault(&self, operation: &str, table_name: &str) -> Result<(), DynamoDBError> {
        if !self.faults.has_active_rules() {
            return Ok(());
        }
        if let Some(rustack_core::faults::FaultAction::Error { code, message, .. }) = self
            .faults
            .evaluate_resource_scoped(&rustack_core::faults::FaultContext {
                service: "dynamodb",
                operation: Some(operation),
                resource: Some(table_name),
                key: None,
                region: Some(&self.config.default_region),
                az: None,
            })
        {
            let err_code = match code.as_str() {
                "ProvisionedThroughputExceededException" => {
                    DynamoDBErrorCode::ProvisionedThroughputExceededException
                }
                "RequestLimitExceeded" => DynamoDBErrorCode::RequestLimitExceeded,
                "ConditionalCheckFailedException" => {
                    DynamoDBErrorCode::ConditionalCheckFailedException
                }
                "ResourceNotFoundException" => DynamoDBErrorCode::ResourceNotFoundException,
                "AccessDeniedException" => DynamoDBErrorCode::AccessDeniedException,
                "ValidationException" => DynamoDBErrorCode::ValidationException,
                _ => DynamoDBErrorCode::InternalServerError,
            };
            return Err(DynamoDBError::with_message(
                err_code,
                message.unwrap_or_else(|| format!("Injected fault: {code}")),
            ));
        }
        Ok(())
    }

    /// Handle `PutItem`.
    #[allow(clippy::too_many_lines)]
    pub fn handle_put_item(&self, mut input: PutItemInput) -> Result<PutItemOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        validate_table_name(&input.table_name)?;
        self.check_table_fault("PutItem", &input.table_name)?;
        let table = self.state.require_table(&input.table_name)?;

        // Validate return_values: PutItem only supports NONE and ALL_OLD.
        if let Some(ref rv) = input.return_values {
            if !matches!(rv, ReturnValue::None | ReturnValue::AllOld) {
                return Err(DynamoDBError::validation(format!(
                    "Return values set to invalid value for this operation: {rv}"
                )));
            }
        }

        // Validate key attributes are not empty.
        validate_key_not_empty(&table.key_schema, &input.item)?;

        // Validate item does not contain empty sets.
        validate_item_no_empty_sets(&input.item)?;

        // Reject mixing Expected with ConditionExpression.
        if !input.expected.is_empty() && input.condition_expression.is_some() {
            return Err(DynamoDBError::validation(
                "Can not use both expression and non-expression parameters in the same request: \
                 Non-expression parameters: {Expected} Expression parameters: \
                 {ConditionExpression}",
            ));
        }

        // Legacy API: convert Expected to ConditionExpression.
        if !input.expected.is_empty() && input.condition_expression.is_none() {
            validate_expected(&input.expected)?;
            let (expr, names, values) =
                convert_expected_to_condition(&input.expected, input.conditional_operator.as_ref());
            input.condition_expression = Some(expr);
            merge_expression_names(&mut input.expression_attribute_names, names);
            merge_expression_values(&mut input.expression_attribute_values, values);
        }

        // Validate return_values_on_condition_check_failure.
        validate_return_values_on_condition_check_failure(
            input.return_values_on_condition_check_failure.as_deref(),
        )?;

        // Validate numbers in item and in expression attribute values.
        validate_numbers_in_item(&input.item)?;
        validate_numbers_in_item(&input.expression_attribute_values)?;

        // Validate item size.
        let size = calculate_item_size(&input.item);
        if size > MAX_ITEM_SIZE_BYTES {
            return Err(DynamoDBError::validation(format!(
                "Item size has exceeded the maximum allowed size of {MAX_ITEM_SIZE_BYTES} bytes"
            )));
        }
        if rustack_core::settings::is_strict_aws() {
            const MAX_ATTR_NAME_BYTES: usize = 65_535;
            if let Some(attr) = input
                .item
                .keys()
                .find(|name| name.len() > MAX_ATTR_NAME_BYTES)
            {
                return Err(DynamoDBError::validation(format!(
                    "Attribute name '{}' exceeds maximum allowed length of {MAX_ATTR_NAME_BYTES} \
                     bytes in strict AWS mode",
                    &attr[..attr.len().min(64)]
                )));
            }
        }

        // Reject empty condition expression.
        validate_condition_not_empty(input.condition_expression.as_deref())?;

        // Parse and validate condition expression once (reused during evaluation).
        let parsed_condition = {
            let mut used_names = HashSet::new();
            let mut used_values = HashSet::new();
            let parsed = if let Some(ref condition) = input.condition_expression {
                let expr = parse_condition(condition).map_err(expression_error_to_dynamodb)?;
                collect_names_from_expr(&expr, &mut used_names);
                collect_values_from_expr(&expr, &mut used_values);
                Some(expr)
            } else {
                None
            };
            validate_no_unused_names(&input.expression_attribute_names, &used_names)?;
            validate_no_unused_values(&input.expression_attribute_values, &used_values)?;
            parsed
        };

        let pk = extract_primary_key(&table.key_schema, &input.item)
            .map_err(storage_error_to_dynamodb)?;
        self.enforce_partition_physics("PutItem", &table.name, &pk, true, write_units(size))?;
        let has_indexes = !table.indexes.is_empty();
        let has_streams = table
            .stream_specification
            .read()
            .as_ref()
            .is_some_and(|s| s.stream_enabled);
        let has_ttl = table.active_ttl_attribute().is_some();
        let has_capacity = input
            .return_consumed_capacity
            .as_ref()
            .is_some_and(rustack_dynamodb_model::types::ReturnConsumedCapacity::should_report);
        let need_new_after_put = has_indexes || has_streams || has_capacity;

        let (old, consumed_capacity, stream_event) = {
            let _key_lock = self.key_locks.lock_one(&table.name, &pk);

            // Evaluate condition expression if present.
            if let Some(ref expr) = parsed_condition {
                let existing = self.get_visible_item(&table, &pk)?;
                let empty = HashMap::new();
                let item_ref = existing.as_ref().unwrap_or(&empty);
                let ctx = EvalContext {
                    item: item_ref,
                    names: &input.expression_attribute_names,
                    values: &input.expression_attribute_values,
                };
                let result = ctx.evaluate(expr).map_err(expression_error_to_dynamodb)?;
                if !result {
                    let mut err =
                        DynamoDBError::conditional_check_failed("The conditional request failed");
                    if input.return_values_on_condition_check_failure.as_deref() == Some("ALL_OLD")
                        && let Some(ref existing_item) = existing
                    {
                        err = err.with_item(existing_item.clone());
                    }
                    return Err(err);
                }
            }

            let lag_ms = self.effective_write_lag_ms();
            if need_new_after_put {
                let new_item = input.item.clone();
                if has_ttl {
                    Self::sync_ttl_index(&table, &pk, Some(&new_item));
                }
                let old =
                    table
                        .storage
                        .put_prepared_with_lag(pk.clone(), input.item, size, lag_ms)?;
                if has_indexes {
                    table
                        .indexes
                        .apply_mutation(&pk, old.as_ref(), Some(&new_item));
                }
                let consumed_capacity = single_write_capacity(
                    input.return_consumed_capacity.as_ref(),
                    &table,
                    old.as_ref(),
                    Some(&new_item),
                );
                let event = if has_streams {
                    let event_name = if old.is_some() {
                        ChangeEventName::Modify
                    } else {
                        ChangeEventName::Insert
                    };
                    let keys = extract_key_attributes(&new_item, &table.key_schema_elements);
                    Some(ChangeEvent {
                        table_name: table.name.clone(),
                        event_name,
                        keys,
                        old_image: old.clone(),
                        new_image: Some(new_item),
                        size_bytes: size,
                        user_identity: None,
                    })
                } else {
                    None
                };
                (old, consumed_capacity, event)
            } else {
                if has_ttl {
                    Self::sync_ttl_index(&table, &pk, Some(&input.item));
                }
                let old = table
                    .storage
                    .put_prepared_with_lag(pk, input.item, size, lag_ms)?;
                (old, None, None)
            }
        };

        if let Some(event) = stream_event {
            self.emitter.emit(event);
        }

        // ALL_OLD: return the old item if it existed, otherwise omit Attributes.
        let attributes = match input.return_values {
            Some(ReturnValue::AllOld) => old.unwrap_or_default(),
            _ => HashMap::new(),
        };

        Ok(PutItemOutput {
            attributes,
            consumed_capacity,
            item_collection_metrics: None,
        })
    }

    /// Handle `GetItem`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_get_item(&self, mut input: GetItemInput) -> Result<GetItemOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        validate_table_name(&input.table_name)?;
        self.check_table_fault("GetItem", &input.table_name)?;
        let table = self.state.require_table(&input.table_name)?;

        // Reject both ProjectionExpression and AttributesToGet.
        if input.projection_expression.is_some()
            && input
                .attributes_to_get
                .as_ref()
                .is_some_and(|v| !v.is_empty())
        {
            return Err(DynamoDBError::validation(
                "Cannot have both AttributesToGet and ProjectionExpression",
            ));
        }

        // Validate key: no spurious columns, correct types, not empty.
        validate_key_only_has_key_attrs(&table.key_schema, &input.key)?;
        validate_key_types(&table.key_schema, &input.key)?;
        validate_key_not_empty(&table.key_schema, &input.key)?;
        let pk = extract_primary_key(&table.key_schema, &input.key)
            .map_err(storage_error_to_dynamodb)?;

        // Legacy API: convert AttributesToGet to ProjectionExpression.
        if let Some(ref atg) = input.attributes_to_get {
            if atg.is_empty() {
                return Err(DynamoDBError::validation(
                    "One or more parameter values are not valid. The AttributesToGet parameter \
                     must contain at least one element",
                ));
            }
            validate_no_duplicate_attributes_to_get(atg)?;
            if input.projection_expression.is_none() {
                input.projection_expression = Some(convert_attributes_to_get(atg));
            }
        }

        // Parse and validate projection expression once.
        let parsed_projection = {
            let mut used_names = HashSet::new();
            let parsed = if let Some(ref proj) = input.projection_expression {
                let paths = parse_projection(proj).map_err(projection_error_to_dynamodb)?;
                collect_names_from_projection(&paths, &mut used_names);
                Some(paths)
            } else {
                None
            };
            validate_no_unused_names(&input.expression_attribute_names, &used_names)?;
            parsed
        };

        let consistent = input.consistent_read.unwrap_or(false);
        self.enforce_partition_physics(
            "GetItem",
            &table.name,
            &pk,
            false,
            if consistent { 1.0 } else { 0.5 },
        )?;
        let item = self.get_visible_item_with_consistency(&table, &pk, consistent)?;
        let item_bytes = item.as_ref().map_or(0, calculate_item_size);
        let consumed_capacity = single_read_capacity(
            input.return_consumed_capacity.as_ref(),
            &table.name,
            item_bytes,
            consistent,
        );

        // Apply projection if specified.
        let projected = match (item, parsed_projection.as_deref()) {
            (Some(item), Some(paths)) => {
                let ctx = EvalContext {
                    item: &item,
                    names: &input.expression_attribute_names,
                    values: &HashMap::new(),
                };
                Some(ctx.apply_projection(paths))
            }
            (Some(item), None) => Some(item),
            (None, _) => None,
        };

        Ok(GetItemOutput {
            item: projected,
            consumed_capacity,
        })
    }

    /// Handle `DeleteItem`.
    #[allow(clippy::too_many_lines)]
    pub fn handle_delete_item(
        &self,
        mut input: DeleteItemInput,
    ) -> Result<DeleteItemOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        validate_table_name(&input.table_name)?;
        self.check_table_fault("DeleteItem", &input.table_name)?;
        let table = self.state.require_table(&input.table_name)?;

        // Validate return_values: DeleteItem only supports NONE and ALL_OLD.
        if let Some(ref rv) = input.return_values {
            if !matches!(rv, ReturnValue::None | ReturnValue::AllOld) {
                return Err(DynamoDBError::validation(format!(
                    "Return values set to invalid value for this operation: {rv}"
                )));
            }
        }

        // Validate return_values_on_condition_check_failure.
        validate_return_values_on_condition_check_failure(
            input.return_values_on_condition_check_failure.as_deref(),
        )?;

        // Validate key: no spurious columns, correct types, not empty.
        validate_key_only_has_key_attrs(&table.key_schema, &input.key)?;
        validate_key_not_empty(&table.key_schema, &input.key)?;
        let pk = extract_primary_key(&table.key_schema, &input.key)
            .map_err(storage_error_to_dynamodb)?;

        // Validate ConditionalOperator usage.
        validate_conditional_operator(input.conditional_operator.as_ref(), &input.expected)?;

        // Reject mixing Expected with ConditionExpression.
        if !input.expected.is_empty() && input.condition_expression.is_some() {
            return Err(DynamoDBError::validation(
                "Can not use both expression and non-expression parameters in the same request: \
                 Non-expression parameters: {Expected} Expression parameters: \
                 {ConditionExpression}",
            ));
        }

        // Legacy API: convert Expected to ConditionExpression.
        if !input.expected.is_empty() && input.condition_expression.is_none() {
            validate_expected(&input.expected)?;
            let (expr, names, values) =
                convert_expected_to_condition(&input.expected, input.conditional_operator.as_ref());
            input.condition_expression = Some(expr);
            merge_expression_names(&mut input.expression_attribute_names, names);
            merge_expression_values(&mut input.expression_attribute_values, values);
        }

        // Validate numbers in expression attribute values.
        validate_numbers_in_item(&input.expression_attribute_values)?;

        // Reject empty condition expression.
        validate_condition_not_empty(input.condition_expression.as_deref())?;

        // Validate unused expression attribute names/values.
        // Parse and validate condition expression once.
        let parsed_condition = {
            let mut used_names = HashSet::new();
            let mut used_values = HashSet::new();
            let parsed = if let Some(ref condition) = input.condition_expression {
                let expr = parse_condition(condition).map_err(expression_error_to_dynamodb)?;
                collect_names_from_expr(&expr, &mut used_names);
                collect_values_from_expr(&expr, &mut used_values);
                Some(expr)
            } else {
                None
            };
            validate_no_unused_names(&input.expression_attribute_names, &used_names)?;
            validate_no_unused_values(&input.expression_attribute_values, &used_values)?;
            parsed
        };

        let _key_lock = self.key_locks.lock_one(&table.name, &pk);
        self.enforce_partition_physics("DeleteItem", &table.name, &pk, true, 1.0)?;

        // Evaluate condition expression if present.
        if let Some(ref expr) = parsed_condition {
            let existing = self.get_visible_item(&table, &pk)?;
            let empty = HashMap::new();
            let item_ref = existing.as_ref().unwrap_or(&empty);
            let ctx = EvalContext {
                item: item_ref,
                names: &input.expression_attribute_names,
                values: &input.expression_attribute_values,
            };
            let result = ctx.evaluate(expr).map_err(expression_error_to_dynamodb)?;
            if !result {
                let mut err =
                    DynamoDBError::conditional_check_failed("The conditional request failed");
                if input.return_values_on_condition_check_failure.as_deref() == Some("ALL_OLD") {
                    if let Some(ref existing_item) = existing {
                        err = err.with_item(existing_item.clone());
                    }
                }
                return Err(err);
            }
        }

        let old = table.storage.delete_item(&pk)?;
        if old.is_some() {
            table.indexes.apply_mutation(&pk, old.as_ref(), None);
        }
        table.ttl_index.remove(&pk);

        let consumed_capacity = single_write_capacity(
            input.return_consumed_capacity.as_ref(),
            &table,
            old.as_ref(),
            None,
        );

        // Emit stream event if an item was actually deleted and stream is enabled.
        if let Some(ref old_item) = old {
            if table
                .stream_specification
                .read()
                .as_ref()
                .is_some_and(|s| s.stream_enabled)
            {
                let keys = extract_key_attributes(old_item, &table.key_schema_elements);
                let size = calculate_item_size(old_item);
                self.emitter.emit(ChangeEvent {
                    table_name: table.name.clone(),
                    event_name: ChangeEventName::Remove,
                    keys,
                    old_image: Some(old_item.clone()),
                    new_image: None,
                    size_bytes: size,
                    user_identity: None,
                });
            }
        }

        // ALL_OLD: return the old item if it existed, otherwise omit Attributes.
        let attributes = match input.return_values {
            Some(ReturnValue::AllOld) => old.unwrap_or_default(),
            _ => HashMap::new(),
        };

        Ok(DeleteItemOutput {
            attributes,
            consumed_capacity,
            item_collection_metrics: None,
        })
    }

    /// Handle `UpdateItem`.
    #[allow(clippy::needless_pass_by_value, clippy::too_many_lines)]
    pub fn handle_update_item(
        &self,
        mut input: UpdateItemInput,
    ) -> Result<UpdateItemOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        validate_table_name(&input.table_name)?;
        self.check_table_fault("UpdateItem", &input.table_name)?;
        let table = self.state.require_table(&input.table_name)?;

        // Validate return_values.
        if let Some(ref rv) = input.return_values {
            if !matches!(
                rv,
                ReturnValue::None
                    | ReturnValue::AllOld
                    | ReturnValue::AllNew
                    | ReturnValue::UpdatedOld
                    | ReturnValue::UpdatedNew
            ) {
                return Err(DynamoDBError::validation(format!(
                    "Return values set to invalid value for this operation: {rv}"
                )));
            }
        }

        // Validate return_values_on_condition_check_failure.
        validate_return_values_on_condition_check_failure(
            input.return_values_on_condition_check_failure.as_deref(),
        )?;

        // Validate ConditionalOperator usage.
        validate_conditional_operator(input.conditional_operator.as_ref(), &input.expected)?;

        // Reject mixing non-expression parameters with expression parameters.
        if !input.attribute_updates.is_empty() && input.update_expression.is_some() {
            return Err(DynamoDBError::validation(
                "Can not use both expression and non-expression parameters in the same request: \
                 Non-expression parameters: {AttributeUpdates} Expression parameters: \
                 {UpdateExpression}",
            ));
        }
        if !input.attribute_updates.is_empty() && input.condition_expression.is_some() {
            return Err(DynamoDBError::validation(
                "Can not use both expression and non-expression parameters in the same request: \
                 Non-expression parameters: {AttributeUpdates} Expression parameters: \
                 {ConditionExpression}",
            ));
        }
        if !input.expected.is_empty() && input.update_expression.is_some() {
            return Err(DynamoDBError::validation(
                "Can not use both expression and non-expression parameters in the same request: \
                 Non-expression parameters: {Expected} Expression parameters: {UpdateExpression}",
            ));
        }
        if !input.expected.is_empty() && input.condition_expression.is_some() {
            return Err(DynamoDBError::validation(
                "Can not use both expression and non-expression parameters in the same request: \
                 Non-expression parameters: {Expected} Expression parameters: \
                 {ConditionExpression}",
            ));
        }

        // Validate key: no spurious columns, correct types, not empty.
        validate_key_only_has_key_attrs(&table.key_schema, &input.key)?;
        validate_key_not_empty(&table.key_schema, &input.key)?;
        validate_numbers_in_item(&input.key)?;
        let pk = extract_primary_key(&table.key_schema, &input.key)
            .map_err(storage_error_to_dynamodb)?;
        let _key_lock = self.key_locks.lock_one(&table.name, &pk);
        self.enforce_partition_physics("UpdateItem", &table.name, &pk, true, 1.0)?;

        let existing = self.get_visible_item(&table, &pk)?;
        let mut item = existing.clone().unwrap_or_else(|| input.key.clone());

        // Legacy API: convert Expected to ConditionExpression.
        if !input.expected.is_empty() && input.condition_expression.is_none() {
            validate_expected(&input.expected)?;
            let (expr, names, values) =
                convert_expected_to_condition(&input.expected, input.conditional_operator.as_ref());
            input.condition_expression = Some(expr);
            merge_expression_names(&mut input.expression_attribute_names, names);
            merge_expression_values(&mut input.expression_attribute_values, values);
        }

        // Legacy API: handle ADD-for-lists by applying list_append directly.
        // The modern UpdateExpression ADD does not support lists, but the
        // legacy AttributeUpdates ADD does (it appends to lists).
        if !input.attribute_updates.is_empty() && input.update_expression.is_none() {
            let list_add_attrs: Vec<String> = input
                .attribute_updates
                .iter()
                .filter(|(_, u)| {
                    u.action
                        .as_ref()
                        .is_some_and(|a| *a == AttributeAction::Add)
                        && u.value
                            .as_ref()
                            .is_some_and(|v| matches!(v, AttributeValue::L(_)))
                })
                .map(|(k, _)| k.clone())
                .collect();
            for attr in &list_add_attrs {
                if let Some(update) = input.attribute_updates.remove(attr) {
                    if let Some(AttributeValue::L(new_items)) = update.value {
                        match item.get(attr) {
                            Some(AttributeValue::L(existing)) => {
                                let mut merged = existing.clone();
                                merged.extend(new_items);
                                item.insert(attr.clone(), AttributeValue::L(merged));
                            }
                            None => {
                                item.insert(attr.clone(), AttributeValue::L(new_items));
                            }
                            Some(existing_val) => {
                                return Err(DynamoDBError::validation(format!(
                                    "Type mismatch for ADD; operator type: L, existing type: {}",
                                    existing_val.type_descriptor(),
                                )));
                            }
                        }
                    }
                }
            }
        }

        // Legacy API: convert remaining AttributeUpdates to UpdateExpression.
        if !input.attribute_updates.is_empty() && input.update_expression.is_none() {
            let (expr, names, values) =
                convert_attribute_updates_to_expression(&input.attribute_updates);
            input.update_expression = Some(expr);
            merge_expression_names(&mut input.expression_attribute_names, names);
            merge_expression_values(&mut input.expression_attribute_values, values);
        }

        // Validate numbers in expression attribute values.
        validate_numbers_in_item(&input.expression_attribute_values)?;

        // Validate expression attribute values contain no empty sets.
        validate_no_empty_sets(&input.expression_attribute_values)?;

        // Reject empty condition expression.
        validate_condition_not_empty(input.condition_expression.as_deref())?;

        // Validate unused expression attribute names/values.
        {
            let mut used_names = HashSet::new();
            let mut used_values = HashSet::new();
            if let Some(ref condition) = input.condition_expression {
                let expr = parse_condition(condition).map_err(expression_error_to_dynamodb)?;
                collect_names_from_expr(&expr, &mut used_names);
                collect_values_from_expr(&expr, &mut used_values);
            }
            if let Some(ref update_expr) = input.update_expression {
                let parsed = parse_update(update_expr).map_err(expression_error_to_dynamodb)?;
                collect_names_from_update(&parsed, &mut used_names);
                collect_values_from_update(&parsed, &mut used_values);
            }
            validate_no_unused_names(&input.expression_attribute_names, &used_names)?;
            validate_no_unused_values(&input.expression_attribute_values, &used_values)?;
        }

        // Validate update expression: key attributes cannot be modified,
        // and paths must not overlap.
        if let Some(ref update_expr) = input.update_expression {
            let parsed = parse_update(update_expr).map_err(expression_error_to_dynamodb)?;
            validate_update_paths(
                &parsed,
                &table.key_schema,
                &input.expression_attribute_names,
            )?;
        }

        // Evaluate condition expression.
        if let Some(ref condition) = input.condition_expression {
            let empty = HashMap::new();
            let item_ref = existing.as_ref().unwrap_or(&empty);
            let expr = parse_condition(condition).map_err(expression_error_to_dynamodb)?;
            let ctx = EvalContext {
                item: item_ref,
                names: &input.expression_attribute_names,
                values: &input.expression_attribute_values,
            };
            let result = ctx.evaluate(&expr).map_err(expression_error_to_dynamodb)?;
            if !result {
                let mut err =
                    DynamoDBError::conditional_check_failed("The conditional request failed");
                if input.return_values_on_condition_check_failure.as_deref() == Some("ALL_OLD") {
                    let existing_ref = existing.as_ref();
                    if let Some(existing_item) = existing_ref {
                        err = err.with_item(existing_item.clone());
                    }
                }
                return Err(err);
            }
        }

        // Determine if the update contains only subtractive operations (REMOVE
        // and/or DELETE). When such an update targets a non-existent item,
        // DynamoDB does NOT create the item.
        let is_subtractive_only = input.update_expression.as_ref().is_some_and(|expr| {
            let upper = expr.trim().to_ascii_uppercase();
            !upper.contains("SET ") && !upper.contains("ADD ")
        });

        // Parse and apply update expression. Keep the parsed AST for
        // computing UPDATED_OLD / UPDATED_NEW return values later.
        let parsed_update = if let Some(ref update_expr) = input.update_expression {
            let parsed = parse_update(update_expr).map_err(expression_error_to_dynamodb)?;
            let ctx = EvalContext {
                item: &item,
                names: &input.expression_attribute_names,
                values: &input.expression_attribute_values,
            };
            item = ctx
                .apply_update(&parsed)
                .map_err(expression_error_to_dynamodb)?;
            Some(parsed)
        } else {
            None
        };

        // If the original item didn't exist and the update only contains
        // subtractive operations (REMOVE/DELETE), the resulting item would
        // only have key attributes. In this case DynamoDB does NOT create
        // the item.
        let item_not_stored = existing.is_none()
            && is_subtractive_only
            && item_has_only_key_attrs(&item, &table.key_schema);

        if item_not_stored {
            // Do not store the item. Return empty attributes for all ReturnValues
            // variants since there is no old item and no new item to return.
            let consumed_capacity =
                single_write_capacity(input.return_consumed_capacity.as_ref(), &table, None, None);
            return Ok(UpdateItemOutput {
                attributes: HashMap::new(),
                consumed_capacity,
                item_collection_metrics: None,
            });
        }

        validate_numbers_in_item(&item)?;
        validate_item_no_empty_sets(&item)?;
        // Validate updated item size.
        let size = calculate_item_size(&item);
        if size > MAX_ITEM_SIZE_BYTES {
            return Err(DynamoDBError::validation(format!(
                "Item size has exceeded the maximum allowed size of {MAX_ITEM_SIZE_BYTES} bytes"
            )));
        }

        // Store updated item.
        let old_item = table.storage.put_prepared(pk.clone(), item.clone())?;
        let old_for_idx = old_item.as_ref().or(existing.as_ref());
        table.indexes.apply_mutation(&pk, old_for_idx, Some(&item));
        Self::sync_ttl_index(&table, &pk, Some(&item));

        let consumed_capacity = single_write_capacity(
            input.return_consumed_capacity.as_ref(),
            &table,
            old_for_idx,
            Some(&item),
        );

        // Emit stream event if stream is enabled for this table.
        if table
            .stream_specification
            .read()
            .as_ref()
            .is_some_and(|s| s.stream_enabled)
        {
            let event_name = if existing.is_some() || old_item.is_some() {
                ChangeEventName::Modify
            } else {
                ChangeEventName::Insert
            };
            let keys = extract_key_attributes(&item, &table.key_schema_elements);
            self.emitter.emit(ChangeEvent {
                table_name: table.name.clone(),
                event_name,
                keys,
                old_image: old_item.clone().or_else(|| existing.clone()),
                new_image: Some(item.clone()),
                size_bytes: size,
                user_identity: None,
            });
        }

        let old_for_return = old_item.or(existing);

        let attributes = compute_update_return_values(
            input.return_values.as_ref(),
            old_for_return.as_ref(),
            &item,
            &table.key_schema,
            parsed_update.as_deref(),
            &input.expression_attribute_names,
        );

        Ok(UpdateItemOutput {
            attributes,
            consumed_capacity,
            item_collection_metrics: None,
        })
    }
}

// ---------------------------------------------------------------------------
// Query & Scan
// ---------------------------------------------------------------------------

impl RustackDynamoDB {
    /// Handle `Query`.
    #[allow(clippy::needless_pass_by_value, clippy::too_many_lines)]
    pub fn handle_query(&self, mut input: QueryInput) -> Result<QueryOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        self.check_table_fault("Query", &input.table_name)?;
        let table = self.state.require_table(&input.table_name)?;

        // Validate Select parameter.
        let has_atg = input
            .attributes_to_get
            .as_ref()
            .is_some_and(|v| !v.is_empty());
        validate_select(
            input.select.as_ref(),
            input.projection_expression.is_some(),
            has_atg,
            input.index_name.is_some(),
        )?;

        // Validate Limit: must be > 0 if specified.
        if let Some(limit) = input.limit {
            if limit <= 0 {
                return Err(DynamoDBError::validation("Limit must be greater than 0"));
            }
        }

        // Reject both ProjectionExpression and AttributesToGet.
        if input.projection_expression.is_some() && has_atg {
            return Err(DynamoDBError::validation(
                "Cannot have both AttributesToGet and ProjectionExpression",
            ));
        }

        // Validate AttributesToGet: empty list is not allowed.
        if let Some(ref atg) = input.attributes_to_get {
            if atg.is_empty() {
                return Err(DynamoDBError::validation(
                    "One or more parameter values are not valid. The AttributesToGet parameter \
                     must contain at least one element",
                ));
            }
        }

        // Reject mixing non-expression parameter AttributesToGet with expression
        // parameters (FilterExpression, KeyConditionExpression, ProjectionExpression).
        if has_atg {
            let mut expr_params = Vec::new();
            if input.filter_expression.is_some() {
                expr_params.push("FilterExpression");
            }
            if input.key_condition_expression.is_some() {
                expr_params.push("KeyConditionExpression");
            }
            if input.projection_expression.is_some() {
                expr_params.push("ProjectionExpression");
            }
            if !expr_params.is_empty() {
                return Err(DynamoDBError::validation(format!(
                    "Can not use both expression and non-expression parameters in the same \
                     request: Non-expression parameters: {{AttributesToGet}} Expression \
                     parameters: {{{}}}",
                    expr_params.join(", ")
                )));
            }
        }

        // Reject using both KeyConditions and KeyConditionExpression.
        if !input.key_conditions.is_empty() && input.key_condition_expression.is_some() {
            return Err(DynamoDBError::validation(
                "Can not use both expression and non-expression parameters in the same request: \
                 Non-expression parameters: {KeyConditions} Expression parameters: \
                 {KeyConditionExpression}",
            ));
        }

        // Legacy API: convert KeyConditions to KeyConditionExpression.
        if !input.key_conditions.is_empty() && input.key_condition_expression.is_none() {
            let (expr, names, values) = convert_conditions_to_expression(
                &input.key_conditions,
                None, // KeyConditions are always AND-joined
                "#lckc",
                ":lckv",
            );
            input.key_condition_expression = Some(expr);
            merge_expression_names(&mut input.expression_attribute_names, names);
            merge_expression_values(&mut input.expression_attribute_values, values);
        }

        // Legacy API: convert QueryFilter to FilterExpression.
        if !input.query_filter.is_empty() && input.filter_expression.is_none() {
            let (expr, names, values) = convert_conditions_to_expression(
                &input.query_filter,
                input.conditional_operator.as_ref(),
                "#lcqf",
                ":lcqv",
            );
            input.filter_expression = Some(expr);
            merge_expression_names(&mut input.expression_attribute_names, names);
            merge_expression_values(&mut input.expression_attribute_values, values);
        }

        // Legacy API: convert AttributesToGet to ProjectionExpression.
        if let Some(ref atg) = input.attributes_to_get {
            if !atg.is_empty() && input.projection_expression.is_none() {
                input.projection_expression = Some(convert_attributes_to_get(atg));
            }
        }

        // Validate numbers in expression attribute values.
        validate_numbers_in_item(&input.expression_attribute_values)?;

        // Parse key condition expression (must exist for Query).
        let key_condition = input.key_condition_expression.as_deref().ok_or_else(|| {
            DynamoDBError::validation("KeyConditionExpression is required for Query")
        })?;

        // Reject empty key condition expression (before parsing attempt).
        if key_condition.trim().is_empty() {
            return Err(DynamoDBError::validation(
                "Invalid KeyConditionExpression: The expression can not be empty;",
            ));
        }

        // Reject empty filter expression (before parsing attempt).
        validate_filter_not_empty(input.filter_expression.as_deref())?;

        // Resolve target secondary index (GSI or LSI) if IndexName is specified.
        let target_index = if let Some(ref index_name) = input.index_name {
            let idx = table.indexes.get(index_name).ok_or_else(|| {
                DynamoDBError::validation(format!(
                    "The table does not have the specified index: {index_name}"
                ))
            })?;
            if idx.kind == SecondaryIndexKind::Global && input.consistent_read == Some(true) {
                return Err(DynamoDBError::validation(
                    "Consistent reads are not supported on global secondary indexes",
                ));
            }
            Some(idx)
        } else {
            None
        };
        let effective_key_schema = target_index
            .as_ref()
            .map_or(&table.key_schema, |idx| &idx.key_schema);

        // Parse and validate key condition, filter, and projection expressions once.
        let (expr, parsed_filter, parsed_projection) = {
            let mut used_names = HashSet::new();
            let mut used_values = HashSet::new();
            let key_expr = parse_condition(key_condition).map_err(expression_error_to_dynamodb)?;
            collect_names_from_expr(&key_expr, &mut used_names);
            collect_values_from_expr(&key_expr, &mut used_values);

            let filter_expr = if let Some(ref filter) = input.filter_expression {
                let parsed = parse_condition(filter).map_err(expression_error_to_dynamodb)?;
                collect_names_from_expr(&parsed, &mut used_names);
                collect_values_from_expr(&parsed, &mut used_values);

                // FilterExpression must not reference key attributes of the
                // index being queried.
                validate_filter_no_key_attrs(
                    &parsed,
                    effective_key_schema,
                    &input.expression_attribute_names,
                )?;
                Some(parsed)
            } else {
                None
            };
            let proj_paths = if let Some(ref proj) = input.projection_expression {
                let paths = parse_projection(proj).map_err(projection_error_to_dynamodb)?;
                collect_names_from_projection(&paths, &mut used_names);
                Some(paths)
            } else {
                None
            };
            validate_no_unresolved_names(&input.expression_attribute_names, &used_names)?;
            validate_no_unused_names(&input.expression_attribute_names, &used_names)?;
            validate_no_unused_values(&input.expression_attribute_values, &used_values)?;
            (key_expr, filter_expr, proj_paths)
        };

        // Validate key condition against the effective key schema (table or GSI).
        validate_key_condition_expr(
            &expr,
            effective_key_schema,
            &input.expression_attribute_names,
        )?;

        // Extract partition key value and sort condition from the parsed expression.
        let (partition_value, sort_condition) = extract_key_condition(
            &expr,
            effective_key_schema,
            &input.expression_attribute_names,
            &input.expression_attribute_values,
        )?;

        let scan_forward = input.scan_index_forward.unwrap_or(true);
        let limit = input
            .limit
            .map(|l| usize::try_from(l.max(0)).unwrap_or(usize::MAX));

        let consistent = input.consistent_read.unwrap_or(false);
        let query_pk = PrimaryKey {
            partition_key: partition_value.clone(),
            sort_key: None,
        };
        self.enforce_partition_physics(
            "Query",
            &table.name,
            &query_pk,
            false,
            if consistent { 1.0 } else { 0.5 },
        )?;

        // Branch: base table query (with borrowing TTL + Filter + Projection pushdown)
        // vs. live secondary index (GSI/LSI) query.
        let lag_ms = self.effective_read_lag_ms(&table.name, consistent);
        let select_count = input.select == Some(Select::Count);
        let eager_ttl_attr = if self.config.ttl_mode == TtlMode::Eager {
            table.active_ttl_attribute()
        } else {
            None
        };
        let ttl_now_secs = if eager_ttl_attr.is_some() {
            rustack_core::clock::global().now_secs()
        } else {
            0
        };
        let empty_values = HashMap::new();

        let (items, last_evaluated_key, total_scanned_bytes, scanned_count, matched_count) =
            if let Some(ref index) = target_index {
                let now_ms = if lag_ms > 0 {
                    rustack_core::clock::global().now_millis()
                } else {
                    0
                };
                let (mut idx_items, lek, scanned_bytes, stale_reads) = index.query_with_lag(
                    &table.storage,
                    &partition_value,
                    sort_condition.as_ref(),
                    scan_forward,
                    limit,
                    &input.exclusive_start_key,
                    consistent,
                    lag_ms,
                    now_ms,
                )?;
                for _ in 0..stale_reads {
                    self.physics.record_stale_read();
                }
                if let Some(ref ttl_attr) = eager_ttl_attr {
                    idx_items.retain(|item| !is_item_expired(item, ttl_attr, ttl_now_secs));
                }
                let scanned = i32::try_from(idx_items.len()).unwrap_or(i32::MAX);
                if let Some(ref filter_expr) = parsed_filter {
                    idx_items = idx_items
                        .into_iter()
                        .map(|item| {
                            let ctx = EvalContext {
                                item: &item,
                                names: &input.expression_attribute_names,
                                values: &input.expression_attribute_values,
                            };
                            let matched = ctx
                                .evaluate(filter_expr)
                                .map_err(expression_error_to_dynamodb)?;
                            Ok((item, matched))
                        })
                        .collect::<Result<Vec<_>, DynamoDBError>>()?
                        .into_iter()
                        .filter_map(|(item, matched)| matched.then_some(item))
                        .collect();
                }
                if !select_count && let Some(ref paths) = parsed_projection {
                    idx_items = idx_items
                        .into_iter()
                        .map(|item| {
                            let ctx = EvalContext {
                                item: &item,
                                names: &input.expression_attribute_names,
                                values: &empty_values,
                            };
                            ctx.apply_projection(paths)
                        })
                        .collect();
                }
                let matched = i32::try_from(idx_items.len()).unwrap_or(i32::MAX);
                (idx_items, lek, scanned_bytes, scanned, matched)
            } else {
                let exclusive_start_sort = if input.exclusive_start_key.is_empty() {
                    None
                } else {
                    let start_pk =
                        extract_primary_key(&table.key_schema, &input.exclusive_start_key)
                            .map_err(storage_error_to_dynamodb)?;
                    start_pk.sort_key
                };

                let now_ms = if !consistent && lag_ms > 0 {
                    rustack_core::clock::global().now_millis()
                } else {
                    0
                };
                let mut scanned: i32 = 0;
                let mut matched: i32 = 0;
                let (proj_items, last_key_sort, scanned_bytes, stale_reads) =
                    table.storage.query_projected_with_lag(
                        &partition_value,
                        sort_condition.as_ref(),
                        scan_forward,
                        limit,
                        exclusive_start_sort.as_ref(),
                        consistent,
                        lag_ms,
                        now_ms,
                        |item_ref| -> Result<_, DynamoDBError> {
                            if let Some(ref ttl_attr) = eager_ttl_attr
                                && is_item_expired(item_ref, ttl_attr, ttl_now_secs)
                            {
                                return Ok(None);
                            }
                            scanned = scanned.saturating_add(1);
                            if let Some(ref filter_expr) = parsed_filter {
                                let ctx = EvalContext {
                                    item: item_ref,
                                    names: &input.expression_attribute_names,
                                    values: &input.expression_attribute_values,
                                };
                                if !ctx
                                    .evaluate(filter_expr)
                                    .map_err(expression_error_to_dynamodb)?
                                {
                                    return Ok(None);
                                }
                            }
                            matched = matched.saturating_add(1);
                            if select_count {
                                return Ok(None);
                            }
                            if let Some(ref paths) = parsed_projection {
                                let ctx = EvalContext {
                                    item: item_ref,
                                    names: &input.expression_attribute_names,
                                    values: &empty_values,
                                };
                                Ok(Some(ctx.apply_projection(paths)))
                            } else {
                                Ok(Some(item_ref.clone()))
                            }
                        },
                    )?;
                for _ in 0..stale_reads {
                    self.physics.record_stale_read();
                }

                let last_evaluated_key = last_key_sort.map(|pk| {
                    let sort_av = pk
                        .sort_key
                        .as_ref()
                        .and_then(SortableAttributeValue::to_attribute_value);
                    build_last_evaluated_key(&table.key_schema, &pk.partition_key, sort_av.as_ref())
                });

                (
                    proj_items,
                    last_evaluated_key,
                    scanned_bytes,
                    scanned,
                    matched,
                )
            };

        let consumed_capacity = range_read_capacity(
            input.return_consumed_capacity.as_ref(),
            &table.name,
            target_index
                .as_ref()
                .map(|idx| (idx.name.as_str(), idx.kind)),
            total_scanned_bytes,
            input.consistent_read.unwrap_or(false),
        );

        let count = matched_count;

        // If Select=COUNT, return only the count (no items).
        if select_count {
            return Ok(QueryOutput {
                items: None,
                count,
                scanned_count,
                last_evaluated_key: last_evaluated_key.unwrap_or_default(),
                consumed_capacity,
            });
        }

        Ok(QueryOutput {
            items: Some(items),
            count,
            scanned_count,
            last_evaluated_key: last_evaluated_key.unwrap_or_default(),
            consumed_capacity,
        })
    }

    /// Handle `Scan`.
    #[allow(clippy::needless_pass_by_value, clippy::too_many_lines)]
    pub fn handle_scan(&self, mut input: ScanInput) -> Result<ScanOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        self.check_table_fault("Scan", &input.table_name)?;
        let table = self.state.require_table(&input.table_name)?;

        let has_atg = input
            .attributes_to_get
            .as_ref()
            .is_some_and(|v| !v.is_empty());
        // Validate Select parameter.
        validate_select(
            input.select.as_ref(),
            input.projection_expression.is_some(),
            has_atg,
            input.index_name.is_some(),
        )?;

        // Reject both ProjectionExpression and AttributesToGet.
        if input.projection_expression.is_some() && has_atg {
            return Err(DynamoDBError::validation(
                "Cannot have both AttributesToGet and ProjectionExpression",
            ));
        }

        // Validate AttributesToGet: empty list is not allowed.
        if let Some(ref atg) = input.attributes_to_get {
            if atg.is_empty() {
                return Err(DynamoDBError::validation(
                    "One or more parameter values are not valid. The AttributesToGet parameter \
                     must contain at least one element",
                ));
            }
        }

        // Legacy API: convert ScanFilter to FilterExpression.
        if !input.scan_filter.is_empty() && input.filter_expression.is_none() {
            let (expr, names, values) = convert_conditions_to_expression(
                &input.scan_filter,
                input.conditional_operator.as_ref(),
                "#lcsf",
                ":lcsv",
            );
            input.filter_expression = Some(expr);
            merge_expression_names(&mut input.expression_attribute_names, names);
            merge_expression_values(&mut input.expression_attribute_values, values);
        }

        // Legacy API: convert AttributesToGet to ProjectionExpression.
        if let Some(ref atg) = input.attributes_to_get {
            if !atg.is_empty() && input.projection_expression.is_none() {
                input.projection_expression = Some(convert_attributes_to_get(atg));
            }
        }

        // Validate numbers in expression attribute values.
        validate_numbers_in_item(&input.expression_attribute_values)?;

        // Reject empty filter expression (before parsing attempt).
        validate_filter_not_empty(input.filter_expression.as_deref())?;

        // Parse and validate filter & projection expressions once.
        let (parsed_filter, parsed_projection) = {
            let mut used_names = HashSet::new();
            let mut used_values = HashSet::new();
            let filter_expr = if let Some(ref filter) = input.filter_expression {
                let parsed = parse_condition(filter).map_err(expression_error_to_dynamodb)?;
                collect_names_from_expr(&parsed, &mut used_names);
                collect_values_from_expr(&parsed, &mut used_values);
                Some(parsed)
            } else {
                None
            };
            let proj_paths = if let Some(ref proj) = input.projection_expression {
                let paths = parse_projection(proj).map_err(projection_error_to_dynamodb)?;
                collect_names_from_projection(&paths, &mut used_names);
                Some(paths)
            } else {
                None
            };
            validate_no_unused_names(&input.expression_attribute_names, &used_names)?;
            validate_no_unused_values(&input.expression_attribute_values, &used_values)?;
            (filter_expr, proj_paths)
        };

        // Resolve secondary index if Scan specifies IndexName.
        let target_index = if let Some(ref index_name) = input.index_name {
            let idx = table.indexes.get(index_name).ok_or_else(|| {
                DynamoDBError::validation(format!(
                    "The table does not have the specified index: {index_name}"
                ))
            })?;
            if idx.kind == SecondaryIndexKind::Global && input.consistent_read == Some(true) {
                return Err(DynamoDBError::validation(
                    "Consistent reads are not supported on global secondary indexes",
                ));
            }
            Some(idx)
        } else {
            None
        };

        let limit = input
            .limit
            .map(|l| usize::try_from(l.max(0)).unwrap_or(usize::MAX));
        let exclusive_start = if input.exclusive_start_key.is_empty() || target_index.is_some() {
            None
        } else {
            Some(
                extract_primary_key(&table.key_schema, &input.exclusive_start_key)
                    .map_err(storage_error_to_dynamodb)?,
            )
        };

        // Validate and extract parallel scan parameters.
        let (segment, total_segments) = validate_parallel_scan(&input, exclusive_start.as_ref())?;

        let consistent_read = input.consistent_read.unwrap_or(false);
        let lag_ms = self.effective_read_lag_ms(&table.name, consistent_read);
        let now_ms = rustack_core::clock::global().now_millis();
        if self.physics.is_active() {
            let scan_key = PrimaryKey {
                partition_key: AttributeValue::S("__scan__".to_owned()),
                sort_key: None,
            };
            self.enforce_partition_physics(
                "Scan",
                &table.name,
                &scan_key,
                false,
                if consistent_read { 1.0 } else { 0.5 },
            )?;
        }

        let select_count = input.select == Some(Select::Count);
        let eager_ttl_attr = if self.config.ttl_mode == TtlMode::Eager {
            table.active_ttl_attribute()
        } else {
            None
        };
        let ttl_now_secs = if eager_ttl_attr.is_some() {
            rustack_core::clock::global().now_secs()
        } else {
            0
        };
        let empty_values = HashMap::new();

        let (items, last_evaluated_key, total_scanned_bytes, scanned_count, matched_count) =
            if let Some(ref index) = target_index {
                let (mut idx_items, lek, scanned_bytes, stale_reads) = index.scan_with_lag(
                    &table.storage,
                    limit,
                    &input.exclusive_start_key,
                    segment,
                    total_segments,
                    consistent_read,
                    lag_ms,
                    now_ms,
                )?;
                for _ in 0..stale_reads {
                    self.physics.record_stale_read();
                }
                if let Some(ref ttl_attr) = eager_ttl_attr {
                    idx_items.retain(|item| !is_item_expired(item, ttl_attr, ttl_now_secs));
                }
                let scanned = i32::try_from(idx_items.len()).unwrap_or(i32::MAX);
                if let Some(ref filter_expr) = parsed_filter {
                    idx_items = idx_items
                        .into_iter()
                        .map(|item| {
                            let ctx = EvalContext {
                                item: &item,
                                names: &input.expression_attribute_names,
                                values: &input.expression_attribute_values,
                            };
                            let matched = ctx
                                .evaluate(filter_expr)
                                .map_err(expression_error_to_dynamodb)?;
                            Ok((item, matched))
                        })
                        .collect::<Result<Vec<_>, DynamoDBError>>()?
                        .into_iter()
                        .filter_map(|(item, matched)| matched.then_some(item))
                        .collect();
                }
                if !select_count && let Some(ref paths) = parsed_projection {
                    idx_items = idx_items
                        .into_iter()
                        .map(|item| {
                            let ctx = EvalContext {
                                item: &item,
                                names: &input.expression_attribute_names,
                                values: &empty_values,
                            };
                            ctx.apply_projection(paths)
                        })
                        .collect();
                }
                let matched = i32::try_from(idx_items.len()).unwrap_or(i32::MAX);
                (idx_items, lek, scanned_bytes, scanned, matched)
            } else {
                let mut scanned: i32 = 0;
                let mut matched: i32 = 0;
                let (proj_items, last_key, scanned_bytes, stale_reads) =
                    table.storage.scan_projected_with_lag(
                        limit,
                        exclusive_start.as_ref(),
                        segment,
                        total_segments,
                        consistent_read,
                        lag_ms,
                        now_ms,
                        |item_ref| -> Result<_, DynamoDBError> {
                            if let Some(ref ttl_attr) = eager_ttl_attr
                                && is_item_expired(item_ref, ttl_attr, ttl_now_secs)
                            {
                                return Ok(None);
                            }
                            scanned = scanned.saturating_add(1);
                            if let Some(ref filter_expr) = parsed_filter {
                                let ctx = EvalContext {
                                    item: item_ref,
                                    names: &input.expression_attribute_names,
                                    values: &input.expression_attribute_values,
                                };
                                if !ctx
                                    .evaluate(filter_expr)
                                    .map_err(expression_error_to_dynamodb)?
                                {
                                    return Ok(None);
                                }
                            }
                            matched = matched.saturating_add(1);
                            if select_count {
                                return Ok(None);
                            }
                            if let Some(ref paths) = parsed_projection {
                                let ctx = EvalContext {
                                    item: item_ref,
                                    names: &input.expression_attribute_names,
                                    values: &empty_values,
                                };
                                Ok(Some(ctx.apply_projection(paths)))
                            } else {
                                Ok(Some(item_ref.clone()))
                            }
                        },
                    )?;
                for _ in 0..stale_reads {
                    self.physics.record_stale_read();
                }
                let lek = last_key.map(|pk| {
                    let sort_av = pk
                        .sort_key
                        .as_ref()
                        .and_then(SortableAttributeValue::to_attribute_value);
                    build_last_evaluated_key(&table.key_schema, &pk.partition_key, sort_av.as_ref())
                });
                (proj_items, lek, scanned_bytes, scanned, matched)
            };

        let consumed_capacity = range_read_capacity(
            input.return_consumed_capacity.as_ref(),
            &table.name,
            target_index
                .as_ref()
                .map(|idx| (idx.name.as_str(), idx.kind)),
            total_scanned_bytes,
            input.consistent_read.unwrap_or(false),
        );

        let count = matched_count;

        // If Select=COUNT, return only the count (no items).
        if select_count {
            return Ok(ScanOutput {
                items: None,
                count,
                scanned_count,
                last_evaluated_key: last_evaluated_key.unwrap_or_default(),
                consumed_capacity,
            });
        }

        Ok(ScanOutput {
            items: Some(items),
            count,
            scanned_count,
            last_evaluated_key: last_evaluated_key.unwrap_or_default(),
            consumed_capacity,
        })
    }
}

// ---------------------------------------------------------------------------
// Batch operations
// ---------------------------------------------------------------------------

impl RustackDynamoDB {
    /// Handle `BatchGetItem`.
    #[allow(clippy::needless_pass_by_value, clippy::too_many_lines)]
    pub fn handle_batch_get_item(
        &self,
        input: BatchGetItemInput,
    ) -> Result<BatchGetItemOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        // Enforce 100-item limit across all tables.
        let total_keys: usize = input.request_items.values().map(|ka| ka.keys.len()).sum();
        if total_keys > 100 {
            return Err(DynamoDBError::validation(
                "Too many items requested for the BatchGetItem call",
            ));
        }

        let mut responses: HashMap<String, Vec<HashMap<String, AttributeValue>>> = HashMap::new();
        let mut unprocessed_keys: HashMap<String, KeysAndAttributes> = HashMap::new();
        let mut capacity = BatchCapacityAccumulator::new(input.return_consumed_capacity.as_ref());

        let unprocessed_target = if self.faults.has_active_rules() {
            let table_names: Vec<&str> = input.request_items.keys().map(String::as_str).collect();
            self.faults
                .evaluate_partial_batch("BatchGetItem", &table_names)
                .unwrap_or(0)
        } else {
            0
        };
        let mut remaining_to_process = total_keys.saturating_sub(unprocessed_target);

        for (table_name, keys_and_attrs) in &input.request_items {
            let table = self.state.require_table(table_name)?;
            let consistent = keys_and_attrs.consistent_read.unwrap_or(false);

            // Detect duplicate keys within this table.
            detect_duplicate_keys(&table.key_schema, keys_and_attrs.keys.iter())?;

            // Determine effective projection: ProjectionExpression takes priority,
            // then AttributesToGet.
            let effective_projection = if keys_and_attrs.projection_expression.is_some() {
                keys_and_attrs.projection_expression.clone()
            } else if !keys_and_attrs.attributes_to_get.is_empty() {
                Some(convert_attributes_to_get(&keys_and_attrs.attributes_to_get))
            } else {
                None
            };

            // Parse projection once per table and validate expression names.
            let parsed_projection = if let Some(ref proj) = effective_projection {
                let paths = parse_projection(proj).map_err(projection_error_to_dynamodb)?;
                if let Some(ref ean) = keys_and_attrs.expression_attribute_names {
                    if !ean.is_empty() {
                        let mut used_names = HashSet::new();
                        collect_names_from_projection(&paths, &mut used_names);
                        validate_no_unused_names(ean, &used_names)?;
                    }
                }
                Some(paths)
            } else {
                None
            };

            let empty_names = HashMap::new();
            let names_ref = keys_and_attrs
                .expression_attribute_names
                .as_ref()
                .unwrap_or(&empty_names);
            let empty_values = HashMap::new();
            let process_count = remaining_to_process.min(keys_and_attrs.keys.len());
            remaining_to_process -= process_count;
            let mut table_items = Vec::with_capacity(process_count);

            let mut throttled_keys: Vec<HashMap<String, AttributeValue>> = Vec::new();
            for key in &keys_and_attrs.keys[..process_count] {
                let pk = extract_primary_key(&table.key_schema, key)
                    .map_err(storage_error_to_dynamodb)?;
                if self.physics.is_active()
                    && self
                        .enforce_partition_physics(
                            "BatchGetItem",
                            table_name,
                            &pk,
                            false,
                            if consistent { 1.0 } else { 0.5 },
                        )
                        .is_err()
                {
                    throttled_keys.push(key.clone());
                    continue;
                }
                if let Some(item) =
                    self.get_visible_item_with_consistency(&table, &pk, consistent)?
                {
                    capacity.add_read(
                        table_name,
                        read_units(calculate_item_size(&item), consistent),
                    );
                    // Apply projection if specified.
                    let item = if let Some(ref paths) = parsed_projection {
                        let ctx = EvalContext {
                            item: &item,
                            names: names_ref,
                            values: &empty_values,
                        };
                        ctx.apply_projection(paths)
                    } else {
                        item
                    };
                    table_items.push(item);
                } else {
                    capacity.add_read(table_name, read_units(0, consistent));
                }
            }

            if process_count < keys_and_attrs.keys.len() {
                // Validate unprocessed keys too so invalid requests never hide behind fault
                // injection.
                for key in &keys_and_attrs.keys[process_count..] {
                    extract_primary_key(&table.key_schema, key)
                        .map_err(storage_error_to_dynamodb)?;
                }
                throttled_keys.extend_from_slice(&keys_and_attrs.keys[process_count..]);
            }
            if !throttled_keys.is_empty() {
                unprocessed_keys.insert(
                    table_name.clone(),
                    KeysAndAttributes {
                        attributes_to_get: keys_and_attrs.attributes_to_get.clone(),
                        consistent_read: keys_and_attrs.consistent_read,
                        expression_attribute_names: keys_and_attrs
                            .expression_attribute_names
                            .clone(),
                        keys: throttled_keys,
                        projection_expression: keys_and_attrs.projection_expression.clone(),
                    },
                );
            }

            // Always include the table in responses (even if empty).
            responses.insert(table_name.clone(), table_items);
        }

        Ok(BatchGetItemOutput {
            responses,
            unprocessed_keys,
            consumed_capacity: capacity.finish(),
        })
    }

    /// Validate and parse all write requests in a `BatchWriteItem` call in a
    /// single pass before mutating any table or consuming fault rules.
    fn prepare_batch_write_tables(
        &self,
        request_items: HashMap<String, Vec<WriteRequest>>,
    ) -> Result<Vec<ValidatedBatchTable>, DynamoDBError> {
        let mut tables = Vec::with_capacity(request_items.len());

        for (table_name, write_requests) in request_items {
            let table = self.state.require_table(&table_name)?;
            let mut validated_keys: Vec<(PrimaryKey, u64)> =
                Vec::with_capacity(write_requests.len());

            for wr in &write_requests {
                if wr.put_request.is_some() == wr.delete_request.is_some() {
                    return Err(DynamoDBError::validation(
                        "Each batch write must contain exactly one action",
                    ));
                }
                let (key, size_bytes) = if let Some(ref put) = wr.put_request {
                    validate_numbers_in_item(&put.item)?;
                    validate_item_no_empty_sets(&put.item)?;
                    validate_key_not_empty(&table.key_schema, &put.item)?;
                    let size = calculate_item_size(&put.item);
                    if size > MAX_ITEM_SIZE_BYTES {
                        return Err(DynamoDBError::validation(format!(
                            "Item size has exceeded the maximum allowed size of \
                             {MAX_ITEM_SIZE_BYTES} bytes"
                        )));
                    }
                    let pk = extract_primary_key(&table.key_schema, &put.item)
                        .map_err(storage_error_to_dynamodb)?;
                    (pk, size)
                } else if let Some(ref del) = wr.delete_request {
                    validate_key_only_has_key_attrs(&table.key_schema, &del.key)?;
                    validate_key_not_empty(&table.key_schema, &del.key)?;
                    validate_numbers_in_item(&del.key)?;
                    let pk = extract_primary_key(&table.key_schema, &del.key)
                        .map_err(storage_error_to_dynamodb)?;
                    (pk, 0)
                } else {
                    return Err(DynamoDBError::validation("Batch write action is missing"));
                };
                if validated_keys.iter().any(|(existing, _)| existing == &key) {
                    return Err(DynamoDBError::validation(
                        "Provided list of item keys contains duplicates",
                    ));
                }
                validated_keys.push((key, size_bytes));
            }

            tables.push(ValidatedBatchTable {
                table_name,
                table,
                write_requests,
                validated_keys,
            });
        }

        Ok(tables)
    }

    #[allow(clippy::too_many_lines)]
    fn apply_batch_table_writes(
        &self,
        table: &Arc<DynamoDBTable>,
        write_requests: Vec<WriteRequest>,
        validated_keys: Vec<(PrimaryKey, u64)>,
        capacity: &mut BatchCapacityAccumulator,
        pending_streams: &mut Vec<PreparedChange>,
        throttled_unprocessed: &mut Vec<WriteRequest>,
    ) -> Result<(), DynamoDBError> {
        let has_indexes = !table.indexes.is_empty();
        let has_streams = table
            .stream_specification
            .read()
            .as_ref()
            .is_some_and(|spec| spec.stream_enabled);
        let has_ttl = table.active_ttl_attribute().is_some();
        let need_new_after_put = has_indexes || has_streams || capacity.is_enabled();
        let lag_ms = self.effective_write_lag_ms();

        for (wr, (key, size_bytes)) in write_requests.into_iter().zip(validated_keys) {
            if let Some(put) = wr.put_request {
                if self.physics.is_active()
                    && self
                        .enforce_partition_physics(
                            "BatchWriteItem",
                            &table.name,
                            &key,
                            true,
                            write_units(size_bytes),
                        )
                        .is_err()
                {
                    throttled_unprocessed.push(WriteRequest {
                        put_request: Some(put),
                        delete_request: None,
                    });
                    continue;
                }
                let old_item = {
                    let _guard = self.key_locks.lock_one(&table.name, &key);
                    if need_new_after_put {
                        let new_copy = put.item.clone();
                        if has_ttl {
                            Self::sync_ttl_index(table, &key, Some(&new_copy));
                        }
                        let old = table.storage.put_prepared_with_lag(
                            key.clone(),
                            put.item,
                            size_bytes,
                            lag_ms,
                        )?;
                        if has_indexes {
                            table
                                .indexes
                                .apply_mutation(&key, old.as_ref(), Some(&new_copy));
                        }
                        capacity.add_write(table, old.as_ref(), Some(&new_copy), 1.0);
                        if has_streams {
                            pending_streams.push(PreparedChange {
                                table: Arc::clone(table),
                                key,
                                old_image: old,
                                new_image: Some(new_copy),
                                mutate: true,
                            });
                            None
                        } else {
                            old
                        }
                    } else {
                        if has_ttl {
                            Self::sync_ttl_index(table, &key, Some(&put.item));
                        }
                        table
                            .storage
                            .put_prepared_with_lag(key, put.item, size_bytes, lag_ms)?
                    }
                };
                // Drop any replaced item outside the per-key stripe lock.
                drop(old_item);
            } else {
                if self.physics.is_active()
                    && self
                        .enforce_partition_physics("BatchWriteItem", &table.name, &key, true, 1.0)
                        .is_err()
                {
                    throttled_unprocessed.push(wr);
                    continue;
                }
                let old_item = {
                    let _guard = self.key_locks.lock_one(&table.name, &key);
                    let old = table.storage.delete_item(&key)?;
                    if has_indexes && old.is_some() {
                        table.indexes.apply_mutation(&key, old.as_ref(), None);
                    }
                    if has_ttl {
                        table.ttl_index.remove(&key);
                    }
                    capacity.add_write(table, old.as_ref(), None, 1.0);
                    if has_streams && old.is_some() {
                        pending_streams.push(PreparedChange {
                            table: Arc::clone(table),
                            key,
                            old_image: old,
                            new_image: None,
                            mutate: true,
                        });
                        None
                    } else {
                        old
                    }
                };
                drop(old_item);
            }
        }
        Ok(())
    }

    /// Handle `BatchWriteItem`.
    ///
    /// Validation is atomic across all tables before any mutation occurs.
    /// Individual item writes execute under per-key stripe locks (`lock_one`)
    /// rather than holding 25 stripes at once, matching AWS's non-transactional
    /// `BatchWriteItem` semantics and preventing multi-stripe lock convoys.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_batch_write_item(
        &self,
        input: BatchWriteItemInput,
    ) -> Result<BatchWriteItemOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        // Enforce 25-item limit across all tables.
        let total_writes: usize = input.request_items.values().map(Vec::len).sum();
        if total_writes > 25 {
            return Err(DynamoDBError::validation(format!(
                "Too many items in the BatchWriteItem request; the request length {total_writes} \
                 exceeds the limit of 25"
            )));
        }
        if rustack_core::settings::is_strict_aws() {
            const MAX_BATCH_WRITE_BYTES: u64 = 16 * 1024 * 1024;
            let total_bytes: u64 = input
                .request_items
                .values()
                .flat_map(|reqs| reqs.iter())
                .filter_map(|req| req.put_request.as_ref())
                .map(|put| calculate_item_size(&put.item))
                .sum();
            if total_bytes > MAX_BATCH_WRITE_BYTES {
                return Err(DynamoDBError::validation(format!(
                    "BatchWriteItem request payload ({total_bytes} bytes) exceeds the AWS limit \
                     of {MAX_BATCH_WRITE_BYTES} bytes (16 MiB)"
                )));
            }
        }

        let validated_tables = self.prepare_batch_write_tables(input.request_items)?;

        let unprocessed_target = if self.faults.has_active_rules() {
            let table_names: Vec<&str> = validated_tables
                .iter()
                .map(|t| t.table_name.as_str())
                .collect();
            self.faults
                .evaluate_partial_batch("BatchWriteItem", &table_names)
                .unwrap_or(0)
        } else {
            0
        };
        let mut remaining_to_process = total_writes.saturating_sub(unprocessed_target);
        let mut unprocessed_items: HashMap<String, Vec<WriteRequest>> = HashMap::new();
        let mut capacity = BatchCapacityAccumulator::new(input.return_consumed_capacity.as_ref());
        let mut pending_streams: Vec<PreparedChange> = Vec::new();
        let mut applied = Ok(());

        for mut batch_table in validated_tables {
            let process_count = remaining_to_process.min(batch_table.write_requests.len());
            remaining_to_process -= process_count;
            let mut table_unprocessed = if process_count < batch_table.write_requests.len() {
                batch_table.validated_keys.truncate(process_count);
                batch_table.write_requests.split_off(process_count)
            } else {
                Vec::new()
            };
            applied = self.apply_batch_table_writes(
                &batch_table.table,
                batch_table.write_requests,
                batch_table.validated_keys,
                &mut capacity,
                &mut pending_streams,
                &mut table_unprocessed,
            );
            if applied.is_err() {
                break;
            }
            if !table_unprocessed.is_empty() {
                unprocessed_items.insert(batch_table.table_name, table_unprocessed);
            }
        }

        // The writes before a failed one are visible, so their stream records are due either way.
        for change in pending_streams {
            change.emit(self.emitter.as_ref());
        }
        applied?;

        Ok(BatchWriteItemOutput {
            unprocessed_items,
            item_collection_metrics: HashMap::new(),
            consumed_capacity: capacity.finish(),
        })
    }
}

struct ValidatedBatchTable {
    table_name: String,
    table: Arc<DynamoDBTable>,
    write_requests: Vec<WriteRequest>,
    validated_keys: Vec<(PrimaryKey, u64)>,
}

// ---------------------------------------------------------------------------
// Tagging operations
// ---------------------------------------------------------------------------

/// Maximum number of tags per resource.
const MAX_TAGS_PER_RESOURCE: usize = 50;

/// Maximum tag key length (characters).
const MAX_TAG_KEY_LENGTH: usize = 128;

/// Maximum tag value length (characters).
const MAX_TAG_VALUE_LENGTH: usize = 256;

impl RustackDynamoDB {
    /// Resolve a DynamoDB resource ARN to a table name.
    fn resolve_table_from_arn(arn: &str) -> Result<&str, DynamoDBError> {
        arn.rsplit_once('/')
            .map(|(_, name)| name)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| DynamoDBError::validation("Invalid resource ARN"))
    }

    /// Handle `TagResource`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_tag_resource(
        &self,
        input: TagResourceInput,
    ) -> Result<TagResourceOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        let table_name = Self::resolve_table_from_arn(&input.resource_arn)?;
        let table = self.state.require_table(table_name)?;

        // Validate each tag.
        for tag in &input.tags {
            if tag.key.is_empty() || tag.key.len() > MAX_TAG_KEY_LENGTH {
                return Err(DynamoDBError::validation(format!(
                    "Tag key must be between 1 and {MAX_TAG_KEY_LENGTH} characters long"
                )));
            }
            if tag.value.len() > MAX_TAG_VALUE_LENGTH {
                return Err(DynamoDBError::validation(format!(
                    "Tag value must be no more than {MAX_TAG_VALUE_LENGTH} characters long"
                )));
            }
            if tag.key.starts_with("aws:") {
                return Err(DynamoDBError::validation(
                    "Tag keys starting with 'aws:' are reserved for system use",
                ));
            }
        }

        let mut tags = table.tags.write();

        // Clone, merge, validate count, then commit — avoids TOCTOU where
        // over-limit tags persist if validation fails after mutation.
        let mut merged = tags.clone();
        for new_tag in &input.tags {
            if let Some(existing) = merged.iter_mut().find(|t| t.key == new_tag.key) {
                existing.value.clone_from(&new_tag.value);
            } else {
                merged.push(new_tag.clone());
            }
        }

        if merged.len() > MAX_TAGS_PER_RESOURCE {
            return Err(DynamoDBError::validation(format!(
                "The number of tags exceeds the limit of {MAX_TAGS_PER_RESOURCE}"
            )));
        }

        *tags = merged;

        Ok(TagResourceOutput {})
    }

    /// Handle `UntagResource`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_untag_resource(
        &self,
        input: UntagResourceInput,
    ) -> Result<UntagResourceOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        let table_name = Self::resolve_table_from_arn(&input.resource_arn)?;
        let table = self.state.require_table(table_name)?;

        let keys_to_remove: HashSet<&str> = input.tag_keys.iter().map(String::as_str).collect();
        let mut tags = table.tags.write();
        tags.retain(|t| !keys_to_remove.contains(t.key.as_str()));

        Ok(UntagResourceOutput {})
    }

    /// Handle `ListTagsOfResource`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_list_tags_of_resource(
        &self,
        input: ListTagsOfResourceInput,
    ) -> Result<ListTagsOfResourceOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        let table_name = Self::resolve_table_from_arn(&input.resource_arn)?;
        let table = self.state.require_table(table_name)?;

        let tags = table.tags.read().clone();
        Ok(ListTagsOfResourceOutput {
            tags: Some(tags),
            next_token: None,
        })
    }
}

// ---------------------------------------------------------------------------
// Time to Live operations
// ---------------------------------------------------------------------------

impl RustackDynamoDB {
    /// Handle `UpdateTimeToLive`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_update_time_to_live(
        &self,
        input: UpdateTimeToLiveInput,
    ) -> Result<UpdateTimeToLiveOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        validate_table_name(&input.table_name)?;
        let table = self.state.require_table(&input.table_name)?;

        if input.time_to_live_specification.attribute_name.is_empty() {
            return Err(DynamoDBError::validation(
                "TimeToLiveSpecification AttributeName must not be empty",
            ));
        }

        let spec = input.time_to_live_specification;
        *table.ttl.write() = Some(spec.clone());
        table.ttl_index.clear();
        if spec.enabled {
            table.storage.for_each_item(|pk, item| {
                if let Some(exp) = parse_ttl_epoch(item, &spec.attribute_name) {
                    table.ttl_index.upsert(pk, Some(exp));
                }
            })?;
        }

        Ok(UpdateTimeToLiveOutput {
            time_to_live_specification: Some(spec),
        })
    }

    /// Handle `DescribeTimeToLive`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_describe_time_to_live(
        &self,
        input: DescribeTimeToLiveInput,
    ) -> Result<DescribeTimeToLiveOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        validate_table_name(&input.table_name)?;
        let table = self.state.require_table(&input.table_name)?;

        let ttl_guard = table.ttl.read();
        let description = match ttl_guard.as_ref() {
            Some(spec) => TimeToLiveDescription {
                attribute_name: Some(spec.attribute_name.clone()),
                time_to_live_status: Some(if spec.enabled {
                    "ENABLED".to_owned()
                } else {
                    "DISABLED".to_owned()
                }),
            },
            None => TimeToLiveDescription {
                attribute_name: None,
                time_to_live_status: Some("DISABLED".to_owned()),
            },
        };

        Ok(DescribeTimeToLiveOutput {
            time_to_live_description: Some(description),
        })
    }

    /// Handle `DescribeContinuousBackups`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_describe_continuous_backups(
        &self,
        input: DescribeContinuousBackupsInput,
    ) -> Result<DescribeContinuousBackupsOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        validate_table_name(&input.table_name)?;
        let table = self.state.require_table(&input.table_name)?;
        let pitr = table.point_in_time_recovery.read().clone();

        Ok(DescribeContinuousBackupsOutput {
            continuous_backups_description: continuous_backups_description(&pitr),
        })
    }

    /// Handle `UpdateContinuousBackups`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_update_continuous_backups(
        &self,
        input: UpdateContinuousBackupsInput,
    ) -> Result<UpdateContinuousBackupsOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        validate_table_name(&input.table_name)?;
        let table = self.state.require_table(&input.table_name)?;

        if let Some(days) = input
            .point_in_time_recovery_specification
            .recovery_period_in_days
        {
            if !(1..=35).contains(&days) {
                return Err(DynamoDBError::validation(
                    "RecoveryPeriodInDays must be between 1 and 35",
                ));
            }
        }

        let spec = input.point_in_time_recovery_specification;
        *table.point_in_time_recovery.write() = spec.clone();

        Ok(UpdateContinuousBackupsOutput {
            continuous_backups_description: continuous_backups_description(&spec),
        })
    }

    /// Handle `CreateBackup` — capture a full consistent snapshot of a table.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_create_backup(
        &self,
        input: CreateBackupInput,
    ) -> Result<CreateBackupOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        validate_table_name(&input.table_name)?;
        if input.backup_name.trim().is_empty() {
            return Err(DynamoDBError::validation("BackupName must not be empty"));
        }
        let table = self.state.require_table(&input.table_name)?;
        let items = table.storage.snapshot_items()?;
        let size_bytes = i64::try_from(table.storage.total_size_bytes()).unwrap_or(i64::MAX);
        let now_secs = to_epoch_seconds(rustack_core::clock::global().now_utc());
        let backup_id = uuid::Uuid::new_v4().simple().to_string();
        let backup_arn = format!("{}/backup/{backup_id}", table.arn);
        let details = BackupDetails {
            backup_arn: backup_arn.clone(),
            backup_name: input.backup_name.clone(),
            backup_size_bytes: size_bytes,
            backup_status: "AVAILABLE".to_owned(),
            backup_type: "USER".to_owned(),
            backup_creation_date_time: now_secs,
        };
        self.backups.insert(
            backup_arn.clone(),
            TableBackupRecord {
                backup_arn,
                backup_name: input.backup_name,
                table_name: table.name.clone(),
                table_arn: table.arn.clone(),
                created_at_secs: now_secs,
                size_bytes,
                attribute_definitions: table.attribute_definitions.read().clone(),
                key_schema: table.key_schema_elements.clone(),
                billing_mode: table.billing_mode.read().clone(),
                items,
            },
        );
        Ok(CreateBackupOutput {
            backup_details: details,
        })
    }

    /// Handle `DescribeBackup`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_describe_backup(
        &self,
        input: DescribeBackupInput,
    ) -> Result<DescribeBackupOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        let rec = self.backups.get(&input.backup_arn).ok_or_else(|| {
            DynamoDBError::resource_not_found(format!("Backup not found: {}", input.backup_arn))
        })?;
        Ok(DescribeBackupOutput {
            backup_description: backup_record_to_description(rec.value(), "AVAILABLE"),
        })
    }

    /// Handle `ListBackups`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_list_backups(
        &self,
        input: ListBackupsInput,
    ) -> Result<ListBackupsOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        let limit = input
            .limit
            .and_then(|l| usize::try_from(l).ok())
            .unwrap_or(usize::MAX);
        let summaries: Vec<BackupSummary> = self
            .backups
            .iter()
            .filter(|e| {
                input
                    .table_name
                    .as_deref()
                    .is_none_or(|t| e.value().table_name == t)
            })
            .take(limit)
            .map(|e| {
                let r = e.value();
                BackupSummary {
                    table_name: r.table_name.clone(),
                    table_arn: r.table_arn.clone(),
                    backup_arn: r.backup_arn.clone(),
                    backup_name: r.backup_name.clone(),
                    backup_creation_date_time: r.created_at_secs,
                    backup_status: "AVAILABLE".to_owned(),
                    backup_type: "USER".to_owned(),
                    backup_size_bytes: r.size_bytes,
                }
            })
            .collect();
        Ok(ListBackupsOutput {
            backup_summaries: summaries,
        })
    }

    /// Handle `DeleteBackup`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_delete_backup(
        &self,
        input: DeleteBackupInput,
    ) -> Result<DeleteBackupOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        let (_, rec) = self.backups.remove(&input.backup_arn).ok_or_else(|| {
            DynamoDBError::resource_not_found(format!("Backup not found: {}", input.backup_arn))
        })?;
        Ok(DeleteBackupOutput {
            backup_description: backup_record_to_description(&rec, "DELETED"),
        })
    }

    /// Handle `RestoreTableFromBackup`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_restore_table_from_backup(
        &self,
        input: RestoreTableFromBackupInput,
    ) -> Result<RestoreTableFromBackupOutput, DynamoDBError> {
        let rec = {
            let _operation = self.begin_operation()?;
            self.backups
                .get(&input.backup_arn)
                .map(|r| r.value().clone())
                .ok_or_else(|| {
                    DynamoDBError::resource_not_found(format!(
                        "Backup not found: {}",
                        input.backup_arn
                    ))
                })?
        };
        let created = self.handle_create_table(CreateTableInput {
            table_name: input.target_table_name.clone(),
            attribute_definitions: rec.attribute_definitions,
            key_schema: rec.key_schema,
            billing_mode: Some(rec.billing_mode),
            ..Default::default()
        })?;
        for item in rec.items {
            self.handle_put_item(PutItemInput {
                table_name: input.target_table_name.clone(),
                item,
                ..Default::default()
            })?;
        }
        let table_desc = self
            .handle_describe_table(DescribeTableInput {
                table_name: input.target_table_name,
            })
            .ok()
            .and_then(|d| d.table)
            .or(created.table_description)
            .unwrap_or_default();
        Ok(RestoreTableFromBackupOutput {
            table_description: table_desc,
        })
    }

    /// Handle `RestoreTableToPointInTime`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_restore_table_to_point_in_time(
        &self,
        input: RestoreTableToPointInTimeInput,
    ) -> Result<RestoreTableToPointInTimeOutput, DynamoDBError> {
        let source_name = input
            .source_table_name
            .filter(|s| !s.is_empty())
            .ok_or_else(|| DynamoDBError::validation("SourceTableName is required"))?;
        let (attrs, schema, billing, items) = {
            let _operation = self.begin_operation()?;
            let table = self.state.require_table(&source_name)?;
            let pitr_enabled = table
                .point_in_time_recovery
                .read()
                .point_in_time_recovery_enabled;
            if !pitr_enabled {
                return Err(DynamoDBError::validation(format!(
                    "Point-in-time recovery is not enabled for table '{source_name}'"
                )));
            }
            let items = table.storage.snapshot_items()?;
            (
                table.attribute_definitions.read().clone(),
                table.key_schema_elements.clone(),
                table.billing_mode.read().clone(),
                items,
            )
        };
        let created = self.handle_create_table(CreateTableInput {
            table_name: input.target_table_name.clone(),
            attribute_definitions: attrs,
            key_schema: schema,
            billing_mode: Some(billing),
            ..Default::default()
        })?;
        for item in items {
            self.handle_put_item(PutItemInput {
                table_name: input.target_table_name.clone(),
                item,
                ..Default::default()
            })?;
        }
        let table_desc = self
            .handle_describe_table(DescribeTableInput {
                table_name: input.target_table_name,
            })
            .ok()
            .and_then(|d| d.table)
            .or(created.table_description)
            .unwrap_or_default();
        Ok(RestoreTableToPointInTimeOutput {
            table_description: table_desc,
        })
    }

    /// Handle `ExportTableToPointInTime` — export table items in DynamoDB JSON
    /// Lines format to a local S3 bucket via the configured [`DdbS3ExportBridge`].
    pub fn handle_export_table_to_point_in_time(
        &self,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, DynamoDBError> {
        let _operation = self.operation_gate.read();
        let table_arn = input
            .get("TableArn")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| DynamoDBError::validation("TableArn is required"))?;
        let table_name = table_arn
            .rsplit_once(":table/")
            .map_or(table_arn, |(_, tail)| tail);
        let s3_bucket = input
            .get("S3Bucket")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| DynamoDBError::validation("S3Bucket is required"))?;
        let s3_prefix = input
            .get("S3Prefix")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("AWSDynamoDB");
        let export_format = input
            .get("ExportFormat")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("DYNAMODB_JSON");
        let table = self.state.get_table(table_name).ok_or_else(|| {
            DynamoDBError::resource_not_found(format!("Table {table_name} not found"))
        })?;
        let items = table.storage.snapshot_items()?;
        let item_count = u64::try_from(items.len()).unwrap_or(u64::MAX);

        let mut ndjson = Vec::new();
        for item in &items {
            let line = serde_json::to_vec(&serde_json::json!({ "Item": item }))
                .map_err(|e| DynamoDBError::internal_error(e.to_string()))?;
            ndjson.extend_from_slice(&line);
            ndjson.push(b'\n');
        }

        let export_id = uuid::Uuid::new_v4().simple().to_string();
        let export_arn = format!("{table_arn}/export/{export_id}");
        let base_prefix = s3_prefix.trim_end_matches('/');
        let data_key = format!("{base_prefix}/{export_id}/data/000001.json");
        let manifest_key = format!("{base_prefix}/{export_id}/manifest-summary.json");
        let now_secs = rustack_core::clock::global().now_secs();

        let manifest = serde_json::to_vec_pretty(&serde_json::json!({
            "version": "2020-06-30",
            "exportArn": export_arn,
            "tableArn": table_arn,
            "exportFormat": export_format,
            "itemCount": item_count,
            "dataKey": data_key,
        }))
        .map_err(|e| DynamoDBError::internal_error(e.to_string()))?;

        if let Some(ref bridge) = self.s3_bridge {
            bridge
                .put_export_object(s3_bucket, &data_key, ndjson)
                .map_err(DynamoDBError::internal_error)?;
            bridge
                .put_export_object(s3_bucket, &manifest_key, manifest)
                .map_err(DynamoDBError::internal_error)?;
        }

        let record = ExportTaskRecord {
            export_arn: export_arn.clone(),
            export_status: "COMPLETED".to_owned(),
            table_arn: table_arn.to_owned(),
            s3_bucket: s3_bucket.to_owned(),
            s3_prefix: s3_prefix.to_owned(),
            export_format: export_format.to_owned(),
            item_count,
            export_manifest: manifest_key,
            start_time: now_secs,
            end_time: now_secs,
        };
        self.exports.insert(export_arn, record.clone());
        Ok(serde_json::json!({ "ExportDescription": record }))
    }

    /// Handle `DescribeExport`.
    pub fn handle_describe_export(
        &self,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, DynamoDBError> {
        let arn = input
            .get("ExportArn")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| DynamoDBError::validation("ExportArn is required"))?;
        let rec = self
            .exports
            .get(arn)
            .ok_or_else(|| DynamoDBError::resource_not_found(format!("Export {arn} not found")))?;
        Ok(serde_json::json!({ "ExportDescription": rec.value() }))
    }

    /// Handle `ListExports`.
    pub fn handle_list_exports(
        &self,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, DynamoDBError> {
        let filter_arn = input.get("TableArn").and_then(serde_json::Value::as_str);
        let summaries: Vec<serde_json::Value> = self
            .exports
            .iter()
            .filter(|e| filter_arn.is_none_or(|t| e.value().table_arn == t))
            .map(|e| {
                serde_json::json!({
                    "ExportArn": e.value().export_arn,
                    "ExportStatus": e.value().export_status,
                })
            })
            .collect();
        Ok(serde_json::json!({ "ExportSummaries": summaries }))
    }

    /// Handle `ImportTable` — create a new table and import DynamoDB JSON Lines
    /// objects from a local S3 bucket via [`DdbS3ExportBridge`].
    pub fn handle_import_table(
        &self,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, DynamoDBError> {
        let s3_src = input
            .get("S3BucketSource")
            .ok_or_else(|| DynamoDBError::validation("S3BucketSource is required"))?;
        let bucket = s3_src
            .get("S3Bucket")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| DynamoDBError::validation("S3BucketSource.S3Bucket is required"))?;
        let prefix = s3_src
            .get("S3KeyPrefix")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let creation = input
            .get("TableCreationParameters")
            .ok_or_else(|| DynamoDBError::validation("TableCreationParameters is required"))?;
        let create_input: CreateTableInput =
            serde_json::from_value(creation.clone()).map_err(|e| {
                DynamoDBError::validation(format!("Invalid TableCreationParameters: {e}"))
            })?;
        let target_table_name = create_input.table_name.clone();
        let created = self.handle_create_table(create_input)?;
        let table_arn = created
            .table_description
            .as_ref()
            .and_then(|d| d.table_arn.clone())
            .unwrap_or_else(|| {
                format!(
                    "arn:aws:dynamodb:{}:000000000000:table/{target_table_name}",
                    self.config.default_region
                )
            });

        let mut imported = 0u64;
        if let Some(ref bridge) = self.s3_bridge {
            let objects = bridge
                .list_and_get_objects(bucket, prefix)
                .map_err(DynamoDBError::internal_error)?;
            for (key, raw) in objects {
                if key.ends_with("manifest-summary.json") {
                    continue;
                }
                let text = String::from_utf8_lossy(&raw);
                for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else {
                        continue;
                    };
                    let item_val = val.get("Item").unwrap_or(&val);
                    if let Ok(item) =
                        serde_json::from_value::<HashMap<String, AttributeValue>>(item_val.clone())
                    {
                        let _ = self.handle_put_item(PutItemInput {
                            table_name: target_table_name.clone(),
                            item,
                            ..Default::default()
                        })?;
                        imported += 1;
                    }
                }
            }
        }

        let import_id = uuid::Uuid::new_v4().simple().to_string();
        let import_arn = format!("{table_arn}/import/{import_id}");
        let now_secs = rustack_core::clock::global().now_secs();
        let record = ImportTaskRecord {
            import_arn: import_arn.clone(),
            import_status: "COMPLETED".to_owned(),
            table_arn,
            imported_item_count: imported,
            processed_item_count: imported,
            start_time: now_secs,
            end_time: now_secs,
        };
        self.imports.insert(import_arn, record.clone());
        Ok(serde_json::json!({ "ImportTableDescription": record }))
    }

    /// Handle `DescribeImport`.
    pub fn handle_describe_import(
        &self,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, DynamoDBError> {
        let arn = input
            .get("ImportArn")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| DynamoDBError::validation("ImportArn is required"))?;
        let rec = self
            .imports
            .get(arn)
            .ok_or_else(|| DynamoDBError::resource_not_found(format!("Import {arn} not found")))?;
        Ok(serde_json::json!({ "ImportTableDescription": rec.value() }))
    }
}

fn backup_record_to_description(rec: &TableBackupRecord, status: &str) -> BackupDescription {
    BackupDescription {
        backup_details: BackupDetails {
            backup_arn: rec.backup_arn.clone(),
            backup_name: rec.backup_name.clone(),
            backup_size_bytes: rec.size_bytes,
            backup_status: status.to_owned(),
            backup_type: "USER".to_owned(),
            backup_creation_date_time: rec.created_at_secs,
        },
        source_table_details: SourceTableDetails {
            table_name: rec.table_name.clone(),
            table_arn: rec.table_arn.clone(),
            item_count: i64::try_from(rec.items.len()).unwrap_or(i64::MAX),
            table_size_bytes: rec.size_bytes,
            key_schema: rec.key_schema.clone(),
        },
    }
}

fn continuous_backups_description(
    spec: &PointInTimeRecoverySpecification,
) -> ContinuousBackupsDescription {
    let pitr_enabled = spec.point_in_time_recovery_enabled;
    let recovery_period_in_days = spec.recovery_period_in_days.unwrap_or(35);

    let (recovery_period, earliest, latest) = if pitr_enabled {
        let now = rustack_core::clock::global().now_utc();
        let latest = now - chrono::Duration::minutes(5);
        let earliest = now - chrono::Duration::days(i64::from(recovery_period_in_days));
        (
            Some(recovery_period_in_days),
            Some(to_epoch_seconds(earliest)),
            Some(to_epoch_seconds(latest)),
        )
    } else {
        (None, None, None)
    };

    ContinuousBackupsDescription {
        continuous_backups_status: ContinuousBackupsStatus::Enabled,
        point_in_time_recovery_description: Some(PointInTimeRecoveryDescription {
            point_in_time_recovery_status: Some(if pitr_enabled {
                PointInTimeRecoveryStatus::Enabled
            } else {
                PointInTimeRecoveryStatus::Disabled
            }),
            recovery_period_in_days: recovery_period,
            earliest_restorable_date_time: earliest,
            latest_restorable_date_time: latest,
        }),
    }
}

#[allow(clippy::cast_precision_loss)]
fn to_epoch_seconds(value: chrono::DateTime<chrono::Utc>) -> f64 {
    value.timestamp_millis() as f64 / 1000.0
}

// ---------------------------------------------------------------------------
// Describe operations
// ---------------------------------------------------------------------------

impl RustackDynamoDB {
    /// Handle `DescribeLimits`.
    ///
    /// Returns hardcoded account and table capacity limits matching the default
    /// AWS DynamoDB provisioned-mode limits.
    pub fn handle_describe_limits(
        &self,
        _input: DescribeLimitsInput,
    ) -> Result<DescribeLimitsOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        Ok(DescribeLimitsOutput {
            account_max_read_capacity_units: Some(80_000),
            account_max_write_capacity_units: Some(80_000),
            table_max_read_capacity_units: Some(40_000),
            table_max_write_capacity_units: Some(40_000),
        })
    }

    /// Handle `DescribeEndpoints`.
    ///
    /// Returns a single endpoint for the configured region with a 1440-minute
    /// (24 hour) cache period, matching the real DynamoDB behaviour.
    pub fn handle_describe_endpoints(
        &self,
        _input: DescribeEndpointsInput,
    ) -> Result<DescribeEndpointsOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        let address = format!("dynamodb.{}.amazonaws.com", self.config.default_region);
        Ok(DescribeEndpointsOutput {
            endpoints: vec![Endpoint {
                address,
                cache_period_in_minutes: 1440,
            }],
        })
    }
}

// ---------------------------------------------------------------------------
// Transaction operations
// ---------------------------------------------------------------------------

/// Maximum number of items in a transaction.
const MAX_TRANSACT_ITEMS: usize = 100;

struct TransactionParts<'a> {
    table_name: &'a str,
    key_map: &'a HashMap<String, AttributeValue>,
    condition: Option<&'a str>,
    names: &'a Option<HashMap<String, String>>,
    values: &'a Option<HashMap<String, AttributeValue>>,
    failure_return: Option<&'a str>,
}

impl<'a> TryFrom<&'a TransactWriteItem> for TransactionParts<'a> {
    type Error = DynamoDBError;
    fn try_from(action: &'a TransactWriteItem) -> Result<Self, Self::Error> {
        if let Some(put) = &action.put {
            Ok(Self {
                table_name: &put.table_name,
                key_map: &put.item,
                condition: put.condition_expression.as_deref(),
                names: &put.expression_attribute_names,
                values: &put.expression_attribute_values,
                failure_return: put.return_values_on_condition_check_failure.as_deref(),
            })
        } else if let Some(update) = &action.update {
            Ok(Self {
                table_name: &update.table_name,
                key_map: &update.key,
                condition: update.condition_expression.as_deref(),
                names: &update.expression_attribute_names,
                values: &update.expression_attribute_values,
                failure_return: update.return_values_on_condition_check_failure.as_deref(),
            })
        } else if let Some(delete) = &action.delete {
            Ok(Self {
                table_name: &delete.table_name,
                key_map: &delete.key,
                condition: delete.condition_expression.as_deref(),
                names: &delete.expression_attribute_names,
                values: &delete.expression_attribute_values,
                failure_return: delete.return_values_on_condition_check_failure.as_deref(),
            })
        } else if let Some(check) = &action.condition_check {
            Ok(Self {
                table_name: &check.table_name,
                key_map: &check.key,
                condition: Some(&check.condition_expression),
                names: &check.expression_attribute_names,
                values: &check.expression_attribute_values,
                failure_return: check.return_values_on_condition_check_failure.as_deref(),
            })
        } else {
            Err(DynamoDBError::validation("Transaction action is missing"))
        }
    }
}

struct PreparedChange {
    table: Arc<DynamoDBTable>,
    key: PrimaryKey,
    old_image: Option<HashMap<String, AttributeValue>>,
    new_image: Option<HashMap<String, AttributeValue>>,
    mutate: bool,
}

impl PreparedChange {
    fn size_bytes(&self) -> u64 {
        self.new_image
            .as_ref()
            .or(self.old_image.as_ref())
            .map_or(0, calculate_item_size)
    }

    fn emit(self, emitter: &dyn StreamEmitter) {
        if !self.mutate
            || !self
                .table
                .stream_specification
                .read()
                .as_ref()
                .is_some_and(|spec| spec.stream_enabled)
        {
            return;
        }
        let Some(image) = self.new_image.as_ref().or(self.old_image.as_ref()) else {
            return;
        };
        let event_name = match (&self.old_image, &self.new_image) {
            (_, None) => ChangeEventName::Remove,
            (None, Some(_)) => ChangeEventName::Insert,
            (Some(_), Some(_)) => ChangeEventName::Modify,
        };
        emitter.emit(ChangeEvent {
            table_name: self.table.name.clone(),
            event_name,
            keys: extract_key_attributes(image, &self.table.key_schema_elements),
            size_bytes: calculate_item_size(image),
            old_image: self.old_image,
            new_image: self.new_image,
            user_identity: None,
        });
    }
}

impl RustackDynamoDB {
    /// Handle `TransactGetItems`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn handle_transact_get_items(
        &self,
        input: TransactGetItemsInput,
    ) -> Result<TransactGetItemsOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        if input.transact_items.is_empty() {
            return Err(DynamoDBError::validation(
                "1 validation error detected: Value null at 'transactItems' failed to satisfy \
                 constraint: Member must not be null",
            ));
        }
        if input.transact_items.len() > MAX_TRANSACT_ITEMS {
            return Err(DynamoDBError::validation(format!(
                "1 validation error detected: Value '[TransactGetItem]' at 'transactItems' failed \
                 to satisfy constraint: Member must have length less than or equal to \
                 {MAX_TRANSACT_ITEMS}"
            )));
        }

        let mut lock_keys: Vec<(String, PrimaryKey)> =
            Vec::with_capacity(input.transact_items.len());
        for transact_item in &input.transact_items {
            let get = &transact_item.get;
            validate_table_name(&get.table_name)?;
            let table = self.state.require_table(&get.table_name)?;
            validate_key_only_has_key_attrs(&table.key_schema, &get.key)?;
            validate_key_types(&table.key_schema, &get.key)?;
            validate_key_not_empty(&table.key_schema, &get.key)?;
            let pk = extract_primary_key(&table.key_schema, &get.key)
                .map_err(storage_error_to_dynamodb)?;
            lock_keys.push((get.table_name.clone(), pk));
        }
        let _stripe_guards = self
            .key_locks
            .lock_many(lock_keys.iter().map(|(t, k)| (t.as_str(), k)));

        let mut capacity = BatchCapacityAccumulator::new(input.return_consumed_capacity.as_ref());
        let mut responses = Vec::with_capacity(input.transact_items.len());

        for (transact_item, (_, pk)) in input.transact_items.iter().zip(lock_keys.iter()) {
            let get = &transact_item.get;
            let table = self.state.require_table(&get.table_name)?;
            let item = self.get_visible_item(&table, pk)?;
            let item_bytes = item.as_ref().map_or(0, calculate_item_size);
            capacity.add_read(&table.name, transact_read_units(item_bytes));

            // Apply projection if specified.
            let result_item = match (item, &get.projection_expression) {
                (Some(found_item), Some(projection)) => {
                    let names = get.expression_attribute_names.as_ref();
                    let empty_names = HashMap::new();
                    let names_ref = names.unwrap_or(&empty_names);
                    let paths =
                        parse_projection(projection).map_err(projection_error_to_dynamodb)?;
                    let empty_values = HashMap::new();
                    let ctx = EvalContext {
                        item: &found_item,
                        names: names_ref,
                        values: &empty_values,
                    };
                    let projected = ctx.apply_projection(&paths);
                    if projected.is_empty() {
                        None
                    } else {
                        Some(projected)
                    }
                }
                (Some(found_item), None) => Some(found_item),
                (None, _) => None,
            };

            responses.push(ItemResponse { item: result_item });
        }

        Ok(TransactGetItemsOutput {
            consumed_capacity: capacity.finish(),
            responses: Some(responses),
        })
    }

    /// Handle `TransactWriteItems`.
    #[allow(clippy::too_many_lines, clippy::needless_pass_by_value)]
    pub fn handle_transact_write_items(
        &self,
        input: TransactWriteItemsInput,
    ) -> Result<TransactWriteItemsOutput, DynamoDBError> {
        let _operation = self.begin_operation()?;
        let _token_guard = input
            .client_request_token
            .as_ref()
            .map(|_| self.token_lock.lock());
        let fingerprint = self.admit_transaction_token(&input)?;
        if let Some(token) = input.client_request_token.as_ref() {
            if let Some(completed) = self.tokens.get(token) {
                return Ok(completed.output.clone());
            }
        }
        if input.transact_items.is_empty() {
            return Err(DynamoDBError::validation(
                "1 validation error detected: Value null at 'transactItems' failed to satisfy \
                 constraint: Member must not be null",
            ));
        }
        if input.transact_items.len() > MAX_TRANSACT_ITEMS {
            return Err(DynamoDBError::validation(format!(
                "1 validation error detected: Value '[TransactWriteItem]' at 'transactItems' \
                 failed to satisfy constraint: Member must have length less than or equal to \
                 {MAX_TRANSACT_ITEMS}"
            )));
        }

        // Phase 1: Validate each item has exactly one action and collect
        // (table_name, primary_key) pairs for duplicate detection.
        let mut seen_keys: HashSet<(String, PrimaryKey)> = HashSet::new();

        for (idx, item) in input.transact_items.iter().enumerate() {
            let action_count = [
                item.condition_check.is_some(),
                item.put.is_some(),
                item.delete.is_some(),
                item.update.is_some(),
            ]
            .iter()
            .filter(|&&b| b)
            .count();

            if action_count != 1 {
                return Err(DynamoDBError::validation(format!(
                    "TransactItems[{idx}] must specify exactly one of ConditionCheck, Put, \
                     Delete, or Update"
                )));
            }

            // Extract (table_name, key) for duplicate detection.
            let (table_name, key_map) = if let Some(ref cc) = item.condition_check {
                (cc.table_name.as_str(), &cc.key)
            } else if let Some(ref put) = item.put {
                let table = self.state.require_table(&put.table_name)?;
                let pk = extract_primary_key(&table.key_schema, &put.item)
                    .map_err(storage_error_to_dynamodb)?;
                if !seen_keys.insert((put.table_name.clone(), pk)) {
                    return Err(DynamoDBError::validation(
                        "Transaction request cannot include multiple operations on one item",
                    ));
                }
                continue;
            } else if let Some(ref del) = item.delete {
                (del.table_name.as_str(), &del.key)
            } else if let Some(ref upd) = item.update {
                (upd.table_name.as_str(), &upd.key)
            } else {
                continue;
            };

            let table = self.state.require_table(table_name)?;
            let pk = extract_primary_key(&table.key_schema, key_map)
                .map_err(storage_error_to_dynamodb)?;
            if !seen_keys.insert((table_name.to_owned(), pk)) {
                return Err(DynamoDBError::validation(
                    "Transaction request cannot include multiple operations on one item",
                ));
            }
        }

        // Acquire deduplicated key stripe locks in strict ascending order so
        // concurrent multi-key transactions are serializable and deadlock-free.
        let _stripe_guards = self
            .key_locks
            .lock_many(seen_keys.iter().map(|(t, k)| (t.as_str(), k)));

        // Bring every partition of the transaction into memory and keep it there until the commit
        // is done. A partition that cannot be read back fails the request here, before the first
        // write; after this no write of the commit can fail.
        let mut partitions: HashMap<&str, (Arc<DynamoDBTable>, Vec<&AttributeValue>)> =
            HashMap::new();
        for (table_name, key) in &seen_keys {
            match partitions.entry(table_name.as_str()) {
                Entry::Occupied(mut entry) => entry.get_mut().1.push(&key.partition_key),
                Entry::Vacant(entry) => {
                    let table = self.state.require_table(table_name)?;
                    entry.insert((table, vec![&key.partition_key]));
                }
            }
        }
        let held = partitions
            .values()
            .map(|(table, keys)| table.storage.hold_hot(keys.iter().copied()))
            .collect::<Result<Vec<_>, _>>()?;

        // Phase 2: Evaluate all condition expressions.
        let mut cancellation_reasons: Vec<CancellationReason> = vec![
            CancellationReason {
                code: Some("None".to_owned()),
                message: Some("None".to_owned()),
                item: None,
            };
            input.transact_items.len()
        ];
        let mut any_cancelled = false;

        for (idx, item) in input.transact_items.iter().enumerate() {
            let condition_result = self.evaluate_transact_write_condition(item);
            match condition_result {
                Ok(()) => {}
                Err(reason) => {
                    cancellation_reasons[idx] = reason;
                    any_cancelled = true;
                }
            }
        }

        if any_cancelled {
            return Err(DynamoDBError::transaction_cancelled(cancellation_reasons));
        }

        // Prepare computes every final value without touching visible storage.
        let mut capacity = BatchCapacityAccumulator::new(input.return_consumed_capacity.as_ref());
        let mut prepared = Vec::with_capacity(input.transact_items.len());
        let mut total_size = 0u64;
        for item in &input.transact_items {
            let change = self.prepare_transaction_change(item)?;
            total_size = total_size.saturating_add(change.size_bytes());
            if total_size > 4 * 1024 * 1024 {
                return Err(DynamoDBError::validation("Transaction exceeds 4 MiB"));
            }
            if change.mutate {
                capacity.add_write(
                    &change.table,
                    change.old_image.as_ref(),
                    change.new_image.as_ref(),
                    2.0,
                );
            } else {
                // ConditionCheck charges 2x WCU on the base table for the checked item.
                capacity.add_write(&change.table, change.old_image.as_ref(), None, 2.0);
            }
            prepared.push(change);
        }

        self.commit_prepared(prepared)?;
        drop(held);
        for (table, _) in partitions.values() {
            table.storage.relieve_memory_pressure();
        }
        let output = TransactWriteItemsOutput {
            consumed_capacity: capacity.finish(),
            item_collection_metrics: HashMap::new(),
        };
        if let (Some(token), Some(fingerprint)) = (input.client_request_token, fingerprint) {
            self.tokens.insert(
                token,
                CompletedTransaction {
                    fingerprint,
                    completed_at: Instant::now(),
                    output: output.clone(),
                },
            );
        }
        Ok(output)
    }

    /// Commit fully prepared data before publishing any stream notifications.
    ///
    /// The caller holds the partitions of all changes in memory (`TableStorage::hold_hot`), so
    /// that no write can fail after an earlier one was made.
    fn commit_prepared(&self, prepared: Vec<PreparedChange>) -> Result<(), DynamoDBError> {
        for change in &prepared {
            if !change.mutate {
                continue;
            }
            if let Some(item) = &change.new_image {
                change
                    .table
                    .storage
                    .put_prepared(change.key.clone(), item.clone())?;
                change.table.indexes.apply_mutation(
                    &change.key,
                    change.old_image.as_ref(),
                    Some(item),
                );
                Self::sync_ttl_index(&change.table, &change.key, Some(item));
            } else {
                change.table.storage.delete_item(&change.key)?;
                if change.old_image.is_some() {
                    change.table.indexes.apply_mutation(
                        &change.key,
                        change.old_image.as_ref(),
                        None,
                    );
                }
                change.table.ttl_index.remove(&change.key);
            }
        }
        for change in prepared {
            change.emit(self.emitter.as_ref());
        }
        Ok(())
    }

    fn admit_transaction_token(
        &self,
        input: &TransactWriteItemsInput,
    ) -> Result<Option<String>, DynamoDBError> {
        let Some(token) = &input.client_request_token else {
            return Ok(None);
        };
        if token.is_empty() || token.len() > 36 {
            return Err(DynamoDBError::validation(
                "ClientRequestToken must contain 1..36 bytes",
            ));
        }
        let mut fingerprint = serde_json::to_value(input)
            .map_err(|error| DynamoDBError::internal_error(error.to_string()))?;
        if let Some(object) = fingerprint.as_object_mut() {
            object.remove("ClientRequestToken");
        }
        fingerprint.sort_all_objects();
        let canonical = serde_json::to_vec(&fingerprint)
            .map_err(|error| DynamoDBError::internal_error(error.to_string()))?;
        if canonical.len() > 8 * 1024 * 1024 {
            return Err(DynamoDBError::validation(
                "Transaction request exceeds 8 MiB",
            ));
        }
        let fingerprint = hash_payload(&canonical);
        self.tokens
            .retain(|_, entry| entry.completed_at.elapsed() < Duration::from_mins(10));
        if let Some(entry) = self.tokens.get(token) {
            if entry.fingerprint != fingerprint {
                return Err(DynamoDBError::with_message(
                    DynamoDBErrorCode::IdempotentParameterMismatchException,
                    "ClientRequestToken was already used with different parameters",
                ));
            }
        } else if self.tokens.len() >= self.config.max_transaction_tokens {
            return Err(DynamoDBError::with_message(
                DynamoDBErrorCode::RequestLimitExceeded,
                "Transaction token capacity is full; retry after the idempotency window expires \
                 or raise DYNAMODB_MAX_TRANSACTION_TOKENS",
            ));
        }
        Ok(Some(fingerprint))
    }

    fn prepare_transaction_change(
        &self,
        action: &TransactWriteItem,
    ) -> Result<PreparedChange, DynamoDBError> {
        let TransactionParts {
            table_name,
            key_map,
            condition,
            names,
            values,
            failure_return,
        } = TransactionParts::try_from(action)?;
        validate_table_name(table_name)?;
        let table = self.state.require_table(table_name)?;
        validate_key_types(&table.key_schema, key_map)?;
        validate_key_not_empty(&table.key_schema, key_map)?;
        if action.put.is_none() {
            validate_key_only_has_key_attrs(&table.key_schema, key_map)?;
        }
        validate_return_values_on_condition_check_failure(failure_return)?;
        validate_condition_not_empty(condition)?;
        let empty_names = HashMap::new();
        let empty_values = HashMap::new();
        let names = names.as_ref().unwrap_or(&empty_names);
        let values = values.as_ref().unwrap_or(&empty_values);
        validate_numbers_in_item(values)?;
        validate_no_empty_sets(values)?;
        let mut used_names = HashSet::new();
        let mut used_values = HashSet::new();
        if let Some(condition) = condition {
            let parsed = parse_condition(condition).map_err(expression_error_to_dynamodb)?;
            collect_names_from_expr(&parsed, &mut used_names);
            collect_values_from_expr(&parsed, &mut used_values);
        }
        let key =
            extract_primary_key(&table.key_schema, key_map).map_err(storage_error_to_dynamodb)?;
        let old_image = table.storage.get_item(&key)?;
        let new_image = if let Some(put) = &action.put {
            Some(put.item.clone())
        } else if let Some(update) = &action.update {
            let parsed =
                parse_update(&update.update_expression).map_err(expression_error_to_dynamodb)?;
            validate_update_paths(&parsed, &table.key_schema, names)?;
            collect_names_from_update(&parsed, &mut used_names);
            collect_values_from_update(&parsed, &mut used_values);
            let current = old_image.as_ref().unwrap_or(key_map);
            let updated = EvalContext {
                item: current,
                names,
                values,
            }
            .apply_update(&parsed)
            .map_err(expression_error_to_dynamodb)?;
            Some(updated)
        } else {
            None
        };
        validate_no_unused_names(names, &used_names)?;
        validate_no_unused_values(values, &used_values)?;
        if let Some(item) = &new_image {
            validate_numbers_in_item(item)?;
            validate_item_no_empty_sets(item)?;
            validate_key_types(&table.key_schema, item)?;
            validate_key_not_empty(&table.key_schema, item)?;
            if extract_primary_key(&table.key_schema, item).map_err(storage_error_to_dynamodb)?
                != key
            {
                return Err(DynamoDBError::validation(
                    "Transaction update cannot modify primary key",
                ));
            }
            if calculate_item_size(item) > MAX_ITEM_SIZE_BYTES {
                return Err(DynamoDBError::validation("Item exceeds 400 KiB"));
            }
        }
        let mutate = action.condition_check.is_none();
        Ok(PreparedChange {
            table,
            key,
            old_image,
            new_image,
            mutate,
        })
    }

    /// Evaluate a condition expression for a single transaction write item.
    ///
    /// Returns `Ok(())` if the condition passes (or no condition exists),
    /// or a `CancellationReason` if the condition fails.
    fn evaluate_transact_write_condition(
        &self,
        item: &TransactWriteItem,
    ) -> Result<(), CancellationReason> {
        if let Some(ref cc) = item.condition_check {
            self.evaluate_condition_for_key(
                &cc.table_name,
                &cc.key,
                Some(&cc.condition_expression),
                cc.expression_attribute_names.as_ref(),
                cc.expression_attribute_values.as_ref(),
                cc.return_values_on_condition_check_failure.as_deref(),
            )
        } else if let Some(ref put) = item.put {
            if let Some(ref condition) = put.condition_expression {
                self.evaluate_transact_put_condition(put, condition)
            } else {
                Ok(())
            }
        } else if let Some(ref del) = item.delete {
            self.evaluate_condition_for_key(
                &del.table_name,
                &del.key,
                del.condition_expression.as_deref(),
                del.expression_attribute_names.as_ref(),
                del.expression_attribute_values.as_ref(),
                del.return_values_on_condition_check_failure.as_deref(),
            )
        } else if let Some(ref upd) = item.update {
            self.evaluate_condition_for_key(
                &upd.table_name,
                &upd.key,
                upd.condition_expression.as_deref(),
                upd.expression_attribute_names.as_ref(),
                upd.expression_attribute_values.as_ref(),
                upd.return_values_on_condition_check_failure.as_deref(),
            )
        } else {
            Ok(())
        }
    }

    /// Evaluate a condition expression for a `TransactPut` action.
    ///
    /// Put actions derive their primary key from the item rather than a
    /// separate `Key` field, requiring special handling.
    fn evaluate_transact_put_condition(
        &self,
        put: &rustack_dynamodb_model::types::TransactPut,
        condition: &str,
    ) -> Result<(), CancellationReason> {
        let table = self
            .state
            .require_table(&put.table_name)
            .map_err(|e| CancellationReason {
                code: Some("ValidationException".to_owned()),
                message: Some(e.message.clone()),
                item: None,
            })?;
        let pk =
            extract_primary_key(&table.key_schema, &put.item).map_err(|e| CancellationReason {
                code: Some("ValidationException".to_owned()),
                message: Some(e.to_string()),
                item: None,
            })?;
        let key_map: HashMap<String, AttributeValue> =
            extract_key_attributes(&put.item, &table.key_schema_elements);
        let existing = self
            .get_visible_item(&table, &pk)
            .map_err(|e| CancellationReason {
                code: Some(e.code.as_str().to_owned()),
                message: Some(e.message),
                item: None,
            })?;
        let empty = HashMap::new();
        let item_ref = existing.as_ref().unwrap_or(&empty);
        let empty_names = HashMap::new();
        let empty_values = HashMap::new();
        let names = put
            .expression_attribute_names
            .as_ref()
            .unwrap_or(&empty_names);
        let values = put
            .expression_attribute_values
            .as_ref()
            .unwrap_or(&empty_values);

        let expr = parse_condition(condition).map_err(|e| CancellationReason {
            code: Some("ValidationException".to_owned()),
            message: Some(e.to_string()),
            item: None,
        })?;
        let ctx = EvalContext {
            item: item_ref,
            names,
            values,
        };
        let result = ctx.evaluate(&expr).map_err(|e| CancellationReason {
            code: Some("ValidationException".to_owned()),
            message: Some(e.to_string()),
            item: None,
        })?;
        if !result {
            let return_item =
                if put.return_values_on_condition_check_failure.as_deref() == Some("ALL_OLD") {
                    existing
                } else {
                    None
                };
            return Err(CancellationReason {
                code: Some("ConditionalCheckFailed".to_owned()),
                message: Some("The conditional request failed".to_owned()),
                item: return_item.or(Some(key_map)),
            });
        }
        Ok(())
    }

    /// Evaluate a condition expression for a given table and key.
    fn evaluate_condition_for_key(
        &self,
        table_name: &str,
        key: &HashMap<String, AttributeValue>,
        condition_expression: Option<&str>,
        expression_names: Option<&HashMap<String, String>>,
        expression_values: Option<&HashMap<String, AttributeValue>>,
        return_values_on_failure: Option<&str>,
    ) -> Result<(), CancellationReason> {
        let Some(condition_str) = condition_expression else {
            return Ok(());
        };

        let table = self
            .state
            .require_table(table_name)
            .map_err(|e| CancellationReason {
                code: Some("ValidationException".to_owned()),
                message: Some(e.message.clone()),
                item: None,
            })?;
        let pk = extract_primary_key(&table.key_schema, key).map_err(|e| CancellationReason {
            code: Some("ValidationException".to_owned()),
            message: Some(e.to_string()),
            item: None,
        })?;
        let existing = self
            .get_visible_item(&table, &pk)
            .map_err(|e| CancellationReason {
                code: Some(e.code.as_str().to_owned()),
                message: Some(e.message),
                item: None,
            })?;
        let empty = HashMap::new();
        let item_ref = existing.as_ref().unwrap_or(&empty);
        let empty_names = HashMap::new();
        let empty_values = HashMap::new();
        let names = expression_names.unwrap_or(&empty_names);
        let values = expression_values.unwrap_or(&empty_values);

        let expr = parse_condition(condition_str).map_err(|e| CancellationReason {
            code: Some("ValidationException".to_owned()),
            message: Some(e.to_string()),
            item: None,
        })?;
        let ctx = EvalContext {
            item: item_ref,
            names,
            values,
        };
        let result = ctx.evaluate(&expr).map_err(|e| CancellationReason {
            code: Some("ValidationException".to_owned()),
            message: Some(e.to_string()),
            item: None,
        })?;

        if !result {
            let return_item = if return_values_on_failure == Some("ALL_OLD") {
                existing
            } else {
                None
            };
            return Err(CancellationReason {
                code: Some("ConditionalCheckFailed".to_owned()),
                message: Some("The conditional request failed".to_owned()),
                item: return_item,
            });
        }

        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Legacy API conversion functions
// ---------------------------------------------------------------------------

/// Convert a legacy `Condition` map (used by `KeyConditions`, `QueryFilter`,
/// `ScanFilter`) into an expression string with synthetic attribute name and
/// value placeholders.
///
/// Returns `(expression_string, name_map, value_map)`.
fn convert_conditions_to_expression(
    conditions: &HashMap<String, Condition>,
    conditional_operator: Option<&ConditionalOperator>,
    name_prefix: &str,
    val_prefix: &str,
) -> (
    String,
    HashMap<String, String>,
    HashMap<String, AttributeValue>,
) {
    let joiner = match conditional_operator {
        Some(ConditionalOperator::Or) => " OR ",
        _ => " AND ",
    };

    let mut names: HashMap<String, String> = HashMap::new();
    let mut values: HashMap<String, AttributeValue> = HashMap::new();
    let mut parts: Vec<String> = Vec::new();
    let mut counter: usize = 0;

    // Sort keys for deterministic output (important for tests).
    let mut sorted_keys: Vec<&String> = conditions.keys().collect();
    sorted_keys.sort();

    for attr_name in sorted_keys {
        let Some(condition) = conditions.get(attr_name) else {
            continue;
        };
        let name_placeholder = format!("{name_prefix}{counter}");
        names.insert(name_placeholder.clone(), attr_name.clone());

        let fragment = build_condition_fragment(
            &name_placeholder,
            &condition.comparison_operator,
            &condition.attribute_value_list,
            &mut values,
            &mut counter,
            val_prefix,
        );
        parts.push(fragment);
        counter += 1;
    }

    (parts.join(joiner), names, values)
}

/// Convert a legacy `Expected` map into a `ConditionExpression` string.
///
/// Returns `(expression_string, name_map, value_map)`.
fn convert_expected_to_condition(
    expected: &HashMap<String, ExpectedAttributeValue>,
    conditional_operator: Option<&ConditionalOperator>,
) -> (
    String,
    HashMap<String, String>,
    HashMap<String, AttributeValue>,
) {
    let joiner = match conditional_operator {
        Some(ConditionalOperator::Or) => " OR ",
        _ => " AND ",
    };

    let mut names: HashMap<String, String> = HashMap::new();
    let mut values: HashMap<String, AttributeValue> = HashMap::new();
    let mut parts: Vec<String> = Vec::new();
    let mut counter: usize = 0;

    // Sort keys for deterministic output.
    let mut sorted_keys: Vec<&String> = expected.keys().collect();
    sorted_keys.sort();

    for attr_name in sorted_keys {
        let Some(exp) = expected.get(attr_name) else {
            continue;
        };
        // Use distinct prefixes (#lcexp / :lcexpv) to avoid collisions with
        // placeholders generated by convert_attribute_updates_to_expression
        // (#lcattr / :lcval) when both Expected and AttributeUpdates are
        // present in the same request.
        let name_placeholder = format!("#lcexp{counter}");
        names.insert(name_placeholder.clone(), attr_name.clone());

        if let Some(ref comp_op) = exp.comparison_operator {
            // Extended form: uses comparison_operator with attribute_value_list.
            let fragment = build_expected_condition_fragment(
                &name_placeholder,
                comp_op,
                &exp.attribute_value_list,
                &mut values,
                &mut counter,
            );
            parts.push(fragment);
        } else if let Some(ref value) = exp.value {
            // Simple form with value: attribute must equal value.
            let val_placeholder = format!(":lcexpv{counter}");
            values.insert(val_placeholder.clone(), value.clone());
            parts.push(format!("{name_placeholder} = {val_placeholder}"));
        } else if let Some(false) = exp.exists {
            // exists=false means attribute must not exist.
            parts.push(format!("attribute_not_exists({name_placeholder})"));
        } else {
            // exists=true (or default): attribute must exist.
            parts.push(format!("attribute_exists({name_placeholder})"));
        }

        counter += 1;
    }

    if parts.is_empty() {
        // Fallback: should not happen with non-empty expected map, but be safe.
        return (String::new(), names, values);
    }

    (parts.join(joiner), names, values)
}

/// Convert a legacy `AttributeUpdates` map into an `UpdateExpression` string.
///
/// Returns `(expression_string, name_map, value_map)`.
fn convert_attribute_updates_to_expression(
    updates: &HashMap<String, AttributeValueUpdate>,
) -> (
    String,
    HashMap<String, String>,
    HashMap<String, AttributeValue>,
) {
    let mut names: HashMap<String, String> = HashMap::new();
    let mut values: HashMap<String, AttributeValue> = HashMap::new();

    let mut set_parts: Vec<String> = Vec::new();
    let mut remove_parts: Vec<String> = Vec::new();
    let mut add_parts: Vec<String> = Vec::new();
    let mut delete_parts: Vec<String> = Vec::new();

    let mut counter: usize = 0;

    // Sort keys for deterministic output.
    let mut sorted_keys: Vec<&String> = updates.keys().collect();
    sorted_keys.sort();

    for attr_name in sorted_keys {
        let Some(update) = updates.get(attr_name) else {
            continue;
        };
        let name_placeholder = format!("#lcattr{counter}");
        names.insert(name_placeholder.clone(), attr_name.clone());

        let action = update.action.clone().unwrap_or(AttributeAction::Put);

        match action {
            AttributeAction::Put => {
                if let Some(ref val) = update.value {
                    let val_placeholder = format!(":lcval{counter}");
                    values.insert(val_placeholder.clone(), val.clone());
                    set_parts.push(format!("{name_placeholder} = {val_placeholder}"));
                }
                // PUT without value is a no-op per DynamoDB behaviour.
            }
            AttributeAction::Add => {
                if let Some(ref val) = update.value {
                    let val_placeholder = format!(":lcval{counter}");
                    values.insert(val_placeholder.clone(), val.clone());
                    add_parts.push(format!("{name_placeholder} {val_placeholder}"));
                }
            }
            AttributeAction::Delete => {
                if let Some(ref val) = update.value {
                    // DELETE with value: remove elements from a set.
                    let val_placeholder = format!(":lcval{counter}");
                    values.insert(val_placeholder.clone(), val.clone());
                    delete_parts.push(format!("{name_placeholder} {val_placeholder}"));
                } else {
                    // DELETE without value: remove the attribute entirely.
                    remove_parts.push(name_placeholder.clone());
                }
            }
        }

        counter += 1;
    }

    let mut clauses: Vec<String> = Vec::new();
    if !set_parts.is_empty() {
        clauses.push(format!("SET {}", set_parts.join(", ")));
    }
    if !remove_parts.is_empty() {
        clauses.push(format!("REMOVE {}", remove_parts.join(", ")));
    }
    if !add_parts.is_empty() {
        clauses.push(format!("ADD {}", add_parts.join(", ")));
    }
    if !delete_parts.is_empty() {
        clauses.push(format!("DELETE {}", delete_parts.join(", ")));
    }

    (clauses.join(" "), names, values)
}

/// Convert a legacy `AttributesToGet` list into a `ProjectionExpression` string.
///
/// Since attribute names may contain reserved words or special characters,
/// we emit them directly (without placeholders) joined by commas. This is
/// sufficient because `AttributesToGet` was always simple top-level attribute
/// names.
fn convert_attributes_to_get(attrs: &[String]) -> String {
    attrs.join(", ")
}

/// Build a single condition fragment for a given comparison operator and values.
fn build_condition_fragment(
    name_placeholder: &str,
    op: &ComparisonOperator,
    value_list: &[AttributeValue],
    values: &mut HashMap<String, AttributeValue>,
    counter: &mut usize,
    val_prefix: &str,
) -> String {
    match op {
        ComparisonOperator::Eq => {
            let val_ph = format!("{val_prefix}{counter}");
            if let Some(v) = value_list.first() {
                values.insert(val_ph.clone(), v.clone());
            }
            format!("{name_placeholder} = {val_ph}")
        }
        ComparisonOperator::Ne => {
            let val_ph = format!("{val_prefix}{counter}");
            if let Some(v) = value_list.first() {
                values.insert(val_ph.clone(), v.clone());
            }
            format!("{name_placeholder} <> {val_ph}")
        }
        ComparisonOperator::Lt => {
            let val_ph = format!("{val_prefix}{counter}");
            if let Some(v) = value_list.first() {
                values.insert(val_ph.clone(), v.clone());
            }
            format!("{name_placeholder} < {val_ph}")
        }
        ComparisonOperator::Le => {
            let val_ph = format!("{val_prefix}{counter}");
            if let Some(v) = value_list.first() {
                values.insert(val_ph.clone(), v.clone());
            }
            format!("{name_placeholder} <= {val_ph}")
        }
        ComparisonOperator::Gt => {
            let val_ph = format!("{val_prefix}{counter}");
            if let Some(v) = value_list.first() {
                values.insert(val_ph.clone(), v.clone());
            }
            format!("{name_placeholder} > {val_ph}")
        }
        ComparisonOperator::Ge => {
            let val_ph = format!("{val_prefix}{counter}");
            if let Some(v) = value_list.first() {
                values.insert(val_ph.clone(), v.clone());
            }
            format!("{name_placeholder} >= {val_ph}")
        }
        ComparisonOperator::Null => {
            format!("attribute_not_exists({name_placeholder})")
        }
        ComparisonOperator::NotNull => {
            format!("attribute_exists({name_placeholder})")
        }
        ComparisonOperator::Contains => {
            let val_ph = format!("{val_prefix}{counter}");
            if let Some(v) = value_list.first() {
                values.insert(val_ph.clone(), v.clone());
            }
            format!("contains({name_placeholder}, {val_ph})")
        }
        ComparisonOperator::NotContains => {
            // In the legacy API, NOT_CONTAINS fails when the attribute does
            // not exist.  The modern `NOT contains(path, :v)` expression
            // would return true for a missing attribute, so we additionally
            // require `attribute_exists(path)`.
            let val_ph = format!("{val_prefix}{counter}");
            if let Some(v) = value_list.first() {
                values.insert(val_ph.clone(), v.clone());
            }
            format!(
                "(attribute_exists({name_placeholder}) AND NOT contains({name_placeholder}, \
                 {val_ph}))"
            )
        }
        ComparisonOperator::BeginsWith => {
            let val_ph = format!("{val_prefix}{counter}");
            if let Some(v) = value_list.first() {
                values.insert(val_ph.clone(), v.clone());
            }
            format!("begins_with({name_placeholder}, {val_ph})")
        }
        ComparisonOperator::In => {
            let mut in_vals = Vec::new();
            for (i, v) in value_list.iter().enumerate() {
                let val_ph = format!("{val_prefix}{counter}i{i}");
                values.insert(val_ph.clone(), v.clone());
                in_vals.push(val_ph);
            }
            format!("{name_placeholder} IN ({})", in_vals.join(", "))
        }
        ComparisonOperator::Between => {
            let low_ph = format!("{val_prefix}{counter}lo");
            let high_ph = format!("{val_prefix}{counter}hi");
            if let Some(v) = value_list.first() {
                values.insert(low_ph.clone(), v.clone());
            }
            if let Some(v) = value_list.get(1) {
                values.insert(high_ph.clone(), v.clone());
            }
            format!("{name_placeholder} BETWEEN {low_ph} AND {high_ph}")
        }
    }
}

/// Build a condition fragment for Expected conversion (uses `:lcexpv` prefix).
fn build_expected_condition_fragment(
    name_placeholder: &str,
    op: &ComparisonOperator,
    value_list: &[AttributeValue],
    values: &mut HashMap<String, AttributeValue>,
    counter: &mut usize,
) -> String {
    build_condition_fragment(name_placeholder, op, value_list, values, counter, ":lcexpv")
}

/// Merge generated expression attribute names into an existing map.
fn merge_expression_names(target: &mut HashMap<String, String>, source: HashMap<String, String>) {
    for (k, v) in source {
        target.entry(k).or_insert(v);
    }
}

/// Merge generated expression attribute values into an existing map.
fn merge_expression_values(
    target: &mut HashMap<String, AttributeValue>,
    source: HashMap<String, AttributeValue>,
) {
    for (k, v) in source {
        target.entry(k).or_insert(v);
    }
}

// ---------------------------------------------------------------------------
// Expression attribute name/value usage validation
// ---------------------------------------------------------------------------

/// Validate that expression attribute values do not contain empty sets.
///
/// DynamoDB does not allow empty sets (SS, NS, BS with zero elements).
/// Validate an `Expected` map for correctness before converting to a condition expression.
/// Validate that `ConditionalOperator` is only used when `Expected` has
/// conditions.  DynamoDB rejects `ConditionalOperator` when `Expected` is
/// missing or empty.
fn validate_conditional_operator(
    conditional_operator: Option<&ConditionalOperator>,
    expected: &HashMap<String, ExpectedAttributeValue>,
) -> Result<(), DynamoDBError> {
    if conditional_operator.is_some() && expected.is_empty() {
        return Err(DynamoDBError::validation(
            "ConditionalOperator cannot be used without Expected or with an empty Expected map",
        ));
    }
    Ok(())
}

/// Validate that `ReturnValuesOnConditionCheckFailure` has a valid value.
/// Only `NONE` and `ALL_OLD` are accepted.
fn validate_return_values_on_condition_check_failure(
    value: Option<&str>,
) -> Result<(), DynamoDBError> {
    if let Some(v) = value {
        if v != "NONE" && v != "ALL_OLD" {
            return Err(DynamoDBError::validation(format!(
                "1 validation error detected: Value '{v}' at \
                 'returnValuesOnConditionCheckFailure' failed to satisfy constraint: Member must \
                 satisfy enum value set: [NONE, ALL_OLD]"
            )));
        }
    }
    Ok(())
}

/// Detect duplicate primary keys within a batch of items.
fn detect_duplicate_keys<'a>(
    key_schema: &KeySchema,
    items: impl Iterator<Item = &'a HashMap<String, AttributeValue>>,
) -> Result<(), DynamoDBError> {
    let mut seen = HashSet::new();
    for item in items {
        if let Ok(pk) = extract_primary_key(key_schema, item) {
            if !seen.insert(pk) {
                return Err(DynamoDBError::validation(
                    "Provided list of item keys contains duplicates",
                ));
            }
        }
    }
    Ok(())
}

/// Validate the operand count and value types for a single `ComparisonOperator`.
fn validate_comparison_operator(
    comp_op: &ComparisonOperator,
    value_list: &[AttributeValue],
) -> Result<(), DynamoDBError> {
    let count = value_list.len();
    match comp_op {
        ComparisonOperator::Eq
        | ComparisonOperator::Ne
        | ComparisonOperator::Lt
        | ComparisonOperator::Le
        | ComparisonOperator::Gt
        | ComparisonOperator::Ge
        | ComparisonOperator::BeginsWith => {
            if count != 1 {
                return Err(DynamoDBError::validation(format!(
                    "One or more parameter values were invalid: Invalid number of argument(s) for \
                     the {comp_op} ComparisonOperator"
                )));
            }
        }
        ComparisonOperator::Contains | ComparisonOperator::NotContains => {
            if count != 1 {
                return Err(DynamoDBError::validation(format!(
                    "One or more parameter values were invalid: Invalid number of argument(s) for \
                     the {comp_op} ComparisonOperator"
                )));
            }
            // CONTAINS/NOT_CONTAINS only accept scalar types (S, N, B).
            if let Some(val) = value_list.first() {
                if !is_scalar_attribute_value(val) {
                    return Err(DynamoDBError::validation(format!(
                        "One or more parameter values were invalid: ComparisonOperator {comp_op} \
                         is not valid for {val_type} AttributeValue type",
                        val_type = val.type_descriptor(),
                    )));
                }
            }
        }
        ComparisonOperator::Between => {
            if count != 2 {
                return Err(DynamoDBError::validation(
                    "One or more parameter values were invalid: Invalid number of argument(s) for \
                     the BETWEEN ComparisonOperator",
                ));
            }
        }
        ComparisonOperator::In => {
            if count == 0 {
                return Err(DynamoDBError::validation(
                    "One or more parameter values were invalid: Invalid number of argument(s) for \
                     the IN ComparisonOperator",
                ));
            }
            // IN requires all values to be scalar and of the same type.
            for val in value_list {
                if !is_scalar_attribute_value(val) {
                    return Err(DynamoDBError::validation(
                        "One or more parameter values were invalid: ComparisonOperator IN is not \
                         valid for non-scalar AttributeValue type",
                    ));
                }
            }
            // All values must be the same type.
            if count > 1 {
                let first_type = value_list[0].type_descriptor();
                for val in &value_list[1..] {
                    if val.type_descriptor() != first_type {
                        return Err(DynamoDBError::validation(
                            "One or more parameter values were invalid: AttributeValues inside \
                             AttributeValueList must all be of the same type",
                        ));
                    }
                }
            }
        }
        ComparisonOperator::Null | ComparisonOperator::NotNull => {
            if count != 0 {
                return Err(DynamoDBError::validation(format!(
                    "One or more parameter values were invalid: Invalid number of argument(s) for \
                     the {comp_op} ComparisonOperator"
                )));
            }
        }
    }
    Ok(())
}

/// Validate all entries in the legacy `Expected` parameter.
fn validate_expected(
    expected: &HashMap<String, ExpectedAttributeValue>,
) -> Result<(), DynamoDBError> {
    for (attr_name, exp) in expected {
        if let Some(ref comp_op) = exp.comparison_operator {
            // When using ComparisonOperator, the legacy Value/Exists fields must not be set.
            if exp.value.is_some() || exp.exists.is_some() {
                return Err(DynamoDBError::validation(format!(
                    "One or more parameter values were invalid: Value or Exists cannot be used \
                     with ComparisonOperator for attribute ({attr_name})"
                )));
            }
            validate_comparison_operator(comp_op, &exp.attribute_value_list)?;
        } else if exp.value.is_none() && exp.exists.is_none() {
            // Must have at least one of: ComparisonOperator, Value, or Exists.
            return Err(DynamoDBError::validation(format!(
                "One or more parameter values were invalid: Value or ComparisonOperator must be \
                 used in Expected for attribute ({attr_name})"
            )));
        } else if exp.exists == Some(true) && exp.value.is_none() {
            // Exists:True without Value is a validation error.
            return Err(DynamoDBError::validation(format!(
                "One or more parameter values were invalid: Exists is set to TRUE for attribute \
                 ({attr_name}), Value must also be set"
            )));
        } else if exp.exists == Some(false) && exp.value.is_some() {
            // Exists:False with Value is a validation error.
            return Err(DynamoDBError::validation(format!(
                "One or more parameter values were invalid: Value cannot be used when Exists is \
                 set to FALSE for attribute ({attr_name})"
            )));
        }
    }
    Ok(())
}

/// Check whether an `AttributeValue` is a scalar type (S, N, or B).
fn is_scalar_attribute_value(val: &AttributeValue) -> bool {
    matches!(
        val,
        AttributeValue::S(_) | AttributeValue::N(_) | AttributeValue::B(_)
    )
}

fn validate_no_empty_sets(values: &HashMap<String, AttributeValue>) -> Result<(), DynamoDBError> {
    for (key, val) in values {
        if is_empty_set(val) {
            return Err(DynamoDBError::validation(format!(
                "One or more parameter values are not valid. The AttributeValue for a member of \
                 the ExpressionAttributeValues ({key}) contains an empty set"
            )));
        }
    }
    Ok(())
}

/// Reject an empty condition expression.
fn validate_condition_not_empty(condition: Option<&str>) -> Result<(), DynamoDBError> {
    if let Some(cond) = condition {
        if cond.trim().is_empty() {
            return Err(DynamoDBError::validation(
                "Invalid ConditionExpression: The expression can not be empty;",
            ));
        }
    }
    Ok(())
}

/// Reject an empty filter expression.
fn validate_filter_not_empty(filter: Option<&str>) -> Result<(), DynamoDBError> {
    if let Some(f) = filter {
        if f.trim().is_empty() {
            return Err(DynamoDBError::validation(
                "Invalid FilterExpression: The expression can not be empty;",
            ));
        }
    }
    Ok(())
}

/// Validate that a FilterExpression does not reference any key attributes
/// (partition key or sort key). DynamoDB forbids filtering on key attributes;
/// users must use `KeyConditionExpression` instead.
fn validate_filter_no_key_attrs(
    expr: &crate::expression::Expr,
    key_schema: &KeySchema,
    names: &HashMap<String, String>,
) -> Result<(), DynamoDBError> {
    let mut paths: HashSet<String> = HashSet::new();
    collect_paths_from_expr(expr, &mut paths);
    for path_name in &paths {
        // Resolve `#placeholder` references to actual attribute names.
        let resolved = if path_name.starts_with('#') {
            names.get(path_name.as_str()).map(String::as_str)
        } else {
            Some(path_name.as_str())
        };
        if let Some(attr_name) = resolved {
            if is_key_attribute(attr_name, key_schema) {
                return Err(DynamoDBError::validation(format!(
                    "Filter Expression can not contain key attribute {attr_name}",
                )));
            }
        }
    }
    Ok(())
}

/// Validate that an item's attributes do not contain empty sets.
fn validate_item_no_empty_sets(
    item: &HashMap<String, AttributeValue>,
) -> Result<(), DynamoDBError> {
    for val in item.values() {
        if contains_empty_set(val) {
            return Err(DynamoDBError::validation(
                "One or more parameter values were invalid: An number of elements of the input \
                 set is empty",
            ));
        }
    }
    Ok(())
}

/// Check if an `AttributeValue` is an empty set.
fn is_empty_set(val: &AttributeValue) -> bool {
    matches!(val, AttributeValue::Ss(v) if v.is_empty())
        || matches!(val, AttributeValue::Ns(v) if v.is_empty())
        || matches!(val, AttributeValue::Bs(v) if v.is_empty())
}

/// Check if an `AttributeValue` contains an empty set (including nested).
fn contains_empty_set(val: &AttributeValue) -> bool {
    if is_empty_set(val) {
        return true;
    }
    match val {
        AttributeValue::L(list) => list.iter().any(contains_empty_set),
        AttributeValue::M(map) => map.values().any(contains_empty_set),
        _ => false,
    }
}

/// Validate that all provided expression attribute names and values are
/// actually used in the parsed expressions. DynamoDB returns a
/// `ValidationException` if any unused names or values are present.
///
/// The `used_names` and `used_values` sets should be pre-populated by calling
/// the `collect_*` functions on all parsed expression ASTs.
fn validate_no_unused_names(
    provided_names: &HashMap<String, String>,
    used_names: &HashSet<String>,
) -> Result<(), DynamoDBError> {
    let unused: Vec<&str> = provided_names
        .keys()
        .filter(|k| !used_names.contains(k.as_str()))
        .map(String::as_str)
        .collect();
    if !unused.is_empty() {
        return Err(DynamoDBError::validation(format!(
            "Value provided in ExpressionAttributeNames unused in expressions: keys: {{{}}}",
            unused.join(", ")
        )));
    }
    Ok(())
}

/// Validate that all provided expression attribute values are used.
fn validate_no_unused_values(
    provided_values: &HashMap<String, AttributeValue>,
    used_values: &HashSet<String>,
) -> Result<(), DynamoDBError> {
    let unused: Vec<&str> = provided_values
        .keys()
        .filter(|k| !used_values.contains(k.as_str()))
        .map(String::as_str)
        .collect();
    if !unused.is_empty() {
        return Err(DynamoDBError::validation(format!(
            "Value provided in ExpressionAttributeValues unused in expressions: keys: {{{}}}",
            unused.join(", ")
        )));
    }
    Ok(())
}

/// Validate that all expression attribute name references used in expressions
/// are provided in `ExpressionAttributeNames`.
fn validate_no_unresolved_names(
    provided_names: &HashMap<String, String>,
    used_names: &HashSet<String>,
) -> Result<(), DynamoDBError> {
    for name in used_names {
        if name.starts_with('#') && !provided_names.contains_key(name.as_str()) {
            return Err(DynamoDBError::validation(format!(
                "Value provided in ExpressionAttributeNames unused in expressions: unresolved \
                 attribute name reference: {name}"
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Update expression validation
// ---------------------------------------------------------------------------

/// Resolve the top-level attribute name from a path element.
fn resolve_path_top_name(path: &AttributePath, names: &HashMap<String, String>) -> Option<String> {
    let PathElement::Attribute(name) = path.elements.first()? else {
        return None;
    };
    if name.starts_with('#') {
        names.get(name.as_str()).cloned()
    } else {
        Some(name.clone())
    }
}

/// Resolve all path elements to concrete names/indices for comparison.
fn resolve_path_elements(
    path: &AttributePath,
    names: &HashMap<String, String>,
) -> Vec<ResolvedPathElement> {
    path.elements
        .iter()
        .map(|elem| match elem {
            PathElement::Attribute(name) => {
                let resolved = if name.starts_with('#') {
                    names
                        .get(name.as_str())
                        .cloned()
                        .unwrap_or_else(|| name.clone())
                } else {
                    name.clone()
                };
                ResolvedPathElement::Attribute(resolved)
            }
            PathElement::Index(idx) => ResolvedPathElement::Index(*idx),
        })
        .collect()
}

/// A resolved path element (after `#name` substitution).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedPathElement {
    /// A resolved attribute name.
    Attribute(String),
    /// A list index.
    Index(usize),
}

/// Check whether two resolved paths overlap (one is a prefix of the other or they are equal).
fn paths_overlap(a: &[ResolvedPathElement], b: &[ResolvedPathElement]) -> bool {
    let min_len = a.len().min(b.len());
    for i in 0..min_len {
        if a[i] != b[i] {
            return false;
        }
    }
    true
}

/// Check whether two resolved paths conflict (one uses dot access and the other uses
/// index access at the same position).
fn paths_conflict(a: &[ResolvedPathElement], b: &[ResolvedPathElement]) -> bool {
    let min_len = a.len().min(b.len());
    for i in 0..min_len {
        match (&a[i], &b[i]) {
            // Same attribute or same index: continue
            (ResolvedPathElement::Attribute(na), ResolvedPathElement::Attribute(nb)) => {
                if na != nb {
                    return false;
                }
            }
            (ResolvedPathElement::Index(ia), ResolvedPathElement::Index(ib)) => {
                if ia != ib {
                    return false;
                }
            }
            // One uses dot, other uses index at same position: conflict
            (ResolvedPathElement::Attribute(_), ResolvedPathElement::Index(_))
            | (ResolvedPathElement::Index(_), ResolvedPathElement::Attribute(_)) => {
                return true;
            }
        }
    }
    false
}

/// Validate update expression paths: reject key attribute modifications and overlapping paths.
fn validate_update_paths(
    update: &UpdateExpr,
    key_schema: &KeySchema,
    names: &HashMap<String, String>,
) -> Result<(), DynamoDBError> {
    // Collect all target paths from the update expression.
    let mut all_paths: Vec<&AttributePath> = Vec::new();
    for action in &update.set_actions {
        all_paths.push(&action.path);
    }
    for path in &update.remove_paths {
        all_paths.push(path);
    }
    for action in &update.add_actions {
        all_paths.push(&action.path);
    }
    for action in &update.delete_actions {
        all_paths.push(&action.path);
    }

    // Check that no path targets a key attribute (top-level only).
    let key_names: Vec<&str> = {
        let mut v = vec![key_schema.partition_key.name.as_str()];
        if let Some(ref sk) = key_schema.sort_key {
            v.push(sk.name.as_str());
        }
        v
    };

    for path in &all_paths {
        if let Some(top_name) = resolve_path_top_name(path, names) {
            // Only top-level paths that directly target a key attribute are rejected.
            // Nested paths like key_attr.sub_attr are not key modifications.
            if path.elements.len() == 1 && key_names.contains(&top_name.as_str()) {
                return Err(DynamoDBError::validation(format!(
                    "Cannot update attribute ({top_name}). This attribute is part of the key"
                )));
            }
        }
    }

    // Check for overlapping or conflicting paths.
    let resolved: Vec<Vec<ResolvedPathElement>> = all_paths
        .iter()
        .map(|p| resolve_path_elements(p, names))
        .collect();

    for i in 0..resolved.len() {
        for j in (i + 1)..resolved.len() {
            if paths_overlap(&resolved[i], &resolved[j]) {
                return Err(DynamoDBError::validation(
                    "Invalid UpdateExpression: Two document paths overlap with each other; must \
                     remove or rewrite one of these paths",
                ));
            }
            if paths_conflict(&resolved[i], &resolved[j]) {
                return Err(DynamoDBError::validation(
                    "Invalid UpdateExpression: Two document paths conflict with each other; must \
                     remove or rewrite one of these paths",
                ));
            }
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// ReturnValues helpers
// ---------------------------------------------------------------------------

/// Check whether an item only contains key attributes (partition key and
/// optional sort key). Used to detect REMOVE-only updates on non-existent
/// items where the result would be an item with only key attributes, which
/// DynamoDB does not store.
fn item_has_only_key_attrs(item: &HashMap<String, AttributeValue>, key_schema: &KeySchema) -> bool {
    item.keys().all(|k| {
        k == &key_schema.partition_key.name
            || key_schema.sort_key.as_ref().is_some_and(|sk| k == &sk.name)
    })
}

/// Extract only the key attributes from an item.
///
/// Used to build the `Keys` field in DynamoDB Streams change records.
fn extract_key_attributes(
    item: &HashMap<String, AttributeValue>,
    key_schema_elements: &[rustack_dynamodb_model::types::KeySchemaElement],
) -> HashMap<String, AttributeValue> {
    key_schema_elements
        .iter()
        .filter_map(|ks| {
            item.get(&ks.attribute_name)
                .map(|v| (ks.attribute_name.clone(), v.clone()))
        })
        .collect()
}

/// Collect all target paths from an update expression (SET targets, REMOVE
/// paths, ADD targets, DELETE targets), with `#name` placeholders resolved.
fn collect_update_target_paths(
    update: &UpdateExpr,
    names: &HashMap<String, String>,
) -> Vec<Vec<ResolvedPathElement>> {
    let mut paths = Vec::new();
    for action in &update.set_actions {
        paths.push(resolve_path_elements(&action.path, names));
    }
    for path in &update.remove_paths {
        paths.push(resolve_path_elements(path, names));
    }
    for action in &update.add_actions {
        paths.push(resolve_path_elements(&action.path, names));
    }
    for action in &update.delete_actions {
        paths.push(resolve_path_elements(&action.path, names));
    }
    paths
}

/// Look up the value at a resolved path within an item. Returns `None` if
/// the path does not exist in the item.
fn lookup_resolved_path_value(
    item: &HashMap<String, AttributeValue>,
    path: &[ResolvedPathElement],
) -> Option<AttributeValue> {
    if path.is_empty() {
        return None;
    }

    let mut current: Option<&AttributeValue> = None;
    for (i, elem) in path.iter().enumerate() {
        match elem {
            ResolvedPathElement::Attribute(name) => {
                if i == 0 {
                    current = item.get(name);
                } else {
                    let map = current?.as_m()?;
                    current = map.get(name);
                }
            }
            ResolvedPathElement::Index(idx) => {
                let list = current?.as_l()?;
                current = list.get(*idx);
            }
        }
    }

    current.cloned()
}

/// Insert a value into a result map at a given resolved path, reconstructing
/// the nested structure. For nested paths like `[Attribute("a"),
/// Attribute("b")]` with value `"hi"`, this produces `{"a": {"b": "hi"}}`.
///
/// For list index paths like `[Attribute("a"), Attribute("c"), Index(1)]`
/// with value `2`, this produces `{"a": {"c": [2]}}` (a single-element list
/// containing just the value at that index).
///
/// When multiple paths share a common prefix (e.g., `a.b` and `a.c[1]`),
/// the results are merged into a single nested structure.
fn insert_at_resolved_path(
    result: &mut HashMap<String, AttributeValue>,
    path: &[ResolvedPathElement],
    value: AttributeValue,
) {
    if path.is_empty() {
        return;
    }

    // The first element must be an Attribute (top-level key).
    let ResolvedPathElement::Attribute(top_key) = &path[0] else {
        return;
    };

    if path.len() == 1 {
        // Simple top-level attribute: just insert directly.
        result.insert(top_key.clone(), value);
        return;
    }

    // For nested paths, wrap the value in the appropriate nested structure
    // and merge with any existing content at the same path.
    let nested_value = wrap_value_in_nested_path(&path[1..], value);

    match result.get_mut(top_key) {
        Some(existing) => {
            merge_attribute_values(existing, nested_value);
        }
        None => {
            result.insert(top_key.clone(), nested_value);
        }
    }
}

/// Wrap a value in nested Map/List structure according to the remaining path
/// elements. For example, path `[Attribute("b")]` with value `"hi"` produces
/// `M({"b": "hi"})`. Path `[Attribute("c"), Index(1)]` with value `2`
/// produces `M({"c": L([2])})`.
fn wrap_value_in_nested_path(
    path: &[ResolvedPathElement],
    value: AttributeValue,
) -> AttributeValue {
    if path.is_empty() {
        return value;
    }

    match &path[0] {
        ResolvedPathElement::Attribute(name) => {
            let inner = wrap_value_in_nested_path(&path[1..], value);
            let mut map = HashMap::new();
            map.insert(name.clone(), inner);
            AttributeValue::M(map)
        }
        ResolvedPathElement::Index(_) => {
            // For list indices, wrap the leaf value in a single-element list.
            // DynamoDB returns just the single affected element in
            // UPDATED_OLD / UPDATED_NEW for list index paths.
            let inner = wrap_value_in_nested_path(&path[1..], value);
            AttributeValue::L(vec![inner])
        }
    }
}

/// Deep-merge `source` into `target`. When both are maps, merge recursively.
/// When both are lists, concatenate. Otherwise, `source` overwrites `target`.
fn merge_attribute_values(target: &mut AttributeValue, source: AttributeValue) {
    match (target, source) {
        (AttributeValue::M(target_map), AttributeValue::M(source_map)) => {
            for (key, source_val) in source_map {
                match target_map.get_mut(&key) {
                    Some(existing) => merge_attribute_values(existing, source_val),
                    None => {
                        target_map.insert(key, source_val);
                    }
                }
            }
        }
        (AttributeValue::L(target_list), AttributeValue::L(source_list)) => {
            target_list.extend(source_list);
        }
        (target, source) => {
            *target = source;
        }
    }
}

/// Compute the return value attributes for `UpdateItem` based on the
/// `ReturnValues` parameter.
///
/// - `NONE` / `None`: empty map
/// - `ALL_OLD`: all attributes of the old item (or empty if no old item)
/// - `ALL_NEW`: all attributes of the new item
/// - `UPDATED_OLD`: for each path targeted by the update expression, return the old value if it
///   existed (before the update). Only returns the specific nested sub-path, not the entire
///   top-level attribute.
/// - `UPDATED_NEW`: for each path targeted by the update expression, return the new value if it
///   exists (after the update). For REMOVE'd attributes, the path no longer exists so it is not
///   returned.
fn compute_update_return_values(
    return_values: Option<&ReturnValue>,
    old_item: Option<&HashMap<String, AttributeValue>>,
    new_item: &HashMap<String, AttributeValue>,
    key_schema: &KeySchema,
    parsed_update: Option<&UpdateExpr>,
    expression_names: &HashMap<String, String>,
) -> HashMap<String, AttributeValue> {
    match return_values {
        Some(ReturnValue::AllOld) => old_item.cloned().unwrap_or_default(),
        Some(ReturnValue::AllNew) => new_item.clone(),
        Some(ReturnValue::UpdatedOld) => {
            let Some(old) = old_item else {
                return HashMap::new();
            };
            let Some(update) = parsed_update else {
                return HashMap::new();
            };
            let paths = collect_update_target_paths(update, expression_names);
            let mut result = HashMap::new();
            for path in &paths {
                // Skip key attributes (the first element of the path is the
                // top-level attribute name).
                if let Some(ResolvedPathElement::Attribute(name)) = path.first() {
                    if is_key_attribute(name, key_schema) {
                        continue;
                    }
                }
                // Look up the old value at this exact path.
                if let Some(old_val) = lookup_resolved_path_value(old, path) {
                    insert_at_resolved_path(&mut result, path, old_val);
                }
            }
            result
        }
        Some(ReturnValue::UpdatedNew) => {
            let Some(update) = parsed_update else {
                return HashMap::new();
            };
            let paths = collect_update_target_paths(update, expression_names);
            let mut result = HashMap::new();
            for path in &paths {
                // Skip key attributes.
                if let Some(ResolvedPathElement::Attribute(name)) = path.first() {
                    if is_key_attribute(name, key_schema) {
                        continue;
                    }
                }
                // Look up the new value at this exact path. REMOVE'd paths
                // will not exist in the new item, so they are naturally
                // excluded.
                if let Some(new_val) = lookup_resolved_path_value(new_item, path) {
                    insert_at_resolved_path(&mut result, path, new_val);
                }
            }
            result
        }
        _ => HashMap::new(),
    }
}

/// Check if an attribute name is a key attribute (partition or sort key).
fn is_key_attribute(name: &str, key_schema: &KeySchema) -> bool {
    name == key_schema.partition_key.name
        || key_schema
            .sort_key
            .as_ref()
            .is_some_and(|sk| name == sk.name)
}

// ---------------------------------------------------------------------------
// Helper functions
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// CreateTable validation helpers
// ---------------------------------------------------------------------------

/// Validate `KeySchema` structure: exactly 1 HASH, at most 1 RANGE, max 2 elements.
fn validate_key_schema_structure(
    elements: &[rustack_dynamodb_model::types::KeySchemaElement],
) -> Result<(), DynamoDBError> {
    let hash_count = elements
        .iter()
        .filter(|e| e.key_type == KeyType::Hash)
        .count();
    let range_count = elements
        .iter()
        .filter(|e| e.key_type == KeyType::Range)
        .count();

    if hash_count != 1 {
        return Err(DynamoDBError::validation(
            "Invalid KeySchema: Some index key schema element is not valid",
        ));
    }
    if range_count > 1 {
        return Err(DynamoDBError::validation(
            "Too many KeySchema elements; expected at most 2",
        ));
    }
    if elements.len() > 2 {
        return Err(DynamoDBError::validation(
            "Too many KeySchema elements; expected at most 2",
        ));
    }
    Ok(())
}

/// Validate `AttributeDefinitions` for duplicates.
fn validate_attribute_definitions(
    definitions: &[AttributeDefinition],
) -> Result<(), DynamoDBError> {
    let mut seen = HashSet::new();
    for def in definitions {
        if !seen.insert(&def.attribute_name) {
            return Err(DynamoDBError::validation(format!(
                "Duplicate AttributeName in AttributeDefinitions: {}",
                def.attribute_name,
            )));
        }
    }
    Ok(())
}

/// Validate billing mode: unknown values rejected, consistency between billing
/// mode and provisioned throughput.
fn validate_billing_mode(
    billing_mode: Option<&BillingMode>,
    provisioned_throughput: Option<&rustack_dynamodb_model::types::ProvisionedThroughput>,
) -> Result<BillingMode, DynamoDBError> {
    let mode = billing_mode.cloned().unwrap_or(BillingMode::Provisioned);
    match &mode {
        BillingMode::Unknown(val) => {
            return Err(DynamoDBError::validation(format!(
                "1 validation error detected: Value '{val}' at 'billingMode' failed to satisfy \
                 constraint: Member must satisfy enum value set: [PROVISIONED, PAY_PER_REQUEST]"
            )));
        }
        BillingMode::PayPerRequest => {
            if provisioned_throughput.is_some() {
                return Err(DynamoDBError::validation(
                    "One or more parameter values were invalid: Neither ReadCapacityUnits nor \
                     WriteCapacityUnits can be specified when BillingMode is PAY_PER_REQUEST",
                ));
            }
        }
        BillingMode::Provisioned => {
            if provisioned_throughput.is_none() {
                return Err(DynamoDBError::validation(
                    "No provisioned throughput specified for the table",
                ));
            }
        }
    }
    Ok(mode)
}

/// Validate that all defined attributes are used as keys in the table or indexes.
fn validate_no_spurious_attribute_definitions(
    definitions: &[AttributeDefinition],
    key_schema: &[rustack_dynamodb_model::types::KeySchemaElement],
    gsi_definitions: &[rustack_dynamodb_model::types::GlobalSecondaryIndex],
    lsi_definitions: &[rustack_dynamodb_model::types::LocalSecondaryIndex],
) -> Result<(), DynamoDBError> {
    let mut used_attrs = HashSet::new();
    for elem in key_schema {
        used_attrs.insert(elem.attribute_name.as_str());
    }
    for gsi in gsi_definitions {
        for elem in &gsi.key_schema {
            used_attrs.insert(elem.attribute_name.as_str());
        }
    }
    for lsi in lsi_definitions {
        for elem in &lsi.key_schema {
            used_attrs.insert(elem.attribute_name.as_str());
        }
    }

    let spurious: Vec<&str> = definitions
        .iter()
        .filter(|d| !used_attrs.contains(d.attribute_name.as_str()))
        .map(|d| d.attribute_name.as_str())
        .collect();

    if !spurious.is_empty() {
        return Err(DynamoDBError::validation(
            "Number of attributes in AttributeDefinitions does not exactly match number of \
             attributes in KeySchema and secondary indexes",
        ));
    }
    Ok(())
}

/// Parse key schema elements and attribute definitions into a `KeySchema`.
pub(crate) fn parse_key_schema(
    elements: &[rustack_dynamodb_model::types::KeySchemaElement],
    definitions: &[AttributeDefinition],
) -> Result<KeySchema, DynamoDBError> {
    let mut partition_key = None;
    let mut sort_key = None;

    for elem in elements {
        match elem.key_type {
            KeyType::Hash => partition_key = Some(elem.attribute_name.clone()),
            KeyType::Range => sort_key = Some(elem.attribute_name.clone()),
        }
    }

    let pk_name = partition_key
        .ok_or_else(|| DynamoDBError::validation("Key schema must contain a HASH key element"))?;

    let pk_type = find_attribute_type(definitions, &pk_name)?;
    validate_key_attribute_type(&pk_type, &pk_name)?;

    let sk_attr = if let Some(ref sk) = sort_key {
        let sk_type = find_attribute_type(definitions, sk)?;
        validate_key_attribute_type(&sk_type, sk)?;
        Some(KeyAttribute {
            name: sk.clone(),
            attr_type: sk_type,
        })
    } else {
        None
    };

    Ok(KeySchema {
        partition_key: KeyAttribute {
            name: pk_name,
            attr_type: pk_type,
        },
        sort_key: sk_attr,
    })
}

/// Validate that a key attribute type is one of the allowed types (S, N, B).
fn validate_key_attribute_type(
    attr_type: &ScalarAttributeType,
    _attr_name: &str,
) -> Result<(), DynamoDBError> {
    if attr_type.is_valid_key_type() {
        Ok(())
    } else {
        Err(DynamoDBError::validation(format!(
            "Member must satisfy enum value set: [S, N, B], got '{attr_type}'"
        )))
    }
}

fn find_attribute_type(
    definitions: &[AttributeDefinition],
    name: &str,
) -> Result<ScalarAttributeType, DynamoDBError> {
    definitions
        .iter()
        .find(|d| d.attribute_name == name)
        .map(|d| d.attribute_type.clone())
        .ok_or_else(|| {
            DynamoDBError::validation(format!(
                "One or more parameter values were invalid: Some index key schema elements are \
                 not valid. The following index key schema element does not have a matching \
                 AttributeDefinition: {name}"
            ))
        })
}

/// Resolve an attribute path operand to its real name (resolving `#name` references).
///
/// Returns `Some((resolved_name, is_nested))` if the operand is a path, or `None` for
/// value references.
fn resolve_kce_path_name(
    operand: &crate::expression::ast::Operand,
    names: &HashMap<String, String>,
) -> Option<(String, bool)> {
    if let crate::expression::ast::Operand::Path(path) = operand {
        if path.elements.len() > 1 {
            return Some(("__nested__".to_owned(), true));
        }
        if let Some(crate::expression::ast::PathElement::Attribute(name)) = path.elements.first() {
            let resolved = if name.starts_with('#') {
                names
                    .get(name.as_str())
                    .cloned()
                    .unwrap_or_else(|| name.clone())
            } else {
                name.clone()
            };
            return Some((resolved, false));
        }
    }
    None
}

/// Validate a resolved path name is a key attribute, rejecting nested paths.
fn validate_kce_path_is_key(
    resolved: &str,
    nested: bool,
    key_schema: &KeySchema,
) -> Result<(), DynamoDBError> {
    if nested {
        return Err(DynamoDBError::validation(
            "Key condition expression does not support nested attribute paths",
        ));
    }
    if !is_key_attribute(resolved, key_schema) {
        return Err(DynamoDBError::validation(format!(
            "Query condition missed key schema element: {}",
            key_schema.partition_key.name,
        )));
    }
    Ok(())
}

/// Recursively count key attribute references in a key condition expression,
/// rejecting illegal constructs (OR, NOT, IN, `<>`, non-key attributes, etc.).
fn collect_kce_key_refs(
    expr: &crate::expression::Expr,
    key_schema: &KeySchema,
    names: &HashMap<String, String>,
    pk_count: &mut u32,
    sk_count: &mut u32,
) -> Result<(), DynamoDBError> {
    use crate::expression::ast::{CompareOp, Expr, FunctionName, LogicalOp};

    match expr {
        Expr::Compare { left, op, right } => {
            // Both sides: check path references are key attributes.
            for operand in [left.as_ref(), right.as_ref()] {
                if let Some((resolved, nested)) = resolve_kce_path_name(operand, names) {
                    validate_kce_path_is_key(&resolved, nested, key_schema)?;
                }
            }
            // Count which key attribute this condition references.
            for operand in [left.as_ref(), right.as_ref()] {
                if let Some((resolved, _)) = resolve_kce_path_name(operand, names) {
                    if resolved == key_schema.partition_key.name {
                        if *op != CompareOp::Eq {
                            return Err(DynamoDBError::validation(
                                "Query key condition not supported",
                            ));
                        }
                        *pk_count += 1;
                    } else if key_schema
                        .sort_key
                        .as_ref()
                        .is_some_and(|sk| sk.name == resolved)
                    {
                        if *op == CompareOp::Ne {
                            return Err(DynamoDBError::validation(
                                "Unsupported operator on KeyConditionExpression: operator: <>",
                            ));
                        }
                        *sk_count += 1;
                    }
                }
            }
            Ok(())
        }
        Expr::Between { value, .. } => {
            if let Some((resolved, nested)) = resolve_kce_path_name(value, names) {
                validate_kce_path_is_key(&resolved, nested, key_schema)?;
                if resolved == key_schema.partition_key.name {
                    return Err(DynamoDBError::validation(
                        "Query key condition not supported",
                    ));
                }
                *sk_count += 1;
            }
            Ok(())
        }
        Expr::In { .. } => Err(DynamoDBError::validation(
            "Unsupported operator on KeyConditionExpression: operator: IN",
        )),
        Expr::Logical { op, left, right } => {
            if *op == LogicalOp::Or {
                return Err(DynamoDBError::validation(
                    "Unsupported operator in KeyConditionExpression: OR",
                ));
            }
            collect_kce_key_refs(left, key_schema, names, pk_count, sk_count)?;
            collect_kce_key_refs(right, key_schema, names, pk_count, sk_count)
        }
        Expr::Not(_) => Err(DynamoDBError::validation(
            "Unsupported operator in KeyConditionExpression: NOT",
        )),
        Expr::Function { name, args, .. } => match name {
            FunctionName::BeginsWith => {
                if let Some(first_arg) = args.first() {
                    if let Some((resolved, nested)) = resolve_kce_path_name(first_arg, names) {
                        validate_kce_path_is_key(&resolved, nested, key_schema)?;
                        if resolved == key_schema.partition_key.name {
                            return Err(DynamoDBError::validation(
                                "Query key condition not supported",
                            ));
                        }
                        *sk_count += 1;
                    }
                }
                Ok(())
            }
            other => Err(DynamoDBError::validation(format!(
                "Unsupported function in KeyConditionExpression: {other}",
            ))),
        },
    }
}

/// Validate a parsed key condition expression.
///
/// Rejects patterns not allowed in `KeyConditionExpression`:
/// - OR operator, NOT operator
/// - `<>` (not-equal) and `IN` operators
/// - Non-key attributes, nested attribute paths
/// - Functions other than `begins_with`
/// - Multiple conditions on the same key attribute
/// - Non-equality conditions on the partition key
fn validate_key_condition_expr(
    expr: &crate::expression::Expr,
    key_schema: &KeySchema,
    names: &HashMap<String, String>,
) -> Result<(), DynamoDBError> {
    let mut pk_count = 0u32;
    let mut sk_count = 0u32;
    collect_kce_key_refs(expr, key_schema, names, &mut pk_count, &mut sk_count)?;

    if pk_count == 0 {
        return Err(DynamoDBError::validation(format!(
            "Query condition missed key schema element: {}",
            key_schema.partition_key.name,
        )));
    }
    if pk_count > 1 || sk_count > 1 {
        return Err(DynamoDBError::validation(
            "KeyConditionExpressions must only contain one condition per key",
        ));
    }
    Ok(())
}

/// Extract partition key value and optional sort key condition from a parsed
/// key condition expression. This is a simplified extraction that handles the
/// common patterns: `pk = :val` and `pk = :val AND sk <op> :val2`.
///
/// Also validates that the value types match the key schema types.
fn extract_key_condition(
    expr: &crate::expression::Expr,
    key_schema: &KeySchema,
    names: &HashMap<String, String>,
    values: &HashMap<String, AttributeValue>,
) -> Result<(AttributeValue, Option<SortKeyCondition>), DynamoDBError> {
    use crate::expression::ast::{CompareOp, Expr, LogicalOp};

    match expr {
        // Simple: pk = :val
        Expr::Compare {
            left,
            op: CompareOp::Eq,
            right,
        } => {
            let pk_val =
                resolve_key_value(left, right, &key_schema.partition_key.name, names, values)?;
            validate_key_value_type(&pk_val, &key_schema.partition_key)?;
            Ok((pk_val, None))
        }
        // AND: pk = :val AND sk <op> :val2
        Expr::Logical {
            op: LogicalOp::And,
            left,
            right,
        } => {
            // Try left as partition, right as sort.
            if let Ok((pk_val, _)) = extract_key_condition(left, key_schema, names, values) {
                let sort_cond = extract_sort_condition(right, key_schema, names, values)?;
                if let (Some(sk), Some(cond)) = (&key_schema.sort_key, &sort_cond) {
                    validate_sort_condition_type(cond, sk)?;
                }
                return Ok((pk_val, sort_cond));
            }
            // Try right as partition, left as sort.
            if let Ok((pk_val, _)) = extract_key_condition(right, key_schema, names, values) {
                let sort_cond = extract_sort_condition(left, key_schema, names, values)?;
                if let (Some(sk), Some(cond)) = (&key_schema.sort_key, &sort_cond) {
                    validate_sort_condition_type(cond, sk)?;
                }
                return Ok((pk_val, sort_cond));
            }
            Err(DynamoDBError::validation(
                "KeyConditionExpression must contain an equality condition on the partition key",
            ))
        }
        _ => Err(DynamoDBError::validation(
            "KeyConditionExpression must contain an equality condition on the partition key",
        )),
    }
}

/// Validate that the provided attribute value matches the expected key attribute type.
fn validate_key_value_type(
    value: &AttributeValue,
    key_attr: &KeyAttribute,
) -> Result<(), DynamoDBError> {
    if !matches!(
        (&key_attr.attr_type, value),
        (ScalarAttributeType::S, AttributeValue::S(_))
            | (ScalarAttributeType::N, AttributeValue::N(_))
            | (ScalarAttributeType::B, AttributeValue::B(_))
    ) {
        return Err(DynamoDBError::validation(format!(
            "Condition parameter type does not match schema type for key attribute '{}'",
            key_attr.name,
        )));
    }
    Ok(())
}

/// Validate that the sort key condition values match the expected sort key type.
fn validate_sort_condition_type(
    cond: &SortKeyCondition,
    sk: &KeyAttribute,
) -> Result<(), DynamoDBError> {
    let validate = |sort_val: &SortableAttributeValue| -> Result<(), DynamoDBError> {
        if !matches!(
            (&sk.attr_type, sort_val),
            (ScalarAttributeType::S, SortableAttributeValue::S(_))
                | (ScalarAttributeType::N, SortableAttributeValue::N(_))
                | (ScalarAttributeType::B, SortableAttributeValue::B(_))
        ) {
            return Err(DynamoDBError::validation(format!(
                "Condition parameter type does not match schema type for key attribute '{}'",
                sk.name,
            )));
        }
        Ok(())
    };

    match cond {
        SortKeyCondition::Eq(v)
        | SortKeyCondition::Lt(v)
        | SortKeyCondition::Le(v)
        | SortKeyCondition::Gt(v)
        | SortKeyCondition::Ge(v) => validate(v),
        SortKeyCondition::Between(low, high) => {
            validate(low)?;
            validate(high)
        }
        SortKeyCondition::BeginsWithStr(_) | SortKeyCondition::BeginsWithBytes(_) => {
            // begins_with type checking is handled elsewhere (string/binary only)
            Ok(())
        }
    }
}

/// Extract a sort key condition from an expression node.
///
/// Handles reversed comparisons: `:val < key` is equivalent to `key > :val`.
fn extract_sort_condition(
    expr: &crate::expression::Expr,
    key_schema: &KeySchema,
    names: &HashMap<String, String>,
    values: &HashMap<String, AttributeValue>,
) -> Result<Option<SortKeyCondition>, DynamoDBError> {
    use crate::expression::ast::{CompareOp, Expr, FunctionName};

    let sk_name = match &key_schema.sort_key {
        Some(sk) => &sk.name,
        None => return Ok(None),
    };

    match expr {
        Expr::Compare { left, op, right } => {
            // Determine whether the key path is on the left or right side.
            // If reversed (value on left, key on right), flip the operator.
            let (val, effective_op) =
                resolve_sort_value_with_direction(left, right, sk_name, names, values, *op)?;
            let sortable = to_sortable(sk_name, &val)?;
            let cond = match effective_op {
                CompareOp::Eq => SortKeyCondition::Eq(sortable),
                CompareOp::Lt => SortKeyCondition::Lt(sortable),
                CompareOp::Le => SortKeyCondition::Le(sortable),
                CompareOp::Gt => SortKeyCondition::Gt(sortable),
                CompareOp::Ge => SortKeyCondition::Ge(sortable),
                CompareOp::Ne => {
                    return Err(DynamoDBError::validation(
                        "Sort key condition does not support <> operator",
                    ));
                }
            };
            Ok(Some(cond))
        }
        Expr::Between {
            value: _,
            low,
            high,
        } => {
            let low_val = resolve_operand_value(low, names, values)?;
            let high_val = resolve_operand_value(high, names, values)?;
            let low_s = to_sortable(sk_name, &low_val)?;
            let high_s = to_sortable(sk_name, &high_val)?;
            Ok(Some(SortKeyCondition::Between(low_s, high_s)))
        }
        Expr::Function {
            name: FunctionName::BeginsWith,
            args,
        } if args.len() == 2 => {
            let prefix_val = resolve_operand_value(&args[1], names, values)?;
            match prefix_val {
                AttributeValue::S(s) => Ok(Some(SortKeyCondition::BeginsWithStr(s))),
                AttributeValue::B(b) => Ok(Some(SortKeyCondition::BeginsWithBytes(b))),
                _ => Err(DynamoDBError::validation(
                    "begins_with requires a string or binary argument",
                )),
            }
        }
        _ => Ok(None),
    }
}

/// Resolve an operand to an `AttributeValue`.
fn resolve_operand_value(
    operand: &crate::expression::ast::Operand,
    _names: &HashMap<String, String>,
    values: &HashMap<String, AttributeValue>,
) -> Result<AttributeValue, DynamoDBError> {
    use crate::expression::ast::Operand;
    match operand {
        Operand::Value(name) => {
            let key = format!(":{name}");
            values.get(&key).cloned().ok_or_else(|| {
                DynamoDBError::validation(format!(
                    "Value {key} not found in ExpressionAttributeValues"
                ))
            })
        }
        _ => Err(DynamoDBError::validation(
            "Expected a value reference (:value) in key condition",
        )),
    }
}

/// Resolve a key equality condition: one side should be the key path, the other
/// a value reference.
fn resolve_key_value(
    left: &crate::expression::ast::Operand,
    right: &crate::expression::ast::Operand,
    key_name: &str,
    names: &HashMap<String, String>,
    values: &HashMap<String, AttributeValue>,
) -> Result<AttributeValue, DynamoDBError> {
    use crate::expression::ast::Operand;

    let is_key_path = |op: &Operand| -> bool {
        if let Operand::Path(path) = op {
            if path.elements.len() == 1 {
                if let crate::expression::ast::PathElement::Attribute(name) = &path.elements[0] {
                    let resolved = if name.starts_with('#') {
                        names
                            .get(name.as_str())
                            .map_or(name.as_str(), String::as_str)
                    } else {
                        name.as_str()
                    };
                    return resolved == key_name;
                }
            }
        }
        false
    };

    if is_key_path(left) {
        resolve_operand_value(right, names, values)
    } else if is_key_path(right) {
        resolve_operand_value(left, names, values)
    } else {
        Err(DynamoDBError::validation(format!(
            "KeyConditionExpression must reference key attribute '{key_name}'"
        )))
    }
}

/// Resolve a sort key comparison, detecting whether the key path is on the
/// left or right side. If the key is on the right (reversed comparison like
/// `:val < key`), the operator is flipped (`<` becomes `>`, etc.).
fn resolve_sort_value_with_direction(
    left: &crate::expression::ast::Operand,
    right: &crate::expression::ast::Operand,
    key_name: &str,
    names: &HashMap<String, String>,
    values: &HashMap<String, AttributeValue>,
    op: crate::expression::ast::CompareOp,
) -> Result<(AttributeValue, crate::expression::ast::CompareOp), DynamoDBError> {
    use crate::expression::ast::{CompareOp, Operand};

    let is_key_path = |operand: &Operand| -> bool {
        if let Operand::Path(path) = operand {
            if path.elements.len() == 1 {
                if let crate::expression::ast::PathElement::Attribute(name) = &path.elements[0] {
                    let resolved = if name.starts_with('#') {
                        names
                            .get(name.as_str())
                            .map_or(name.as_str(), String::as_str)
                    } else {
                        name.as_str()
                    };
                    return resolved == key_name;
                }
            }
        }
        false
    };

    if is_key_path(left) {
        // Normal order: key <op> value
        let val = resolve_operand_value(right, names, values)?;
        Ok((val, op))
    } else if is_key_path(right) {
        // Reversed: value <op> key -> key <flipped_op> value
        let val = resolve_operand_value(left, names, values)?;
        let flipped = match op {
            CompareOp::Eq => CompareOp::Eq,
            CompareOp::Ne => CompareOp::Ne,
            CompareOp::Lt => CompareOp::Gt,
            CompareOp::Le => CompareOp::Ge,
            CompareOp::Gt => CompareOp::Lt,
            CompareOp::Ge => CompareOp::Le,
        };
        Ok((val, flipped))
    } else {
        Err(DynamoDBError::validation(format!(
            "KeyConditionExpression must reference key attribute '{key_name}'"
        )))
    }
}

/// Convert an `AttributeValue` to a `SortableAttributeValue` for key conditions.
fn to_sortable(
    attr_name: &str,
    val: &AttributeValue,
) -> Result<SortableAttributeValue, DynamoDBError> {
    SortableAttributeValue::from_attribute_value(attr_name, val).map_err(storage_error_to_dynamodb)
}

/// Build a `last_evaluated_key` map from partition and optional sort key.
fn build_last_evaluated_key(
    key_schema: &KeySchema,
    partition: &AttributeValue,
    sort: Option<&AttributeValue>,
) -> HashMap<String, AttributeValue> {
    let mut key = HashMap::new();
    key.insert(key_schema.partition_key.name.clone(), partition.clone());
    if let (Some(sk), Some(sv)) = (&key_schema.sort_key, sort) {
        key.insert(sk.name.clone(), sv.clone());
    }
    key
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[path = "transaction_tests.rs"]
mod transaction_tests;

#[cfg(test)]
mod tests {
    use rustack_dynamodb_model::{
        error::DynamoDBErrorCode,
        input::{
            BatchWriteItemInput, CreateTableInput, DescribeContinuousBackupsInput,
            DescribeTableInput, UpdateContinuousBackupsInput, UpdateItemInput,
        },
        types::{
            AttributeDefinition, KeySchemaElement, KeyType, PutRequest, ScalarAttributeType,
            WriteRequest,
        },
    };

    use super::*;

    /// Create a provider with a pre-configured test table named "TestTable".
    fn setup_provider_with_table() -> RustackDynamoDB {
        let provider = RustackDynamoDB::new(DynamoDBConfig::default());
        let input = CreateTableInput {
            table_name: "TestTable".to_owned(),
            key_schema: vec![KeySchemaElement {
                attribute_name: "pk".to_owned(),
                key_type: KeyType::Hash,
            }],
            attribute_definitions: vec![AttributeDefinition {
                attribute_name: "pk".to_owned(),
                attribute_type: ScalarAttributeType::S,
            }],
            billing_mode: Some(BillingMode::PayPerRequest),
            ..Default::default()
        };
        provider.handle_create_table(input).unwrap();
        provider
    }

    #[test]
    fn test_should_allow_update_item_without_update_expression() {
        // UpdateItem without update_expression should create the item from key.
        let provider = setup_provider_with_table();
        let input = UpdateItemInput {
            table_name: "TestTable".to_owned(),
            key: HashMap::from([("pk".to_owned(), AttributeValue::S("k1".to_owned()))]),
            update_expression: None,
            ..Default::default()
        };
        let result = provider.handle_update_item(input);
        assert!(result.is_ok());
    }

    #[test]
    fn test_should_return_active_warm_throughput_for_provider_waiters() {
        let provider = setup_provider_with_table();
        let output = provider
            .handle_describe_table(DescribeTableInput {
                table_name: "TestTable".to_owned(),
            })
            .unwrap();

        let table = output.table.unwrap();
        let warm = table.warm_throughput.expect("warm throughput description");
        assert_eq!(warm.status, Some(TableStatus::Active));
        assert_eq!(warm.read_units_per_second, Some(12_000));
        assert_eq!(warm.write_units_per_second, Some(4_000));
    }

    #[test]
    fn test_should_describe_and_update_continuous_backups() {
        let provider = setup_provider_with_table();

        let initial = provider
            .handle_describe_continuous_backups(DescribeContinuousBackupsInput {
                table_name: "TestTable".to_owned(),
            })
            .unwrap();
        let pitr = initial
            .continuous_backups_description
            .point_in_time_recovery_description
            .unwrap();
        assert_eq!(
            pitr.point_in_time_recovery_status,
            Some(PointInTimeRecoveryStatus::Disabled)
        );

        let updated = provider
            .handle_update_continuous_backups(UpdateContinuousBackupsInput {
                table_name: "TestTable".to_owned(),
                point_in_time_recovery_specification: PointInTimeRecoverySpecification {
                    point_in_time_recovery_enabled: true,
                    recovery_period_in_days: Some(7),
                },
            })
            .unwrap();
        let pitr = updated
            .continuous_backups_description
            .point_in_time_recovery_description
            .unwrap();
        assert_eq!(
            pitr.point_in_time_recovery_status,
            Some(PointInTimeRecoveryStatus::Enabled)
        );
        assert_eq!(pitr.recovery_period_in_days, Some(7));
    }

    #[test]
    fn test_should_error_on_batch_write_item_exceeding_25_items() {
        let provider = setup_provider_with_table();

        let mut writes = Vec::new();
        for i in 0..26 {
            writes.push(WriteRequest {
                put_request: Some(PutRequest {
                    item: HashMap::from([("pk".to_owned(), AttributeValue::S(format!("key{i}")))]),
                }),
                delete_request: None,
            });
        }

        let input = BatchWriteItemInput {
            request_items: HashMap::from([("TestTable".to_owned(), writes)]),
            return_consumed_capacity: None,
            return_item_collection_metrics: None,
        };
        let result = provider.handle_batch_write_item(input);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(err.code, DynamoDBErrorCode::ValidationException);
        assert!(err.message.contains("exceeds the limit"));
    }

    #[test]
    fn test_should_allow_batch_write_item_at_exactly_25_items() {
        let provider = setup_provider_with_table();

        let writes: Vec<WriteRequest> = (0..25)
            .map(|i| WriteRequest {
                put_request: Some(PutRequest {
                    item: HashMap::from([("pk".to_owned(), AttributeValue::S(format!("key{i}")))]),
                }),
                delete_request: None,
            })
            .collect();

        let input = BatchWriteItemInput {
            request_items: HashMap::from([("TestTable".to_owned(), writes)]),
            return_consumed_capacity: None,
            return_item_collection_metrics: None,
        };
        let result = provider.handle_batch_write_item(input);
        assert!(result.is_ok());
    }

    #[test]
    fn test_should_resolve_operand_value_with_colon_prefix() {
        // Verify that resolve_operand_value correctly prepends ":" when
        // looking up values in the expression attribute values map.
        use crate::expression::ast::Operand;

        let values = HashMap::from([(":myval".to_owned(), AttributeValue::S("hello".to_owned()))]);
        let names = HashMap::new();

        // The parser stores Operand::Value("myval") without the ":" prefix.
        let operand = Operand::Value("myval".to_owned());
        let result = resolve_operand_value(&operand, &names, &values);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), AttributeValue::S("hello".to_owned()));
    }

    #[test]
    fn test_should_error_resolve_operand_value_missing_prefix() {
        // Verify that looking up a value not in the map produces an error.
        use crate::expression::ast::Operand;

        let values = HashMap::new();
        let names = HashMap::new();

        let operand = Operand::Value("missing".to_owned());
        let result = resolve_operand_value(&operand, &names, &values);
        assert!(result.is_err());
    }

    #[test]
    fn test_should_convert_conditions_eq() {
        let conditions = HashMap::from([(
            "age".to_owned(),
            Condition {
                comparison_operator: ComparisonOperator::Eq,
                attribute_value_list: vec![AttributeValue::N("25".to_owned())],
            },
        )]);
        let (expr, names, values) =
            convert_conditions_to_expression(&conditions, None, "#lcattr", ":lcval");
        assert!(expr.contains('='));
        assert!(names.values().any(|v| v == "age"));
        assert_eq!(values.len(), 1);
    }

    #[test]
    fn test_should_convert_conditions_between() {
        let conditions = HashMap::from([(
            "score".to_owned(),
            Condition {
                comparison_operator: ComparisonOperator::Between,
                attribute_value_list: vec![
                    AttributeValue::N("10".to_owned()),
                    AttributeValue::N("90".to_owned()),
                ],
            },
        )]);
        let (expr, names, values) =
            convert_conditions_to_expression(&conditions, None, "#lcattr", ":lcval");
        assert!(expr.contains("BETWEEN"));
        assert!(expr.contains("AND"));
        assert!(names.values().any(|v| v == "score"));
        assert_eq!(values.len(), 2);
    }

    #[test]
    fn test_should_convert_conditions_in() {
        let conditions = HashMap::from([(
            "status".to_owned(),
            Condition {
                comparison_operator: ComparisonOperator::In,
                attribute_value_list: vec![
                    AttributeValue::S("active".to_owned()),
                    AttributeValue::S("pending".to_owned()),
                ],
            },
        )]);
        let (expr, names, values) =
            convert_conditions_to_expression(&conditions, None, "#lcattr", ":lcval");
        assert!(expr.contains("IN"));
        assert!(names.values().any(|v| v == "status"));
        assert_eq!(values.len(), 2);
    }

    #[test]
    fn test_should_convert_expected_exists_false() {
        let expected = HashMap::from([(
            "email".to_owned(),
            ExpectedAttributeValue {
                exists: Some(false),
                ..Default::default()
            },
        )]);
        let (expr, names, _values) = convert_expected_to_condition(&expected, None);
        assert!(expr.contains("attribute_not_exists"));
        assert!(names.values().any(|v| v == "email"));
    }

    #[test]
    fn test_should_convert_expected_value_equality() {
        let expected = HashMap::from([(
            "name".to_owned(),
            ExpectedAttributeValue {
                value: Some(AttributeValue::S("Alice".to_owned())),
                ..Default::default()
            },
        )]);
        let (expr, names, values) = convert_expected_to_condition(&expected, None);
        assert!(expr.contains('='));
        assert!(names.values().any(|v| v == "name"));
        assert_eq!(values.len(), 1);
    }

    #[test]
    fn test_should_convert_attribute_updates_set_and_remove() {
        let updates = HashMap::from([
            (
                "name".to_owned(),
                AttributeValueUpdate {
                    value: Some(AttributeValue::S("Bob".to_owned())),
                    action: Some(AttributeAction::Put),
                },
            ),
            (
                "old_field".to_owned(),
                AttributeValueUpdate {
                    value: None,
                    action: Some(AttributeAction::Delete),
                },
            ),
        ]);
        let (expr, names, values) = convert_attribute_updates_to_expression(&updates);
        assert!(expr.contains("SET"));
        assert!(expr.contains("REMOVE"));
        assert!(names.values().any(|v| v == "name"));
        assert!(names.values().any(|v| v == "old_field"));
        assert_eq!(values.len(), 1); // Only SET has a value
    }

    #[test]
    fn test_should_convert_attributes_to_get() {
        let attrs = vec!["id".to_owned(), "name".to_owned(), "email".to_owned()];
        let result = convert_attributes_to_get(&attrs);
        assert_eq!(result, "id, name, email");
    }

    #[test]
    fn test_should_return_none_for_missing_get_item() {
        let provider = setup_provider_with_table();
        let input = GetItemInput {
            table_name: "TestTable".to_owned(),
            key: HashMap::from([("pk".to_owned(), AttributeValue::S("nonexistent".to_owned()))]),
            ..Default::default()
        };
        let result = provider.handle_get_item(input).unwrap();
        assert!(result.item.is_none());
    }

    #[test]
    fn test_should_delete_table_with_deleting_status() {
        let provider = setup_provider_with_table();
        let input = DeleteTableInput {
            table_name: "TestTable".to_owned(),
        };
        let result = provider.handle_delete_table(input).unwrap();
        let desc = result.table_description.unwrap();
        assert_eq!(desc.table_status, Some(TableStatus::Deleting));
    }

    #[test]
    fn test_should_reject_invalid_return_values_for_put_item() {
        let provider = setup_provider_with_table();
        let input = PutItemInput {
            table_name: "TestTable".to_owned(),
            item: HashMap::from([("pk".to_owned(), AttributeValue::S("k1".to_owned()))]),
            return_values: Some(rustack_dynamodb_model::types::ReturnValue::AllNew),
            ..Default::default()
        };
        let result = provider.handle_put_item(input);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(err.code, DynamoDBErrorCode::ValidationException);
    }

    #[test]
    fn test_should_reject_invalid_return_values_for_delete_item() {
        let provider = setup_provider_with_table();
        let input = DeleteItemInput {
            table_name: "TestTable".to_owned(),
            key: HashMap::from([("pk".to_owned(), AttributeValue::S("k1".to_owned()))]),
            return_values: Some(rustack_dynamodb_model::types::ReturnValue::AllNew),
            ..Default::default()
        };
        let result = provider.handle_delete_item(input);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(err.code, DynamoDBErrorCode::ValidationException);
    }

    #[test]
    fn test_should_handle_update_table() {
        let provider = setup_provider_with_table();
        let input = UpdateTableInput {
            table_name: "TestTable".to_owned(),
            ..Default::default()
        };
        let result = provider.handle_update_table(input);
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.table_description.is_some());
    }

    #[test]
    fn test_should_reclaim_empty_partitions_on_delete() {
        let provider = setup_provider_with_table();
        for i in 0..50 {
            provider
                .handle_put_item(PutItemInput {
                    table_name: "TestTable".to_owned(),
                    item: HashMap::from([("pk".to_owned(), AttributeValue::S(format!("k{i}")))]),
                    ..Default::default()
                })
                .unwrap();
        }
        assert_eq!(provider.stats().total_partitions, 50);

        for i in 0..50 {
            provider
                .handle_delete_item(DeleteItemInput {
                    table_name: "TestTable".to_owned(),
                    key: HashMap::from([("pk".to_owned(), AttributeValue::S(format!("k{i}")))]),
                    ..Default::default()
                })
                .unwrap();
        }
        let stats = provider.stats();
        assert_eq!(stats.total_items, 0);
        assert_eq!(stats.total_partitions, 0);
    }

    #[derive(Debug, Default)]
    struct CaptureEmitter(std::sync::Mutex<Vec<ChangeEvent>>);
    impl StreamEmitter for CaptureEmitter {
        fn emit(&self, event: ChangeEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    #[derive(Debug)]
    struct StubLifecycle;
    impl StreamLifecycle for StubLifecycle {
        fn on_stream_enabled(
            &self,
            table_name: &str,
            _table_arn: &str,
            _key_schema: Vec<rustack_dynamodb_model::types::KeySchemaElement>,
            _stream_view_type: rustack_dynamodb_model::types::StreamViewType,
        ) -> String {
            format!("arn:aws:dynamodb:us-east-1:000000000000:table/{table_name}/stream/test")
        }
        fn on_stream_disabled(&self, _table_name: &str) {}
        fn on_table_deleted(&self, _table_name: &str) {}
        fn get_stream_arn(&self, table_name: &str) -> Option<String> {
            Some(format!(
                "arn:aws:dynamodb:us-east-1:000000000000:table/{table_name}/stream/test"
            ))
        }
        fn get_stream_label(&self, _table_name: &str) -> Option<String> {
            Some("test".to_owned())
        }
    }

    fn create_pk_table(provider: &RustackDynamoDB, name: &str) {
        provider
            .handle_create_table(CreateTableInput {
                table_name: name.to_owned(),
                attribute_definitions: vec![AttributeDefinition {
                    attribute_name: "pk".to_owned(),
                    attribute_type: ScalarAttributeType::S,
                }],
                key_schema: vec![rustack_dynamodb_model::types::KeySchemaElement {
                    attribute_name: "pk".to_owned(),
                    key_type: KeyType::Hash,
                }],
                billing_mode: Some(BillingMode::PayPerRequest),
                ..Default::default()
            })
            .unwrap();
    }

    #[test]
    fn test_should_reap_expired_ttl_items_and_emit_service_identity() {
        let emitter = Arc::new(CaptureEmitter::default());
        let mut provider = RustackDynamoDB::new(DynamoDBConfig::default());
        provider.set_emitter(Arc::clone(&emitter) as Arc<dyn StreamEmitter>);
        provider.set_lifecycle(Arc::new(StubLifecycle));
        create_pk_table(&provider, "TtlTable");

        // Enable Streams dynamically via UpdateTable.
        let upd = provider
            .handle_update_table(UpdateTableInput {
                table_name: "TtlTable".to_owned(),
                stream_specification: Some(rustack_dynamodb_model::types::StreamSpecification {
                    stream_enabled: true,
                    stream_view_type: Some(
                        rustack_dynamodb_model::types::StreamViewType::NewAndOldImages,
                    ),
                }),
                ..Default::default()
            })
            .unwrap();
        assert!(
            upd.table_description
                .as_ref()
                .and_then(|d| d.latest_stream_arn.as_deref())
                .is_some_and(|arn| arn.contains("TtlTable/stream/test"))
        );

        // Insert one already-expired item (ttl = 1) and one far-future item BEFORE enabling TTL.
        provider
            .handle_put_item(PutItemInput {
                table_name: "TtlTable".to_owned(),
                item: HashMap::from([
                    ("pk".to_owned(), AttributeValue::S("expired".to_owned())),
                    ("ttl".to_owned(), AttributeValue::N("1".to_owned())),
                ]),
                ..Default::default()
            })
            .unwrap();
        provider
            .handle_put_item(PutItemInput {
                table_name: "TtlTable".to_owned(),
                item: HashMap::from([
                    ("pk".to_owned(), AttributeValue::S("alive".to_owned())),
                    ("ttl".to_owned(), AttributeValue::N("9999999999".to_owned())),
                ]),
                ..Default::default()
            })
            .unwrap();

        // Enable TTL -> should backfill existing items into TTL index.
        provider
            .handle_update_time_to_live(UpdateTimeToLiveInput {
                table_name: "TtlTable".to_owned(),
                time_to_live_specification:
                    rustack_dynamodb_model::types::TimeToLiveSpecification {
                        attribute_name: "ttl".to_owned(),
                        enabled: true,
                    },
            })
            .unwrap();

        // In default AwsDelayed mode, expired item is still visible before reaping.
        let before = provider
            .handle_get_item(GetItemInput {
                table_name: "TtlTable".to_owned(),
                key: HashMap::from([("pk".to_owned(), AttributeValue::S("expired".to_owned()))]),
                ..Default::default()
            })
            .unwrap();
        assert!(before.item.is_some());

        // Trigger reaper sweep -> physically deletes expired item, reclaims empty partition,
        // and emits REMOVE with dynamodb.amazonaws.com userIdentity.
        let reaped = provider.reap_expired_ttl_items(100);
        assert_eq!(reaped, 1);

        let after = provider
            .handle_get_item(GetItemInput {
                table_name: "TtlTable".to_owned(),
                key: HashMap::from([("pk".to_owned(), AttributeValue::S("expired".to_owned()))]),
                ..Default::default()
            })
            .unwrap();
        assert!(after.item.is_none());

        let alive = provider
            .handle_get_item(GetItemInput {
                table_name: "TtlTable".to_owned(),
                key: HashMap::from([("pk".to_owned(), AttributeValue::S("alive".to_owned()))]),
                ..Default::default()
            })
            .unwrap();
        assert!(alive.item.is_some());

        let stats = provider.stats();
        assert_eq!(stats.total_items, 1);
        assert_eq!(stats.total_partitions, 1);

        let events = emitter.0.lock().unwrap();
        let remove = events
            .iter()
            .find(|e| e.event_name == ChangeEventName::Remove)
            .expect("TTL reap should emit REMOVE stream event");
        assert_eq!(
            remove.user_identity,
            Some(StreamUserIdentity::dynamodb_ttl())
        );
    }

    #[test]
    fn test_should_hide_expired_items_immediately_in_eager_ttl_mode() {
        let provider = RustackDynamoDB::new(DynamoDBConfig {
            ttl_mode: TtlMode::Eager,
            ..DynamoDBConfig::default()
        });
        provider
            .handle_create_table(CreateTableInput {
                table_name: "EagerTtl".to_owned(),
                attribute_definitions: vec![AttributeDefinition {
                    attribute_name: "pk".to_owned(),
                    attribute_type: ScalarAttributeType::S,
                }],
                key_schema: vec![rustack_dynamodb_model::types::KeySchemaElement {
                    attribute_name: "pk".to_owned(),
                    key_type: KeyType::Hash,
                }],
                billing_mode: Some(BillingMode::PayPerRequest),
                ..Default::default()
            })
            .unwrap();
        provider
            .handle_update_time_to_live(UpdateTimeToLiveInput {
                table_name: "EagerTtl".to_owned(),
                time_to_live_specification:
                    rustack_dynamodb_model::types::TimeToLiveSpecification {
                        attribute_name: "ttl".to_owned(),
                        enabled: true,
                    },
            })
            .unwrap();
        provider
            .handle_put_item(PutItemInput {
                table_name: "EagerTtl".to_owned(),
                item: HashMap::from([
                    ("pk".to_owned(), AttributeValue::S("gone".to_owned())),
                    ("ttl".to_owned(), AttributeValue::N("1".to_owned())),
                ]),
                ..Default::default()
            })
            .unwrap();

        let get = provider
            .handle_get_item(GetItemInput {
                table_name: "EagerTtl".to_owned(),
                key: HashMap::from([("pk".to_owned(), AttributeValue::S("gone".to_owned()))]),
                ..Default::default()
            })
            .unwrap();
        assert!(get.item.is_none());

        let scan = provider
            .handle_scan(ScanInput {
                table_name: "EagerTtl".to_owned(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(scan.count, 0);
    }

    #[test]
    fn test_should_serialize_concurrent_crossing_transactions_without_deadlock() {
        use rustack_dynamodb_model::types::TransactUpdate;

        let provider = Arc::new(RustackDynamoDB::new(DynamoDBConfig::default()));
        create_pk_table(&provider, "Ledger");
        for key in ["acct-a", "acct-b"] {
            provider
                .handle_put_item(PutItemInput {
                    table_name: "Ledger".to_owned(),
                    item: HashMap::from([
                        ("pk".to_owned(), AttributeValue::S(key.to_owned())),
                        ("bal".to_owned(), AttributeValue::N("1000".to_owned())),
                    ]),
                    ..Default::default()
                })
                .unwrap();
        }

        let mut handles = Vec::new();
        for worker in 0..8 {
            let p = Arc::clone(&provider);
            handles.push(std::thread::spawn(move || {
                // Half transfer A->B, half transfer B->A to stress crossing key-stripe lock order.
                let (from, to) = if worker % 2 == 0 {
                    ("acct-a", "acct-b")
                } else {
                    ("acct-b", "acct-a")
                };
                for _ in 0..25 {
                    let tx = TransactWriteItemsInput {
                        transact_items: vec![
                            TransactWriteItem {
                                condition_check: None,
                                put: None,
                                delete: None,
                                update: Some(TransactUpdate {
                                    table_name: "Ledger".to_owned(),
                                    key: HashMap::from([(
                                        "pk".to_owned(),
                                        AttributeValue::S(from.to_owned()),
                                    )]),
                                    update_expression: "SET bal = bal - :amt".to_owned(),
                                    condition_expression: None,
                                    expression_attribute_names: None,
                                    expression_attribute_values: Some(HashMap::from([(
                                        ":amt".to_owned(),
                                        AttributeValue::N("1".to_owned()),
                                    )])),
                                    return_values_on_condition_check_failure: None,
                                }),
                            },
                            TransactWriteItem {
                                condition_check: None,
                                put: None,
                                delete: None,
                                update: Some(TransactUpdate {
                                    table_name: "Ledger".to_owned(),
                                    key: HashMap::from([(
                                        "pk".to_owned(),
                                        AttributeValue::S(to.to_owned()),
                                    )]),
                                    update_expression: "SET bal = bal + :amt".to_owned(),
                                    condition_expression: None,
                                    expression_attribute_names: None,
                                    expression_attribute_values: Some(HashMap::from([(
                                        ":amt".to_owned(),
                                        AttributeValue::N("1".to_owned()),
                                    )])),
                                    return_values_on_condition_check_failure: None,
                                }),
                            },
                        ],
                        ..Default::default()
                    };
                    p.handle_transact_write_items(tx).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let get_bal = |key: &str| -> i64 {
            provider
                .handle_get_item(GetItemInput {
                    table_name: "Ledger".to_owned(),
                    key: HashMap::from([("pk".to_owned(), AttributeValue::S(key.to_owned()))]),
                    ..Default::default()
                })
                .unwrap()
                .item
                .unwrap()
                .get("bal")
                .and_then(AttributeValue::as_n)
                .unwrap()
                .parse()
                .unwrap()
        };
        assert_eq!(get_bal("acct-a") + get_bal("acct-b"), 2000);
    }

    #[test]
    fn test_should_report_accurate_consumed_capacity_across_operations() {
        use rustack_dynamodb_model::types::{ReturnConsumedCapacity, TransactPut};

        let provider = RustackDynamoDB::new(DynamoDBConfig::default());
        create_pk_table(&provider, "CostTable");

        // 2 KiB payload -> 3 WCU (pk + payload > 2048 bytes).
        let payload = "x".repeat(2048);
        let put = provider
            .handle_put_item(PutItemInput {
                table_name: "CostTable".to_owned(),
                item: HashMap::from([
                    ("pk".to_owned(), AttributeValue::S("k1".to_owned())),
                    ("blob".to_owned(), AttributeValue::S(payload)),
                ]),
                return_consumed_capacity: Some(ReturnConsumedCapacity::Total),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            put.consumed_capacity
                .as_ref()
                .and_then(|c| c.capacity_units),
            Some(3.0)
        );

        // Eventual GetItem of ~2 KiB -> 0.5 RCU; strong GetItem -> 1.0 RCU.
        let get_ev = provider
            .handle_get_item(GetItemInput {
                table_name: "CostTable".to_owned(),
                key: HashMap::from([("pk".to_owned(), AttributeValue::S("k1".to_owned()))]),
                consistent_read: Some(false),
                return_consumed_capacity: Some(ReturnConsumedCapacity::Total),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            get_ev
                .consumed_capacity
                .as_ref()
                .and_then(|c| c.capacity_units),
            Some(0.5)
        );

        let get_strong = provider
            .handle_get_item(GetItemInput {
                table_name: "CostTable".to_owned(),
                key: HashMap::from([("pk".to_owned(), AttributeValue::S("k1".to_owned()))]),
                consistent_read: Some(true),
                return_consumed_capacity: Some(ReturnConsumedCapacity::Total),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            get_strong
                .consumed_capacity
                .as_ref()
                .and_then(|c| c.capacity_units),
            Some(1.0)
        );

        // TransactWriteItems of a <= 1 KiB item -> 2.0 WCU.
        let tx = provider
            .handle_transact_write_items(TransactWriteItemsInput {
                transact_items: vec![TransactWriteItem {
                    condition_check: None,
                    put: Some(TransactPut {
                        table_name: "CostTable".to_owned(),
                        item: HashMap::from([(
                            "pk".to_owned(),
                            AttributeValue::S("k2".to_owned()),
                        )]),
                        condition_expression: None,
                        expression_attribute_names: None,
                        expression_attribute_values: None,
                        return_values_on_condition_check_failure: None,
                    }),
                    delete: None,
                    update: None,
                }],
                return_consumed_capacity: Some(ReturnConsumedCapacity::Total),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(tx.consumed_capacity.len(), 1);
        assert_eq!(tx.consumed_capacity[0].capacity_units, Some(2.0));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn test_should_support_sparse_gsi_lsi_projection_scan_and_update_table() {
        use rustack_dynamodb_model::types::{
            CreateGlobalSecondaryIndexAction, DeleteGlobalSecondaryIndexAction,
            GlobalSecondaryIndex, GlobalSecondaryIndexUpdate, KeySchemaElement,
            LocalSecondaryIndex, Projection, ProjectionType, ReturnConsumedCapacity,
        };

        let provider = RustackDynamoDB::new(DynamoDBConfig::default());
        provider
            .handle_create_table(CreateTableInput {
                table_name: "IndexedTable".to_owned(),
                attribute_definitions: vec![
                    AttributeDefinition {
                        attribute_name: "pk".to_owned(),
                        attribute_type: ScalarAttributeType::S,
                    },
                    AttributeDefinition {
                        attribute_name: "sk".to_owned(),
                        attribute_type: ScalarAttributeType::S,
                    },
                    AttributeDefinition {
                        attribute_name: "lsi_sk".to_owned(),
                        attribute_type: ScalarAttributeType::N,
                    },
                    AttributeDefinition {
                        attribute_name: "gsi_pk".to_owned(),
                        attribute_type: ScalarAttributeType::S,
                    },
                ],
                key_schema: vec![
                    KeySchemaElement {
                        attribute_name: "pk".to_owned(),
                        key_type: KeyType::Hash,
                    },
                    KeySchemaElement {
                        attribute_name: "sk".to_owned(),
                        key_type: KeyType::Range,
                    },
                ],
                local_secondary_indexes: vec![LocalSecondaryIndex {
                    index_name: "lsi-rank".to_owned(),
                    key_schema: vec![
                        KeySchemaElement {
                            attribute_name: "pk".to_owned(),
                            key_type: KeyType::Hash,
                        },
                        KeySchemaElement {
                            attribute_name: "lsi_sk".to_owned(),
                            key_type: KeyType::Range,
                        },
                    ],
                    projection: Projection {
                        projection_type: Some(ProjectionType::All),
                        non_key_attributes: Vec::new(),
                    },
                }],
                global_secondary_indexes: vec![GlobalSecondaryIndex {
                    index_name: "gsi-keys-only".to_owned(),
                    key_schema: vec![KeySchemaElement {
                        attribute_name: "gsi_pk".to_owned(),
                        key_type: KeyType::Hash,
                    }],
                    projection: Projection {
                        projection_type: Some(ProjectionType::KeysOnly),
                        non_key_attributes: Vec::new(),
                    },
                    provisioned_throughput: None,
                }],
                billing_mode: Some(BillingMode::PayPerRequest),
                ..Default::default()
            })
            .unwrap();

        // Item 1 has both LSI and GSI keys; Item 2 has neither (sparse).
        provider
            .handle_put_item(PutItemInput {
                table_name: "IndexedTable".to_owned(),
                item: HashMap::from([
                    ("pk".to_owned(), AttributeValue::S("u1".to_owned())),
                    ("sk".to_owned(), AttributeValue::S("a".to_owned())),
                    ("lsi_sk".to_owned(), AttributeValue::N("10".to_owned())),
                    ("gsi_pk".to_owned(), AttributeValue::S("active".to_owned())),
                    ("secret".to_owned(), AttributeValue::S("hidden".to_owned())),
                ]),
                return_consumed_capacity: Some(ReturnConsumedCapacity::Indexes),
                ..Default::default()
            })
            .unwrap();
        provider
            .handle_put_item(PutItemInput {
                table_name: "IndexedTable".to_owned(),
                item: HashMap::from([
                    ("pk".to_owned(), AttributeValue::S("u1".to_owned())),
                    ("sk".to_owned(), AttributeValue::S("b".to_owned())),
                ]),
                ..Default::default()
            })
            .unwrap();

        // Query LSI with ConsistentRead = true (allowed on LSI!).
        let lsi_q = provider
            .handle_query(QueryInput {
                table_name: "IndexedTable".to_owned(),
                index_name: Some("lsi-rank".to_owned()),
                consistent_read: Some(true),
                key_condition_expression: Some("pk = :pk AND lsi_sk >= :n".to_owned()),
                expression_attribute_values: HashMap::from([
                    (":pk".to_owned(), AttributeValue::S("u1".to_owned())),
                    (":n".to_owned(), AttributeValue::N("5".to_owned())),
                ]),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(lsi_q.count, 1);

        // Query GSI with ConsistentRead = true -> ValidationException.
        assert!(
            provider
                .handle_query(QueryInput {
                    table_name: "IndexedTable".to_owned(),
                    index_name: Some("gsi-keys-only".to_owned()),
                    consistent_read: Some(true),
                    key_condition_expression: Some("gsi_pk = :g".to_owned()),
                    expression_attribute_values: HashMap::from([(
                        ":g".to_owned(),
                        AttributeValue::S("active".to_owned()),
                    )]),
                    ..Default::default()
                })
                .is_err()
        );

        // Query GSI with Select=ALL_PROJECTED_ATTRIBUTES strips non-key `secret`.
        let gsi_q = provider
            .handle_query(QueryInput {
                table_name: "IndexedTable".to_owned(),
                index_name: Some("gsi-keys-only".to_owned()),
                select: Some(Select::AllProjectedAttributes),
                key_condition_expression: Some("gsi_pk = :g".to_owned()),
                expression_attribute_values: HashMap::from([(
                    ":g".to_owned(),
                    AttributeValue::S("active".to_owned()),
                )]),
                ..Default::default()
            })
            .unwrap();
        let gsi_items = gsi_q.items.unwrap();
        assert_eq!(gsi_items.len(), 1);
        assert!(!gsi_items[0].contains_key("secret"));
        assert!(gsi_items[0].contains_key("gsi_pk"));

        // Scan(IndexName) returns only sparse items present in the GSI.
        let gsi_scan = provider
            .handle_scan(ScanInput {
                table_name: "IndexedTable".to_owned(),
                index_name: Some("gsi-keys-only".to_owned()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(gsi_scan.count, 1);

        // Dynamically add a new GSI via UpdateTable -> backfills existing items, then delete it.
        provider
            .handle_update_table(UpdateTableInput {
                table_name: "IndexedTable".to_owned(),
                attribute_definitions: vec![AttributeDefinition {
                    attribute_name: "secret".to_owned(),
                    attribute_type: ScalarAttributeType::S,
                }],
                global_secondary_index_updates: vec![GlobalSecondaryIndexUpdate {
                    create: Some(CreateGlobalSecondaryIndexAction {
                        index_name: "gsi-dynamic".to_owned(),
                        key_schema: vec![KeySchemaElement {
                            attribute_name: "secret".to_owned(),
                            key_type: KeyType::Hash,
                        }],
                        projection: Projection {
                            projection_type: Some(ProjectionType::All),
                            non_key_attributes: Vec::new(),
                        },
                        provisioned_throughput: None,
                    }),
                    delete: None,
                    update: None,
                }],
                ..Default::default()
            })
            .unwrap();

        let dyn_q = provider
            .handle_query(QueryInput {
                table_name: "IndexedTable".to_owned(),
                index_name: Some("gsi-dynamic".to_owned()),
                key_condition_expression: Some("secret = :s".to_owned()),
                expression_attribute_values: HashMap::from([(
                    ":s".to_owned(),
                    AttributeValue::S("hidden".to_owned()),
                )]),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(dyn_q.count, 1);

        provider
            .handle_update_table(UpdateTableInput {
                table_name: "IndexedTable".to_owned(),
                global_secondary_index_updates: vec![GlobalSecondaryIndexUpdate {
                    create: None,
                    delete: Some(DeleteGlobalSecondaryIndexAction {
                        index_name: "gsi-dynamic".to_owned(),
                    }),
                    update: None,
                }],
                ..Default::default()
            })
            .unwrap();
        assert!(
            provider
                .handle_query(QueryInput {
                    table_name: "IndexedTable".to_owned(),
                    index_name: Some("gsi-dynamic".to_owned()),
                    key_condition_expression: Some("secret = :s".to_owned()),
                    expression_attribute_values: HashMap::from([(
                        ":s".to_owned(),
                        AttributeValue::S("hidden".to_owned()),
                    )]),
                    ..Default::default()
                })
                .is_err()
        );
    }

    #[test]
    fn test_should_compute_update_return_values_updated_old() {
        let key_schema = KeySchema {
            partition_key: KeyAttribute {
                name: "pk".to_owned(),
                attr_type: ScalarAttributeType::S,
            },
            sort_key: None,
        };
        let old = HashMap::from([
            ("pk".to_owned(), AttributeValue::S("k1".to_owned())),
            ("name".to_owned(), AttributeValue::S("Alice".to_owned())),
            ("age".to_owned(), AttributeValue::N("30".to_owned())),
        ]);
        let new = HashMap::from([
            ("pk".to_owned(), AttributeValue::S("k1".to_owned())),
            ("name".to_owned(), AttributeValue::S("Bob".to_owned())),
            ("age".to_owned(), AttributeValue::N("30".to_owned())),
            (
                "email".to_owned(),
                AttributeValue::S("bob@example.com".to_owned()),
            ),
        ]);
        // Simulate: SET name = :val1, email = :val2
        let update = parse_update("SET #n = :val1, email = :val2").unwrap();
        let names = HashMap::from([("#n".to_owned(), "name".to_owned())]);
        let changed = compute_update_return_values(
            Some(&ReturnValue::UpdatedOld),
            Some(&old),
            &new,
            &key_schema,
            Some(&update),
            &names,
        );
        // "name" was targeted by SET: old was Alice, so it should be in result.
        assert_eq!(
            changed.get("name"),
            Some(&AttributeValue::S("Alice".to_owned()))
        );
        // "email" was targeted by SET but didn't exist in old, so not in
        // UPDATED_OLD result.
        assert!(!changed.contains_key("email"));
        // "pk" is not targeted by the update expression.
        assert!(!changed.contains_key("pk"));
        // "age" is not targeted by the update expression.
        assert!(!changed.contains_key("age"));
    }

    #[test]
    fn test_should_compute_update_return_values_updated_new() {
        let key_schema = KeySchema {
            partition_key: KeyAttribute {
                name: "pk".to_owned(),
                attr_type: ScalarAttributeType::S,
            },
            sort_key: None,
        };
        let old = HashMap::from([
            ("pk".to_owned(), AttributeValue::S("k1".to_owned())),
            ("name".to_owned(), AttributeValue::S("Alice".to_owned())),
        ]);
        let new = HashMap::from([
            ("pk".to_owned(), AttributeValue::S("k1".to_owned())),
            ("name".to_owned(), AttributeValue::S("Bob".to_owned())),
            (
                "email".to_owned(),
                AttributeValue::S("bob@example.com".to_owned()),
            ),
        ]);
        // Simulate: SET name = :val1, email = :val2
        let update = parse_update("SET #n = :val1, email = :val2").unwrap();
        let names = HashMap::from([("#n".to_owned(), "name".to_owned())]);
        let changed = compute_update_return_values(
            Some(&ReturnValue::UpdatedNew),
            Some(&old),
            &new,
            &key_schema,
            Some(&update),
            &names,
        );
        // "name" was targeted by SET: new value is Bob.
        assert_eq!(
            changed.get("name"),
            Some(&AttributeValue::S("Bob".to_owned()))
        );
        // "email" was targeted by SET: new value in the new item.
        assert_eq!(
            changed.get("email"),
            Some(&AttributeValue::S("bob@example.com".to_owned()))
        );
        // "pk" is not targeted by the update expression.
        assert!(!changed.contains_key("pk"));
    }

    #[test]
    fn test_should_compute_update_return_values_nested_paths() {
        let key_schema = KeySchema {
            partition_key: KeyAttribute {
                name: "pk".to_owned(),
                attr_type: ScalarAttributeType::S,
            },
            sort_key: None,
        };
        let old = HashMap::from([
            ("pk".to_owned(), AttributeValue::S("k1".to_owned())),
            (
                "a".to_owned(),
                AttributeValue::M(HashMap::from([
                    ("b".to_owned(), AttributeValue::S("dog".to_owned())),
                    (
                        "c".to_owned(),
                        AttributeValue::L(vec![
                            AttributeValue::N("1".to_owned()),
                            AttributeValue::N("2".to_owned()),
                            AttributeValue::N("3".to_owned()),
                        ]),
                    ),
                ])),
            ),
        ]);
        let new = HashMap::from([
            ("pk".to_owned(), AttributeValue::S("k1".to_owned())),
            (
                "a".to_owned(),
                AttributeValue::M(HashMap::from([
                    ("b".to_owned(), AttributeValue::S("hi".to_owned())),
                    (
                        "c".to_owned(),
                        AttributeValue::L(vec![
                            AttributeValue::N("1".to_owned()),
                            AttributeValue::N("2".to_owned()),
                            AttributeValue::N("3".to_owned()),
                        ]),
                    ),
                ])),
            ),
        ]);
        // Simulate: SET a.b = :val
        let update = parse_update("SET a.b = :val").unwrap();
        let names = HashMap::new();
        let changed = compute_update_return_values(
            Some(&ReturnValue::UpdatedOld),
            Some(&old),
            &new,
            &key_schema,
            Some(&update),
            &names,
        );
        // Should return only the nested path a.b, not the entire a attribute.
        assert_eq!(
            changed,
            HashMap::from([(
                "a".to_owned(),
                AttributeValue::M(HashMap::from([(
                    "b".to_owned(),
                    AttributeValue::S("dog".to_owned()),
                )])),
            )])
        );

        // Test UPDATED_NEW for the same scenario.
        let changed = compute_update_return_values(
            Some(&ReturnValue::UpdatedNew),
            Some(&old),
            &new,
            &key_schema,
            Some(&update),
            &names,
        );
        assert_eq!(
            changed,
            HashMap::from([(
                "a".to_owned(),
                AttributeValue::M(HashMap::from([(
                    "b".to_owned(),
                    AttributeValue::S("hi".to_owned()),
                )])),
            )])
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn test_should_return_unprocessed_items_and_keys_on_partial_batch_fault() {
        use rustack_core::faults::{FaultAction, FaultRuleSpec};
        use rustack_dynamodb_model::types::{KeySchemaElement, PutRequest};

        let faults = Arc::new(FaultRegistry::new(true));
        let mut ddb = RustackDynamoDB::new(DynamoDBConfig::default());
        ddb.set_faults(Arc::clone(&faults));

        ddb.handle_create_table(CreateTableInput {
            table_name: "batch-faults".to_owned(),
            attribute_definitions: vec![AttributeDefinition {
                attribute_name: "pk".to_owned(),
                attribute_type: ScalarAttributeType::S,
            }],
            key_schema: vec![KeySchemaElement {
                attribute_name: "pk".to_owned(),
                key_type: KeyType::Hash,
            }],
            billing_mode: Some(BillingMode::PayPerRequest),
            ..Default::default()
        })
        .unwrap();

        faults
            .add_rule(FaultRuleSpec {
                service: "dynamodb".to_owned(),
                operation: Some("BatchWriteItem".to_owned()),
                resource: Some("batch-faults".to_owned()),
                key_prefix: None,
                region: None,
                az: None,
                after: 0,
                count: Some(1),
                probability: None,
                start_after_ms: None,
                duration_ms: None,
                phase: rustack_core::faults::FaultPhase::PreExecution,
                waveform: None,
                action: FaultAction::PartialBatch {
                    unprocessed_count: 2,
                },
            })
            .unwrap();

        let writes: Vec<WriteRequest> = (0..5)
            .map(|i| WriteRequest {
                put_request: Some(PutRequest {
                    item: HashMap::from([("pk".to_owned(), AttributeValue::S(format!("k{i}")))]),
                }),
                delete_request: None,
            })
            .collect();
        let write_out = ddb
            .handle_batch_write_item(BatchWriteItemInput {
                request_items: HashMap::from([("batch-faults".to_owned(), writes)]),
                ..Default::default()
            })
            .unwrap();
        let unprocessed = write_out
            .unprocessed_items
            .get("batch-faults")
            .expect("expected 2 unprocessed items");
        assert_eq!(unprocessed.len(), 2);

        // Retrying the unprocessed items succeeds with empty UnprocessedItems.
        let retry_out = ddb
            .handle_batch_write_item(BatchWriteItemInput {
                request_items: write_out.unprocessed_items,
                ..Default::default()
            })
            .unwrap();
        assert!(retry_out.unprocessed_items.is_empty());

        // Inject PartialBatch on BatchGetItem (leave 1 of 3 keys unprocessed).
        faults
            .add_rule(FaultRuleSpec {
                service: "dynamodb".to_owned(),
                operation: Some("BatchGetItem".to_owned()),
                resource: Some("batch-faults".to_owned()),
                key_prefix: None,
                region: None,
                az: None,
                after: 0,
                count: Some(1),
                probability: None,
                start_after_ms: None,
                duration_ms: None,
                phase: rustack_core::faults::FaultPhase::PreExecution,
                waveform: None,
                action: FaultAction::PartialBatch {
                    unprocessed_count: 1,
                },
            })
            .unwrap();

        let keys: Vec<HashMap<String, AttributeValue>> = (0..3)
            .map(|i| HashMap::from([("pk".to_owned(), AttributeValue::S(format!("k{i}")))]))
            .collect();
        let get_out = ddb
            .handle_batch_get_item(BatchGetItemInput {
                request_items: HashMap::from([(
                    "batch-faults".to_owned(),
                    KeysAndAttributes {
                        attributes_to_get: Vec::new(),
                        consistent_read: Some(true),
                        expression_attribute_names: None,
                        keys,
                        projection_expression: None,
                    },
                )]),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(get_out.responses["batch-faults"].len(), 2);
        let unproc_keys = get_out
            .unprocessed_keys
            .get("batch-faults")
            .expect("expected 1 unprocessed key");
        assert_eq!(unproc_keys.keys.len(), 1);
        assert_eq!(unproc_keys.consistent_read, Some(true));
    }

    static SIM_CLOCK_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    #[allow(clippy::too_many_lines)]
    fn test_should_enforce_per_partition_physics_and_eventual_consistency_lag() {
        use rustack_core::physics::{PhysicsConfig, PhysicsEngine, PhysicsProfile};

        let _clock_guard = SIM_CLOCK_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        rustack_core::clock::global().reset();

        let mut cfg = PhysicsConfig::for_profile(PhysicsProfile::AwsRealistic);
        cfg.ddb_partition_wcu_per_sec = 2.0;
        cfg.ddb_burst_seconds = 1.0;
        cfg.ddb_eventual_consistency_ms = 5_000;
        let physics = Arc::new(PhysicsEngine::new(cfg, 123));

        let mut ddb = RustackDynamoDB::new(DynamoDBConfig::default());
        ddb.set_physics(Arc::clone(&physics));
        ddb.handle_create_table(CreateTableInput {
            table_name: "phys-tbl".to_owned(),
            billing_mode: Some(BillingMode::PayPerRequest),
            attribute_definitions: vec![AttributeDefinition {
                attribute_name: "pk".to_owned(),
                attribute_type: ScalarAttributeType::S,
            }],
            key_schema: vec![KeySchemaElement {
                attribute_name: "pk".to_owned(),
                key_type: KeyType::Hash,
            }],
            ..Default::default()
        })
        .unwrap();

        // Freeze virtual clock to test deterministic lag window + hot partition throttling.
        let clock = rustack_core::clock::global();
        clock.freeze_at(None);

        // First write to pk="hot" (v1) succeeds.
        ddb.handle_put_item(PutItemInput {
            table_name: "phys-tbl".to_owned(),
            item: HashMap::from([
                ("pk".to_owned(), AttributeValue::S("hot".to_owned())),
                ("v".to_owned(), AttributeValue::S("v1".to_owned())),
            ]),
            ..Default::default()
        })
        .unwrap();

        // Eventual read inside 5s lag window returns None (item didn't exist before v1).
        let stale_get = ddb
            .handle_get_item(GetItemInput {
                table_name: "phys-tbl".to_owned(),
                key: HashMap::from([("pk".to_owned(), AttributeValue::S("hot".to_owned()))]),
                consistent_read: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert!(stale_get.item.is_none());
        assert!(physics.stale_reads_total() >= 1);

        // Strongly consistent read immediately observes v1.
        let strong_get = ddb
            .handle_get_item(GetItemInput {
                table_name: "phys-tbl".to_owned(),
                key: HashMap::from([("pk".to_owned(), AttributeValue::S("hot".to_owned()))]),
                consistent_read: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            strong_get.item.as_ref().and_then(|i| i.get("v")),
            Some(&AttributeValue::S("v1".to_owned()))
        );

        // Second write to pk="hot" (v2) consumes 2nd WCU token; 3rd write throttles ONLY "hot".
        ddb.handle_put_item(PutItemInput {
            table_name: "phys-tbl".to_owned(),
            item: HashMap::from([
                ("pk".to_owned(), AttributeValue::S("hot".to_owned())),
                ("v".to_owned(), AttributeValue::S("v2".to_owned())),
            ]),
            ..Default::default()
        })
        .unwrap();
        let throttled = ddb.handle_put_item(PutItemInput {
            table_name: "phys-tbl".to_owned(),
            item: HashMap::from([
                ("pk".to_owned(), AttributeValue::S("hot".to_owned())),
                ("v".to_owned(), AttributeValue::S("v3".to_owned())),
            ]),
            ..Default::default()
        });
        assert!(throttled.is_err());

        // Cold partition "cold" is completely unaffected by "hot" throttling!
        ddb.handle_put_item(PutItemInput {
            table_name: "phys-tbl".to_owned(),
            item: HashMap::from([
                ("pk".to_owned(), AttributeValue::S("cold".to_owned())),
                ("v".to_owned(), AttributeValue::S("ok".to_owned())),
            ]),
            ..Default::default()
        })
        .unwrap();

        // Advance virtual clock past 5s lag window -> eventual read now sees v2!
        clock.advance_millis(6_000);
        let caught_up = ddb
            .handle_get_item(GetItemInput {
                table_name: "phys-tbl".to_owned(),
                key: HashMap::from([("pk".to_owned(), AttributeValue::S("hot".to_owned()))]),
                consistent_read: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            caught_up.item.as_ref().and_then(|i| i.get("v")),
            Some(&AttributeValue::S("v2".to_owned()))
        );

        // Clean up global physics/clock state for sibling tests.
        physics.set_config(PhysicsConfig::for_profile(PhysicsProfile::Instant));
        clock.reset();
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn test_should_return_unprocessed_items_and_query_scan_stale_reads() {
        use rustack_core::physics::{PhysicsConfig, PhysicsEngine, PhysicsProfile};

        let _clock_guard = SIM_CLOCK_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let clock = rustack_core::clock::global();
        clock.reset();
        let mut cfg = PhysicsConfig::for_profile(PhysicsProfile::AwsRealistic);
        cfg.ddb_partition_wcu_per_sec = 2.0;
        cfg.ddb_partition_rcu_per_sec = 100.0;
        cfg.ddb_burst_seconds = 1.0;
        cfg.ddb_eventual_consistency_ms = 5_000;
        let physics = Arc::new(PhysicsEngine::new(cfg, 42));

        let mut ddb = RustackDynamoDB::new(DynamoDBConfig::default());
        ddb.set_physics(Arc::clone(&physics));
        ddb.handle_create_table(CreateTableInput {
            table_name: "batch-phys".to_owned(),
            key_schema: vec![
                KeySchemaElement {
                    attribute_name: "pk".to_owned(),
                    key_type: KeyType::Hash,
                },
                KeySchemaElement {
                    attribute_name: "sk".to_owned(),
                    key_type: KeyType::Range,
                },
            ],
            attribute_definitions: vec![
                AttributeDefinition {
                    attribute_name: "pk".to_owned(),
                    attribute_type: ScalarAttributeType::S,
                },
                AttributeDefinition {
                    attribute_name: "sk".to_owned(),
                    attribute_type: ScalarAttributeType::S,
                },
            ],
            billing_mode: Some(BillingMode::PayPerRequest),
            ..Default::default()
        })
        .unwrap();

        // BatchWriteItem with 4 puts on the SAME hot partition pk="hot" with 2 WCU budget:
        // 2 items succeed and 2 items must be returned in UnprocessedItems!
        let mut requests = Vec::new();
        for i in 0..4 {
            requests.push(WriteRequest {
                put_request: Some(PutRequest {
                    item: HashMap::from([
                        ("pk".to_owned(), AttributeValue::S("hot".to_owned())),
                        ("sk".to_owned(), AttributeValue::S(format!("k{i}"))),
                        ("v".to_owned(), AttributeValue::S(format!("val{i}"))),
                    ]),
                }),
                delete_request: None,
            });
        }
        let batch_out = ddb
            .handle_batch_write_item(BatchWriteItemInput {
                request_items: HashMap::from([("batch-phys".to_owned(), requests)]),
                ..Default::default()
            })
            .unwrap();
        let unproc = batch_out
            .unprocessed_items
            .get("batch-phys")
            .map_or(0, Vec::len);
        assert_eq!(
            unproc, 2,
            "hot-partition BatchWriteItem must return throttled writes in UnprocessedItems"
        );

        // Eventual Query & Scan within 5s lag window see stale empty previous revision;
        // Strong Query sees the 2 committed items immediately.
        let eventual_q = ddb
            .handle_query(QueryInput {
                table_name: "batch-phys".to_owned(),
                key_condition_expression: Some("pk = :p".to_owned()),
                expression_attribute_values: HashMap::from([(
                    ":p".to_owned(),
                    AttributeValue::S("hot".to_owned()),
                )]),
                consistent_read: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(eventual_q.count, 0);

        let strong_q = ddb
            .handle_query(QueryInput {
                table_name: "batch-phys".to_owned(),
                key_condition_expression: Some("pk = :p".to_owned()),
                expression_attribute_values: HashMap::from([(
                    ":p".to_owned(),
                    AttributeValue::S("hot".to_owned()),
                )]),
                consistent_read: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(strong_q.count, 2);

        let eventual_scan = ddb
            .handle_scan(ScanInput {
                table_name: "batch-phys".to_owned(),
                consistent_read: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(eventual_scan.count, 0);

        // Advance SimClock past lag window -> eventual Scan now sees both items!
        clock.advance_millis(6_000);
        let caught_up_scan = ddb
            .handle_scan(ScanInput {
                table_name: "batch-phys".to_owned(),
                consistent_read: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(caught_up_scan.count, 2);

        physics.set_config(PhysicsConfig::for_profile(PhysicsProfile::Instant));
        clock.reset();
    }

    #[test]
    fn test_should_pushdown_filter_projection_and_select_count_on_query_and_scan() {
        let ddb = RustackDynamoDB::new(DynamoDBConfig::default());
        ddb.handle_create_table(CreateTableInput {
            table_name: "pushdown-tbl".to_owned(),
            key_schema: vec![
                KeySchemaElement {
                    attribute_name: "pk".to_owned(),
                    key_type: KeyType::Hash,
                },
                KeySchemaElement {
                    attribute_name: "sk".to_owned(),
                    key_type: KeyType::Range,
                },
            ],
            attribute_definitions: vec![
                AttributeDefinition {
                    attribute_name: "pk".to_owned(),
                    attribute_type: ScalarAttributeType::S,
                },
                AttributeDefinition {
                    attribute_name: "sk".to_owned(),
                    attribute_type: ScalarAttributeType::N,
                },
            ],
            billing_mode: Some(BillingMode::PayPerRequest),
            ..Default::default()
        })
        .unwrap();

        for i in 0..10 {
            ddb.handle_put_item(PutItemInput {
                table_name: "pushdown-tbl".to_owned(),
                item: HashMap::from([
                    ("pk".to_owned(), AttributeValue::S("p1".to_owned())),
                    ("sk".to_owned(), AttributeValue::N(i.to_string())),
                    (
                        "status".to_owned(),
                        AttributeValue::S(if i % 2 == 0 { "OPEN" } else { "CLOSED" }.to_owned()),
                    ),
                    ("heavy".to_owned(), AttributeValue::S("x".repeat(2048))),
                ]),
                ..Default::default()
            })
            .unwrap();
        }

        // Query with FilterExpression + ProjectionExpression returns only projected fields.
        let q = ddb
            .handle_query(QueryInput {
                table_name: "pushdown-tbl".to_owned(),
                key_condition_expression: Some("pk = :p".to_owned()),
                filter_expression: Some("#st = :open".to_owned()),
                projection_expression: Some("sk, #st".to_owned()),
                expression_attribute_names: HashMap::from([(
                    "#st".to_owned(),
                    "status".to_owned(),
                )]),
                expression_attribute_values: HashMap::from([
                    (":p".to_owned(), AttributeValue::S("p1".to_owned())),
                    (":open".to_owned(), AttributeValue::S("OPEN".to_owned())),
                ]),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(q.scanned_count, 10);
        assert_eq!(q.count, 5);
        let items = q.items.unwrap();
        assert_eq!(items.len(), 5);
        assert!(
            items
                .iter()
                .all(|it| !it.contains_key("heavy") && it.contains_key("status"))
        );

        // Scan with Select=COUNT + FilterExpression returns Count=5, ScannedCount=10, Items=None.
        let s = ddb
            .handle_scan(ScanInput {
                table_name: "pushdown-tbl".to_owned(),
                filter_expression: Some("#st = :open".to_owned()),
                select: Some(Select::Count),
                expression_attribute_names: HashMap::from([(
                    "#st".to_owned(),
                    "status".to_owned(),
                )]),
                expression_attribute_values: HashMap::from([(
                    ":open".to_owned(),
                    AttributeValue::S("OPEN".to_owned()),
                )]),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(s.scanned_count, 10);
        assert_eq!(s.count, 5);
        assert!(s.items.is_none());
    }

    #[test]
    fn test_should_enforce_gsi_eventual_consistency_lag() {
        use rustack_core::physics::{PhysicsConfig, PhysicsEngine, PhysicsProfile};
        use rustack_dynamodb_model::types::{GlobalSecondaryIndex, Projection, ProjectionType};

        let _clock_guard = SIM_CLOCK_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let clock = rustack_core::clock::global();
        clock.reset();
        let mut cfg = PhysicsConfig::for_profile(PhysicsProfile::AwsRealistic);
        cfg.ddb_eventual_consistency_ms = 5_000;
        let physics = Arc::new(PhysicsEngine::new(cfg, 99));

        let mut ddb = RustackDynamoDB::new(DynamoDBConfig::default());
        ddb.set_physics(Arc::clone(&physics));
        ddb.handle_create_table(CreateTableInput {
            table_name: "gsi-lag".to_owned(),
            key_schema: vec![KeySchemaElement {
                attribute_name: "pk".to_owned(),
                key_type: KeyType::Hash,
            }],
            attribute_definitions: vec![
                AttributeDefinition {
                    attribute_name: "pk".to_owned(),
                    attribute_type: ScalarAttributeType::S,
                },
                AttributeDefinition {
                    attribute_name: "gsi_pk".to_owned(),
                    attribute_type: ScalarAttributeType::S,
                },
            ],
            global_secondary_indexes: vec![GlobalSecondaryIndex {
                index_name: "by_gsi".to_owned(),
                key_schema: vec![KeySchemaElement {
                    attribute_name: "gsi_pk".to_owned(),
                    key_type: KeyType::Hash,
                }],
                projection: Projection {
                    projection_type: Some(ProjectionType::All),
                    non_key_attributes: Vec::new(),
                },
                provisioned_throughput: None,
            }],
            billing_mode: Some(BillingMode::PayPerRequest),
            ..Default::default()
        })
        .unwrap();

        ddb.handle_put_item(PutItemInput {
            table_name: "gsi-lag".to_owned(),
            item: HashMap::from([
                ("pk".to_owned(), AttributeValue::S("id-1".to_owned())),
                (
                    "gsi_pk".to_owned(),
                    AttributeValue::S("tenant-a".to_owned()),
                ),
                ("v".to_owned(), AttributeValue::S("fresh".to_owned())),
            ]),
            ..Default::default()
        })
        .unwrap();

        // Immediately querying GSI within the 5s lag window sees stale empty previous revision!
        let stale_q = ddb
            .handle_query(QueryInput {
                table_name: "gsi-lag".to_owned(),
                index_name: Some("by_gsi".to_owned()),
                key_condition_expression: Some("gsi_pk = :g".to_owned()),
                expression_attribute_values: HashMap::from([(
                    ":g".to_owned(),
                    AttributeValue::S("tenant-a".to_owned()),
                )]),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(stale_q.count, 0);
        assert!(physics.stale_reads_total() >= 1);

        // After advancing SimClock past lag window, GSI catches up and returns the item!
        clock.advance_millis(6_000);
        let fresh_q = ddb
            .handle_query(QueryInput {
                table_name: "gsi-lag".to_owned(),
                index_name: Some("by_gsi".to_owned()),
                key_condition_expression: Some("gsi_pk = :g".to_owned()),
                expression_attribute_values: HashMap::from([(
                    ":g".to_owned(),
                    AttributeValue::S("tenant-a".to_owned()),
                )]),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(fresh_q.count, 1);

        physics.set_config(PhysicsConfig::for_profile(PhysicsProfile::Instant));
        clock.reset();
    }

    #[derive(Debug, Clone)]
    enum DdbModelOp {
        Put(u8, u16),
        PutIfNotExists(u8, u16),
        Get(u8),
        Delete(u8),
        TransactPutWithCheck {
            put_k: u8,
            put_v: u16,
            check_k: u8,
            require_exists: bool,
        },
    }

    fn ddb_op_strategy() -> impl proptest::strategy::Strategy<Value = DdbModelOp> {
        use proptest::prelude::*;
        prop_oneof![
            (0u8..4, 0u16..1000).prop_map(|(k, v)| DdbModelOp::Put(k, v)),
            (0u8..4, 0u16..1000).prop_map(|(k, v)| DdbModelOp::PutIfNotExists(k, v)),
            (0u8..4).prop_map(DdbModelOp::Get),
            (0u8..4).prop_map(DdbModelOp::Delete),
            (0u8..4, 0u16..1000, 0u8..4, any::<bool>()).prop_map(
                |(put_k, put_v, check_k, require_exists)| DdbModelOp::TransactPutWithCheck {
                    put_k,
                    put_v,
                    check_k,
                    require_exists,
                }
            ),
        ]
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(32))]

        #[test]
        fn test_should_match_reference_model_under_random_item_and_tx_sequences(
            ops in proptest::collection::vec(ddb_op_strategy(), 1..30)
        ) {
            let ddb = RustackDynamoDB::new(DynamoDBConfig::default());
            ddb.handle_create_table(CreateTableInput {
                table_name: "prop-tbl".to_owned(),
                key_schema: vec![KeySchemaElement {
                    attribute_name: "pk".to_owned(),
                    key_type: KeyType::Hash,
                }],
                attribute_definitions: vec![AttributeDefinition {
                    attribute_name: "pk".to_owned(),
                    attribute_type: ScalarAttributeType::S,
                }],
                billing_mode: Some(BillingMode::PayPerRequest),
                ..Default::default()
            })
            .unwrap();

            let mut model: std::collections::BTreeMap<String, String> =
                std::collections::BTreeMap::new();

            for op in ops {
                match op {
                    DdbModelOp::Put(k, v) => {
                        let pk = format!("pk-{k}");
                        let val = format!("v-{v}");
                        ddb.handle_put_item(PutItemInput {
                            table_name: "prop-tbl".to_owned(),
                            item: HashMap::from([
                                ("pk".to_owned(), AttributeValue::S(pk.clone())),
                                ("val".to_owned(), AttributeValue::S(val.clone())),
                            ]),
                            ..Default::default()
                        })
                        .unwrap();
                        model.insert(pk, val);
                    }
                    DdbModelOp::PutIfNotExists(k, v) => {
                        let pk = format!("pk-{k}");
                        let val = format!("v-{v}");
                        let res = ddb.handle_put_item(PutItemInput {
                            table_name: "prop-tbl".to_owned(),
                            item: HashMap::from([
                                ("pk".to_owned(), AttributeValue::S(pk.clone())),
                                ("val".to_owned(), AttributeValue::S(val.clone())),
                            ]),
                            condition_expression: Some("attribute_not_exists(pk)".to_owned()),
                            ..Default::default()
                        });
                        if let std::collections::btree_map::Entry::Vacant(e) = model.entry(pk) {
                            res.unwrap();
                            e.insert(val);
                        } else {
                            assert!(res.is_err());
                        }
                    }
                    DdbModelOp::Get(k) => {
                        let pk = format!("pk-{k}");
                        let out = ddb
                            .handle_get_item(GetItemInput {
                                table_name: "prop-tbl".to_owned(),
                                key: HashMap::from([(
                                    "pk".to_owned(),
                                    AttributeValue::S(pk.clone()),
                                )]),
                                ..Default::default()
                            })
                            .unwrap();
                        let got = out.item.and_then(|m| match m.get("val") {
                            Some(AttributeValue::S(s)) => Some(s.clone()),
                            _ => None,
                        });
                        assert_eq!(got, model.get(&pk).cloned());
                    }
                    DdbModelOp::Delete(k) => {
                        let pk = format!("pk-{k}");
                        ddb.handle_delete_item(DeleteItemInput {
                            table_name: "prop-tbl".to_owned(),
                            key: HashMap::from([(
                                "pk".to_owned(),
                                AttributeValue::S(pk.clone()),
                            )]),
                            ..Default::default()
                        })
                        .unwrap();
                        model.remove(&pk);
                    }
                    DdbModelOp::TransactPutWithCheck {
                        put_k,
                        put_v,
                        check_k,
                        require_exists,
                    } => {
                        // DynamoDB forbids two actions targeting the same key in one transaction.
                        let check_k = if check_k == put_k {
                            (put_k + 1) % 4
                        } else {
                            check_k
                        };
                        let put_pk = format!("pk-{put_k}");
                        let put_val = format!("v-{put_v}");
                        let check_pk = format!("pk-{check_k}");
                        let cond_expr = if require_exists {
                            "attribute_exists(pk)"
                        } else {
                            "attribute_not_exists(pk)"
                        };
                        let res = ddb.handle_transact_write_items(TransactWriteItemsInput {
                            transact_items: vec![
                                TransactWriteItem {
                                    put: Some(rustack_dynamodb_model::types::TransactPut {
                                        table_name: "prop-tbl".to_owned(),
                                        item: HashMap::from([
                                            ("pk".to_owned(), AttributeValue::S(put_pk.clone())),
                                            ("val".to_owned(), AttributeValue::S(put_val.clone())),
                                        ]),
                                        condition_expression: None,
                                        expression_attribute_names: None,
                                        expression_attribute_values: None,
                                        return_values_on_condition_check_failure: None,
                                    }),
                                    condition_check: None,
                                    delete: None,
                                    update: None,
                                },
                                TransactWriteItem {
                                    condition_check: Some(
                                        rustack_dynamodb_model::types::ConditionCheck {
                                            table_name: "prop-tbl".to_owned(),
                                            key: HashMap::from([(
                                                "pk".to_owned(),
                                                AttributeValue::S(check_pk.clone()),
                                            )]),
                                            condition_expression: cond_expr.to_owned(),
                                            expression_attribute_names: None,
                                            expression_attribute_values: None,
                                            return_values_on_condition_check_failure: None,
                                        },
                                    ),
                                    put: None,
                                    delete: None,
                                    update: None,
                                },
                            ],
                            ..Default::default()
                        });
                        let check_passes = model.contains_key(&check_pk) == require_exists;
                        if check_passes {
                            res.unwrap();
                            model.insert(put_pk, put_val);
                        } else {
                            assert!(res.is_err());
                            // Atomic rollback invariant: put_pk must remain untouched!
                        }
                    }
                }
            }

            // Full-table final equivalence assertion.
            for k in 0u8..4 {
                let pk = format!("pk-{k}");
                let out = ddb
                    .handle_get_item(GetItemInput {
                        table_name: "prop-tbl".to_owned(),
                        key: HashMap::from([("pk".to_owned(), AttributeValue::S(pk.clone()))]),
                        ..Default::default()
                    })
                    .unwrap();
                let got = out.item.and_then(|m| match m.get("val") {
                    Some(AttributeValue::S(s)) => Some(s.clone()),
                    _ => None,
                });
                assert_eq!(got, model.get(&pk).cloned());
            }
        }

        #[test]
        fn test_should_keep_sparse_gsi_consistent_across_random_mutations(
            ops in proptest::collection::vec(
                (0u8..5, proptest::option::of(0u8..3), proptest::prelude::any::<bool>()),
                1..30,
            )
        ) {
            let ddb = RustackDynamoDB::new(DynamoDBConfig::default());
            ddb.handle_create_table(CreateTableInput {
                table_name: "sparse-gsi-prop".to_owned(),
                key_schema: vec![KeySchemaElement {
                    attribute_name: "pk".to_owned(),
                    key_type: KeyType::Hash,
                }],
                attribute_definitions: vec![
                    AttributeDefinition {
                        attribute_name: "pk".to_owned(),
                        attribute_type: ScalarAttributeType::S,
                    },
                    AttributeDefinition {
                        attribute_name: "gsi_pk".to_owned(),
                        attribute_type: ScalarAttributeType::S,
                    },
                ],
                global_secondary_indexes: vec![rustack_dynamodb_model::types::GlobalSecondaryIndex {
                    index_name: "by_gsi".to_owned(),
                    key_schema: vec![KeySchemaElement {
                        attribute_name: "gsi_pk".to_owned(),
                        key_type: KeyType::Hash,
                    }],
                    projection: rustack_dynamodb_model::types::Projection {
                        projection_type: Some(rustack_dynamodb_model::types::ProjectionType::All),
                        non_key_attributes: Vec::new(),
                    },
                    provisioned_throughput: None,
                }],
                billing_mode: Some(BillingMode::PayPerRequest),
                ..Default::default()
            })
            .unwrap();

            // Reference model: pk -> Option<gsi_pk> (None means present in table without GSI key).
            let mut model: std::collections::BTreeMap<String, Option<String>> =
                std::collections::BTreeMap::new();

            for (k, gsi_opt, is_delete) in ops {
                let pk = format!("pk-{k}");
                if is_delete {
                    ddb.handle_delete_item(DeleteItemInput {
                        table_name: "sparse-gsi-prop".to_owned(),
                        key: HashMap::from([("pk".to_owned(), AttributeValue::S(pk.clone()))]),
                        ..Default::default()
                    })
                    .unwrap();
                    model.remove(&pk);
                } else {
                    let mut item =
                        HashMap::from([("pk".to_owned(), AttributeValue::S(pk.clone()))]);
                    let gsi_str = gsi_opt.map(|g| format!("g-{g}"));
                    if let Some(ref g) = gsi_str {
                        item.insert("gsi_pk".to_owned(), AttributeValue::S(g.clone()));
                    }
                    ddb.handle_put_item(PutItemInput {
                        table_name: "sparse-gsi-prop".to_owned(),
                        item,
                        ..Default::default()
                    })
                    .unwrap();
                    model.insert(pk, gsi_str);
                }
            }

            // Every GSI partition query must return the exact set of primary keys currently
            // carrying that `gsi_pk` (sparse items without `gsi_pk` must never appear).
            for g in 0u8..3 {
                let target_g = format!("g-{g}");
                let expected_pks: std::collections::BTreeSet<String> = model
                    .iter()
                    .filter(|(_, g_opt)| g_opt.as_deref() == Some(target_g.as_str()))
                    .map(|(pk, _)| pk.clone())
                    .collect();
                let q = ddb
                    .handle_query(QueryInput {
                        table_name: "sparse-gsi-prop".to_owned(),
                        index_name: Some("by_gsi".to_owned()),
                        key_condition_expression: Some("gsi_pk = :g".to_owned()),
                        expression_attribute_values: HashMap::from([(
                            ":g".to_owned(),
                            AttributeValue::S(target_g),
                        )]),
                        ..Default::default()
                    })
                    .unwrap();
                let actual_pks: std::collections::BTreeSet<String> = q
                    .items
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|item| match item.get("pk") {
                        Some(AttributeValue::S(s)) => Some(s.clone()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(actual_pks, expected_pks);
            }
        }
    }
}
