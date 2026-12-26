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
    sync::{
        Arc,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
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

/// One AWS IAM policy statement (with optional `NotAction`, `NotResource`, and `Condition` block).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyStatement {
    /// Optional statement ID.
    #[serde(rename = "Sid", default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<String>,
    /// `"Allow"` or `"Deny"`.
    #[serde(rename = "Effect")]
    pub effect: String,
    /// Action pattern(s), e.g., `"dynamodb:GetItem"` or `"s3:*"`.
    #[serde(rename = "Action", default, skip_serializing_if = "Option::is_none")]
    pub action: Option<StringOrVec>,
    /// Negated action pattern(s) matching any action NOT in this list.
    #[serde(rename = "NotAction", default, skip_serializing_if = "Option::is_none")]
    pub not_action: Option<StringOrVec>,
    /// Resource ARN pattern(s), e.g., `"arn:aws:s3:::my-bucket/*"` or `"*"`.
    #[serde(rename = "Resource", default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<StringOrVec>,
    /// Negated resource ARN pattern(s) matching any resource NOT in this list.
    #[serde(
        rename = "NotResource",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub not_resource: Option<StringOrVec>,
    /// Optional AWS IAM `Condition` map: `{ operator: { key: value_or_list } }`.
    #[serde(
        rename = "Condition",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub condition: BTreeMap<String, BTreeMap<String, StringOrVec>>,
}

/// Evaluation context for a single AWS request.
#[derive(Debug, Clone, Default)]
pub struct IamEvalContext<'a> {
    /// Access key ID or caller principal identifier.
    pub principal: &'a str,
    /// Optional STS `X-Amz-Security-Token`.
    pub session_token: Option<&'a str>,
    /// AWS action (e.g. `"dynamodb:PutItem"`, `"s3:GetObject"`).
    pub action: &'a str,
    /// Target resource ARN.
    pub resource: &'a str,
    /// Optional caller IP address for `aws:SourceIp` conditions.
    pub source_ip: Option<&'a str>,
    /// Optional AWS region for `aws:RequestedRegion` conditions.
    pub region: Option<&'a str>,
}

/// Live identity + policy resolution returned by [`LivePolicyResolver`].
#[derive(Debug, Default)]
pub struct LivePolicyResolution {
    /// Whether the supplied STS temporary session token is expired against
    /// [`crate::clock::SimClock`].
    pub session_expired: bool,
    /// Identity-based policies attached to the resolved IAM user/role/session.
    pub identity_policies: Vec<PolicyDocument>,
    /// Optional IAM permissions boundary policies (evaluated as Identity Allow ∩ Boundary Allow).
    pub permission_boundaries: Vec<PolicyDocument>,
    /// Resource-based policies (e.g. S3 Bucket Policy / SQS Queue Policy) attached to the target.
    pub resource_policies: Vec<PolicyDocument>,
}

/// Pluggable bridge connecting [`IamEvaluator`] to live `rustack-iam-core`,
/// `rustack-sts-core`, and resource-policy providers (S3/SQS) without introducing
/// cyclic crate dependencies.
pub trait LivePolicyResolver: Send + Sync + std::fmt::Debug {
    /// Resolve live identity & resource policies for an incoming request.
    fn resolve(
        &self,
        principal: &str,
        session_token: Option<&str>,
        resource: &str,
        now_secs: i64,
    ) -> LivePolicyResolution;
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
    resource_policies: RwLock<BTreeMap<String, PolicyDocument>>,
    live_resolver: RwLock<Option<Arc<dyn LivePolicyResolver>>>,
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
            resource_policies: RwLock::new(BTreeMap::new()),
            live_resolver: RwLock::new(None),
            total_evaluated: AtomicU64::new(0),
            allowed: AtomicU64::new(0),
            denied: AtomicU64::new(0),
            observed: DashMap::new(),
            violations: Mutex::new(VecDeque::with_capacity(64)),
        }
    }

    /// Attach a live STS/IAM/resource policy resolver.
    pub fn set_live_resolver(&self, resolver: Arc<dyn LivePolicyResolver>) {
        *self.live_resolver.write() = Some(resolver);
    }

    /// Install or replace a resource-based policy (e.g. S3 Bucket Policy / SQS Queue Policy).
    pub fn put_resource_policy(&self, resource_arn: String, document: PolicyDocument) {
        self.resource_policies
            .write()
            .insert(resource_arn, document);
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
        self.resource_policies.write().clear();
        self.observed.clear();
        self.violations.lock().clear();
        self.total_evaluated.store(0, Ordering::Relaxed);
        self.allowed.store(0, Ordering::Relaxed);
        self.denied.store(0, Ordering::Relaxed);
    }

    /// Evaluate a single request against installed and live policies.
    #[must_use]
    pub fn evaluate(&self, principal: &str, action: &str, resource: &str) -> IamDecision {
        self.evaluate_context(&IamEvalContext {
            principal,
            session_token: None,
            action,
            resource,
            source_ip: None,
            region: None,
        })
    }

    /// Evaluate a full request context (including STS session token, `Condition`
    /// blocks, live IAM/STS policies, and resource-based policies).
    #[must_use]
    pub fn evaluate_context(&self, ctx: &IamEvalContext<'_>) -> IamDecision {
        let mode = self.mode();
        if mode == IamMode::Off {
            return IamDecision::Allow;
        }
        self.total_evaluated.fetch_add(1, Ordering::Relaxed);
        self.observed
            .entry((ctx.action.to_owned(), ctx.resource.to_owned()))
            .and_modify(|c| *c += 1)
            .or_insert(1);

        let live = self.live_resolver.read().as_ref().map(|resolver| {
            resolver.resolve(
                ctx.principal,
                ctx.session_token,
                ctx.resource,
                crate::clock::global().now_secs(),
            )
        });

        if live.as_ref().is_some_and(|res| res.session_expired) {
            return self.record_denial(mode, ctx, "expired_session_token");
        }

        let mut explicitly_allowed = false;
        let mut explicitly_denied = false;

        let policies = self.policies.read();
        eval_documents(
            policies.values(),
            ctx,
            &mut explicitly_allowed,
            &mut explicitly_denied,
        );
        drop(policies);

        if !explicitly_denied {
            let res_policies = self.resource_policies.read();
            eval_documents(
                res_policies.values(),
                ctx,
                &mut explicitly_allowed,
                &mut explicitly_denied,
            );
        }

        if !explicitly_denied && let Some(ref resolved) = live {
            let mut identity_allowed = explicitly_allowed;
            eval_documents(
                resolved.identity_policies.iter(),
                ctx,
                &mut identity_allowed,
                &mut explicitly_denied,
            );
            if !explicitly_denied && !resolved.permission_boundaries.is_empty() {
                let mut boundary_allowed = false;
                eval_documents(
                    resolved.permission_boundaries.iter(),
                    ctx,
                    &mut boundary_allowed,
                    &mut explicitly_denied,
                );
                identity_allowed = identity_allowed && boundary_allowed;
            }
            explicitly_allowed = identity_allowed;
            if !explicitly_denied {
                eval_documents(
                    resolved.resource_policies.iter(),
                    ctx,
                    &mut explicitly_allowed,
                    &mut explicitly_denied,
                );
            }
        }

        if !explicitly_denied && explicitly_allowed {
            self.allowed.fetch_add(1, Ordering::Relaxed);
            return IamDecision::Allow;
        }

        let reason = if explicitly_denied {
            "explicit_deny"
        } else {
            "implicit_deny"
        };
        self.record_denial(mode, ctx, reason)
    }

    fn record_denial(
        &self,
        mode: IamMode,
        ctx: &IamEvalContext<'_>,
        reason: &'static str,
    ) -> IamDecision {
        self.denied.fetch_add(1, Ordering::Relaxed);
        let mut violations = self.violations.lock();
        if violations.len() >= 200 {
            violations.pop_front();
        }
        violations.push_back(IamViolation {
            principal: ctx.principal.to_owned(),
            action: ctx.action.to_owned(),
            resource: ctx.resource.to_owned(),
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
                action: Some(StringOrVec::Many(actions.into_iter().collect())),
                not_action: None,
                resource: Some(StringOrVec::One(resource)),
                not_resource: None,
                condition: BTreeMap::new(),
            })
            .collect();

        IamAuditReport {
            mode: self.mode(),
            total_evaluated: self.total_evaluated.load(Ordering::Relaxed),
            allowed: self.allowed.load(Ordering::Relaxed),
            denied: self.denied.load(Ordering::Relaxed),
            policy_count: self.policies.read().len() + self.resource_policies.read().len(),
            recent_violations: self.violations.lock().iter().cloned().collect(),
            least_privilege_policy: PolicyDocument {
                version: "2012-10-17".to_owned(),
                statement: statements,
            },
        }
    }
}

fn eval_documents<'a>(
    docs: impl Iterator<Item = &'a PolicyDocument>,
    ctx: &IamEvalContext<'_>,
    explicitly_allowed: &mut bool,
    explicitly_denied: &mut bool,
) {
    for doc in docs {
        for stmt in &doc.statement {
            let action_match = match (&stmt.action, &stmt.not_action) {
                (Some(actions), _) => actions.iter().any(|pat| wildcard_match_ci(pat, ctx.action)),
                (None, Some(not_actions)) => !not_actions
                    .iter()
                    .any(|pat| wildcard_match_ci(pat, ctx.action)),
                (None, None) => false,
            };
            if !action_match {
                continue;
            }
            let resource_match = match (&stmt.resource, &stmt.not_resource) {
                (Some(resources), _) => resources
                    .iter()
                    .any(|pat| wildcard_match(pat, ctx.resource)),
                (None, Some(not_resources)) => !not_resources
                    .iter()
                    .any(|pat| wildcard_match(pat, ctx.resource)),
                (None, None) => false,
            };
            if !resource_match {
                continue;
            }
            if !conditions_match(&stmt.condition, ctx) {
                continue;
            }
            if stmt.effect.eq_ignore_ascii_case("Deny") {
                *explicitly_denied = true;
                return;
            }
            if stmt.effect.eq_ignore_ascii_case("Allow") {
                *explicitly_allowed = true;
            }
        }
    }
}

fn resolve_condition_key<'a>(key: &str, ctx: &'a IamEvalContext<'a>) -> Option<&'a str> {
    match key.to_ascii_lowercase().as_str() {
        "aws:username" | "aws:principalarn" | "aws:userid" => Some(ctx.principal),
        "aws:requestedregion" => ctx.region,
        "aws:sourceip" => ctx.source_ip,
        "aws:securetransport" => Some("true"),
        _ => None,
    }
}

fn ipv4_matches_cidr(ip_str: &str, cidr_or_ip: &str) -> bool {
    let Ok(ip) = ip_str.parse::<std::net::Ipv4Addr>() else {
        return false;
    };
    if let Some((net_str, prefix_str)) = cidr_or_ip.split_once('/') {
        let Ok(net) = net_str.parse::<std::net::Ipv4Addr>() else {
            return false;
        };
        let Ok(prefix) = prefix_str.parse::<u32>() else {
            return false;
        };
        if prefix > 32 {
            return false;
        }
        let mask = if prefix == 0 {
            0u32
        } else {
            u32::MAX.checked_shl(32 - prefix).unwrap_or(0)
        };
        (u32::from(ip) & mask) == (u32::from(net) & mask)
    } else {
        cidr_or_ip
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|target| target == ip)
    }
}

fn conditions_match(
    conditions: &BTreeMap<String, BTreeMap<String, StringOrVec>>,
    ctx: &IamEvalContext<'_>,
) -> bool {
    for (op, kv_map) in conditions {
        for (key, expected) in kv_map {
            let resolved = resolve_condition_key(key, ctx);
            if op == "Null" {
                let want_null = expected.iter().any(|v| v.eq_ignore_ascii_case("true"));
                let is_null = resolved.is_none();
                if is_null != want_null {
                    return false;
                }
                continue;
            }
            let actual = resolved.unwrap_or("");
            let matched = match op.as_str() {
                "StringEquals" | "ArnEquals" => expected.iter().any(|v| actual == v),
                "StringEqualsIgnoreCase" | "Bool" => {
                    expected.iter().any(|v| actual.eq_ignore_ascii_case(v))
                }
                "StringNotEquals" | "ArnNotEquals" => expected.iter().all(|v| actual != v),
                "StringNotEqualsIgnoreCase" => {
                    expected.iter().all(|v| !actual.eq_ignore_ascii_case(v))
                }
                "StringLike" | "ArnLike" => expected.iter().any(|v| wildcard_match(v, actual)),
                "StringNotLike" | "ArnNotLike" => {
                    expected.iter().all(|v| !wildcard_match(v, actual))
                }
                "NumericEquals" => actual.parse::<f64>().is_ok_and(|a| {
                    expected
                        .iter()
                        .any(|v| v.parse::<f64>().is_ok_and(|b| (a - b).abs() < f64::EPSILON))
                }),
                "NumericNotEquals" => actual.parse::<f64>().is_ok_and(|a| {
                    expected.iter().all(|v| {
                        v.parse::<f64>()
                            .is_ok_and(|b| (a - b).abs() >= f64::EPSILON)
                    })
                }),
                "NumericLessThan" => actual.parse::<f64>().is_ok_and(|a| {
                    expected
                        .iter()
                        .any(|v| v.parse::<f64>().is_ok_and(|b| a < b))
                }),
                "NumericLessThanEquals" => actual.parse::<f64>().is_ok_and(|a| {
                    expected
                        .iter()
                        .any(|v| v.parse::<f64>().is_ok_and(|b| a <= b))
                }),
                "NumericGreaterThan" => actual.parse::<f64>().is_ok_and(|a| {
                    expected
                        .iter()
                        .any(|v| v.parse::<f64>().is_ok_and(|b| a > b))
                }),
                "NumericGreaterThanEquals" => actual.parse::<f64>().is_ok_and(|a| {
                    expected
                        .iter()
                        .any(|v| v.parse::<f64>().is_ok_and(|b| a >= b))
                }),
                "IpAddress" => expected.iter().any(|v| ipv4_matches_cidr(actual, v)),
                "NotIpAddress" => expected.iter().all(|v| !ipv4_matches_cidr(actual, v)),
                _ => true,
            };
            if !matched {
                return false;
            }
        }
    }
    true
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
    while let Some(&tb) = txt.get(ti) {
        if let Some(&pb) = pat.get(pi)
            && (pb == b'?' || eq_byte(pb, tb, ci))
        {
            pi += 1;
            ti += 1;
        } else if pat.get(pi) == Some(&b'*') {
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
    while pat.get(pi) == Some(&b'*') {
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
                        action: Some(StringOrVec::One("s3:Get*".to_owned())),
                        not_action: None,
                        resource: Some(StringOrVec::One("arn:aws:s3:::docs/*".to_owned())),
                        not_resource: None,
                        condition: BTreeMap::new(),
                    },
                    PolicyStatement {
                        sid: Some("DenySecrets".to_owned()),
                        effect: "Deny".to_owned(),
                        action: Some(StringOrVec::One("s3:*".to_owned())),
                        not_action: None,
                        resource: Some(StringOrVec::One("arn:aws:s3:::docs/secret/*".to_owned())),
                        not_resource: None,
                        condition: BTreeMap::new(),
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

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(48))]

        #[test]
        fn test_should_uphold_iam_explicit_deny_and_implicit_deny_invariants(
            allow_s3_get in proptest::prelude::any::<bool>(),
            allow_s3_put in proptest::prelude::any::<bool>(),
            allow_star in proptest::prelude::any::<bool>(),
            deny_s3_get in proptest::prelude::any::<bool>(),
            deny_all_s3 in proptest::prelude::any::<bool>(),
        ) {
            let eval = IamEvaluator::new(IamMode::Enforce);
            let mut statements = Vec::new();
            if allow_s3_get {
                statements.push(PolicyStatement {
                    sid: None,
                    effect: "Allow".to_owned(),
                    action: Some(StringOrVec::One("s3:GetObject".to_owned())),
                    not_action: None,
                    resource: Some(StringOrVec::One("arn:aws:s3:::bucket/*".to_owned())),
                    not_resource: None,
                    condition: BTreeMap::new(),
                });
            }
            if allow_s3_put {
                statements.push(PolicyStatement {
                    sid: None,
                    effect: "Allow".to_owned(),
                    action: Some(StringOrVec::One("s3:PutObject".to_owned())),
                    not_action: None,
                    resource: Some(StringOrVec::One("arn:aws:s3:::bucket/*".to_owned())),
                    not_resource: None,
                    condition: BTreeMap::new(),
                });
            }
            if allow_star {
                statements.push(PolicyStatement {
                    sid: None,
                    effect: "Allow".to_owned(),
                    action: Some(StringOrVec::One("s3:*".to_owned())),
                    not_action: None,
                    resource: Some(StringOrVec::One("*".to_owned())),
                    not_resource: None,
                    condition: BTreeMap::new(),
                });
            }
            if deny_s3_get {
                statements.push(PolicyStatement {
                    sid: None,
                    effect: "Deny".to_owned(),
                    action: Some(StringOrVec::One("s3:GetObject".to_owned())),
                    not_action: None,
                    resource: Some(StringOrVec::One("arn:aws:s3:::bucket/*".to_owned())),
                    not_resource: None,
                    condition: BTreeMap::new(),
                });
            }
            if deny_all_s3 {
                statements.push(PolicyStatement {
                    sid: None,
                    effect: "Deny".to_owned(),
                    action: Some(StringOrVec::One("s3:*".to_owned())),
                    not_action: None,
                    resource: Some(StringOrVec::One("*".to_owned())),
                    not_resource: None,
                    condition: BTreeMap::new(),
                });
            }
            eval.put_policy(
                "prop-policy".to_owned(),
                PolicyDocument {
                    version: "2012-10-17".to_owned(),
                    statement: statements,
                },
            );

            // Invariant 1 & 2: Explicit Deny always overrides any Allow; Implicit Deny when no Allow matches.
            let expected_get = if deny_s3_get || deny_all_s3 {
                IamDecision::Deny
            } else if allow_s3_get || allow_star {
                IamDecision::Allow
            } else {
                IamDecision::Deny
            };
            assert_eq!(
                eval.evaluate("user", "s3:GetObject", "arn:aws:s3:::bucket/obj"),
                expected_get
            );

            let expected_put = if deny_all_s3 {
                IamDecision::Deny
            } else if allow_s3_put || allow_star {
                IamDecision::Allow
            } else {
                IamDecision::Deny
            };
            assert_eq!(
                eval.evaluate("user", "s3:PutObject", "arn:aws:s3:::bucket/obj"),
                expected_put
            );

            // Invariant 3: Unrelated service actions are never allowed by s3-scoped policies.
            assert_eq!(
                eval.evaluate("user", "dynamodb:DeleteTable", "arn:aws:dynamodb:*:*:table/t"),
                IamDecision::Deny
            );
        }
    }
}
