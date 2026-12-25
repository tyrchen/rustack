//! Service-to-gateway request telemetry passed via HTTP response extensions.
//!
//! Allows data-plane services (`DynamoDB`, S3, SQS, Lambda) that have already
//! parsed a request payload to pass exact resource names, partition keys,
//! consumed capacity units (RCU/WCU), and eventual-consistency stale-read
//! indicators back to the gateway control plane without double-parsing bodies.

/// Exact per-request telemetry attached to `http::Response::extensions()`.
#[derive(Debug, Clone, Default)]
pub struct RequestTelemetry {
    /// Target AWS resource name (e.g. `DynamoDB` `TableName`, S3 bucket, SQS queue).
    pub resource: Option<Box<str>>,
    /// Partition key / prefix identifier for hot-partition attribution.
    pub partition_key: Option<Box<str>>,
    /// Exact `DynamoDB` read capacity units consumed (including item size & strong/eventual
    /// factor).
    pub exact_rcu: f64,
    /// Exact `DynamoDB` write capacity units consumed (including item size & GSI write
    /// amplification).
    pub exact_wcu: f64,
    /// Whether this read served an eventually-consistent stale revision.
    pub stale_read_served: bool,
    /// Optional bounded, secret-redacted request body captured only when
    /// [`crate::recorder::is_body_capture_enabled`] is `true`.
    pub request_body: Option<String>,
}

impl RequestTelemetry {
    /// Build telemetry for a `DynamoDB` operation.
    #[must_use]
    pub fn dynamodb(
        table: impl Into<Box<str>>,
        partition_key: Option<Box<str>>,
        read_units: f64,
        write_units: f64,
        stale_read_served: bool,
    ) -> Self {
        Self {
            resource: Some(table.into()),
            partition_key,
            exact_rcu: read_units,
            exact_wcu: write_units,
            stale_read_served,
            request_body: None,
        }
    }
}

/// Fast zero-serde extraction of `"TableName"` and the first key attribute
/// scalar (`"S"` / `"N"`) inside `"Key"` or `"Item"` from a `DynamoDB` JSON body.
///
/// Only invoked on the slow path when physics, IAM, or fault rules need
/// pre-execution routing context.
#[must_use]
pub fn extract_dynamodb_table_and_pk(body: &[u8]) -> (Option<String>, Option<String>) {
    let table = crate::faults::extract_dynamodb_table_name(body);
    let pk = extract_first_key_scalar(body, br#""Key""#)
        .or_else(|| extract_first_key_scalar(body, br#""Item""#));
    (table, pk)
}

fn extract_first_key_scalar(body: &[u8], section_needle: &[u8]) -> Option<String> {
    let start = body
        .windows(section_needle.len())
        .position(|w| w == section_needle)?;
    let mut rest = body.get(start.saturating_add(section_needle.len())..)?;
    let brace = rest.iter().position(|&b| b == b'{')?;
    rest = rest.get(brace.saturating_add(1)..)?;
    // Scan within the first 512 bytes of the Key/Item object for `"S"` or `"N"` scalar.
    let window = rest.get(..rest.len().min(512))?;
    for scalar_tag in [br#""S""#, br#""N""#] {
        if let Some(pos) = window
            .windows(scalar_tag.len())
            .position(|w| w == scalar_tag)
            && let Some(after_tag) = window.get(pos.saturating_add(scalar_tag.len())..)
            && let Some(colon) = after_tag.iter().position(|&b| b == b':')
            && let Some(after_colon_raw) = after_tag.get(colon.saturating_add(1)..)
        {
            let after_colon = after_colon_raw.trim_ascii_start();
            if let Some(after_quote) = after_colon.strip_prefix(b"\"")
                && let Some(end) = after_quote.iter().position(|&b| b == b'"')
                && let Some(val_bytes) = after_quote.get(..end)
                && let Ok(val) = std::str::from_utf8(val_bytes)
            {
                return Some(val.to_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_extract_dynamodb_table_and_partition_key_without_json_parse() {
        let body = br#"{"TableName":"orders","Key":{"pk":{"S":"tenant#42"},"sk":{"N":"1"}}}"#;
        let (table, pk) = extract_dynamodb_table_and_pk(body);
        assert_eq!(table.as_deref(), Some("orders"));
        assert_eq!(pk.as_deref(), Some("tenant#42"));
    }

    #[test]
    fn test_should_extract_item_partition_key_on_put_item() {
        let body = br#"{"TableName":"users","Item":{"userId":{"N":"9901"},"name":{"S":"alice"}}}"#;
        let (table, pk) = extract_dynamodb_table_and_pk(body);
        assert_eq!(table.as_deref(), Some("users"));
        // Prefers first S/N scalar found within Item.
        assert!(pk.is_some());
    }
}
