//! Live bridge connecting [`rustack_core::iam_eval::IamEvaluator`] to
//! `rustack-sts-core` (temporary credentials & session expiration),
//! `rustack-iam-core` (users, roles, groups, managed/inline policies),
//! and `rustack-s3-core` (live S3 bucket resource policies).

#[cfg(any(feature = "iam", feature = "sts", feature = "s3", feature = "sqs"))]
use std::sync::Arc;

#[cfg(any(feature = "iam", feature = "sts", feature = "s3", feature = "sqs"))]
use rustack_core::iam_eval::PolicyDocument;
use rustack_core::iam_eval::{LivePolicyResolution, LivePolicyResolver};
#[cfg(feature = "iam")]
use rustack_iam_core::{provider::RustackIam, store::IamStore};
#[cfg(feature = "s3")]
use rustack_s3_core::provider::RustackS3;
#[cfg(feature = "sqs")]
use rustack_sqs_core::provider::RustackSqs;
#[cfg(feature = "sts")]
use rustack_sts_core::{identity::CallerIdentity, provider::RustackSts};

/// Live resolver reading STS sessions, IAM policies + permissions boundaries,
/// S3 bucket policies, and SQS queue policies.
#[derive(Debug, Default)]
pub(crate) struct LiveAwsPolicyResolver {
    #[cfg(feature = "iam")]
    pub(crate) iam: Option<Arc<RustackIam>>,
    #[cfg(feature = "sts")]
    pub(crate) sts: Option<Arc<RustackSts>>,
    #[cfg(feature = "s3")]
    pub(crate) s3: Option<Arc<RustackS3>>,
    #[cfg(feature = "sqs")]
    pub(crate) sqs: Option<Arc<RustackSqs>>,
}

impl LivePolicyResolver for LiveAwsPolicyResolver {
    fn resolve(
        &self,
        principal: &str,
        session_token: Option<&str>,
        resource: &str,
        now_secs: i64,
    ) -> LivePolicyResolution {
        #[cfg_attr(
            not(any(feature = "iam", feature = "sts", feature = "s3", feature = "sqs")),
            allow(unused_mut)
        )]
        let mut out = LivePolicyResolution::default();

        // 1. Resolve STS credentials / temporary session expiration & inline session policy.
        #[cfg(feature = "sts")]
        let mut resolved_role: Option<String> = None;
        #[cfg(feature = "sts")]
        let mut resolved_user: Option<String> = None;

        #[cfg(feature = "sts")]
        if let Some(ref sts) = self.sts {
            if let Some(cred) = sts.state().credentials.get(principal) {
                if cred.expiration.is_some_and(|exp| exp <= now_secs) {
                    out.session_expired = true;
                    return out;
                }
                match &cred.identity {
                    CallerIdentity::AssumedRole { role_name, .. } => {
                        resolved_role = Some(role_name.clone());
                    }
                    CallerIdentity::User { user_name, .. } => {
                        resolved_user = Some(user_name.clone());
                    }
                    CallerIdentity::Root { .. } | CallerIdentity::FederatedUser { .. } => {}
                }
            }
            if let Some(tok) = session_token
                && let Some(sess) = sts.state().sessions.get(tok)
            {
                let expires_at = sess
                    .created_at
                    .saturating_add(i64::from(sess.duration_seconds));
                if expires_at <= now_secs {
                    out.session_expired = true;
                    return out;
                }
                if let Some(ref policy_json) = sess.policy
                    && let Ok(doc) = serde_json::from_str::<PolicyDocument>(policy_json)
                {
                    out.identity_policies.push(doc);
                }
            }
        }

        // 2. Resolve IAM identity policies + Permissions Boundaries for resolved role/user.
        #[cfg(feature = "iam")]
        if let Some(ref iam) = self.iam {
            let store = iam.store();
            #[cfg(feature = "sts")]
            if let Some(ref role_name) = resolved_role {
                collect_role_policies(
                    store,
                    role_name,
                    &mut out.identity_policies,
                    &mut out.permission_boundaries,
                );
            }
            #[cfg(feature = "sts")]
            let user_from_sts = resolved_user;
            #[cfg(not(feature = "sts"))]
            let user_from_sts: Option<String> = None;

            let user_name = user_from_sts.or_else(|| {
                store
                    .access_keys
                    .get(principal)
                    .map(|k| k.user_name.clone())
            });
            if let Some(user_name) = user_name {
                collect_user_policies(
                    store,
                    &user_name,
                    &mut out.identity_policies,
                    &mut out.permission_boundaries,
                );
            }
        }

        self.resolve_resource_policies(resource, &mut out);

        #[cfg(not(any(feature = "iam", feature = "sts", feature = "s3", feature = "sqs")))]
        let _ = (principal, session_token, resource, now_secs);

        out
    }
}

impl LiveAwsPolicyResolver {
    #[cfg_attr(not(any(feature = "s3", feature = "sqs")), allow(clippy::unused_self))]
    fn resolve_resource_policies(&self, resource: &str, out: &mut LivePolicyResolution) {
        // 3. Resolve live S3 bucket resource policy when targeting an S3 ARN.
        #[cfg(feature = "s3")]
        if let Some(ref s3) = self.s3
            && let Some(rest) = resource.strip_prefix("arn:aws:s3:::")
        {
            let bucket_name = rest.split('/').next().unwrap_or("");
            if !bucket_name.is_empty()
                && bucket_name != "*"
                && let Ok(bucket) = s3.state().get_bucket(bucket_name)
                && let Some(ref raw_policy) = *bucket.policy.read()
                && let Ok(doc) = serde_json::from_str::<PolicyDocument>(raw_policy)
            {
                out.resource_policies.push(doc);
            }
        }

        // 4. Resolve live SQS queue resource policy when targeting an SQS ARN.
        #[cfg(feature = "sqs")]
        if let Some(ref sqs) = self.sqs
            && resource.starts_with("arn:aws:sqs:")
            && let Some(queue_name) = resource.rsplit(':').next()
            && !queue_name.is_empty()
            && queue_name != "*"
            && let Some(raw_policy) = sqs.queue_policy(queue_name)
            && let Ok(doc) = serde_json::from_str::<PolicyDocument>(&raw_policy)
        {
            out.resource_policies.push(doc);
        }

        #[cfg(not(any(feature = "s3", feature = "sqs")))]
        let _ = (resource, out);
    }
}

#[cfg(feature = "iam")]
fn push_managed_policy(store: &IamStore, arn: &str, out: &mut Vec<PolicyDocument>) {
    if let Some(managed) = store.policies.get(arn)
        && let Some(ver) = managed
            .versions
            .iter()
            .find(|v| v.version_id == managed.default_version_id)
        && let Ok(doc) = serde_json::from_str::<PolicyDocument>(&ver.document)
    {
        out.push(doc);
    }
}

#[cfg(feature = "iam")]
fn collect_role_policies(
    store: &IamStore,
    role_name: &str,
    out: &mut Vec<PolicyDocument>,
    boundaries: &mut Vec<PolicyDocument>,
) {
    let Some(role) = store.roles.get(role_name) else {
        return;
    };
    for arn in &role.attached_policies {
        push_managed_policy(store, arn, out);
    }
    for raw in role.inline_policies.values() {
        if let Ok(doc) = serde_json::from_str::<PolicyDocument>(raw) {
            out.push(doc);
        }
    }
    if let Some(ref boundary_arn) = role.permissions_boundary {
        push_managed_policy(store, boundary_arn, boundaries);
    }
}

#[cfg(feature = "iam")]
fn collect_user_policies(
    store: &IamStore,
    user_name: &str,
    out: &mut Vec<PolicyDocument>,
    boundaries: &mut Vec<PolicyDocument>,
) {
    let Some(user) = store.users.get(user_name) else {
        return;
    };
    for arn in &user.attached_policies {
        push_managed_policy(store, arn, out);
    }
    for raw in user.inline_policies.values() {
        if let Ok(doc) = serde_json::from_str::<PolicyDocument>(raw) {
            out.push(doc);
        }
    }
    if let Some(ref boundary_arn) = user.permissions_boundary {
        push_managed_policy(store, boundary_arn, boundaries);
    }
    for group_name in &user.groups {
        if let Some(group) = store.groups.get(group_name) {
            for arn in &group.attached_policies {
                push_managed_policy(store, arn, out);
            }
            for raw in group.inline_policies.values() {
                if let Ok(doc) = serde_json::from_str::<PolicyDocument>(raw) {
                    out.push(doc);
                }
            }
        }
    }
}
