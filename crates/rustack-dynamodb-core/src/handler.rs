//! DynamoDB handler implementation bridging HTTP to business logic.

use std::{future::Future, pin::Pin, sync::Arc};

use bytes::Bytes;
use rustack_core::telemetry::RequestTelemetry;
use rustack_dynamodb_http::{
    body::DynamoDBResponseBody, dispatch::DynamoDBHandler, response::json_response,
};
use rustack_dynamodb_model::{
    error::DynamoDBError,
    input::{
        BatchGetItemInput, BatchWriteItemInput, CreateTableInput, DeleteItemInput,
        DescribeTableInput, GetItemInput, PutItemInput, QueryInput, ScanInput, UpdateItemInput,
    },
    operations::DynamoDBOperation,
};
use tokio::task::spawn_blocking;

use crate::{
    capacity::{read_units, write_units},
    provider::RustackDynamoDB,
    storage::calculate_item_size,
};

/// Handler that bridges the HTTP layer to the DynamoDB provider.
#[derive(Debug)]
pub struct RustackDynamoDBHandler {
    provider: Arc<RustackDynamoDB>,
}

impl RustackDynamoDBHandler {
    /// Create a new handler wrapping a provider.
    #[must_use]
    pub fn new(provider: Arc<RustackDynamoDB>) -> Self {
        Self { provider }
    }
}

impl DynamoDBHandler for RustackDynamoDBHandler {
    fn handle_operation(
        &self,
        op: DynamoDBOperation,
        body: Bytes,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<http::Response<DynamoDBResponseBody>, DynamoDBError>> + Send,
        >,
    > {
        let provider = Arc::clone(&self.provider);
        Box::pin(async move {
            let permit = provider.requests.admit()?;
            // Keep pure in-memory point/bounded reads inline to eliminate
            // cross-thread scheduling hops; keep mutating operations (which may
            // call pluggable StreamEmitter/StreamLifecycle traits and must
            // survive HTTP cancellation cleanly) and full-table Scans on the
            // blocking pool where KeyLockStripes allow full multi-core parallelism.
            if matches!(
                op,
                DynamoDBOperation::GetItem
                    | DynamoDBOperation::Query
                    | DynamoDBOperation::BatchGetItem
                    | DynamoDBOperation::TransactGetItems
                    | DynamoDBOperation::DescribeTable
                    | DynamoDBOperation::ListTables
                    | DynamoDBOperation::DescribeTimeToLive
                    | DynamoDBOperation::DescribeContinuousBackups
                    | DynamoDBOperation::DescribeLimits
                    | DynamoDBOperation::DescribeEndpoints
                    | DynamoDBOperation::ListTagsOfResource
            ) {
                let _permit = permit;
                dispatch(provider.as_ref(), op, &body)
            } else {
                spawn_blocking(move || {
                    let _permit = permit;
                    dispatch(provider.as_ref(), op, &body)
                })
                .await
                .map_err(|error| {
                    DynamoDBError::internal_error(format!(
                        "DynamoDB operation task failed: {error}"
                    ))
                })?
            }
        })
    }
}

/// Dispatch a DynamoDB operation to the appropriate handler method.
#[allow(clippy::too_many_lines)]
fn dispatch(
    provider: &RustackDynamoDB,
    op: DynamoDBOperation,
    body: &[u8],
) -> Result<http::Response<DynamoDBResponseBody>, DynamoDBError> {
    // Generate a deterministic simulation-compatible request ID without OS CSPRNG syscall.
    let request_id = rustack_core::rng::global().next_uuid_v4();

    match op {
        DynamoDBOperation::CreateTable => {
            let input: CreateTableInput = deserialize(body)?;
            tracing::debug!(table_name = %input.table_name, "handling DynamoDB CreateTable");
            let output = provider.handle_create_table(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::DeleteTable => {
            let input = deserialize(body)?;
            let output = provider.handle_delete_table(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::UpdateTable => {
            let input = deserialize(body)?;
            let output = provider.handle_update_table(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::DescribeTable => {
            let input: DescribeTableInput = deserialize(body)?;
            tracing::debug!(table_name = %input.table_name, "handling DynamoDB DescribeTable");
            let output = provider.handle_describe_table(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::DescribeContinuousBackups => {
            let input = deserialize(body)?;
            let output = provider.handle_describe_continuous_backups(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::UpdateContinuousBackups => {
            let input = deserialize(body)?;
            let output = provider.handle_update_continuous_backups(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::CreateBackup => {
            let input = deserialize(body)?;
            let output = provider.handle_create_backup(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::DescribeBackup => {
            let input = deserialize(body)?;
            let output = provider.handle_describe_backup(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::ListBackups => {
            let input = deserialize(body)?;
            let output = provider.handle_list_backups(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::DeleteBackup => {
            let input = deserialize(body)?;
            let output = provider.handle_delete_backup(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::RestoreTableFromBackup => {
            let input = deserialize(body)?;
            let output = provider.handle_restore_table_from_backup(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::RestoreTableToPointInTime => {
            let input = deserialize(body)?;
            let output = provider.handle_restore_table_to_point_in_time(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::ListTables => {
            let input = deserialize(body)?;
            let output = provider.handle_list_tables(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::PutItem => {
            let input: PutItemInput = deserialize(body)?;
            let table_name = input.table_name.clone();
            let item_bytes = calculate_item_size(&input.item);
            let output = provider.handle_put_item(input)?;
            let wcu = output
                .consumed_capacity
                .as_ref()
                .and_then(|c| c.capacity_units)
                .unwrap_or_else(|| write_units(item_bytes));
            serialize_with_telemetry(
                &output,
                &request_id,
                RequestTelemetry::dynamodb(table_name, None, 0.0, wcu, false),
            )
        }
        DynamoDBOperation::GetItem => {
            let input: GetItemInput = deserialize(body)?;
            let table_name = input.table_name.clone();
            let consistent = input.consistent_read.unwrap_or(false);
            let output = provider.handle_get_item(input)?;
            let rcu = output
                .consumed_capacity
                .as_ref()
                .and_then(|c| c.capacity_units)
                .unwrap_or_else(|| {
                    let bytes = output.item.as_ref().map_or(0, calculate_item_size);
                    read_units(bytes, consistent)
                });
            serialize_with_telemetry(
                &output,
                &request_id,
                RequestTelemetry::dynamodb(table_name, None, rcu, 0.0, false),
            )
        }
        DynamoDBOperation::UpdateItem => {
            let input: UpdateItemInput = deserialize(body)?;
            let table_name = input.table_name.clone();
            let output = provider.handle_update_item(input)?;
            let wcu = output
                .consumed_capacity
                .as_ref()
                .and_then(|c| c.capacity_units)
                .unwrap_or(1.0);
            serialize_with_telemetry(
                &output,
                &request_id,
                RequestTelemetry::dynamodb(table_name, None, 0.0, wcu, false),
            )
        }
        DynamoDBOperation::DeleteItem => {
            let input: DeleteItemInput = deserialize(body)?;
            let table_name = input.table_name.clone();
            let output = provider.handle_delete_item(input)?;
            let wcu = output
                .consumed_capacity
                .as_ref()
                .and_then(|c| c.capacity_units)
                .unwrap_or(1.0);
            serialize_with_telemetry(
                &output,
                &request_id,
                RequestTelemetry::dynamodb(table_name, None, 0.0, wcu, false),
            )
        }
        DynamoDBOperation::Query => {
            let input: QueryInput = deserialize(body)?;
            let table_name = input.table_name.clone();
            let consistent = input.consistent_read.unwrap_or(false);
            let output = provider.handle_query(input)?;
            let rcu = output
                .consumed_capacity
                .as_ref()
                .and_then(|c| c.capacity_units)
                .unwrap_or_else(|| {
                    let bytes: u64 = output
                        .items
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .map(calculate_item_size)
                        .sum();
                    read_units(bytes, consistent)
                });
            serialize_with_telemetry(
                &output,
                &request_id,
                RequestTelemetry::dynamodb(table_name, None, rcu, 0.0, false),
            )
        }
        DynamoDBOperation::Scan => {
            let input: ScanInput = deserialize(body)?;
            let table_name = input.table_name.clone();
            let consistent = input.consistent_read.unwrap_or(false);
            let output = provider.handle_scan(input)?;
            let rcu = output
                .consumed_capacity
                .as_ref()
                .and_then(|c| c.capacity_units)
                .unwrap_or_else(|| {
                    let bytes: u64 = output
                        .items
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .map(calculate_item_size)
                        .sum();
                    read_units(bytes, consistent)
                });
            serialize_with_telemetry(
                &output,
                &request_id,
                RequestTelemetry::dynamodb(table_name, None, rcu, 0.0, false),
            )
        }
        DynamoDBOperation::BatchGetItem => {
            let input: BatchGetItemInput = deserialize(body)?;
            let first_table = input.request_items.keys().next().cloned();
            let output = provider.handle_batch_get_item(input)?;
            let rcu: f64 = if output.consumed_capacity.is_empty() {
                let bytes: u64 = output
                    .responses
                    .values()
                    .flat_map(|v| v.iter())
                    .map(calculate_item_size)
                    .sum();
                read_units(bytes, false)
            } else {
                output
                    .consumed_capacity
                    .iter()
                    .filter_map(|c| c.capacity_units)
                    .sum()
            };
            serialize_with_telemetry(
                &output,
                &request_id,
                RequestTelemetry {
                    resource: first_table.map(String::into_boxed_str),
                    partition_key: None,
                    exact_rcu: rcu,
                    exact_wcu: 0.0,
                    stale_read_served: false,
                    request_body: None,
                },
            )
        }
        DynamoDBOperation::BatchWriteItem => {
            let input: BatchWriteItemInput = deserialize(body)?;
            let first_table = input.request_items.keys().next().cloned();
            let total_writes: usize = input.request_items.values().map(Vec::len).sum();
            let output = provider.handle_batch_write_item(input)?;
            let wcu = if output.consumed_capacity.is_empty() {
                #[allow(clippy::cast_precision_loss)]
                let per_item_kb = ((body.len() as f64) / (total_writes.max(1) as f64) / 1024.0)
                    .ceil()
                    .max(1.0);
                #[allow(clippy::cast_precision_loss)]
                {
                    (total_writes as f64) * per_item_kb
                }
            } else {
                output
                    .consumed_capacity
                    .iter()
                    .filter_map(|c| c.capacity_units)
                    .sum()
            };
            serialize_with_telemetry(
                &output,
                &request_id,
                RequestTelemetry {
                    resource: first_table.map(String::into_boxed_str),
                    partition_key: None,
                    exact_rcu: 0.0,
                    exact_wcu: wcu,
                    stale_read_served: false,
                    request_body: None,
                },
            )
        }
        DynamoDBOperation::TagResource => {
            let input = deserialize(body)?;
            let output = provider.handle_tag_resource(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::UntagResource => {
            let input = deserialize(body)?;
            let output = provider.handle_untag_resource(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::ListTagsOfResource => {
            let input = deserialize(body)?;
            let output = provider.handle_list_tags_of_resource(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::DescribeTimeToLive => {
            let input = deserialize(body)?;
            let output = provider.handle_describe_time_to_live(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::UpdateTimeToLive => {
            let input = deserialize(body)?;
            let output = provider.handle_update_time_to_live(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::TransactGetItems => {
            let input = deserialize(body)?;
            let output = provider.handle_transact_get_items(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::TransactWriteItems => {
            let input = deserialize(body)?;
            let output = provider.handle_transact_write_items(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::ExecuteStatement => {
            let input = deserialize(body)?;
            let output = crate::partiql::execute_statement(provider, input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::BatchExecuteStatement => {
            let input = deserialize(body)?;
            let output = crate::partiql::batch_execute_statement(provider, input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::ExecuteTransaction => {
            let input = deserialize(body)?;
            let output = crate::partiql::execute_transaction(provider, input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::ExportTableToPointInTime => {
            let input: serde_json::Value = deserialize(body)?;
            let output = provider.handle_export_table_to_point_in_time(&input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::DescribeExport => {
            let input: serde_json::Value = deserialize(body)?;
            let output = provider.handle_describe_export(&input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::ListExports => {
            let input: serde_json::Value = deserialize(body)?;
            let output = provider.handle_list_exports(&input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::ImportTable => {
            let input: serde_json::Value = deserialize(body)?;
            let output = provider.handle_import_table(&input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::DescribeImport => {
            let input: serde_json::Value = deserialize(body)?;
            let output = provider.handle_describe_import(&input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::DescribeLimits => {
            let input = deserialize(body)?;
            let output = provider.handle_describe_limits(input)?;
            serialize(&output, &request_id)
        }
        DynamoDBOperation::DescribeEndpoints => {
            let input = deserialize(body)?;
            let output = provider.handle_describe_endpoints(input)?;
            serialize(&output, &request_id)
        }
    }
}

/// Deserialize a JSON request body into the input type.
///
/// Serde errors for missing required fields (e.g., `missing field 'AttributeName'`)
/// are mapped to `ValidationException` to match DynamoDB behaviour, while other
/// deserialization errors remain `SerializationException`.
fn deserialize<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, DynamoDBError> {
    serde_json::from_slice(body).map_err(|e| {
        let msg = e.to_string();
        if msg.contains("missing field") || msg.contains("unknown variant") {
            DynamoDBError::validation(format!("1 validation error detected: {msg}"))
        } else {
            DynamoDBError::serialization_exception(format!(
                "Failed to deserialize request body: {e}"
            ))
        }
    })
}

/// Serialize an output type into a JSON HTTP response.
fn serialize<T: serde::Serialize>(
    output: &T,
    request_id: &str,
) -> Result<http::Response<DynamoDBResponseBody>, DynamoDBError> {
    let json = serde_json::to_vec(output)
        .map_err(|e| DynamoDBError::internal_error(format!("Failed to serialize response: {e}")))?;
    Ok(json_response(json, request_id))
}

/// Serialize an output type and attach exact [`RequestTelemetry`] for gateway FinOps & metrics.
fn serialize_with_telemetry<T: serde::Serialize>(
    output: &T,
    request_id: &str,
    telemetry: RequestTelemetry,
) -> Result<http::Response<DynamoDBResponseBody>, DynamoDBError> {
    let mut resp = serialize(output, request_id)?;
    resp.extensions_mut().insert(telemetry);
    Ok(resp)
}
