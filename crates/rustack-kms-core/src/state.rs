//! KMS in-memory state store using DashMap.

use std::collections::HashMap;

use dashmap::DashMap;
use rustack_kms_model::types::{GrantConstraints, GrantOperation};

use crate::key::KmsKey;

/// Grant entry stored in the grant store.
#[derive(Debug, Clone)]
pub struct GrantEntry {
    /// The grant ID.
    pub grant_id: String,
    /// The opaque grant token returned by `CreateGrant`.
    pub grant_token: String,
    /// The key ID the grant is for.
    pub key_id: String,
    /// The grantee principal.
    pub grantee_principal: String,
    /// The retiring principal (optional).
    pub retiring_principal: Option<String>,
    /// The operations allowed by this grant.
    pub operations: Vec<GrantOperation>,
    /// Grant constraints.
    pub constraints: Option<GrantConstraints>,
    /// Grant name (optional).
    pub name: Option<String>,
    /// Creation timestamp.
    pub creation_date: chrono::DateTime<chrono::Utc>,
    /// Whether this grant has been retired.
    pub retired: bool,
    /// Issuing account.
    pub issuing_account: String,
}

/// Alias entry stored in the alias store.
#[derive(Debug, Clone)]
pub struct AliasEntry {
    /// The alias name (e.g., "alias/my-key").
    pub alias_name: String,
    /// The alias ARN.
    pub alias_arn: String,
    /// The target key ID.
    pub target_key_id: String,
    /// Creation timestamp.
    pub creation_date: chrono::DateTime<chrono::Utc>,
    /// Last updated timestamp.
    pub last_updated_date: chrono::DateTime<chrono::Utc>,
}

/// In-memory hot snapshot of KMS store state.
#[derive(Debug, Clone)]
pub struct KmsStoreSnapshot {
    /// Stored KMS keys.
    pub keys: Vec<(String, KmsKey)>,
    /// Stored KMS aliases.
    pub aliases: Vec<(String, AliasEntry)>,
    /// Stored KMS grants.
    pub grants: Vec<(String, GrantEntry)>,
    /// Reverse index from key ID to grant IDs.
    pub key_grants: Vec<(String, Vec<String>)>,
}

/// In-memory KMS state store.
#[derive(Debug)]
pub struct KmsStore {
    /// Keys indexed by key ID.
    pub keys: DashMap<String, KmsKey>,
    /// Aliases indexed by alias name.
    pub aliases: DashMap<String, AliasEntry>,
    /// Grants indexed by grant ID.
    pub grants: DashMap<String, GrantEntry>,
    /// Index: key ID -> set of grant IDs for that key.
    pub key_grants: DashMap<String, Vec<String>>,
    /// Default account ID.
    pub account_id: String,
    /// Default region.
    pub region: String,
}

impl KmsStore {
    /// Create a new empty store.
    pub fn new(account_id: String, region: String) -> Self {
        Self {
            keys: DashMap::new(),
            aliases: DashMap::new(),
            grants: DashMap::new(),
            key_grants: DashMap::new(),
            account_id,
            region,
        }
    }

    /// Clear all stored keys, aliases, and grants.
    pub fn clear(&self) {
        self.keys.clear();
        self.aliases.clear();
        self.grants.clear();
        self.key_grants.clear();
    }

    /// Export a point-in-time snapshot of all KMS keys, aliases, and grants.
    #[must_use]
    pub fn export_snapshot(&self) -> KmsStoreSnapshot {
        KmsStoreSnapshot {
            keys: self
                .keys
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            aliases: self
                .aliases
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            grants: self
                .grants
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            key_grants: self
                .key_grants
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
        }
    }

    /// Replace all KMS store state from a previously exported snapshot.
    pub fn import_snapshot(&self, snapshot: KmsStoreSnapshot) {
        self.clear();
        for (k, v) in snapshot.keys {
            self.keys.insert(k, v);
        }
        for (k, v) in snapshot.aliases {
            self.aliases.insert(k, v);
        }
        for (k, v) in snapshot.grants {
            self.grants.insert(k, v);
        }
        for (k, v) in snapshot.key_grants {
            self.key_grants.insert(k, v);
        }
    }

    /// Get a key by ID.
    pub fn get_key(&self, key_id: &str) -> Option<KmsKey> {
        self.keys.get(key_id).map(|r| r.value().clone())
    }

    /// Insert or update a key.
    pub fn put_key(&self, key: KmsKey) {
        self.keys.insert(key.key_id.clone(), key);
    }

    /// Get an alias by name.
    pub fn get_alias(&self, alias_name: &str) -> Option<AliasEntry> {
        self.aliases.get(alias_name).map(|r| r.value().clone())
    }

    /// Insert or update an alias.
    pub fn put_alias(&self, alias: AliasEntry) {
        self.aliases.insert(alias.alias_name.clone(), alias);
    }

    /// Remove an alias by name.
    pub fn remove_alias(&self, alias_name: &str) -> Option<AliasEntry> {
        self.aliases.remove(alias_name).map(|(_, v)| v)
    }

    /// List all aliases, optionally filtered by key ID.
    pub fn list_aliases(&self, key_id: Option<&str>) -> Vec<AliasEntry> {
        self.aliases
            .iter()
            .filter(|entry| key_id.is_none_or(|kid| entry.value().target_key_id == kid))
            .map(|entry| entry.value().clone())
            .collect()
    }

    /// Insert a grant.
    pub fn put_grant(&self, grant: GrantEntry) {
        let key_id = grant.key_id.clone();
        let grant_id = grant.grant_id.clone();
        self.grants.insert(grant.grant_id.clone(), grant);
        self.key_grants.entry(key_id).or_default().push(grant_id);
    }

    /// Get a grant by ID.
    pub fn get_grant(&self, grant_id: &str) -> Option<GrantEntry> {
        self.grants.get(grant_id).map(|r| r.value().clone())
    }

    /// List grants for a key.
    pub fn list_grants_for_key(&self, key_id: &str) -> Vec<GrantEntry> {
        self.key_grants
            .get(key_id)
            .map(|grant_ids| {
                grant_ids
                    .iter()
                    .filter_map(|gid| self.grants.get(gid).map(|r| r.value().clone()))
                    .filter(|g| !g.retired)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// List all grants that have the given retiring principal.
    pub fn list_retirable_grants(&self, retiring_principal: &str) -> Vec<GrantEntry> {
        self.grants
            .iter()
            .filter(|entry| {
                let g = entry.value();
                !g.retired
                    && g.retiring_principal
                        .as_deref()
                        .is_some_and(|rp| rp == retiring_principal)
            })
            .map(|entry| entry.value().clone())
            .collect()
    }

    /// Retire a grant by setting its retired flag.
    pub fn retire_grant(&self, grant_id: &str) -> bool {
        if let Some(mut grant) = self.grants.get_mut(grant_id) {
            grant.retired = true;
            true
        } else {
            false
        }
    }

    /// Retire a grant by its opaque `grant_token`.
    pub fn retire_grant_by_token(&self, grant_token: &str) -> bool {
        let grant_id = self
            .grants
            .iter()
            .find(|entry| entry.value().grant_token == grant_token)
            .map(|entry| entry.key().clone());
        grant_id.is_some_and(|gid| self.retire_grant(&gid))
    }

    /// Remove a grant entirely (revoke).
    pub fn remove_grant(&self, grant_id: &str) -> Option<GrantEntry> {
        if let Some((_, grant)) = self.grants.remove(grant_id) {
            // Also remove from key_grants index.
            if let Some(mut grant_ids) = self.key_grants.get_mut(&grant.key_id) {
                grant_ids.retain(|id| id != grant_id);
            }
            Some(grant)
        } else {
            None
        }
    }

    /// Get tags for a key as a HashMap.
    pub fn get_tags(&self, key_id: &str) -> HashMap<String, String> {
        self.keys
            .get(key_id)
            .map(|r| r.value().tags.clone())
            .unwrap_or_default()
    }
}
