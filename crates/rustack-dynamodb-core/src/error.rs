//! Core error type for DynamoDB operations.

use rustack_dynamodb_model::error::{DynamoDBError, DynamoDBErrorCode};

use crate::storage::StorageError;

impl From<StorageError> for DynamoDBError {
    /// A key that does not fit the table is the client's mistake; a partition that cannot be
    /// read back is an internal error.
    fn from(error: StorageError) -> Self {
        let code = match error {
            StorageError::MissingKeyAttribute { .. } | StorageError::InvalidKeyType { .. } => {
                DynamoDBErrorCode::ValidationException
            }
            StorageError::SpilledPartitionUnreadable { .. } => {
                DynamoDBErrorCode::InternalServerError
            }
        };
        Self::with_message(code, error.to_string())
    }
}

/// Convert a storage error into a DynamoDB error, for use with `.map_err()`.
#[must_use]
pub fn storage_error_to_dynamodb(e: StorageError) -> DynamoDBError {
    e.into()
}

/// Convert an expression error into a DynamoDB validation error.
///
/// Takes `e` by value because this is used as a closure argument to `.map_err()`.
#[must_use]
#[allow(clippy::needless_pass_by_value)]
pub fn expression_error_to_dynamodb(e: crate::expression::ExpressionError) -> DynamoDBError {
    DynamoDBError::with_message(DynamoDBErrorCode::ValidationException, e.to_string())
}
