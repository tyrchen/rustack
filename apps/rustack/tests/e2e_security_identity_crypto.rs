//! Orthogonal black-box E2E test suite package 4/5 for Rustack:
//! IAM + STS + KMS + Secrets Manager + SSM + Cognito IDP (210 tests: e2e_1135..e2e_1344).

#![forbid(unsafe_code)]
#![allow(
    clippy::too_many_lines,
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation,
    clippy::assert_is_empty,
    clippy::similar_names
)]

#[allow(
    missing_docs,
    missing_debug_implementations,
    clippy::must_use_candidate
)]
#[path = "e2e/harness.rs"]
pub mod harness;

/// Shared XML, SigV4, JWT, and control-plane helpers for E2E suites.
mod helpers {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use bytes::Bytes;
    use http::{Method, StatusCode};
    use serde_json::{Value, json};

    use crate::harness::TestServer;

    /// Extract the first occurrence of `<tag>...</tag>` from an XML string.
    #[must_use]
    pub fn xml_tag(xml: &str, tag: &str) -> Option<String> {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        let rest = xml.split(&open).nth(1)?;
        rest.split(&close).next().map(str::to_owned)
    }

    /// Extract all occurrences of `<tag>...</tag>` from an XML string.
    #[must_use]
    pub fn xml_all_tags(xml: &str, tag: &str) -> Vec<String> {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        xml.split(&open)
            .skip(1)
            .filter_map(|chunk| chunk.split(&close).next().map(str::to_owned))
            .collect()
    }

    /// Percent-encode a form value for AWS Query (`application/x-www-form-urlencoded`).
    #[must_use]
    pub fn url_encode(val: &str) -> String {
        form_urlencoded::byte_serialize(val.as_bytes()).collect()
    }

    /// Build a `SigV4`-style Authorization header with given access key, region, and service.
    #[must_use]
    pub fn sigv4_auth(access_key: &str, region: &str, service: &str) -> String {
        format!(
            "AWS4-HMAC-SHA256 Credential={access_key}/20260101/{region}/{service}/aws4_request, \
             SignedHeaders=host, Signature=00"
        )
    }

    /// Send an IAM awsQuery RPC with automatic form-encoding of parameters.
    pub async fn iam_rpc(
        srv: &TestServer,
        action: &str,
        params: &[(&str, &str)],
    ) -> (StatusCode, String) {
        let mut body = format!("Action={action}&Version=2010-05-08");
        for (k, v) in params {
            body.push('&');
            body.push_str(k);
            body.push('=');
            body.push_str(&url_encode(v));
        }
        srv.form_rpc("iam", &body).await
    }

    /// Send an STS awsQuery RPC signed with optional access key and security token.
    pub async fn sts_rpc(
        srv: &TestServer,
        action: &str,
        params: &[(&str, &str)],
        access_key: Option<&str>,
        session_token: Option<&str>,
    ) -> (StatusCode, String) {
        let mut body = format!("Action={action}&Version=2011-06-15");
        for (k, v) in params {
            body.push('&');
            body.push_str(k);
            body.push('=');
            body.push_str(&url_encode(v));
        }
        let ak = access_key.unwrap_or("test");
        let auth = sigv4_auth(ak, "us-east-1", "sts");
        let mut hdrs: Vec<(&str, &str)> = vec![
            ("content-type", "application/x-www-form-urlencoded"),
            ("authorization", &auth),
        ];
        if let Some(tok) = session_token {
            hdrs.push(("x-amz-security-token", tok));
        }
        let (st, bytes) = srv
            .raw_http(Method::POST, "/", &hdrs, Some(Bytes::from(body)))
            .await
            .expect("sts_rpc transport");
        (st, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Install a named IAM policy via the Rustack control plane.
    pub async fn install_iam_policy(srv: &TestServer, name: &str, doc: Value) {
        let (st, body) = srv
            .raw_http(
                Method::POST,
                "/_rustack/iam/policies",
                &[("content-type", "application/json")],
                Some(Bytes::from(
                    json!({ "name": name, "document": doc }).to_string(),
                )),
            )
            .await
            .expect("install_iam_policy transport");
        assert!(st.is_success(), "install_iam_policy {name}: {st} {body:?}");
    }

    /// Switch Rustack IAM evaluation mode (`"off"`, `"audit"`, or `"enforce"`).
    pub async fn set_iam_mode(srv: &TestServer, mode: &str) {
        let (st, body) = srv
            .raw_http(
                Method::PUT,
                "/_rustack/iam/mode",
                &[("content-type", "application/json")],
                Some(Bytes::from(json!({ "mode": mode }).to_string())),
            )
            .await
            .expect("set_iam_mode transport");
        assert_eq!(st, StatusCode::OK, "set_iam_mode {mode}: {body:?}");
    }

    /// Decode a base64url JWT segment (0 = header, 1 = payload) as JSON.
    #[must_use]
    pub fn decode_jwt_segment(jwt: &str, index: usize) -> Value {
        let part = jwt.split('.').nth(index).expect("jwt segment missing");
        let raw = URL_SAFE_NO_PAD
            .decode(part)
            .expect("jwt segment valid base64url");
        serde_json::from_slice(&raw).expect("jwt segment valid json")
    }
}

#[path = "e2e_security_identity_crypto/suite_01_iam_entities_and_access_keys.rs"]
mod suite_01_iam_entities_and_access_keys;
#[path = "e2e_security_identity_crypto/suite_02_iam_policies_versions_boundaries.rs"]
mod suite_02_iam_policies_versions_boundaries;
#[path = "e2e_security_identity_crypto/suite_03_iam_enforce_evaluation_matrix.rs"]
mod suite_03_iam_enforce_evaluation_matrix;
#[path = "e2e_security_identity_crypto/suite_04_sts_tokens_federation_web_identity.rs"]
mod suite_04_sts_tokens_federation_web_identity;
#[path = "e2e_security_identity_crypto/suite_05_kms_symmetric_context_rotation.rs"]
mod suite_05_kms_symmetric_context_rotation;
#[path = "e2e_security_identity_crypto/suite_06_kms_asymmetric_hmac_aliases_grants.rs"]
mod suite_06_kms_asymmetric_hmac_aliases_grants;
#[path = "e2e_security_identity_crypto/suite_07_secretsmanager_versions_labels_policies.rs"]
mod suite_07_secretsmanager_versions_labels_policies;
#[path = "e2e_security_identity_crypto/suite_08_secretsmanager_rotation_passwords_tags.rs"]
mod suite_08_secretsmanager_rotation_passwords_tags;
#[path = "e2e_security_identity_crypto/suite_09_ssm_parameters_hierarchy_labels.rs"]
mod suite_09_ssm_parameters_hierarchy_labels;
#[path = "e2e_security_identity_crypto/suite_10_cognito_idp_pools_groups_jwt_flows.rs"]
mod suite_10_cognito_idp_pools_groups_jwt_flows;
