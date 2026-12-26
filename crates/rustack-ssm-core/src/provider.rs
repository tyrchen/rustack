//! SSM provider implementing Phase 0, Phase 1, and Phase 2 operations.

use std::sync::Arc;

use rustack_ssm_model::{
    error::{SsmError, SsmErrorCode},
    input::{
        AddTagsToResourceInput, DeleteParameterInput, DeleteParametersInput,
        DescribeParametersInput, GetParameterHistoryInput, GetParameterInput,
        GetParametersByPathInput, GetParametersInput, LabelParameterVersionInput,
        ListTagsForResourceInput, PutParameterInput, RemoveTagsFromResourceInput,
        UnlabelParameterVersionInput,
    },
    output::{
        AddTagsToResourceOutput, DeleteParameterOutput, DeleteParametersOutput,
        DescribeParametersOutput, GetParameterHistoryOutput, GetParameterOutput,
        GetParametersByPathOutput, GetParametersOutput, LabelParameterVersionOutput,
        ListTagsForResourceOutput, PutParameterOutput, RemoveTagsFromResourceOutput,
        UnlabelParameterVersionOutput,
    },
    types::ParameterTier,
};

use crate::{
    config::SsmConfig,
    filter::validate_filters,
    selector::parse_name_with_selector,
    storage::{ParameterStore, ParameterStoreSnapshot},
    validation::{
        MAX_BATCH_SIZE, parse_parameter_type, parse_tier, validate_allowed_pattern,
        validate_description, validate_name, validate_tags, validate_value,
    },
};

/// Default max results for `GetParametersByPath`.
const DEFAULT_PATH_MAX_RESULTS: i32 = 10;

/// Maximum max results for `GetParametersByPath`.
const MAX_PATH_MAX_RESULTS: i32 = 10;

/// Default max results for `DescribeParameters` and `GetParameterHistory`.
const DEFAULT_DESCRIBE_MAX_RESULTS: i32 = 50;

/// Maximum max results for `DescribeParameters` and `GetParameterHistory`.
const MAX_DESCRIBE_MAX_RESULTS: i32 = 50;

/// The only valid resource type for tag operations.
const RESOURCE_TYPE_PARAMETER: &str = "Parameter";

/// Application-owned KMS crypto port used to encrypt/decrypt SSM `SecureString`
/// parameters without creating a core-to-core dependency on `rustack-kms-core`.
pub trait SsmKmsCrypto: Send + Sync + std::fmt::Debug + 'static {
    /// Encrypt plaintext with an optional KMS key ID, returning a base64 ciphertext.
    fn encrypt(&self, key_id: Option<&str>, plaintext: &[u8]) -> Result<String, String>;
    /// Decrypt a base64 KMS ciphertext back to UTF-8 plaintext.
    fn decrypt(&self, ciphertext_b64: &str) -> Result<String, String>;
}

/// The SSM Parameter Store provider.
#[derive(Debug)]
pub struct RustackSsm {
    config: SsmConfig,
    store: ParameterStore,
    kms_crypto: Option<Arc<dyn SsmKmsCrypto>>,
}

impl RustackSsm {
    /// Create a new SSM provider with the given configuration.
    #[must_use]
    pub fn new(config: SsmConfig) -> Self {
        Self {
            config,
            store: ParameterStore::new(),
            kms_crypto: None,
        }
    }

    /// Attach a KMS crypto port so `SecureString` parameters are encrypted at rest
    /// and decrypted only when `WithDecryption=true`.
    #[must_use]
    pub fn with_kms_crypto(mut self, crypto: Arc<dyn SsmKmsCrypto>) -> Self {
        self.kms_crypto = Some(crypto);
        self
    }

    fn maybe_decrypt_param(
        &self,
        param: &mut rustack_ssm_model::types::Parameter,
        with_decryption: bool,
    ) -> Result<(), SsmError> {
        if !with_decryption
            || param.parameter_type.as_deref() != Some("SecureString")
            || self.kms_crypto.is_none()
        {
            return Ok(());
        }
        if let (Some(crypto), Some(val)) = (self.kms_crypto.as_ref(), param.value.as_deref()) {
            let plain = crypto.decrypt(val).map_err(|reason| {
                SsmError::with_message(
                    SsmErrorCode::InternalServerError,
                    format!("KMS decryption failed: {reason}"),
                )
            })?;
            param.value = Some(plain);
        }
        Ok(())
    }

    fn maybe_decrypt_history(
        &self,
        entry: &mut rustack_ssm_model::types::ParameterHistory,
        with_decryption: bool,
    ) -> Result<(), SsmError> {
        if !with_decryption
            || entry.parameter_type.as_deref() != Some("SecureString")
            || self.kms_crypto.is_none()
        {
            return Ok(());
        }
        if let (Some(crypto), Some(val)) = (self.kms_crypto.as_ref(), entry.value.as_deref()) {
            let plain = crypto.decrypt(val).map_err(|reason| {
                SsmError::with_message(
                    SsmErrorCode::InternalServerError,
                    format!("KMS decryption failed: {reason}"),
                )
            })?;
            entry.value = Some(plain);
        }
        Ok(())
    }

    /// Export SSM Parameter Store state for runtime snapshots.
    #[must_use]
    pub fn export_snapshot(&self) -> ParameterStoreSnapshot {
        self.store.export_snapshot()
    }

    /// Import SSM Parameter Store state from a runtime snapshot.
    pub fn import_snapshot(&self, snapshot: ParameterStoreSnapshot) {
        self.store.import_snapshot(snapshot);
    }

    /// Clear all stored SSM parameters, versions, labels, and tags.
    pub fn reset(&self) {
        self.store
            .import_snapshot(ParameterStoreSnapshot::default());
    }

    /// Delete all SSM parameters whose name starts with `prefix` (namespace cleanup).
    #[must_use]
    pub fn delete_namespace_prefix(&self, prefix: &str) -> usize {
        let mut snap = self.store.export_snapshot();
        let before = snap.parameters.len();
        snap.parameters.retain(|p| !p.name.starts_with(prefix));
        let removed = before.saturating_sub(snap.parameters.len());
        if removed > 0 {
            self.store.import_snapshot(snap);
        }
        removed
    }

    /// Handle `PutParameter`.
    pub fn handle_put_parameter(
        &self,
        input: PutParameterInput,
    ) -> Result<PutParameterOutput, SsmError> {
        // Validate name.
        validate_name(&input.name)?;

        // Parse and validate type.
        let param_type = if let Some(ref type_str) = input.parameter_type {
            parse_parameter_type(type_str)?
        } else {
            rustack_ssm_model::types::ParameterType::String
        };

        // Parse tier.
        let tier = if let Some(ref tier_str) = input.tier {
            parse_tier(tier_str)?
        } else {
            ParameterTier::Standard
        };

        // Validate value.
        validate_value(&input.value, &tier)?;

        // Validate description.
        if let Some(ref desc) = input.description {
            validate_description(desc)?;
        }

        // Validate tags.
        validate_tags(&input.tags)?;

        // The AWS provider sends an empty AllowedPattern when the Pulumi field
        // is unset; AWS treats that as absent rather than an invalid regex.
        let allowed_pattern = input.allowed_pattern.filter(|pattern| !pattern.is_empty());

        // Validate allowed pattern.
        if let Some(ref pattern) = allowed_pattern {
            validate_allowed_pattern(pattern, &input.value)?;
        }

        let overwrite = input.overwrite.unwrap_or(false);
        let data_type = input.data_type.unwrap_or_else(|| "text".to_owned());

        let policies: Vec<String> = if let Some(ref p) = input.policies {
            if p.is_empty() {
                vec![]
            } else {
                vec![p.clone()]
            }
        } else {
            vec![]
        };

        let stored_value = if param_type == rustack_ssm_model::types::ParameterType::SecureString
            && let Some(ref crypto) = self.kms_crypto
        {
            crypto
                .encrypt(input.key_id.as_deref(), input.value.as_bytes())
                .map_err(|reason| {
                    SsmError::validation(format!("KMS encryption failed: {reason}"))
                })?
        } else {
            input.value
        };

        let (version, effective_tier) = self.store.put_parameter(
            &input.name,
            stored_value,
            param_type,
            input.description,
            input.key_id,
            overwrite,
            allowed_pattern,
            &input.tags,
            &tier,
            data_type,
            policies,
            &self.config.default_account_id,
        )?;

        Ok(PutParameterOutput {
            version: version.cast_signed(),
            tier: effective_tier.as_str().to_owned(),
        })
    }

    /// Handle `GetParameter`.
    pub fn handle_get_parameter(
        &self,
        input: &GetParameterInput,
    ) -> Result<GetParameterOutput, SsmError> {
        let parsed = parse_name_with_selector(&input.name)?;

        let mut param = self.store.get_parameter(
            &parsed.name,
            parsed.selector.as_ref(),
            &self.config.default_region,
            &self.config.default_account_id,
        )?;
        self.maybe_decrypt_param(&mut param, input.with_decryption.unwrap_or(false))?;

        Ok(GetParameterOutput {
            parameter: Some(param),
        })
    }

    /// Handle `GetParameters`.
    pub fn handle_get_parameters(
        &self,
        input: &GetParametersInput,
    ) -> Result<GetParametersOutput, SsmError> {
        if input.names.len() > MAX_BATCH_SIZE {
            return Err(SsmError::validation(format!(
                "GetParameters request exceeds the maximum batch size of {MAX_BATCH_SIZE}."
            )));
        }

        let (mut parameters, invalid_parameters) = self.store.get_parameters(
            &input.names,
            &self.config.default_region,
            &self.config.default_account_id,
        );
        let decrypt = input.with_decryption.unwrap_or(false);
        for param in &mut parameters {
            self.maybe_decrypt_param(param, decrypt)?;
        }

        Ok(GetParametersOutput {
            parameters,
            invalid_parameters,
        })
    }

    /// Handle `GetParametersByPath`.
    pub fn handle_get_parameters_by_path(
        &self,
        input: &GetParametersByPathInput,
    ) -> Result<GetParametersByPathOutput, SsmError> {
        // Validate filters.
        validate_filters(&input.parameter_filters)?;

        #[allow(clippy::cast_sign_loss)]
        let max_results = input
            .max_results
            .unwrap_or(DEFAULT_PATH_MAX_RESULTS)
            .clamp(0, MAX_PATH_MAX_RESULTS) as usize;

        let recursive = input.recursive.unwrap_or(false);

        let (mut parameters, next_token) = self.store.get_parameters_by_path(
            &input.path,
            recursive,
            &input.parameter_filters,
            max_results,
            input.next_token.as_deref(),
            &self.config.default_region,
            &self.config.default_account_id,
        )?;
        let decrypt = input.with_decryption.unwrap_or(false);
        for param in &mut parameters {
            self.maybe_decrypt_param(param, decrypt)?;
        }

        Ok(GetParametersByPathOutput {
            parameters,
            next_token,
        })
    }

    /// Handle `DeleteParameter`.
    pub fn handle_delete_parameter(
        &self,
        input: &DeleteParameterInput,
    ) -> Result<DeleteParameterOutput, SsmError> {
        self.store.delete_parameter(&input.name)?;
        Ok(DeleteParameterOutput {})
    }

    /// Handle `DeleteParameters`.
    pub fn handle_delete_parameters(
        &self,
        input: &DeleteParametersInput,
    ) -> Result<DeleteParametersOutput, SsmError> {
        if input.names.len() > MAX_BATCH_SIZE {
            return Err(SsmError::validation(format!(
                "DeleteParameters request exceeds the maximum batch size of {MAX_BATCH_SIZE}."
            )));
        }

        let (deleted_parameters, invalid_parameters) = self.store.delete_parameters(&input.names);

        Ok(DeleteParametersOutput {
            deleted_parameters,
            invalid_parameters,
        })
    }

    // ----- Phase 1 operations -----

    /// Handle `DescribeParameters`.
    pub fn handle_describe_parameters(
        &self,
        input: &DescribeParametersInput,
    ) -> Result<DescribeParametersOutput, SsmError> {
        // Validate filters.
        validate_filters(&input.parameter_filters)?;

        #[allow(clippy::cast_sign_loss)]
        let max_results = input
            .max_results
            .unwrap_or(DEFAULT_DESCRIBE_MAX_RESULTS)
            .clamp(1, MAX_DESCRIBE_MAX_RESULTS) as usize;

        let (parameters, next_token) = self.store.describe_parameters(
            &input.parameter_filters,
            max_results,
            input.next_token.as_deref(),
        )?;

        Ok(DescribeParametersOutput {
            parameters,
            next_token,
        })
    }

    /// Handle `GetParameterHistory`.
    pub fn handle_get_parameter_history(
        &self,
        input: &GetParameterHistoryInput,
    ) -> Result<GetParameterHistoryOutput, SsmError> {
        #[allow(clippy::cast_sign_loss)]
        let max_results = input
            .max_results
            .unwrap_or(DEFAULT_DESCRIBE_MAX_RESULTS)
            .clamp(1, MAX_DESCRIBE_MAX_RESULTS) as usize;

        let (mut parameters, next_token) = self.store.get_parameter_history(
            &input.name,
            max_results,
            input.next_token.as_deref(),
        )?;
        let decrypt = input.with_decryption.unwrap_or(false);
        for entry in &mut parameters {
            self.maybe_decrypt_history(entry, decrypt)?;
        }

        Ok(GetParameterHistoryOutput {
            parameters,
            next_token,
        })
    }

    /// Handle `AddTagsToResource`.
    pub fn handle_add_tags_to_resource(
        &self,
        input: &AddTagsToResourceInput,
    ) -> Result<AddTagsToResourceOutput, SsmError> {
        validate_resource_type(&input.resource_type)?;
        validate_tags(&input.tags)?;
        self.store.add_tags(&input.resource_id, &input.tags)?;
        Ok(AddTagsToResourceOutput {})
    }

    /// Handle `RemoveTagsFromResource`.
    pub fn handle_remove_tags_from_resource(
        &self,
        input: &RemoveTagsFromResourceInput,
    ) -> Result<RemoveTagsFromResourceOutput, SsmError> {
        validate_resource_type(&input.resource_type)?;
        self.store
            .remove_tags(&input.resource_id, &input.tag_keys)?;
        Ok(RemoveTagsFromResourceOutput {})
    }

    /// Handle `ListTagsForResource`.
    pub fn handle_list_tags_for_resource(
        &self,
        input: &ListTagsForResourceInput,
    ) -> Result<ListTagsForResourceOutput, SsmError> {
        validate_resource_type(&input.resource_type)?;
        let tag_list = self.store.list_tags(&input.resource_id)?;
        Ok(ListTagsForResourceOutput { tag_list })
    }

    // ----- Phase 2 operations -----

    /// Handle `LabelParameterVersion`.
    pub fn handle_label_parameter_version(
        &self,
        input: &LabelParameterVersionInput,
    ) -> Result<LabelParameterVersionOutput, SsmError> {
        #[allow(clippy::cast_sign_loss)]
        let version = input.parameter_version.map(|v| v as u64);

        let (invalid_labels, parameter_version) =
            self.store
                .label_parameter_version(&input.name, version, &input.labels)?;

        Ok(LabelParameterVersionOutput {
            invalid_labels,
            parameter_version: parameter_version.cast_signed(),
        })
    }

    /// Handle `UnlabelParameterVersion`.
    pub fn handle_unlabel_parameter_version(
        &self,
        input: &UnlabelParameterVersionInput,
    ) -> Result<UnlabelParameterVersionOutput, SsmError> {
        #[allow(clippy::cast_sign_loss)]
        let version = input.parameter_version as u64;

        let (invalid_labels, removed_labels) =
            self.store
                .unlabel_parameter_version(&input.name, version, &input.labels)?;

        Ok(UnlabelParameterVersionOutput {
            invalid_labels,
            removed_labels,
        })
    }
}

/// Validate that the resource type is `"Parameter"`.
fn validate_resource_type(resource_type: &str) -> Result<(), SsmError> {
    if resource_type != RESOURCE_TYPE_PARAMETER {
        return Err(SsmError::with_message(
            SsmErrorCode::InvalidResourceType,
            format!(
                "The resource type '{resource_type}' is not valid. Valid resource types: \
                 Parameter."
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_parameter_should_treat_empty_allowed_pattern_as_unset() {
        let provider = RustackSsm::new(SsmConfig::default());

        let output = provider
            .handle_put_parameter(PutParameterInput {
                name: "/pulumi/empty-allowed-pattern".to_owned(),
                value: "value".to_owned(),
                allowed_pattern: Some(String::new()),
                ..Default::default()
            })
            .unwrap();

        assert_eq!(output.version, 1);
        provider
            .handle_get_parameter(&GetParameterInput {
                name: "/pulumi/empty-allowed-pattern".to_owned(),
                with_decryption: None,
            })
            .unwrap();
        let history = provider
            .handle_get_parameter_history(&GetParameterHistoryInput {
                name: "/pulumi/empty-allowed-pattern".to_owned(),
                ..Default::default()
            })
            .unwrap();
        assert!(history.parameters[0].allowed_pattern.is_none());
    }
}
