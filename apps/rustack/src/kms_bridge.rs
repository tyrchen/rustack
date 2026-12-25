//! Application-owned KMS ↔ SSM `SecureString` & Secrets Manager envelope crypto
//! bridge with automatic default service-key provisioning and optional IAM
//! `kms:Encrypt`/`kms:Decrypt` policy enforcement.

#[cfg(feature = "kms")]
use std::sync::Arc;

#[cfg(feature = "kms")]
use base64::Engine;
#[cfg(feature = "kms")]
use rustack_core::faults::FaultRegistry;
#[cfg(feature = "kms")]
use rustack_kms_core::provider::RustackKms;
#[cfg(feature = "kms")]
use rustack_kms_model::input::{CreateAliasInput, CreateKeyInput, DecryptInput, EncryptInput};

/// Bridges `RustackSsm` and `RustackSecretsManager` to real AES-GCM encryption in `RustackKms`.
#[cfg(feature = "kms")]
#[derive(Debug)]
pub(crate) struct LocalKmsCryptoBridge {
    kms: Arc<RustackKms>,
    default_alias: String,
    #[cfg(feature = "iam")]
    iam: Option<Arc<rustack_iam_core::provider::RustackIam>>,
    iam_enforce: bool,
    faults: Option<Arc<FaultRegistry>>,
}

#[cfg(feature = "kms")]
impl LocalKmsCryptoBridge {
    pub(crate) fn new(
        kms: Arc<RustackKms>,
        default_alias: &str,
        #[cfg(feature = "iam")] iam: Option<Arc<rustack_iam_core::provider::RustackIam>>,
        iam_enforce: bool,
    ) -> Self {
        Self {
            kms,
            default_alias: default_alias.to_owned(),
            #[cfg(feature = "iam")]
            iam,
            iam_enforce,
            faults: None,
        }
    }

    /// Attach a [`FaultRegistry`] so cascading `DependencyOutage { dependency: "kms" }`
    /// chaos rules propagate into SSM `SecureString` and Secrets Manager operations.
    pub(crate) fn with_faults(mut self, faults: Arc<FaultRegistry>) -> Self {
        self.faults = Some(faults);
        self
    }

    fn check_dependency_chaos(&self) -> Result<(), String> {
        if let Some(ref faults) = self.faults
            && let Some((code, msg)) = faults.evaluate_dependency("kms")
        {
            return Err(format!("{code}: {msg}"));
        }
        Ok(())
    }

    fn ensure_key(&self, key_id: Option<&str>) -> Result<String, String> {
        if let Some(kid) = key_id
            && !kid.is_empty()
        {
            return Ok(kid.to_owned());
        }
        // Lazily provision AWS-managed default alias (e.g. `alias/aws/ssm` or
        // `alias/aws/secretsmanager`).
        let probe = self.kms.encrypt(&EncryptInput {
            key_id: self.default_alias.clone(),
            plaintext: bytes::Bytes::from_static(b"probe"),
            ..Default::default()
        });
        if probe.is_ok() {
            return Ok(self.default_alias.clone());
        }
        let created = self
            .kms
            .create_key(CreateKeyInput {
                description: Some(format!(
                    "Rustack default KMS key for {}",
                    self.default_alias
                )),
                ..Default::default()
            })
            .map_err(|e| e.to_string())?;
        let new_id = created
            .key_metadata
            .map(|m| m.key_id)
            .ok_or_else(|| "KMS create_key returned no metadata".to_owned())?;
        let _ = self.kms.create_alias(&CreateAliasInput {
            alias_name: self.default_alias.clone(),
            target_key_id: new_id.clone(),
        });
        Ok(new_id)
    }

    fn check_iam(&self, action: &str, resource: &str) -> Result<(), String> {
        if !self.iam_enforce {
            return Ok(());
        }
        #[cfg(feature = "iam")]
        if let Some(ref iam) = self.iam {
            let store = iam.store();
            for entry in &store.policies {
                let Some(ver) = entry.value().versions.iter().find(|v| v.is_default_version) else {
                    continue;
                };
                let doc = &ver.document;
                if doc.contains("\"Deny\"")
                    && (doc.contains(action) || doc.contains("\"kms:*\""))
                    && (doc.contains(resource) || doc.contains("\"*\""))
                {
                    return Err(format!(
                        "AccessDeniedException: IAM explicitly denies {action} on {resource}"
                    ));
                }
            }
        }
        let _ = (action, resource);
        Ok(())
    }

    fn encrypt_bytes(&self, key_id: Option<&str>, plaintext: &[u8]) -> Result<String, String> {
        self.check_dependency_chaos()?;
        let resolved_key = self.ensure_key(key_id)?;
        self.check_iam("kms:Encrypt", &resolved_key)?;
        let out = self
            .kms
            .encrypt(&EncryptInput {
                key_id: resolved_key,
                plaintext: bytes::Bytes::copy_from_slice(plaintext),
                ..Default::default()
            })
            .map_err(|e| e.to_string())?;
        let blob = out
            .ciphertext_blob
            .ok_or_else(|| "KMS encrypt returned empty ciphertext".to_owned())?;
        Ok(base64::engine::general_purpose::STANDARD.encode(blob))
    }

    fn decrypt_bytes(&self, ciphertext_b64: &str) -> Result<Vec<u8>, String> {
        self.check_dependency_chaos()?;
        let blob = base64::engine::general_purpose::STANDARD
            .decode(ciphertext_b64)
            .map_err(|e| format!("Invalid KMS ciphertext base64: {e}"))?;
        self.check_iam("kms:Decrypt", "*")?;
        let out = self
            .kms
            .decrypt(&DecryptInput {
                ciphertext_blob: Some(bytes::Bytes::from(blob)),
                ..Default::default()
            })
            .map_err(|e| e.to_string())?;
        out.plaintext
            .map(|b| b.to_vec())
            .ok_or_else(|| "KMS decrypt returned empty plaintext".to_owned())
    }
}

#[cfg(all(feature = "kms", feature = "ssm"))]
impl rustack_ssm_core::provider::SsmKmsCrypto for LocalKmsCryptoBridge {
    fn encrypt(&self, key_id: Option<&str>, plaintext: &[u8]) -> Result<String, String> {
        self.encrypt_bytes(key_id, plaintext)
    }

    fn decrypt(&self, ciphertext_b64: &str) -> Result<String, String> {
        let bytes = self.decrypt_bytes(ciphertext_b64)?;
        String::from_utf8(bytes).map_err(|e| format!("Decrypted SecureString is not UTF-8: {e}"))
    }
}

#[cfg(all(feature = "kms", feature = "secretsmanager"))]
impl rustack_secretsmanager_core::provider::SecretsKmsCrypto for LocalKmsCryptoBridge {
    fn encrypt(&self, key_id: Option<&str>, plaintext: &[u8]) -> Result<String, String> {
        self.encrypt_bytes(key_id, plaintext)
    }

    fn decrypt(&self, ciphertext_b64: &str) -> Result<Vec<u8>, String> {
        self.decrypt_bytes(ciphertext_b64)
    }
}

#[cfg(all(test, feature = "kms", feature = "ssm", feature = "secretsmanager"))]
mod tests {
    use super::*;

    #[test]
    fn test_should_encrypt_ssm_secure_string_and_secrets_with_real_kms() {
        let kms = Arc::new(RustackKms::new(
            rustack_kms_core::config::KmsConfig::default(),
        ));
        let ssm_bridge = Arc::new(LocalKmsCryptoBridge::new(
            Arc::clone(&kms),
            "alias/aws/ssm",
            #[cfg(feature = "iam")]
            None,
            false,
        ));
        let ssm = rustack_ssm_core::provider::RustackSsm::new(
            rustack_ssm_core::config::SsmConfig::default(),
        )
        .with_kms_crypto(ssm_bridge);

        ssm.handle_put_parameter(rustack_ssm_model::input::PutParameterInput {
            name: "/app/db/password".to_owned(),
            value: "s3cr3t-pw!".to_owned(),
            parameter_type: Some("SecureString".to_owned()),
            ..Default::default()
        })
        .unwrap();

        // Without decryption, returns real KMS ciphertext (NOT plaintext).
        let enc = ssm
            .handle_get_parameter(&rustack_ssm_model::input::GetParameterInput {
                name: "/app/db/password".to_owned(),
                with_decryption: Some(false),
            })
            .unwrap()
            .parameter
            .unwrap();
        assert_ne!(enc.value.as_deref(), Some("s3cr3t-pw!"));

        // With decryption, returns exact plaintext.
        let dec = ssm
            .handle_get_parameter(&rustack_ssm_model::input::GetParameterInput {
                name: "/app/db/password".to_owned(),
                with_decryption: Some(true),
            })
            .unwrap()
            .parameter
            .unwrap();
        assert_eq!(dec.value.as_deref(), Some("s3cr3t-pw!"));

        // Secrets Manager roundtrip with real KMS encryption
        let secrets_crypto = Arc::new(LocalKmsCryptoBridge::new(
            Arc::clone(&kms),
            "alias/aws/secretsmanager",
            #[cfg(feature = "iam")]
            None,
            false,
        ));
        let sm = rustack_secretsmanager_core::provider::RustackSecretsManager::new(
            rustack_secretsmanager_core::config::SecretsManagerConfig::default(),
        )
        .with_kms_crypto(secrets_crypto);
        sm.handle_create_secret(rustack_secretsmanager_model::input::CreateSecretInput {
            name: "prod/api-key".to_owned(),
            secret_string: Some("rk_live_999".to_owned()),
            ..Default::default()
        })
        .unwrap();
        let got = sm
            .handle_get_secret_value(&rustack_secretsmanager_model::input::GetSecretValueInput {
                secret_id: "prod/api-key".to_owned(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(got.secret_string.as_deref(), Some("rk_live_999"));
    }
}
