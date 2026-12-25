//! Suite 04: STS Tokens, AssumeRole, Session & Federation Tokens, Web Identity / SAML,
//! SimClock Expiry & Live IAM Enforce Integration (21 tests: e2e_1198..e2e_1218).

use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::json;

use crate::{
    harness::{TestServer, uid},
    helpers::{iam_rpc, set_iam_mode, sigv4_auth, sts_rpc, xml_tag},
};

const TRUST_ALL: &str = concat!(
    r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
    r#""Principal":{"AWS":"*"},"Action":"sts:AssumeRole"}]}"#
);

#[tokio::test]
async fn e2e_1198_sts_get_caller_identity_root_default_and_unknown_key() {
    let srv = TestServer::spawn().await;
    let (st, xml) = sts_rpc(&srv, "GetCallerIdentity", &[], None, None).await;
    assert_eq!(st, StatusCode::OK, "GetCallerIdentity: {xml}");
    assert_eq!(xml_tag(&xml, "Account").as_deref(), Some("000000000000"));
    assert_eq!(
        xml_tag(&xml, "Arn").as_deref(),
        Some("arn:aws:iam::000000000000:root")
    );
    assert_eq!(xml_tag(&xml, "UserId").as_deref(), Some("000000000000"));

    // Unknown access key falls back to default account root identity.
    let (st2, xml2) = sts_rpc(
        &srv,
        "GetCallerIdentity",
        &[],
        Some("AKIAUNKNOWN000000000"),
        None,
    )
    .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(xml_tag(&xml2, "Account").as_deref(), Some("000000000000"));
}

#[tokio::test]
async fn e2e_1199_sts_get_caller_identity_for_assumed_role_temporary_credentials() {
    let srv = TestServer::spawn().await;
    let role_arn = "arn:aws:iam::111122223333:role/DataAnalyst";
    let (st, ax) = sts_rpc(
        &srv,
        "AssumeRole",
        &[("RoleArn", role_arn), ("RoleSessionName", "analyst-01")],
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "AssumeRole: {ax}");
    let ak = xml_tag(&ax, "AccessKeyId").unwrap();
    let tok = xml_tag(&ax, "SessionToken").unwrap();
    assert!(ak.starts_with("ASIA"));

    let (st, id_xml) = sts_rpc(&srv, "GetCallerIdentity", &[], Some(&ak), Some(&tok)).await;
    assert_eq!(st, StatusCode::OK, "GetCallerIdentity: {id_xml}");
    assert_eq!(xml_tag(&id_xml, "Account").as_deref(), Some("111122223333"));
    assert_eq!(
        xml_tag(&id_xml, "Arn").as_deref(),
        Some("arn:aws:sts::111122223333:assumed-role/DataAnalyst/analyst-01")
    );
    assert!(xml_tag(&id_xml, "UserId").unwrap().ends_with(":analyst-01"));
}

#[tokio::test]
async fn e2e_1200_sts_get_caller_identity_for_federated_user_credentials() {
    let srv = TestServer::spawn().await;
    let (st, fx) = sts_rpc(
        &srv,
        "GetFederationToken",
        &[("Name", "fed-alice")],
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "GetFederationToken: {fx}");
    let ak = xml_tag(&fx, "AccessKeyId").unwrap();
    let tok = xml_tag(&fx, "SessionToken").unwrap();
    assert!(ak.starts_with("ASIA"));

    let (st, id_xml) = sts_rpc(&srv, "GetCallerIdentity", &[], Some(&ak), Some(&tok)).await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        xml_tag(&id_xml, "Arn")
            .unwrap()
            .ends_with(":federated-user/fed-alice")
    );
    assert_eq!(
        xml_tag(&id_xml, "UserId").as_deref(),
        Some("000000000000:fed-alice")
    );
}

#[tokio::test]
async fn e2e_1201_sts_assume_role_min_and_max_duration_bounds_accepted() {
    let srv = TestServer::spawn().await;
    let role_arn = "arn:aws:iam::000000000000:role/BoundRole";

    let (st_min, x_min) = sts_rpc(
        &srv,
        "AssumeRole",
        &[
            ("RoleArn", role_arn),
            ("RoleSessionName", "min-dur"),
            ("DurationSeconds", "900"),
        ],
        None,
        None,
    )
    .await;
    assert_eq!(st_min, StatusCode::OK, "min duration: {x_min}");
    assert!(xml_tag(&x_min, "Expiration").is_some());

    let (st_max, x_max) = sts_rpc(
        &srv,
        "AssumeRole",
        &[
            ("RoleArn", role_arn),
            ("RoleSessionName", "max-dur"),
            ("DurationSeconds", "43200"),
        ],
        None,
        None,
    )
    .await;
    assert_eq!(st_max, StatusCode::OK, "max duration: {x_max}");
    assert!(xml_tag(&x_max, "Expiration").is_some());
}

#[tokio::test]
async fn e2e_1202_sts_assume_role_duration_below_900_and_above_43200_rejected() {
    let srv = TestServer::spawn().await;
    let role_arn = "arn:aws:iam::000000000000:role/BoundRole";

    let (st_low, _) = sts_rpc(
        &srv,
        "AssumeRole",
        &[
            ("RoleArn", role_arn),
            ("RoleSessionName", "too-short"),
            ("DurationSeconds", "899"),
        ],
        None,
        None,
    )
    .await;
    assert_eq!(st_low, StatusCode::BAD_REQUEST);

    let (st_high, _) = sts_rpc(
        &srv,
        "AssumeRole",
        &[
            ("RoleArn", role_arn),
            ("RoleSessionName", "too-long"),
            ("DurationSeconds", "43201"),
        ],
        None,
        None,
    )
    .await;
    assert_eq!(st_high, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1203_sts_assume_role_invalid_arn_and_session_name_rejected() {
    let srv = TestServer::spawn().await;
    // User ARN instead of Role ARN.
    let (st1, _) = sts_rpc(
        &srv,
        "AssumeRole",
        &[
            ("RoleArn", "arn:aws:iam::000000000000:user/not-a-role"),
            ("RoleSessionName", "valid-sess"),
        ],
        None,
        None,
    )
    .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);

    // 1-char session name (min is 2).
    let (st2, _) = sts_rpc(
        &srv,
        "AssumeRole",
        &[
            ("RoleArn", "arn:aws:iam::000000000000:role/OkRole"),
            ("RoleSessionName", "x"),
        ],
        None,
        None,
    )
    .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);

    // Space in session name.
    let (st3, _) = sts_rpc(
        &srv,
        "AssumeRole",
        &[
            ("RoleArn", "arn:aws:iam::000000000000:role/OkRole"),
            ("RoleSessionName", "bad session"),
        ],
        None,
        None,
    )
    .await;
    assert_eq!(st3, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1204_sts_assume_role_with_external_id_and_source_identity() {
    let srv = TestServer::spawn().await;
    let (st, xml) = sts_rpc(
        &srv,
        "AssumeRole",
        &[
            ("RoleArn", "arn:aws:iam::000000000000:role/PartnerRole"),
            ("RoleSessionName", "partner-run"),
            ("ExternalId", "ext-tenant-42"),
            ("SourceIdentity", "alice@partner.io"),
        ],
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "AssumeRole: {xml}");
    assert_eq!(
        xml_tag(&xml, "SourceIdentity").as_deref(),
        Some("alice@partner.io")
    );
    assert!(xml_tag(&xml, "PackedPolicySize").is_some());
}

#[tokio::test]
async fn e2e_1205_sts_assume_role_with_session_tags_and_transitive_tag_keys() {
    let srv = TestServer::spawn().await;
    let (st, xml) = sts_rpc(
        &srv,
        "AssumeRole",
        &[
            ("RoleArn", "arn:aws:iam::000000000000:role/TagRole"),
            ("RoleSessionName", "tagged-sess"),
            ("Tags.member.1.Key", "department"),
            ("Tags.member.1.Value", "finance"),
            ("Tags.member.2.Key", "project"),
            ("Tags.member.2.Value", "ledger"),
            ("TransitiveTagKeys.member.1", "department"),
        ],
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "AssumeRole with tags: {xml}");
    let ak = xml_tag(&xml, "AccessKeyId").unwrap();
    let tok = xml_tag(&xml, "SessionToken").unwrap();

    // Role chaining using credentials from the tagged session succeeds.
    let (st2, xml2) = sts_rpc(
        &srv,
        "AssumeRole",
        &[
            ("RoleArn", "arn:aws:iam::000000000000:role/DownstreamRole"),
            ("RoleSessionName", "chained-sess"),
        ],
        Some(&ak),
        Some(&tok),
    )
    .await;
    assert_eq!(st2, StatusCode::OK, "Chained AssumeRole: {xml2}");
    assert!(
        xml_tag(&xml2, "Arn")
            .unwrap()
            .contains("assumed-role/DownstreamRole/chained-sess")
    );
}

#[tokio::test]
async fn e2e_1206_sts_assume_role_with_path_based_role_arn() {
    let srv = TestServer::spawn().await;
    let (st, xml) = sts_rpc(
        &srv,
        "AssumeRole",
        &[
            (
                "RoleArn",
                "arn:aws:iam::222233334444:role/division/sub/BatchWorker",
            ),
            ("RoleSessionName", "batch-1"),
        ],
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "AssumeRole path: {xml}");
    assert_eq!(
        xml_tag(&xml, "Arn").as_deref(),
        Some("arn:aws:sts::222233334444:assumed-role/BatchWorker/batch-1")
    );
}

#[tokio::test]
async fn e2e_1207_sts_assume_role_chained_session_from_assumed_role_creds() {
    let srv = TestServer::spawn().await;
    let (_, x1) = sts_rpc(
        &srv,
        "AssumeRole",
        &[
            ("RoleArn", "arn:aws:iam::000000000000:role/HopOne"),
            ("RoleSessionName", "hop1"),
        ],
        None,
        None,
    )
    .await;
    let ak1 = xml_tag(&x1, "AccessKeyId").unwrap();
    let tok1 = xml_tag(&x1, "SessionToken").unwrap();

    let (st2, x2) = sts_rpc(
        &srv,
        "AssumeRole",
        &[
            ("RoleArn", "arn:aws:iam::999988887777:role/HopTwo"),
            ("RoleSessionName", "hop2"),
        ],
        Some(&ak1),
        Some(&tok1),
    )
    .await;
    assert_eq!(st2, StatusCode::OK);
    let ak2 = xml_tag(&x2, "AccessKeyId").unwrap();
    let tok2 = xml_tag(&x2, "SessionToken").unwrap();
    assert_ne!(ak1, ak2);

    let (st_id, id_xml) = sts_rpc(&srv, "GetCallerIdentity", &[], Some(&ak2), Some(&tok2)).await;
    assert_eq!(st_id, StatusCode::OK);
    assert_eq!(xml_tag(&id_xml, "Account").as_deref(), Some("999988887777"));
    assert!(
        xml_tag(&id_xml, "Arn")
            .unwrap()
            .contains("assumed-role/HopTwo/hop2")
    );
}

#[tokio::test]
async fn e2e_1208_sts_get_session_token_default_and_custom_duration_bounds() {
    let srv = TestServer::spawn().await;
    let (st1, x1) = sts_rpc(&srv, "GetSessionToken", &[], None, None).await;
    assert_eq!(st1, StatusCode::OK, "GetSessionToken default: {x1}");
    let ak1 = xml_tag(&x1, "AccessKeyId").unwrap();
    assert!(ak1.starts_with("ASIA"));
    assert!(xml_tag(&x1, "SecretAccessKey").is_some());
    assert!(xml_tag(&x1, "SessionToken").is_some());

    // Min 900 and Max 129600 both succeed.
    let (st2, _) = sts_rpc(
        &srv,
        "GetSessionToken",
        &[("DurationSeconds", "900")],
        None,
        None,
    )
    .await;
    assert_eq!(st2, StatusCode::OK);
    let (st3, _) = sts_rpc(
        &srv,
        "GetSessionToken",
        &[("DurationSeconds", "129600")],
        None,
        None,
    )
    .await;
    assert_eq!(st3, StatusCode::OK);
}

#[tokio::test]
async fn e2e_1209_sts_get_session_token_duration_out_of_bounds_rejected() {
    let srv = TestServer::spawn().await;
    let (st_low, _) = sts_rpc(
        &srv,
        "GetSessionToken",
        &[("DurationSeconds", "600")],
        None,
        None,
    )
    .await;
    assert_eq!(st_low, StatusCode::BAD_REQUEST);

    let (st_high, _) = sts_rpc(
        &srv,
        "GetSessionToken",
        &[("DurationSeconds", "129601")],
        None,
        None,
    )
    .await;
    assert_eq!(st_high, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1210_sts_get_federation_token_custom_duration_and_invalid_name_rejected() {
    let srv = TestServer::spawn().await;
    let policy = concat!(
        r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
        r#""Action":"s3:*","Resource":"*"}]}"#
    );
    let (st, xml) = sts_rpc(
        &srv,
        "GetFederationToken",
        &[
            ("Name", "bob_fed"),
            ("DurationSeconds", "1800"),
            ("Policy", policy),
        ],
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "GetFederationToken: {xml}");
    assert!(
        xml_tag(&xml, "FederatedUserId")
            .unwrap()
            .ends_with(":bob_fed")
    );

    // 1-char name or >32 chars rejected.
    assert_eq!(
        sts_rpc(&srv, "GetFederationToken", &[("Name", "a")], None, None)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let long_name = "a".repeat(33);
    assert_eq!(
        sts_rpc(
            &srv,
            "GetFederationToken",
            &[("Name", &long_name)],
            None,
            None
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_1211_sts_assume_role_with_web_identity_real_cognito_rs256_jwt() {
    let srv = TestServer::spawn().await;
    // Issue a real Cognito RS256 ID token.
    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("sts-web") }),
        )
        .await;
    let pool_id = pool["UserPool"]["Id"].as_str().unwrap().to_owned();
    let (_, client) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pool_id, "ClientName": "web" }),
        )
        .await;
    let client_id = client["UserPoolClient"]["ClientId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminCreateUser",
            &json!({
                "UserPoolId": pool_id,
                "Username": "oidc-alice",
                "TemporaryPassword": "Password1!"
            }),
        )
        .await;
    let (st_auth, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "oidc-alice", "PASSWORD": "Password1!" }
            }),
        )
        .await;
    assert_eq!(st_auth, StatusCode::OK);
    let id_token = auth["AuthenticationResult"]["IdToken"]
        .as_str()
        .unwrap()
        .to_owned();

    let (st, xml) = sts_rpc(
        &srv,
        "AssumeRoleWithWebIdentity",
        &[
            ("RoleArn", "arn:aws:iam::000000000000:role/WebIdRole"),
            ("RoleSessionName", "cognito-web-sess"),
            ("WebIdentityToken", &id_token),
        ],
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "AssumeRoleWithWebIdentity: {xml}");
    assert_eq!(
        xml_tag(&xml, "Audience").as_deref(),
        Some(client_id.as_str())
    );
    assert!(xml_tag(&xml, "Provider").unwrap().contains(&pool_id));
    assert!(xml_tag(&xml, "SubjectFromWebIdentityToken").is_some());
    assert!(xml_tag(&xml, "AccessKeyId").unwrap().starts_with("ASIA"));
}

#[tokio::test]
async fn e2e_1212_sts_assume_role_with_web_identity_invalid_arn_and_duration_rejected() {
    let srv = TestServer::spawn().await;
    let (st_arn, _) = sts_rpc(
        &srv,
        "AssumeRoleWithWebIdentity",
        &[
            ("RoleArn", "not-an-arn"),
            ("RoleSessionName", "sess-bad"),
            (
                "WebIdentityToken",
                "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ4In0.sig",
            ),
        ],
        None,
        None,
    )
    .await;
    assert_eq!(st_arn, StatusCode::BAD_REQUEST);

    let (st_dur, _) = sts_rpc(
        &srv,
        "AssumeRoleWithWebIdentity",
        &[
            ("RoleArn", "arn:aws:iam::000000000000:role/WebRole"),
            ("RoleSessionName", "sess-dur"),
            (
                "WebIdentityToken",
                "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ4In0.sig",
            ),
            ("DurationSeconds", "100"),
        ],
        None,
        None,
    )
    .await;
    assert_eq!(st_dur, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1213_sts_assume_role_with_saml_custom_duration_and_invalid_arn_rejected() {
    let srv = TestServer::spawn().await;
    let (st, xml) = sts_rpc(
        &srv,
        "AssumeRoleWithSAML",
        &[
            ("RoleArn", "arn:aws:iam::555566667777:role/SamlAdmin"),
            (
                "PrincipalArn",
                "arn:aws:iam::555566667777:saml-provider/Okta",
            ),
            ("SAMLAssertion", "PHNhbWw+YXNzZXJ0aW9uPC9zYW1sPg=="),
            ("DurationSeconds", "1800"),
        ],
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "AssumeRoleWithSAML: {xml}");
    assert!(xml_tag(&xml, "AccessKeyId").unwrap().starts_with("ASIA"));
    assert!(
        xml_tag(&xml, "Arn")
            .unwrap()
            .contains("555566667777:assumed-role/SamlAdmin/")
    );
    assert_eq!(xml_tag(&xml, "SubjectType").as_deref(), Some("persistent"));

    let (st_bad, _) = sts_rpc(
        &srv,
        "AssumeRoleWithSAML",
        &[
            ("RoleArn", "arn:aws:iam::bad:role/X"),
            (
                "PrincipalArn",
                "arn:aws:iam::555566667777:saml-provider/Okta",
            ),
            ("SAMLAssertion", "PHNhbWw+PC9zYW1sPg=="),
        ],
        None,
        None,
    )
    .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1214_sts_get_access_key_info_for_assumed_role_and_cross_account_role() {
    let srv = TestServer::spawn().await;
    let (_, ax) = sts_rpc(
        &srv,
        "AssumeRole",
        &[
            ("RoleArn", "arn:aws:iam::777788889999:role/CrossAcct"),
            ("RoleSessionName", "xacct"),
        ],
        None,
        None,
    )
    .await;
    let ak = xml_tag(&ax, "AccessKeyId").unwrap();

    let (st, info) = sts_rpc(
        &srv,
        "GetAccessKeyInfo",
        &[("AccessKeyId", &ak)],
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "GetAccessKeyInfo: {info}");
    assert_eq!(xml_tag(&info, "Account").as_deref(), Some("777788889999"));
}

#[tokio::test]
async fn e2e_1215_sts_decode_authorization_message_returns_valid_json_and_requires_param() {
    let srv = TestServer::spawn().await;
    let (st, xml) = sts_rpc(
        &srv,
        "DecodeAuthorizationMessage",
        &[("EncodedMessage", "encoded-auth-payload-sample")],
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "DecodeAuthorizationMessage: {xml}");
    let raw_msg = xml_tag(&xml, "DecodedMessage").unwrap();
    let unescaped = raw_msg.replace("&quot;", "\"");
    let parsed: serde_json::Value = serde_json::from_str(&unescaped).expect("valid decoded JSON");
    assert_eq!(parsed["allowed"], false);

    // Missing EncodedMessage returns 400.
    let (st_miss, _) = sts_rpc(&srv, "DecodeAuthorizationMessage", &[], None, None).await;
    assert_eq!(st_miss, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1216_sts_expired_assumed_role_session_rejected_under_iam_enforce_after_simclock() {
    let srv = TestServer::spawn().await;
    let role = uid("exp-role");
    assert_eq!(
        iam_rpc(
            &srv,
            "CreateRole",
            &[("RoleName", &role), ("AssumeRolePolicyDocument", TRUST_ALL),]
        )
        .await
        .0,
        StatusCode::OK
    );
    let allow_all =
        r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":"*","Resource":"*"}]}"#;
    assert_eq!(
        iam_rpc(
            &srv,
            "PutRolePolicy",
            &[
                ("RoleName", &role),
                ("PolicyName", "all"),
                ("PolicyDocument", allow_all),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );

    let role_arn = format!("arn:aws:iam::000000000000:role/{role}");
    let (_, ax) = sts_rpc(
        &srv,
        "AssumeRole",
        &[
            ("RoleArn", &role_arn),
            ("RoleSessionName", "short-lived"),
            ("DurationSeconds", "900"),
        ],
        None,
        None,
    )
    .await;
    let ak = xml_tag(&ax, "AccessKeyId").unwrap();
    let tok = xml_tag(&ax, "SessionToken").unwrap();

    set_iam_mode(&srv, "enforce").await;
    let auth = sigv4_auth(&ak, "us-east-1", "dynamodb");
    let hdrs = [
        ("x-amz-target", "DynamoDB_20120810.ListTables"),
        ("content-type", "application/x-amz-json-1.0"),
        ("authorization", &auth),
        ("x-amz-security-token", &tok),
    ];

    // Before expiry -> allowed.
    let (st_ok, _) = srv
        .raw_http(Method::POST, "/", &hdrs, Some(Bytes::from_static(b"{}")))
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);

    // Advance SimClock past 900s -> session expired -> denied.
    srv.advance_clock(905, false).await;
    let (st_exp, _) = srv
        .raw_http(Method::POST, "/", &hdrs, Some(Bytes::from_static(b"{}")))
        .await
        .unwrap();
    assert_eq!(st_exp, StatusCode::BAD_REQUEST);

    let (_, audit) = srv
        .control_json(Method::GET, "/_rustack/iam/audit", None)
        .await;
    assert!(audit.to_string().contains("expired_session_token"));
}

#[tokio::test]
async fn e2e_1217_sts_expired_session_token_rejected_under_iam_enforce_after_simclock() {
    let srv = TestServer::spawn().await;
    let (_, sx) = sts_rpc(
        &srv,
        "GetSessionToken",
        &[("DurationSeconds", "900")],
        None,
        None,
    )
    .await;
    let ak = xml_tag(&sx, "AccessKeyId").unwrap();
    let tok = xml_tag(&sx, "SessionToken").unwrap();

    crate::helpers::install_iam_policy(
        &srv,
        "allow-all",
        json!({
            "Version": "2012-10-17",
            "Statement": [{ "Effect": "Allow", "Action": "*", "Resource": "*" }]
        }),
    )
    .await;
    set_iam_mode(&srv, "enforce").await;

    let auth = sigv4_auth(&ak, "us-east-1", "kms");
    let (st1, _) = srv
        .json_rpc_with_headers(
            "TrentService.ListKeys",
            &json!({}),
            &[("authorization", &auth), ("x-amz-security-token", &tok)],
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    srv.advance_clock(1000, false).await;
    let (st2, _) = srv
        .json_rpc_with_headers(
            "TrentService.ListKeys",
            &json!({}),
            &[("authorization", &auth), ("x-amz-security-token", &tok)],
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1218_sts_assumed_role_inherits_role_managed_and_inline_policies_in_enforce() {
    let srv = TestServer::spawn().await;
    let role = uid("inh-role");
    let pol = uid("inh-pol");
    assert_eq!(
        iam_rpc(
            &srv,
            "CreateRole",
            &[("RoleName", &role), ("AssumeRolePolicyDocument", TRUST_ALL),]
        )
        .await
        .0,
        StatusCode::OK
    );
    let m_doc = concat!(
        r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
        r#""Action":"kms:ListKeys","Resource":"*"}]}"#
    );
    let i_doc = concat!(
        r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
        r#""Action":"dynamodb:ListTables","Resource":"*"}]}"#
    );
    let (_, px) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pol), ("PolicyDocument", m_doc)],
    )
    .await;
    let p_arn = xml_tag(&px, "Arn").unwrap();
    assert_eq!(
        iam_rpc(
            &srv,
            "AttachRolePolicy",
            &[("RoleName", &role), ("PolicyArn", &p_arn)]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "PutRolePolicy",
            &[
                ("RoleName", &role),
                ("PolicyName", "inl"),
                ("PolicyDocument", i_doc),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );

    let role_arn = format!("arn:aws:iam::000000000000:role/{role}");
    let (_, ax) = sts_rpc(
        &srv,
        "AssumeRole",
        &[("RoleArn", &role_arn), ("RoleSessionName", "inh-sess")],
        None,
        None,
    )
    .await;
    let ak = xml_tag(&ax, "AccessKeyId").unwrap();
    let tok = xml_tag(&ax, "SessionToken").unwrap();

    set_iam_mode(&srv, "enforce").await;
    let kms_auth = sigv4_auth(&ak, "us-east-1", "kms");
    assert_eq!(
        srv.json_rpc_with_headers(
            "TrentService.ListKeys",
            &json!({}),
            &[("authorization", &kms_auth), ("x-amz-security-token", &tok)],
        )
        .await
        .0,
        StatusCode::OK
    );
    let ddb_auth = sigv4_auth(&ak, "us-east-1", "dynamodb");
    assert_eq!(
        srv.raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.ListTables"),
                ("content-type", "application/x-amz-json-1.0"),
                ("authorization", &ddb_auth),
                ("x-amz-security-token", &tok),
            ],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap()
        .0,
        StatusCode::OK
    );
    // Unpermitted SSM action denied.
    let ssm_auth = sigv4_auth(&ak, "us-east-1", "ssm");
    assert_eq!(
        srv.json_rpc_with_headers(
            "AmazonSSM.DescribeParameters",
            &json!({}),
            &[("authorization", &ssm_auth), ("x-amz-security-token", &tok)],
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}
