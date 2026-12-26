//! Multi-tenant isolation scope (`Account × Region × Namespace`).
//!
//! Extracts `(account_id, region, namespace)` from incoming AWS requests
//! (`SigV4` `Authorization` credential scope + `X-Rustack-Namespace` header) and
//! tracks active namespaces for zero-interference parallel CI runs.

use std::sync::atomic::{AtomicU64, Ordering};

use dashmap::DashMap;
use serde::Serialize;

/// Default namespace when no `X-Rustack-Namespace` header is supplied.
pub const DEFAULT_NAMESPACE: &str = "default";

/// Validate and normalize an `X-Rustack-Namespace` header value.
///
/// Returns `None` for empty, `"default"`, or invalid characters.
#[must_use]
pub fn normalize_isolated_namespace(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == DEFAULT_NAMESPACE
        || trimmed.len() > 32
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(trimmed)
}

/// Compute the `DynamoDB` table name prefix (`__ns__{ns}__`) for an isolated namespace.
#[must_use]
pub fn dynamodb_namespace_prefix(ns: &str) -> String {
    format!("__ns__{ns}__")
}

/// Compute an S3-bucket-valid namespace prefix (`ns-{slug}-`, lowercase ASCII
/// letters, digits, and hyphens only).
#[must_use]
pub fn s3_namespace_prefix(ns: &str) -> String {
    let slug: String = ns
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                b.to_ascii_lowercase() as char
            } else {
                '-'
            }
        })
        .collect();
    format!("ns-{slug}-")
}

/// Compute an SSM parameter path prefix (`/__ns__/{ns}`) for an isolated namespace.
#[must_use]
pub fn ssm_namespace_prefix(ns: &str) -> String {
    format!("/__ns__/{ns}")
}

/// Compute a Secrets Manager secret name prefix (`__ns__{ns}__`) for an isolated namespace.
#[must_use]
pub fn secret_namespace_prefix(ns: &str) -> String {
    format!("__ns__{ns}__")
}

/// Compute an SQS-valid queue name prefix (`ns-{slug}-`) for an isolated namespace.
#[must_use]
pub fn sqs_namespace_prefix(ns: &str) -> String {
    s3_namespace_prefix(ns)
}

/// Multi-tenant request scope.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TenantScope {
    /// 12-digit AWS account ID.
    pub account_id: Box<str>,
    /// AWS region (e.g. `"us-east-1"`).
    pub region: Box<str>,
    /// Logical isolation namespace (default `"default"`).
    pub namespace: Box<str>,
}

impl Default for TenantScope {
    fn default() -> Self {
        Self {
            account_id: Box::from("000000000000"),
            region: Box::from("us-east-1"),
            namespace: Box::from(DEFAULT_NAMESPACE),
        }
    }
}

impl TenantScope {
    /// Returns `true` when this scope uses a non-default isolation namespace.
    #[must_use]
    pub fn is_isolated_namespace(&self) -> bool {
        self.namespace.as_ref() != DEFAULT_NAMESPACE
    }

    /// Build a table/bucket prefix for non-default namespaces (`__ns__{ns}__{name}`).
    #[must_use]
    pub fn scoped_resource_name(&self, raw: &str) -> String {
        if self.is_isolated_namespace() {
            format!("__ns__{}__{raw}", self.namespace)
        } else {
            raw.to_owned()
        }
    }
}

/// Summary of one observed namespace returned by `GET /_rustack/namespaces`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NamespaceSummary {
    /// Namespace name.
    pub namespace: String,
    /// Total requests observed in this namespace.
    pub requests: u64,
}

/// Registry of active tenant namespaces observed by the gateway.
#[derive(Debug, Default)]
pub struct NamespaceRegistry {
    counts: DashMap<Box<str>, AtomicU64>,
}

impl NamespaceRegistry {
    /// Create a new namespace registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a request against `namespace` (zero-allocation steady state).
    pub fn observe(&self, namespace: &str) {
        if let Some(counter) = self.counts.get(namespace) {
            counter.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.counts
            .entry(namespace.into())
            .or_insert_with(|| AtomicU64::new(0))
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Remove a namespace entry after cleanup.
    #[must_use]
    pub fn remove(&self, namespace: &str) -> bool {
        self.counts.remove(namespace).is_some()
    }

    /// Reset all tracked namespaces.
    pub fn reset(&self) {
        self.counts.clear();
    }

    /// List all observed namespaces sorted alphabetically.
    #[must_use]
    pub fn list(&self) -> Vec<NamespaceSummary> {
        let mut out: Vec<NamespaceSummary> = self
            .counts
            .iter()
            .map(|e| NamespaceSummary {
                namespace: e.key().to_string(),
                requests: e.value().load(Ordering::Relaxed),
            })
            .collect();
        out.sort_by(|a, b| a.namespace.cmp(&b.namespace));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_prefix_isolated_namespaces_and_track_counts() {
        let def = TenantScope::default();
        assert!(!def.is_isolated_namespace());
        assert_eq!(def.scoped_resource_name("orders"), "orders");

        let iso = TenantScope {
            namespace: Box::from("ci-job-42"),
            ..TenantScope::default()
        };
        assert!(iso.is_isolated_namespace());
        assert_eq!(
            iso.scoped_resource_name("orders"),
            "__ns__ci-job-42__orders"
        );

        let reg = NamespaceRegistry::new();
        reg.observe("ci-job-42");
        reg.observe("ci-job-42");
        reg.observe("default");
        let list = reg.list();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].namespace, "ci-job-42");
        assert_eq!(list[0].requests, 2);
    }
}
