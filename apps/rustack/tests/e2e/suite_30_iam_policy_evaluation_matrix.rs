//! Suite 30: Live IAM Policy Evaluation Matrix — Wildcards, Explicit Deny Dominance,
//! Implicit Deny, Resource ARN Isolation, S3 Bucket Policies, IAM Access Keys,
//! STS Session Policies, Live Policy Deletion & Mode Transitions (18 tests: e2e_397..e2e_414).

use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};

use super::harness::{TestServer, uid};

async fn install_policy(srv: &TestServer, name: &str, doc: Value) {
    let (st, b) = srv
        .raw_http(
            Method::POST,
            "/_rustack/iam/policies",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": name, "document": doc }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert!(st.is_success(), "install_policy {name} failed: {st} {b:?}");
}

async fn set_iam_mode(srv: &TestServer, mode: &str) {
    let (st, _) = srv
        .raw_http(
            Method::PUT,
            "/_rustack/iam/mode",
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "mode": mode }).to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_397_iam_implicit_deny_when_no_allow_statement_matches() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    // Policy only allows S3; DynamoDB ListTables has no Allow -> implicit Deny
    install_policy(
        &srv,
        "s3-only",
        json!({
            "Version": "2012-10-17",
            "Statement": [{ "Effect": "Allow", "Action": ["s3:*"], "Resource": "*" }]
        }),
    )
    .await;

    let (st, body) = srv
        .json_rpc("DynamoDB_20120810.ListTables", &json!({}))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert!(body.to_string().contains("AccessDeniedException"));
}

#[tokio::test]
async fn e2e_398_iam_explicit_deny_overrides_wildcard_allow() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_policy(
        &srv,
        "admin-allow",
        json!({
            "Version": "2012-10-17",
            "Statement": [{ "Effect": "Allow", "Action": "*", "Resource": "*" }]
        }),
    )
    .await;
    install_policy(
        &srv,
        "deny-list",
        json!({
            "Version": "2012-10-17",
            "Statement": [{ "Effect": "Deny", "Action": ["dynamodb:ListTables"], "Resource": "*" }]
        }),
    )
    .await;

    let (st, _) = srv
        .json_rpc("DynamoDB_20120810.ListTables", &json!({}))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Other actions still allowed by wildcard
    let (st_s3, _) = srv.raw_http(Method::GET, "/", &[], None).await.unwrap();
    assert_eq!(st_s3, StatusCode::OK);
}

#[tokio::test]
async fn e2e_399_iam_action_wildcard_prefix_matching() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_policy(
        &srv,
        "ddb-read-prefix",
        json!({
            "Version": "2012-10-17",
            "Statement": [{ "Effect": "Allow", "Action": ["dynamodb:List*", "dynamodb:Describe*"], "Resource": "*" }]
        }),
    )
    .await;

    let (st_list, _) = srv
        .json_rpc("DynamoDB_20120810.ListTables", &json!({}))
        .await;
    assert_eq!(st_list, StatusCode::OK);

    let (st_create, _) = srv
        .json_rpc(
            "DynamoDB_20120810.CreateTable",
            &json!({
                "TableName": uid("blocked"),
                "BillingMode": "PAY_PER_REQUEST",
                "AttributeDefinitions": [{"AttributeName":"pk","AttributeType":"S"}],
                "KeySchema": [{"AttributeName":"pk","KeyType":"HASH"}]
            }),
        )
        .await;
    assert_eq!(st_create, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_400_iam_s3_denied_returns_403_access_denied_xml() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_policy(
        &srv,
        "deny-s3",
        json!({
            "Version": "2012-10-17",
            "Statement": [{ "Effect": "Deny", "Action": ["s3:*"], "Resource": "*" }]
        }),
    )
    .await;

    let (st, body) = srv
        .raw_http(Method::PUT, &format!("/{}", uid("bkt")), &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert!(String::from_utf8_lossy(&body).contains("AccessDenied"));
}

#[tokio::test]
async fn e2e_401_iam_delete_policy_restores_access_immediately() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_policy(
        &srv,
        "allow-all",
        json!({
            "Version": "2012-10-17",
            "Statement": [{ "Effect": "Allow", "Action": "*", "Resource": "*" }]
        }),
    )
    .await;
    install_policy(
        &srv,
        "temp-deny",
        json!({
            "Version": "2012-10-17",
            "Statement": [{ "Effect": "Deny", "Action": ["dynamodb:ListTables"], "Resource": "*" }]
        }),
    )
    .await;

    let (st1, _) = srv
        .json_rpc("DynamoDB_20120810.ListTables", &json!({}))
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);

    let (st_del, _) = srv
        .raw_http(
            Method::DELETE,
            "/_rustack/iam/policies/temp-deny",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_del, StatusCode::OK);

    let (st2, _) = srv
        .json_rpc("DynamoDB_20120810.ListTables", &json!({}))
        .await;
    assert_eq!(st2, StatusCode::OK);
}

#[tokio::test]
async fn e2e_402_iam_delete_nonexistent_policy_returns_404() {
    let srv = TestServer::spawn().await;
    let (st, _) = srv
        .raw_http(
            Method::DELETE,
            "/_rustack/iam/policies/never-existed",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_403_iam_mode_off_bypasses_all_deny_policies() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_policy(
        &srv,
        "deny-everything",
        json!({
            "Version": "2012-10-17",
            "Statement": [{ "Effect": "Deny", "Action": "*", "Resource": "*" }]
        }),
    )
    .await;
    let (st1, _) = srv
        .json_rpc("DynamoDB_20120810.ListTables", &json!({}))
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);

    set_iam_mode(&srv, "off").await;
    let (st2, _) = srv
        .json_rpc("DynamoDB_20120810.ListTables", &json!({}))
        .await;
    assert_eq!(st2, StatusCode::OK);
}

#[tokio::test]
async fn e2e_404_iam_live_user_access_key_attached_policy_enforced() {
    let srv = TestServer::spawn().await;
    let user = uid("live-u");
    let pol = uid("live-p");
    let doc = "%7B%22Version%22%3A%222012-10-17%22%2C%22Statement%22%3A%5B%7B%22Effect%22%3A%\
               22Allow%22%2C%22Action%22%3A%5B%22dynamodb%3AListTables%22%5D%2C%22Resource%22%3A%\
               22*%22%7D%5D%7D";

    let _ = srv
        .form_rpc(
            "iam",
            &format!("Action=CreateUser&Version=2010-05-08&UserName={user}"),
        )
        .await;
    let (_, p_xml) = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=CreatePolicy&Version=2010-05-08&PolicyName={pol}&PolicyDocument={doc}"
            ),
        )
        .await;
    let p_arn = p_xml
        .split("<Arn>")
        .nth(1)
        .unwrap()
        .split("</Arn>")
        .next()
        .unwrap()
        .to_owned();
    let _ = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=AttachUserPolicy&Version=2010-05-08&UserName={user}&PolicyArn={p_arn}"
            ),
        )
        .await;
    let (_, ak_xml) = srv
        .form_rpc(
            "iam",
            &format!("Action=CreateAccessKey&Version=2010-05-08&UserName={user}"),
        )
        .await;
    let ak_id = ak_xml
        .split("<AccessKeyId>")
        .nth(1)
        .unwrap()
        .split("</AccessKeyId>")
        .next()
        .unwrap()
        .to_owned();

    // Switch to enforce mode: user's AccessKeyId is allowed ListTables, denied CreateTable
    set_iam_mode(&srv, "enforce").await;
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={ak_id}/20260101/us-east-1/dynamodb/aws4_request, \
         SignedHeaders=host, Signature=00"
    );

    let (st_ok, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.ListTables"),
                ("content-type", "application/x-amz-json-1.0"),
                ("authorization", &auth),
            ],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);

    let (st_no, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.CreateTable"),
                ("content-type", "application/x-amz-json-1.0"),
                ("authorization", &auth),
            ],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st_no, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_405_iam_live_s3_bucket_policy_explicit_deny_enforced() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("bpol-enf");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("secret.txt")
        .body(b"hi".to_vec().into())
        .send()
        .await
        .unwrap();

    // Install Allow-all identity policy + explicit Deny resource policy on this bucket
    install_policy(
        &srv,
        "allow-all",
        json!({
            "Version": "2012-10-17",
            "Statement": [{ "Effect": "Allow", "Action": "*", "Resource": "*" }]
        }),
    )
    .await;
    let bpol = json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Deny",
            "Principal": "*",
            "Action": "s3:GetObject",
            "Resource": format!("arn:aws:s3:::{bucket}/*")
        }]
    })
    .to_string();
    s3.put_bucket_policy()
        .bucket(&bucket)
        .policy(&bpol)
        .send()
        .await
        .unwrap();

    set_iam_mode(&srv, "enforce").await;
    let (st, _) = srv
        .raw_http(Method::GET, &format!("/{bucket}/secret.txt"), &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn e2e_406_iam_sts_assume_role_inline_session_policy_restricts_access() {
    let srv = TestServer::spawn().await;
    let role = uid("sess-role");
    let trust = "%7B%22Version%22%3A%222012-10-17%22%2C%22Statement%22%3A%5B%7B%22Effect%22%3A%\
                 22Allow%22%2C%22Principal%22%3A%7B%22AWS%22%3A%22*%22%7D%2C%22Action%22%3A%22sts%\
                 3AAssumeRole%22%7D%5D%7D";
    let allow_all = "%7B%22Version%22%3A%222012-10-17%22%2C%22Statement%22%3A%5B%7B%22Effect%22%\
                     3A%22Allow%22%2C%22Action%22%3A%22*%22%2C%22Resource%22%3A%22*%22%7D%5D%7D";
    let sess_deny = "%7B%22Version%22%3A%222012-10-17%22%2C%22Statement%22%3A%5B%7B%22Effect%22%\
                     3A%22Deny%22%2C%22Action%22%3A%22dynamodb%3ADeleteTable%22%2C%22Resource%22%\
                     3A%22*%22%7D%5D%7D";

    let _ = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=CreateRole&Version=2010-05-08&RoleName={role}&\
                 AssumeRolePolicyDocument={trust}"
            ),
        )
        .await;
    let _ = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=PutRolePolicy&Version=2010-05-08&RoleName={role}&PolicyName=all&\
                 PolicyDocument={allow_all}"
            ),
        )
        .await;

    let (_, assume_xml) = srv
        .form_rpc(
            "sts",
            &format!(
                "Action=AssumeRole&Version=2011-06-15&RoleArn=arn:aws:iam::000000000000:role/\
                 {role}&RoleSessionName=scoped&Policy={sess_deny}"
            ),
        )
        .await;
    let ak = assume_xml
        .split("<AccessKeyId>")
        .nth(1)
        .unwrap()
        .split("</AccessKeyId>")
        .next()
        .unwrap()
        .to_owned();
    let tok = assume_xml
        .split("<SessionToken>")
        .nth(1)
        .unwrap()
        .split("</SessionToken>")
        .next()
        .unwrap()
        .to_owned();

    set_iam_mode(&srv, "enforce").await;
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={ak}/20260101/us-east-1/dynamodb/aws4_request, \
         SignedHeaders=host, Signature=00"
    );

    // ListTables allowed by role policy
    let (st_ok, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.ListTables"),
                ("content-type", "application/x-amz-json-1.0"),
                ("authorization", &auth),
                ("x-amz-security-token", &tok),
            ],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);

    // DeleteTable blocked by inline STS session Deny policy
    let (st_no, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.DeleteTable"),
                ("content-type", "application/x-amz-json-1.0"),
                ("authorization", &auth),
                ("x-amz-security-token", &tok),
            ],
            Some(Bytes::from(json!({"TableName": "any"}).to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st_no, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_407_iam_resource_arn_isolation_between_two_s3_buckets() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let b_ok = uid("iam-ok");
    let b_no = uid("iam-no");
    s3.create_bucket().bucket(&b_ok).send().await.unwrap();
    s3.create_bucket().bucket(&b_no).send().await.unwrap();
    s3.put_object()
        .bucket(&b_ok)
        .key("f")
        .body(b"ok".to_vec().into())
        .send()
        .await
        .unwrap();
    s3.put_object()
        .bucket(&b_no)
        .key("f")
        .body(b"no".to_vec().into())
        .send()
        .await
        .unwrap();

    install_policy(
        &srv,
        "only-b-ok",
        json!({
            "Version": "2012-10-17",
            "Statement": [{
                "Effect": "Allow",
                "Action": ["s3:GetObject"],
                "Resource": format!("arn:aws:s3:::{b_ok}/*")
            }]
        }),
    )
    .await;
    set_iam_mode(&srv, "enforce").await;

    let (st_ok, _) = srv
        .raw_http(Method::GET, &format!("/{b_ok}/f"), &[], None)
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);
    let (st_no, _) = srv
        .raw_http(Method::GET, &format!("/{b_no}/f"), &[], None)
        .await
        .unwrap();
    assert_eq!(st_no, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn e2e_408_iam_multiple_policies_union_of_allows() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_policy(
        &srv,
        "p-ddb",
        json!({
            "Version": "2012-10-17",
            "Statement": [{ "Effect": "Allow", "Action": ["dynamodb:ListTables"], "Resource": "*" }]
        }),
    )
    .await;
    install_policy(
        &srv,
        "p-s3",
        json!({
            "Version": "2012-10-17",
            "Statement": [{ "Effect": "Allow", "Action": ["s3:ListBuckets"], "Resource": "*" }]
        }),
    )
    .await;

    assert_eq!(
        srv.json_rpc("DynamoDB_20120810.ListTables", &json!({}))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        srv.raw_http(Method::GET, "/", &[], None).await.unwrap().0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn e2e_409_iam_audit_log_captures_multiple_denied_services() {
    let srv = TestServer::spawn_with(&["--iam-mode", "audit"], &[]).await;
    install_policy(
        &srv,
        "deny-both",
        json!({
            "Version": "2012-10-17",
            "Statement": [{ "Effect": "Deny", "Action": ["dynamodb:ListTables", "s3:ListBuckets"], "Resource": "*" }]
        }),
    )
    .await;

    let _ = srv
        .json_rpc("DynamoDB_20120810.ListTables", &json!({}))
        .await;
    let _ = srv.raw_http(Method::GET, "/", &[], None).await.unwrap();

    let (st, b) = srv
        .raw_http(Method::GET, "/_rustack/iam/audit", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let s = String::from_utf8_lossy(&b);
    assert!(s.contains("ListTables") && s.contains("ListBuckets"));
}

#[tokio::test]
async fn e2e_410_iam_single_char_wildcard_question_mark_action_match() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_policy(
        &srv,
        "qmark",
        json!({
            "Version": "2012-10-17",
            "Statement": [{ "Effect": "Allow", "Action": ["dynamodb:ListTable?"], "Resource": "*" }]
        }),
    )
    .await;
    assert_eq!(
        srv.json_rpc("DynamoDB_20120810.ListTables", &json!({}))
            .await
            .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn e2e_411_iam_kms_operation_blocked_by_explicit_deny_in_enforce() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_policy(
        &srv,
        "deny-kms",
        json!({
            "Version": "2012-10-17",
            "Statement": [
                { "Effect": "Allow", "Action": "*", "Resource": "*" },
                { "Effect": "Deny", "Action": ["kms:CreateKey"], "Resource": "*" }
            ]
        }),
    )
    .await;
    let (st, _) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_412_iam_ssm_operation_blocked_by_explicit_deny_in_enforce() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_policy(
        &srv,
        "deny-ssm",
        json!({
            "Version": "2012-10-17",
            "Statement": [
                { "Effect": "Allow", "Action": "*", "Resource": "*" },
                { "Effect": "Deny", "Action": ["ssm:PutParameter"], "Resource": "*" }
            ]
        }),
    )
    .await;
    let (st, _) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": "/blocked", "Type": "String", "Value": "x" }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_413_iam_sqs_operation_blocked_by_explicit_deny_in_enforce() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    install_policy(
        &srv,
        "deny-sqs",
        json!({
            "Version": "2012-10-17",
            "Statement": [
                { "Effect": "Allow", "Action": "*", "Resource": "*" },
                { "Effect": "Deny", "Action": ["sqs:CreateQueue"], "Resource": "*" }
            ]
        }),
    )
    .await;
    assert!(
        srv.sqs()
            .create_queue()
            .queue_name(uid("blk"))
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_414_iam_invalid_policy_json_rejected_with_400() {
    let srv = TestServer::spawn().await;
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/iam/policies",
            &[("content-type", "application/json")],
            Some(Bytes::from_static(b"{not valid json")),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::BAD_REQUEST);
}
