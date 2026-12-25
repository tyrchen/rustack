//! Error types for the Rustack core.

/// Core error type for Rustack infrastructure.
#[derive(Debug, thiserror::Error)]
pub enum RustackError {
    /// Invalid AWS account ID format.
    #[error("invalid AWS account ID: {0} (must be 12-digit numeric string)")]
    InvalidAccountId(String),

    /// Invalid AWS region format.
    #[error("invalid AWS region: {0}")]
    InvalidRegion(String),

    /// Invalid AWS ARN format.
    #[error("invalid AWS ARN: {0}")]
    InvalidArn(String),

    /// Unknown or invalid Rustack service identifier.
    #[error("invalid AWS service identifier: {0}")]
    InvalidServiceId(String),

    /// Invalid multi-tenant isolation namespace name.
    #[error("invalid namespace name: {0}")]
    InvalidNamespace(String),

    /// Invalid snapshot identifier.
    #[error("invalid snapshot name: {0}")]
    InvalidSnapshotName(String),

    /// Configuration error.
    #[error("configuration error: {0}")]
    Config(String),

    /// Internal error with context.
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

/// Convenience result type for Rustack operations.
pub type RustackResult<T> = Result<T, RustackError>;
