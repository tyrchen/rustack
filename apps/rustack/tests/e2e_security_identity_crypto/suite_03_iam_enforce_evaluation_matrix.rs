//! Suite 03: Live IAM Enforcement & Audit Evaluation Matrix — User/Group Union, Permissions
//! Boundaries, Condition Operators, S3 Resource Policies, Policy Version Live Switching, and
//! Least-Privilege Audit Synthesis (21 tests: e2e_1177..e2e_1197).

use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::{
    harness::{TestServer, uid},
    helpers::{iam_rpc, install_iam_policy, set_iam_mode, sigv4_auth, sts_rpc, xml_tag},
};

const TRUST_ALL: &str = concat!(
    r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
    r#""Principal":{"AWS":"*"},"Action":"sts:AssumeRole"}]}"#
);

async fn ddb_call_as(
    srv: &TestServer,
    ak: &str,
    region: &str,
    tok: Option<&str>,
    op: &str,
    payload: &Value,
) -> StatusCode {
    let auth = sigv4_auth(ak, region, "dynamodb");
    let target = format!("DynamoDB_20120810.{op}");
    let mut hdrs: Vec<(&str, &str)> = vec![
        ("x-amz-target", &target),
        ("content-type", "application/x-amz-json-1.0"),
        ("authorization", &auth),
    ];
    if let Some(t) = tok {
        hdrs.push(("x-amz-security-token", t));
    }
    srv.raw_http(
        Method::POST,
        "/",
        &hdrs,
        Some(Bytes::from(payload.to_string())),
    )
    .await
    .unwrap()
    .0
}

#[tokio::test]
async fn e2e_1177_iam_enforce_user_plus_group_managed_and_inline_policy_union() {
    let srv = TestServer::spawn().await;
    let user = uid("u-uni");
    let group = uid("g-uni");
    let pol = uid("p-uni");

    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(&srv, "CreateGroup", &[("GroupName", &group)])
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "AddUserToGroup",
            &[("GroupName", &group), ("UserName", &user)]
        )
        .await
        .0,
        StatusCode::OK
    );

    // User gets inline DynamoDB ListTables; Group gets managed KMS ListKeys.
    let u_doc = concat!(
        r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
        r#""Action":"dynamodb:ListTables","Resource":"*"}]}"#
    );
    let g_doc = concat!(
        r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
        r#""Action":"kms:ListKeys","Resource":"*"}]}"#
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "PutUserPolicy",
            &[
                ("UserName", &user),
                ("PolicyName", "u-ddb"),
                ("PolicyDocument", u_doc),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, px) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pol), ("PolicyDocument", g_doc)],
    )
    .await;
    let p_arn = xml_tag(&px, "Arn").unwrap();
    assert_eq!(
        iam_rpc(
            &srv,
            "AttachGroupPolicy",
            &[("GroupName", &group), ("PolicyArn", &p_arn)]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, akx) = iam_rpc(&srv, "CreateAccessKey", &[("UserName", &user)]).await;
    let ak = xml_tag(&akx, "AccessKeyId").unwrap();

    set_iam_mode(&srv, "enforce").await;

    // Both DynamoDB ListTables and KMS ListKeys allowed; SSM DescribeParameters implicitly denied.
    assert_eq!(
        ddb_call_as(&srv, &ak, "us-east-1", None, "ListTables", &json!({})).await,
        StatusCode::OK
    );
    let kms_auth = sigv4_auth(&ak, "us-east-1", "kms");
    let (st_kms, _) = srv
        .json_rpc_with_headers(
            "TrentService.ListKeys",
            &json!({}),
            &[("authorization", &kms_auth)],
        )
        .await;
    assert_eq!(st_kms, StatusCode::OK);

    let ssm_auth = sigv4_auth(&ak, "us-east-1", "ssm");
    let (st_ssm, _) = srv
        .json_rpc_with_headers(
            "AmazonSSM.DescribeParameters",
            &json!({}),
            &[("authorization", &ssm_auth)],
        )
        .await;
    assert_eq!(st_ssm, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1178_iam_enforce_group_explicit_deny_overrides_user_allow() {
    let srv = TestServer::spawn().await;
    let user = uid("u-gdeny");
    let group = uid("g-gdeny");
    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(&srv, "CreateGroup", &[("GroupName", &group)])
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "AddUserToGroup",
            &[("GroupName", &group), ("UserName", &user)]
        )
        .await
        .0,
        StatusCode::OK
    );

    let allow_all =
        r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":"*","Resource":"*"}]}"#;
    let deny_ddb = concat!(
        r#"{"Version":"2012-10-17","Statement":[{"Effect":"Deny","#,
        r#""Action":"dynamodb:ListTables","Resource":"*"}]}"#
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "PutUserPolicy",
            &[
                ("UserName", &user),
                ("PolicyName", "all"),
                ("PolicyDocument", allow_all),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "PutGroupPolicy",
            &[
                ("GroupName", &group),
                ("PolicyName", "no-ddb"),
                ("PolicyDocument", deny_ddb),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, akx) = iam_rpc(&srv, "CreateAccessKey", &[("UserName", &user)]).await;
    let ak = xml_tag(&akx, "AccessKeyId").unwrap();

    set_iam_mode(&srv, "enforce").await;
    assert_eq!(
        ddb_call_as(&srv, &ak, "us-east-1", None, "ListTables", &json!({})).await,
        StatusCode::BAD_REQUEST
    );
    // Other service (KMS ListKeys) remains allowed.
    let kms_auth = sigv4_auth(&ak, "us-east-1", "kms");
    let (st_kms, _) = srv
        .json_rpc_with_headers(
            "TrentService.ListKeys",
            &json!({}),
            &[("authorization", &kms_auth)],
        )
        .await;
    assert_eq!(st_kms, StatusCode::OK);
}

#[tokio::test]
async fn e2e_1179_iam_enforce_user_permissions_boundary_intersects_identity_policy() {
    let srv = TestServer::spawn().await;
    let pb_name = uid("pb-ddb");
    let pb_doc = concat!(
        r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
        r#""Action":"dynamodb:*","Resource":"*"}]}"#
    );
    let (_, pbx) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pb_name), ("PolicyDocument", pb_doc)],
    )
    .await;
    let pb_arn = xml_tag(&pbx, "Arn").unwrap();

    let user = uid("u-pb");
    assert_eq!(
        iam_rpc(
            &srv,
            "CreateUser",
            &[("UserName", &user), ("PermissionsBoundary", &pb_arn)]
        )
        .await
        .0,
        StatusCode::OK
    );
    // Identity policy allows everything (*), but boundary only allows dynamodb:*.
    let id_doc =
        r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":"*","Resource":"*"}]}"#;
    assert_eq!(
        iam_rpc(
            &srv,
            "PutUserPolicy",
            &[
                ("UserName", &user),
                ("PolicyName", "wide"),
                ("PolicyDocument", id_doc),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, akx) = iam_rpc(&srv, "CreateAccessKey", &[("UserName", &user)]).await;
    let ak = xml_tag(&akx, "AccessKeyId").unwrap();

    set_iam_mode(&srv, "enforce").await;
    assert_eq!(
        ddb_call_as(&srv, &ak, "us-east-1", None, "ListTables", &json!({})).await,
        StatusCode::OK
    );
    let kms_auth = sigv4_auth(&ak, "us-east-1", "kms");
    let (st_kms, _) = srv
        .json_rpc_with_headers(
            "TrentService.ListKeys",
            &json!({}),
            &[("authorization", &kms_auth)],
        )
        .await;
    assert_eq!(st_kms, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1180_iam_enforce_role_permissions_boundary_intersects_role_policy() {
    let srv = TestServer::spawn().await;
    let pb_name = uid("pb-role");
    let pb_doc = concat!(
        r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
        r#""Action":"kms:ListKeys","Resource":"*"}]}"#
    );
    let (_, pbx) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pb_name), ("PolicyDocument", pb_doc)],
    )
    .await;
    let pb_arn = xml_tag(&pbx, "Arn").unwrap();

    let role = uid("r-pb");
    assert_eq!(
        iam_rpc(
            &srv,
            "CreateRole",
            &[
                ("RoleName", &role),
                ("AssumeRolePolicyDocument", TRUST_ALL),
                ("PermissionsBoundary", &pb_arn),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    let id_doc =
        r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":"*","Resource":"*"}]}"#;
    assert_eq!(
        iam_rpc(
            &srv,
            "PutRolePolicy",
            &[
                ("RoleName", &role),
                ("PolicyName", "wide"),
                ("PolicyDocument", id_doc),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );

    let role_arn = format!("arn:aws:iam::000000000000:role/{role}");
    let (st, ax) = sts_rpc(
        &srv,
        "AssumeRole",
        &[("RoleArn", &role_arn), ("RoleSessionName", "pb-sess")],
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let ak = xml_tag(&ax, "AccessKeyId").unwrap();
    let tok = xml_tag(&ax, "SessionToken").unwrap();

    set_iam_mode(&srv, "enforce").await;
    // kms:ListKeys is in both role policy and boundary -> allowed.
    let kms_auth = sigv4_auth(&ak, "us-east-1", "kms");
    let (st_ok, _) = srv
        .json_rpc_with_headers(
            "TrentService.ListKeys",
            &json!({}),
            &[("authorization", &kms_auth), ("x-amz-security-token", &tok)],
        )
        .await;
    assert_eq!(st_ok, StatusCode::OK);

    // dynamodb:ListTables is outside boundary -> denied.
    assert_eq!(
        ddb_call_as(&srv, &ak, "us-east-1", Some(&tok), "ListTables", &json!({})).await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_1181_iam_enforce_permissions_boundary_alone_does_not_grant_access() {
    let srv = TestServer::spawn().await;
    let pb_name = uid("pb-only");
    let pb_doc =
        r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":"*","Resource":"*"}]}"#;
    let (_, pbx) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pb_name), ("PolicyDocument", pb_doc)],
    )
    .await;
    let pb_arn = xml_tag(&pbx, "Arn").unwrap();

    let user = uid("u-pbonly");
    assert_eq!(
        iam_rpc(
            &srv,
            "CreateUser",
            &[("UserName", &user), ("PermissionsBoundary", &pb_arn)]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, akx) = iam_rpc(&srv, "CreateAccessKey", &[("UserName", &user)]).await;
    let ak = xml_tag(&akx, "AccessKeyId").unwrap();

    set_iam_mode(&srv, "enforce").await;
    // User has no identity policy allowing anything -> boundary alone must NOT grant access.
    assert_eq!(
        ddb_call_as(&srv, &ak, "us-east-1", None, "ListTables", &json!({})).await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_1182_iam_enforce_condition_string_equals_requested_region() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_iam_policy(
        &srv,
        "region-eq",
        json!({
            "Version": "2012-10-17",
            "Statement": [{
                "Effect": "Allow",
                "Action": ["dynamodb:ListTables"],
                "Resource": "*",
                "Condition": {
                    "StringEquals": { "aws:RequestedRegion": "us-west-2" }
                }
            }]
        }),
    )
    .await;

    assert_eq!(
        ddb_call_as(
            &srv,
            "AKIA0000000000000001",
            "us-west-2",
            None,
            "ListTables",
            &json!({})
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        ddb_call_as(
            &srv,
            "AKIA0000000000000001",
            "us-east-1",
            None,
            "ListTables",
            &json!({})
        )
        .await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_1183_iam_enforce_condition_string_not_equals_region_blocks_disallowed() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_iam_policy(
        &srv,
        "region-neq",
        json!({
            "Version": "2012-10-17",
            "Statement": [{
                "Effect": "Allow",
                "Action": ["dynamodb:ListTables"],
                "Resource": "*",
                "Condition": {
                    "StringNotEquals": { "aws:RequestedRegion": "eu-central-1" }
                }
            }]
        }),
    )
    .await;

    assert_eq!(
        ddb_call_as(
            &srv,
            "AKIA0000000000000001",
            "us-east-1",
            None,
            "ListTables",
            &json!({})
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        ddb_call_as(
            &srv,
            "AKIA0000000000000001",
            "eu-central-1",
            None,
            "ListTables",
            &json!({})
        )
        .await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_1184_iam_enforce_condition_string_like_principal_wildcard() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_iam_policy(
        &srv,
        "principal-like",
        json!({
            "Version": "2012-10-17",
            "Statement": [{
                "Effect": "Allow",
                "Action": ["dynamodb:ListTables"],
                "Resource": "*",
                "Condition": {
                    "StringLike": { "aws:username": "AKIAADMIN*" }
                }
            }]
        }),
    )
    .await;

    assert_eq!(
        ddb_call_as(
            &srv,
            "AKIAADMIN12345",
            "us-east-1",
            None,
            "ListTables",
            &json!({})
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        ddb_call_as(
            &srv,
            "AKIAGUEST12345",
            "us-east-1",
            None,
            "ListTables",
            &json!({})
        )
        .await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_1185_iam_enforce_condition_string_not_like_principal_exclusion() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_iam_policy(
        &srv,
        "principal-not-like",
        json!({
            "Version": "2012-10-17",
            "Statement": [{
                "Effect": "Allow",
                "Action": ["dynamodb:ListTables"],
                "Resource": "*",
                "Condition": {
                    "StringNotLike": { "aws:userid": "AKIABANNED*" }
                }
            }]
        }),
    )
    .await;

    assert_eq!(
        ddb_call_as(
            &srv,
            "AKIAOKUSER99",
            "us-east-1",
            None,
            "ListTables",
            &json!({})
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        ddb_call_as(
            &srv,
            "AKIABANNED99",
            "us-east-1",
            None,
            "ListTables",
            &json!({})
        )
        .await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_1186_iam_enforce_condition_arn_like_and_arn_not_like_principal() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_iam_policy(
        &srv,
        "arn-like",
        json!({
            "Version": "2012-10-17",
            "Statement": [{
                "Effect": "Allow",
                "Action": ["dynamodb:ListTables"],
                "Resource": "*",
                "Condition": {
                    "ArnLike": { "aws:PrincipalArn": "AKIASVC-*" },
                    "ArnNotLike": { "aws:PrincipalArn": "AKIASVC-DENY*" }
                }
            }]
        }),
    )
    .await;

    assert_eq!(
        ddb_call_as(
            &srv,
            "AKIASVC-PROD1",
            "us-east-1",
            None,
            "ListTables",
            &json!({})
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        ddb_call_as(
            &srv,
            "AKIASVC-DENY1",
            "us-east-1",
            None,
            "ListTables",
            &json!({})
        )
        .await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_1187_iam_enforce_condition_bool_secure_transport() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_iam_policy(
        &srv,
        "bool-tls",
        json!({
            "Version": "2012-10-17",
            "Statement": [{
                "Effect": "Allow",
                "Action": ["dynamodb:ListTables"],
                "Resource": "*",
                "Condition": {
                    "Bool": { "aws:SecureTransport": "true" }
                }
            }]
        }),
    )
    .await;
    assert_eq!(
        ddb_call_as(&srv, "AKIA1", "us-east-1", None, "ListTables", &json!({})).await,
        StatusCode::OK
    );

    install_iam_policy(
        &srv,
        "bool-tls",
        json!({
            "Version": "2012-10-17",
            "Statement": [{
                "Effect": "Allow",
                "Action": ["dynamodb:ListTables"],
                "Resource": "*",
                "Condition": {
                    "Bool": { "aws:SecureTransport": "false" }
                }
            }]
        }),
    )
    .await;
    assert_eq!(
        ddb_call_as(&srv, "AKIA1", "us-east-1", None, "ListTables", &json!({})).await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_1188_iam_enforce_multiple_conditions_require_all_to_match() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_iam_policy(
        &srv,
        "multi-cond",
        json!({
            "Version": "2012-10-17",
            "Statement": [{
                "Effect": "Allow",
                "Action": ["dynamodb:ListTables"],
                "Resource": "*",
                "Condition": {
                    "StringEquals": { "aws:RequestedRegion": "ap-northeast-1" },
                    "StringLike": { "aws:username": "AKIAJP*" }
                }
            }]
        }),
    )
    .await;

    // Both match -> OK.
    assert_eq!(
        ddb_call_as(
            &srv,
            "AKIAJP01",
            "ap-northeast-1",
            None,
            "ListTables",
            &json!({})
        )
        .await,
        StatusCode::OK
    );
    // Only region matches -> Deny.
    assert_eq!(
        ddb_call_as(
            &srv,
            "AKIAUS01",
            "ap-northeast-1",
            None,
            "ListTables",
            &json!({})
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    // Only principal matches -> Deny.
    assert_eq!(
        ddb_call_as(
            &srv,
            "AKIAJP01",
            "us-east-1",
            None,
            "ListTables",
            &json!({})
        )
        .await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_1189_iam_enforce_s3_bucket_policy_resource_allow_grants_access() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let b_open = uid("bpol-open");
    let b_closed = uid("bpol-closed");
    s3.create_bucket().bucket(&b_open).send().await.unwrap();
    s3.create_bucket().bucket(&b_closed).send().await.unwrap();
    s3.put_object()
        .bucket(&b_open)
        .key("pub.txt")
        .body(b"public".to_vec().into())
        .send()
        .await
        .unwrap();
    s3.put_object()
        .bucket(&b_closed)
        .key("priv.txt")
        .body(b"private".to_vec().into())
        .send()
        .await
        .unwrap();

    // Grant Allow via S3 bucket resource policy only on b_open (no identity policy installed).
    let bpol = json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Principal": "*",
            "Action": "s3:GetObject",
            "Resource": format!("arn:aws:s3:::{b_open}/*")
        }]
    })
    .to_string();
    s3.put_bucket_policy()
        .bucket(&b_open)
        .policy(&bpol)
        .send()
        .await
        .unwrap();

    set_iam_mode(&srv, "enforce").await;
    let (st_ok, body) = srv
        .raw_http(Method::GET, &format!("/{b_open}/pub.txt"), &[], None)
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);
    assert_eq!(&body[..], b"public");

    let (st_no, _) = srv
        .raw_http(Method::GET, &format!("/{b_closed}/priv.txt"), &[], None)
        .await
        .unwrap();
    assert_eq!(st_no, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn e2e_1190_iam_enforce_s3_bucket_policy_deny_beats_user_identity_allow() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("bpol-udeny");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("locked.txt")
        .body(b"topsecret".to_vec().into())
        .send()
        .await
        .unwrap();

    let user = uid("u-s3allow");
    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );
    let allow_s3 = concat!(
        r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
        r#""Action":"s3:*","Resource":"*"}]}"#
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "PutUserPolicy",
            &[
                ("UserName", &user),
                ("PolicyName", "s3-all"),
                ("PolicyDocument", allow_s3),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, akx) = iam_rpc(&srv, "CreateAccessKey", &[("UserName", &user)]).await;
    let ak = xml_tag(&akx, "AccessKeyId").unwrap();

    let deny_pol = json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Deny",
            "Principal": "*",
            "Action": "s3:GetObject",
            "Resource": format!("arn:aws:s3:::{bucket}/locked.txt")
        }]
    })
    .to_string();
    s3.put_bucket_policy()
        .bucket(&bucket)
        .policy(&deny_pol)
        .send()
        .await
        .unwrap();

    set_iam_mode(&srv, "enforce").await;
    let auth = sigv4_auth(&ak, "us-east-1", "s3");
    let (st, _) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/locked.txt"),
            &[("authorization", &auth)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn e2e_1191_iam_enforce_resource_wildcard_question_mark_and_prefix_isolation() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("b-wild");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    for key in ["logs/2026-a.txt", "logs/2026-ab.txt", "private/secret.txt"] {
        s3.put_object()
            .bucket(&bucket)
            .key(key)
            .body(b"x".to_vec().into())
            .send()
            .await
            .unwrap();
    }

    install_iam_policy(
        &srv,
        "qmark-res",
        json!({
            "Version": "2012-10-17",
            "Statement": [{
                "Effect": "Allow",
                "Action": "s3:GetObject",
                "Resource": format!("arn:aws:s3:::{bucket}/logs/2026-?.txt")
            }]
        }),
    )
    .await;
    set_iam_mode(&srv, "enforce").await;

    assert_eq!(
        srv.raw_http(
            Method::GET,
            &format!("/{bucket}/logs/2026-a.txt"),
            &[],
            None
        )
        .await
        .unwrap()
        .0,
        StatusCode::OK
    );
    // Two chars (`ab`) does not match `?`.
    assert_eq!(
        srv.raw_http(
            Method::GET,
            &format!("/{bucket}/logs/2026-ab.txt"),
            &[],
            None
        )
        .await
        .unwrap()
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        srv.raw_http(
            Method::GET,
            &format!("/{bucket}/private/secret.txt"),
            &[],
            None
        )
        .await
        .unwrap()
        .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn e2e_1192_iam_enforce_action_case_insensitive_matching() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_iam_policy(
        &srv,
        "ci-action",
        json!({
            "Version": "2012-10-17",
            "Statement": [{
                "Effect": "Allow",
                "Action": ["DYNAMODB:listtables"],
                "Resource": "*"
            }]
        }),
    )
    .await;

    let (st, _) = srv
        .json_rpc("DynamoDB_20120810.ListTables", &json!({}))
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_1193_iam_enforce_policy_version_switch_changes_live_authorization() {
    let srv = TestServer::spawn().await;
    let user = uid("u-vsw");
    let pol = uid("p-vsw");
    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );
    let v1_doc = concat!(
        r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
        r#""Action":"dynamodb:ListTables","Resource":"*"}]}"#
    );
    let v2_doc = concat!(
        r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
        r#""Action":"kms:ListKeys","Resource":"*"}]}"#
    );
    let (_, px) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pol), ("PolicyDocument", v1_doc)],
    )
    .await;
    let p_arn = xml_tag(&px, "Arn").unwrap();
    assert_eq!(
        iam_rpc(
            &srv,
            "AttachUserPolicy",
            &[("UserName", &user), ("PolicyArn", &p_arn)]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "CreatePolicyVersion",
            &[("PolicyArn", &p_arn), ("PolicyDocument", v2_doc)]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, akx) = iam_rpc(&srv, "CreateAccessKey", &[("UserName", &user)]).await;
    let ak = xml_tag(&akx, "AccessKeyId").unwrap();

    // v1 active -> DynamoDB ListTables allowed.
    set_iam_mode(&srv, "enforce").await;
    assert_eq!(
        ddb_call_as(&srv, &ak, "us-east-1", None, "ListTables", &json!({})).await,
        StatusCode::OK
    );

    // Switch back to off briefly to call SetDefaultPolicyVersion to v2, then re-enforce.
    set_iam_mode(&srv, "off").await;
    assert_eq!(
        iam_rpc(
            &srv,
            "SetDefaultPolicyVersion",
            &[("PolicyArn", &p_arn), ("VersionId", "v2")]
        )
        .await
        .0,
        StatusCode::OK
    );
    set_iam_mode(&srv, "enforce").await;

    // Now DynamoDB ListTables is denied and KMS ListKeys is allowed.
    assert_eq!(
        ddb_call_as(&srv, &ak, "us-east-1", None, "ListTables", &json!({})).await,
        StatusCode::BAD_REQUEST
    );
    let kms_auth = sigv4_auth(&ak, "us-east-1", "kms");
    let (st_kms, _) = srv
        .json_rpc_with_headers(
            "TrentService.ListKeys",
            &json!({}),
            &[("authorization", &kms_auth)],
        )
        .await;
    assert_eq!(st_kms, StatusCode::OK);
}

#[tokio::test]
async fn e2e_1194_iam_enforce_detach_user_policy_revokes_access_immediately() {
    let srv = TestServer::spawn().await;
    let user = uid("u-det");
    let pol = uid("p-det");
    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );
    let doc = concat!(
        r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
        r#""Action":"dynamodb:ListTables","Resource":"*"}]}"#
    );
    let (_, px) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pol), ("PolicyDocument", doc)],
    )
    .await;
    let p_arn = xml_tag(&px, "Arn").unwrap();
    assert_eq!(
        iam_rpc(
            &srv,
            "AttachUserPolicy",
            &[("UserName", &user), ("PolicyArn", &p_arn)]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, akx) = iam_rpc(&srv, "CreateAccessKey", &[("UserName", &user)]).await;
    let ak = xml_tag(&akx, "AccessKeyId").unwrap();

    set_iam_mode(&srv, "enforce").await;
    assert_eq!(
        ddb_call_as(&srv, &ak, "us-east-1", None, "ListTables", &json!({})).await,
        StatusCode::OK
    );

    set_iam_mode(&srv, "off").await;
    assert_eq!(
        iam_rpc(
            &srv,
            "DetachUserPolicy",
            &[("UserName", &user), ("PolicyArn", &p_arn)]
        )
        .await
        .0,
        StatusCode::OK
    );
    set_iam_mode(&srv, "enforce").await;
    assert_eq!(
        ddb_call_as(&srv, &ak, "us-east-1", None, "ListTables", &json!({})).await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_1195_iam_audit_mode_allows_requests_records_violations_and_synthesizes_policy() {
    let srv = TestServer::spawn_with(&["--iam-mode", "audit"], &[]).await;

    // Without any policy, audit mode allows both calls but records implicit_deny violations.
    let (st1, _) = srv
        .json_rpc("DynamoDB_20120810.ListTables", &json!({}))
        .await;
    let (st2, _) = srv.json_rpc("TrentService.ListKeys", &json!({})).await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(st2, StatusCode::OK);

    let (st, report) = srv
        .control_json(Method::GET, "/_rustack/iam/audit", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(report["mode"], "audit");
    assert!(report["denied"].as_u64().unwrap() >= 2);
    let lp = &report["leastPrivilegePolicy"];
    assert_eq!(lp["Version"], "2012-10-17");
    let lp_text = lp.to_string();
    assert!(lp_text.contains("dynamodb:ListTables") && lp_text.contains("kms:ListKeys"));
}

#[tokio::test]
async fn e2e_1196_iam_mode_runtime_transitions_off_audit_enforce_and_audit_counters() {
    let srv = TestServer::spawn().await;
    let (_, r0) = srv
        .control_json(Method::GET, "/_rustack/iam/audit", None)
        .await;
    assert_eq!(r0["mode"], "off");
    assert_eq!(r0["totalEvaluated"], 0);

    set_iam_mode(&srv, "audit").await;
    assert_eq!(
        srv.json_rpc("DynamoDB_20120810.ListTables", &json!({}))
            .await
            .0,
        StatusCode::OK
    );
    let (_, r1) = srv
        .control_json(Method::GET, "/_rustack/iam/audit", None)
        .await;
    assert_eq!(r1["mode"], "audit");
    assert_eq!(r1["totalEvaluated"], 1);
    assert_eq!(r1["denied"], 1);

    set_iam_mode(&srv, "enforce").await;
    assert_eq!(
        srv.json_rpc("DynamoDB_20120810.ListTables", &json!({}))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let (_, r2) = srv
        .control_json(Method::GET, "/_rustack/iam/audit", None)
        .await;
    assert_eq!(r2["mode"], "enforce");
    assert_eq!(r2["totalEvaluated"], 2);
    assert_eq!(r2["denied"], 2);
}

#[tokio::test]
async fn e2e_1197_iam_enforce_secretsmanager_and_cognito_denied_when_blocked() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_iam_policy(
        &srv,
        "allow-except-sm-cog",
        json!({
            "Version": "2012-10-17",
            "Statement": [
                { "Effect": "Allow", "Action": "*", "Resource": "*" },
                {
                    "Effect": "Deny",
                    "Action": ["secretsmanager:ListSecrets", "cognito-idp:ListUserPools"],
                    "Resource": "*"
                }
            ]
        }),
    )
    .await;

    let (st_sm, body_sm) = srv.json_rpc("secretsmanager.ListSecrets", &json!({})).await;
    assert_eq!(st_sm, StatusCode::BAD_REQUEST);
    assert!(body_sm.to_string().contains("AccessDeniedException"));

    let (st_cog, body_cog) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.ListUserPools",
            &json!({}),
        )
        .await;
    assert_eq!(st_cog, StatusCode::BAD_REQUEST);
    assert!(body_cog.to_string().contains("AccessDeniedException"));
}
