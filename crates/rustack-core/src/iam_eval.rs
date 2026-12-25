//! Three-mode IAM Policy Evaluator & Least-Privilege Generator (`/_rustack/iam/*`).
//!
//! Supports:
//! - [`IamMode::Off`]: zero-overhead single atomic load fast path (default).
//! - [`IamMode::Audit`]: allows all requests, evaluates attached policies, records violations, and
//!   synthesizes a minimal least-privilege IAM Policy JSON.
//! - [`IamMode::Enforce`]: strictly enforces explicit Deny > explicit Allow > implicit Deny
//!   semantics and rejects unauthorized requests with AWS `AccessDenied`.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::atomic::{AtomicU8, AtomicU64, Ordering},
};

use dashmap::DashMap;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

/// Enforcement mode for IAM policy evaluation.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IamMode {
    /// Disabled (zero overhead).
    #[default]
    Off,
    /// Observe all requests, record violations, and synthesize least-privilege policies.
    Audit,
    /// Enforce policy decisions and reject unauthorized requests with `403`/`AccessDenied`.
    Enforce,
}

impl IamMode {
    /// Parse from CLI / environment string.
    #[must_use]
    pub fn from_env_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "audit" => Self::Audit,
            "enforce" | "strict" => Self::Enforce,
            _ => Self::Off,
        }
    }

    const fn as_u8(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Audit => 1,
            Self::Enforce => 2,
        }
    }

    const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Audit,
            2 => Self::Enforce,
            _ => Self::Off,
        }
    }
}

/// String or array of strings in AWS IAM policy JSON (`Action`, `Resource`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StringOrVec {
    /// Single value.
    One(String),
    /// Multiple values.
    Many(Vec<String>),
}

impl StringOrVec {
    fn iter(&self) -> impl Iterator<Item = &str> {
        match self {
            Self::One(s) => std::slice::from_ref(s).iter().map(String::as_str),
            Self::Many(v) => v.iter().map(String::as_str),
        }
    }
}

/// One AWS IAM policy statement.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyStatement {
    /// Optional statement ID.
    #[serde(rename = "Sid", default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<String>,
    /// `"Allow"` or `"Deny"`.
    #[serde(rename = "Effect")]
    pub effect: String,
    /// Action pattern(s), e.g., `"dynamodb:GetItem"` or `"s3:*"`.
    #[serde(rename = "Action")]
    pub action: StringOrVec,
    /// Resource ARN pattern(s), e.g., `"arn:aws:s3:::my-bucket/*"` or `"*"`.
    #[serde(rename = "Resource")]
    pub resource: StringOrVec,
}

/// Standard AWS IAM policy document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyDocument {
    /// Policy language version (typically `"2012-10-17"`).
    #[serde(rename = "Version", default = "default_policy_version")]
    pub version: String,
    /// Ordered list of statements.
    #[serde(rename = "Statement")]
    pub statement: Vec<PolicyStatement>,
}

fn default_policy_version() -> String {
    "2012-10-17".to_owned()
}

/// Decision returned by [`IamEvaluator::evaluate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IamDecision {
    /// Request is authorized (or IAM mode is `Off`/`Audit`).
    Allow,
    /// Request must be rejected (`Enforce` mode + unauthorized).
    Deny,
}

/// Recorded policy violation in `Audit` or `Enforce` mode.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IamViolation {
    /// Principal / access key identifier.
    pub principal: String,
    /// AWS IAM action (e.g., `dynamodb:PutItem`, `s3:GetObject`).
    pub action: String,
    /// Target resource ARN.
    pub resource: String,
    /// Reason (`explicit_deny` or `implicit_deny`).
    pub reason: &'static str,
}

/// Audit summary + synthesized least-privilege IAM policy document.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IamAuditReport {
    /// Active IAM mode.
    pub mode: IamMode,
    /// Total requests evaluated.
    pub total_evaluated: u64,
    /// Requests allowed by active policies.
    pub allowed: u64,
    /// Requests denied by active policies (blocked in `Enforce`, logged in `Audit`).
    pub denied: u64,
    /// Number of currently installed policies.
    pub policy_count: usize,
    /// Recent violations (up to 200).
    pub recent_violations: Vec<IamViolation>,
    /// Auto-synthesized least-privilege IAM Policy JSON covering all observed calls.
    pub least_privilege_policy: PolicyDocument,
}

/// Thread-safe IAM policy evaluator and least-privilege synthesizer.
#[derive(Debug)]
pub struct IamEvaluator {
    mode: AtomicU8,
    policies: RwLock<BTreeMap<String, PolicyDocument>>,
    total_evaluated: AtomicU64,
    allowed: AtomicU64,
    denied: AtomicU64,
    /// Observed `(action, resource)` pairs for least-privilege synthesis.
    observed: DashMap<(String, String), u64>,
    violations: Mutex<VecDeque<IamViolation>>,
}

impl Default for IamEvaluator {
    fn default() -> Self {
        Self::new(IamMode::Off)
    }
}

impl IamEvaluator {
    /// Create a new evaluator in the specified [`IamMode`].
    #[must_use]
    pub fn new(mode: IamMode) -> Self {
        Self {
            mode: AtomicU8::new(mode.as_u8()),
            policies: RwLock::new(BTreeMap::new()),
            total_evaluated: AtomicU64::new(0),
            allowed: AtomicU64::new(0),
            denied: AtomicU64::new(0),
            observed: DashMap::new(),
            violations: Mutex::new(VecDeque::with_capacity(64)),
        }
    }

    /// Active evaluation mode.
    #[must_use]
    #[inline]
    pub fn mode(&self) -> IamMode {
        IamMode::from_u8(self.mode.load(Ordering::Relaxed))
    }

    /// Whether evaluation is active (`Audit` or `Enforce`).
    #[must_use]
    #[inline]
    pub fn is_active(&self) -> bool {
        self.mode() != IamMode::Off
    }

    /// Change the IAM mode at runtime.
    pub fn set_mode(&self, mode: IamMode) {
        self.mode.store(mode.as_u8(), Ordering::Release);
    }

    /// Install or replace a named policy document.
    pub fn put_policy(&self, name: String, document: PolicyDocument) {
        self.policies.write().insert(name, document);
    }

    /// Remove a named policy document.
    #[must_use]
    pub fn remove_policy(&self, name: &str) -> bool {
        self.policies.write().remove(name).is_some()
    }

    /// Clear all policies, audit counters, and observed actions.
    pub fn reset(&self) {
        self.policies.write().clear();
        self.observed.clear();
        self.violations.lock().clear();
        self.total_evaluated.store(0, Ordering::Relaxed);
        self.allowed.store(0, Ordering::Relaxed);
        self.denied.store(0, Ordering::Relaxed);
    }

    /// Evaluate a single request against installed policies.
    #[must_use]
    pub fn evaluate(&self, principal: &str, action: &str, resource: &str) -> IamDecision {
        let mode = self.mode();
        if mode == IamMode::Off {
            return IamDecision::Allow;
        }
        self.total_evaluated.fetch_add(1, Ordering::Relaxed);
        self.observed
            .entry((action.to_owned(), resource.to_owned()))
            .and_modify(|c| *c += 1)
            .or_insert(1);

        let policies = self.policies.read();
        let mut explicitly_allowed = false;
        let mut explicitly_denied = false;

        'outer: for doc in policies.values() {
            for stmt in &doc.statement {
                let action_match = stmt.action.iter().any(|pat| wildcard_match_ci(pat, action));
                if !action_match {
                    continue;
                }
                let resource_match = stmt
                    .resource
                    .iter()
                    .any(|pat| wildcard_match(pat, resource));
                if !resource_match {
                    continue;
                }
                if stmt.effect.eq_ignore_ascii_case("Deny") {
                    explicitly_denied = true;
                    break 'outer;
                }
                if stmt.effect.eq_ignore_ascii_case("Allow") {
                    explicitly_allowed = true;
                }
            }
        }
        drop(policies);

        if !explicitly_denied && explicitly_allowed {
            self.allowed.fetch_add(1, Ordering::Relaxed);
            return IamDecision::Allow;
        }

        self.denied.fetch_add(1, Ordering::Relaxed);
        let reason = if explicitly_denied {
            "explicit_deny"
        } else {
            "implicit_deny"
        };
        let mut violations = self.violations.lock();
        if violations.len() >= 200 {
            violations.pop_front();
        }
        violations.push_back(IamViolation {
            principal: principal.to_owned(),
            action: action.to_owned(),
            resource: resource.to_owned(),
            reason,
        });
        drop(violations);

        if mode == IamMode::Enforce {
            IamDecision::Deny
        } else {
            IamDecision::Allow
        }
    }

    /// Return the audit report including an auto-synthesized least-privilege policy.
    #[must_use]
    pub fn audit_report(&self) -> IamAuditReport {
        // Group observed actions by resource ARN to emit clean minimal statements.
        let mut by_resource: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for entry in &self.observed {
            let (action, resource) = entry.key();
            by_resource
                .entry(resource.clone())
                .or_default()
                .insert(action.clone());
        }
        let statements: Vec<PolicyStatement> = by_resource
            .into_iter()
            .enumerate()
            .map(|(idx, (resource, actions))| PolicyStatement {
                sid: Some(format!("Observed{}", idx + 1)),
                effect: "Allow".to_owned(),
                action: StringOrVec::Many(actions.into_iter().collect()),
                resource: StringOrVec::One(resource),
            })
            .collect();

        IamAuditReport {
            mode: self.mode(),
            total_evaluated: self.total_evaluated.load(Ordering::Relaxed),
            allowed: self.allowed.load(Ordering::Relaxed),
            denied: self.denied.load(Ordering::Relaxed),
            policy_count: self.policies.read().len(),
            recent_violations: self.violations.lock().iter().cloned().collect(),
            least_privilege_policy: PolicyDocument {
                version: "2012-10-17".to_owned(),
                statement: statements,
            },
        }
    }
}

/// Linear-time wildcard matcher supporting `*` and `?` (case-sensitive).
fn wildcard_match(pattern: &str, text: &str) -> bool {
    wildcard_match_bytes(pattern.as_bytes(), text.as_bytes(), false)
}

/// Linear-time wildcard matcher supporting `*` and `?` (ASCII case-insensitive).
fn wildcard_match_ci(pattern: &str, text: &str) -> bool {
    wildcard_match_bytes(pattern.as_bytes(), text.as_bytes(), true)
}

fn wildcard_match_bytes(pat: &[u8], txt: &[u8], ci: bool) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_idx, mut match_idx) = (None, 0usize);
    while ti < txt.len() {
        if pi < pat.len() && (pat[pi] == b'?' || eq_byte(pat[pi], txt[ti], ci)) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == b'*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

const fn eq_byte(a: u8, b: u8, ci: bool) -> bool {
    if ci {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_enforce_explicit_deny_over_allow_and_synthesize_least_privilege() {
        let eval = IamEvaluator::new(IamMode::Enforce);
        eval.put_policy(
            "app-role".to_owned(),
            PolicyDocument {
                version: "2012-10-17".to_owned(),
                statement: vec![
                    PolicyStatement {
                        sid: Some("AllowS3Read".to_owned()),
                        effect: "Allow".to_owned(),
                        action: StringOrVec::One("s3:Get*".to_owned()),
                        resource: StringOrVec::One("arn:aws:s3:::docs/*".to_owned()),
                    },
                    PolicyStatement {
                        sid: Some("DenySecrets".to_owned()),
                        effect: "Deny".to_owned(),
                        action: StringOrVec::One("s3:*".to_owned()),
                        resource: StringOrVec::One("arn:aws:s3:::docs/secret/*".to_owned()),
                    },
                ],
            },
        );

        assert_eq!(
            eval.evaluate("dev", "s3:GetObject", "arn:aws:s3:::docs/public/a.txt"),
            IamDecision::Allow
        );
        assert_eq!(
            eval.evaluate("dev", "s3:GetObject", "arn:aws:s3:::docs/secret/key.pem"),
            IamDecision::Deny
        );
        assert_eq!(
            eval.evaluate(
                "dev",
                "dynamodb:PutItem",
                "arn:aws:dynamodb:*:*:table/orders"
            ),
            IamDecision::Deny
        );

        let report = eval.audit_report();
        assert_eq!(report.allowed, 1);
        assert_eq!(report.denied, 2);
        assert_eq!(report.recent_violations.len(), 2);
        assert_eq!(report.least_privilege_policy.statement.len(), 3);
    }

    #[test]
    fn test_should_allow_in_audit_mode_while_recording_violations() {
        let eval = IamEvaluator::new(IamMode::Audit);
        assert_eq!(
            eval.evaluate("dev", "dynamodb:Scan", "arn:aws:dynamodb:*:*:table/users"),
            IamDecision::Allow
        );
        let report = eval.audit_report();
        assert_eq!(report.denied, 1);
        assert_eq!(report.recent_violations[0].reason, "implicit_deny");
    }
}
