//! Key ID resolution logic.
//!
//! KMS accepts key identifiers in several formats:
//! - UUID: `550e8400-e29b-41d4-a716-446655440000`
//! - ARN: `arn:aws:kms:us-east-1:000000000000:key/550e8400-...`
//! - Alias name: `alias/my-key`
//! - Alias ARN: `arn:aws:kms:us-east-1:000000000000:alias/my-key`

use rustack_kms_model::error::{KmsError, KmsErrorCode};

use crate::state::KmsStore;

/// Resolve a key identifier to a key ID (UUID).
///
/// Supports UUID, ARN, alias name, and alias ARN formats.
pub fn resolve_key_id(store: &KmsStore, key_ref: &str) -> Result<String, KmsError> {
    let resolved = if key_ref.starts_with("alias/") {
        resolve_alias(store, key_ref)?
    } else if key_ref.contains(":alias/") {
        let alias_name = key_ref.rsplit_once(':').map_or(key_ref, |(_, rest)| rest);
        resolve_alias(store, alias_name)?
    } else if key_ref.contains(":key/") {
        let key_id = key_ref.rsplit('/').next().ok_or_else(|| {
            KmsError::with_message(
                KmsErrorCode::InvalidArnException,
                format!("Invalid key ARN: {key_ref}"),
            )
        })?;
        key_id.to_owned()
    } else {
        key_ref.to_owned()
    };

    // Enforce PendingDeletion expiry deterministically against SimClock.
    let expired = store.keys.get(&resolved).is_some_and(|k| {
        k.key_state == rustack_kms_model::types::KeyState::PendingDeletion
            && k.deletion_date
                .is_some_and(|d| d <= rustack_core::clock::global().now_utc())
    });
    if expired {
        store.keys.remove(&resolved);
        return Err(KmsError::with_message(
            KmsErrorCode::NotFoundException,
            format!("Key '{key_ref}' has been permanently deleted after pending window elapsed"),
        ));
    }
    Ok(resolved)
}

/// Resolve an alias name to the target key ID.
fn resolve_alias(store: &KmsStore, alias_name: &str) -> Result<String, KmsError> {
    store
        .get_alias(alias_name)
        .map(|a| a.target_key_id)
        .ok_or_else(|| {
            KmsError::with_message(
                KmsErrorCode::NotFoundException,
                format!("Alias {alias_name} is not found."),
            )
        })
}
