//! DynamoDB configuration.

use rustack_core::settings as env;

use crate::ttl::TtlMode;

/// Default for [`DynamoDBConfig::max_transaction_tokens`]: about a hundred
/// transactions a second sustained over the idempotency window.
pub const DEFAULT_MAX_TRANSACTION_TOKENS: usize = 65_536;

/// Default interval (in milliseconds) for the background TTL reaper.
pub const DEFAULT_TTL_REAP_INTERVAL_MS: u64 = 1_000;

/// DynamoDB service configuration.
#[derive(Debug, Clone)]
pub struct DynamoDBConfig {
    /// Skip signature validation (default: true for local dev).
    pub skip_signature_validation: bool,
    /// Default AWS region.
    pub default_region: String,
    /// Maximum `ClientRequestToken`s of `TransactWriteItems` remembered within the
    /// ten-minute idempotency window; a new token beyond it is rejected.
    pub max_transaction_tokens: usize,
    /// TTL expiration visibility mode (`aws_delayed` or `eager`).
    pub ttl_mode: TtlMode,
    /// Background TTL reaper sweep interval in milliseconds (`0` disables timer).
    pub ttl_reap_interval_ms: u64,
}

impl DynamoDBConfig {
    /// Create configuration from environment variables.
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            skip_signature_validation: env_bool("DYNAMODB_SKIP_SIGNATURE_VALIDATION", true),
            default_region: env::var("DEFAULT_REGION").unwrap_or_else(|_| "us-east-1".to_owned()),
            max_transaction_tokens: env::var("DYNAMODB_MAX_TRANSACTION_TOKENS")
                .ok()
                .and_then(|v| v.parse().ok())
                .filter(|&n| n > 0)
                .unwrap_or(DEFAULT_MAX_TRANSACTION_TOKENS),
            ttl_mode: env::var("RUSTACK_TTL_MODE")
                .map(|v| TtlMode::from_env_str(&v))
                .unwrap_or_default(),
            ttl_reap_interval_ms: env::var("RUSTACK_TTL_REAP_INTERVAL_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(DEFAULT_TTL_REAP_INTERVAL_MS),
        }
    }
}

impl Default for DynamoDBConfig {
    fn default() -> Self {
        Self {
            skip_signature_validation: true,
            default_region: "us-east-1".to_owned(),
            max_transaction_tokens: DEFAULT_MAX_TRANSACTION_TOKENS,
            ttl_mode: TtlMode::default(),
            ttl_reap_interval_ms: DEFAULT_TTL_REAP_INTERVAL_MS,
        }
    }
}

fn env_bool(key: &str, default: bool) -> bool {
    env::var(key).map_or(default, |v| {
        matches!(v.as_str(), "1" | "true" | "yes" | "TRUE" | "YES")
    })
}
