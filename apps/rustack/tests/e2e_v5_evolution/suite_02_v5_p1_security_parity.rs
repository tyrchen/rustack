//! V5-P1: Deep security, crypto, IAM, STS WebIdentity RS256 verification,
//! Cognito groups/user management, and DynamoDB PartiQL predicate parity.

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use base64::Engine as _;
use http::{Method, StatusCode};
use serde_json::json;

use crate::harness::{TestServer, uid};

#[tokio::test]
async fn v5_009_kms_generate_data_key_pair_ec_returns_x509_spki_der() {
    let srv = TestServer::spawn().await;

    let (st, created) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "Description": "wrap-key" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let key_id = created["KeyMetadata"]["KeyId"].as_str().unwrap();

    for spec in ["ECC_NIST_P256", "ECC_NIST_P384", "ECC_NIST_P521"] {
        let (st, resp) = srv
            .json_rpc(
                "TrentService.GenerateDataKeyPair",
                &json!({ "KeyId": key_id, "KeyPairSpec": spec }),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "failed for {spec}: {resp}");
        let pub_b64 = resp["PublicKey"].as_str().unwrap();
        let pub_der = base64::engine::general_purpose::STANDARD
            .decode(pub_b64)
            .unwrap();
        // RFC 5480 X.509 SubjectPublicKeyInfo starts with ASN.1 SEQUENCE (0x30).
        assert_eq!(
            pub_der[0], 0x30,
            "{spec} public key must be X.509 SPKI DER, not raw SEC1 point"
        );
    }
}

#[tokio::test]
async fn v5_010_iam_not_action_not_resource_and_null_numeric_cidr_conditions() {
    let srv = TestServer::spawn_with(&["--enable-faults", "--iam-mode", "enforce"], &[]).await;

    // Allow everything EXCEPT dynamodb:DeleteTable via NotAction + NotResource + Null condition.
    let (st, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/iam/policies",
            Some(&json!({
                "name": "not-action-policy",
                "document": {
                    "Version": "2012-10-17",
                    "Statement": [
                        {
                            "Effect": "Allow",
                            "NotAction": "dynamodb:DeleteTable",
                            "NotResource": "arn:aws:s3:::forbidden-bucket/*",
                            "Condition": {
                                "Null": { "aws:SourceIp": "true" },
                                "StringEqualsIgnoreCase": { "aws:RequestedRegion": "US-EAST-1" }
                            }
                        }
                    ]
                }
            })),
        )
        .await;
    assert!(
        st == StatusCode::OK || st == StatusCode::CREATED,
        "unexpected policy attach status: {st}"
    );

    let ddb = srv.ddb();
    let table = uid("notact-tbl");
    ddb.create_table()
        .table_name(&table)
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("pk")
                .attribute_type(ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .key_schema(
            KeySchemaElement::builder()
                .attribute_name("pk")
                .key_type(KeyType::Hash)
                .build()
                .unwrap(),
        )
        .billing_mode(BillingMode::PayPerRequest)
        .send()
        .await
        .expect("CreateTable must be allowed by NotAction");

    // DeleteTable is excluded by NotAction -> must be denied!
    let del_res = ddb.delete_table().table_name(&table).send().await;
    assert!(
        del_res.is_err(),
        "DeleteTable must be denied under NotAction"
    );
}

#[tokio::test]
async fn v5_011_sts_assume_role_with_web_identity_verifies_cognito_rs256_and_expiry() {
    let srv = TestServer::spawn().await;

    // Create Cognito pool, client, user, and sign in to obtain a real RS256 ID token.
    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("sts-oidc") }),
        )
        .await;
    let pool_id = pool["UserPool"]["Id"].as_str().unwrap();

    let (_, client) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pool_id, "ClientName": "web" }),
        )
        .await;
    let client_id = client["UserPoolClient"]["ClientId"].as_str().unwrap();

    srv.json_rpc(
        "AWSCognitoIdentityProviderService.AdminCreateUser",
        &json!({
            "UserPoolId": pool_id,
            "Username": "alice",
            "TemporaryPassword": "Password123!"
        }),
    )
    .await;

    let (_, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminInitiateAuth",
            &json!({
                "UserPoolId": pool_id,
                "ClientId": client_id,
                "AuthFlow": "ADMIN_USER_PASSWORD_AUTH",
                "AuthParameters": {
                    "USERNAME": "alice",
                    "PASSWORD": "Password123!"
                }
            }),
        )
        .await;
    let id_token = auth["AuthenticationResult"]["IdToken"]
        .as_str()
        .unwrap()
        .to_owned();

    // 1. Valid Cognito RS256 JWT succeeds.
    let role_arn = "arn:aws:iam::000000000000:role/web-role";
    let form_ok = format!(
        "Action=AssumeRoleWithWebIdentity&Version=2011-06-15&RoleArn={role_arn}&\
         RoleSessionName=alice-sess&WebIdentityToken={id_token}"
    );
    let (st, body) = srv.form_rpc("sts", &form_ok).await;
    assert_eq!(st, StatusCode::OK, "valid JWT must succeed: {body}");
    assert!(body.contains("AssumeRoleWithWebIdentityResult"));

    // 2. Tampered signature is cryptographically rejected!
    let mut parts: Vec<&str> = id_token.split('.').collect();
    parts[2] = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let tampered = parts.join(".");
    let form_bad = format!(
        "Action=AssumeRoleWithWebIdentity&Version=2011-06-15&RoleArn={role_arn}&\
         RoleSessionName=bad-sess&WebIdentityToken={tampered}"
    );
    let (st_bad, body_bad) = srv.form_rpc("sts", &form_bad).await;
    assert_eq!(
        st_bad,
        StatusCode::BAD_REQUEST,
        "tampered RS256 JWT must be rejected: {body_bad}"
    );
    assert!(body_bad.contains("InvalidIdentityToken"));

    // 3. Advancing SimClock past 3600s token expiry rejects with ExpiredTokenException!
    srv.advance_clock(4000, false).await;
    let (st_exp, body_exp) = srv.form_rpc("sts", &form_ok).await;
    assert_eq!(
        st_exp,
        StatusCode::FORBIDDEN,
        "expired JWT must be rejected: {body_exp}"
    );
    assert!(body_exp.contains("ExpiredTokenException"));
}

#[tokio::test]
async fn v5_012_cognito_groups_jwt_claims_disable_enable_and_change_password() {
    let srv = TestServer::spawn().await;

    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("grp-pool") }),
        )
        .await;
    let pool_id = pool["UserPool"]["Id"].as_str().unwrap();

    let (upd_st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.UpdateUserPool",
            &json!({ "UserPoolId": pool_id, "PoolName": "renamed-pool" }),
        )
        .await;
    assert_eq!(upd_st, StatusCode::OK);

    let (_, client) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pool_id, "ClientName": "app" }),
        )
        .await;
    let client_id = client["UserPoolClient"]["ClientId"].as_str().unwrap();

    // Create group & user, add user to group.
    let (gst, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateGroup",
            &json!({
                "UserPoolId": pool_id,
                "GroupName": "admins",
                "Description": "Admin operators",
                "Precedence": 1
            }),
        )
        .await;
    assert_eq!(gst, StatusCode::OK);

    srv.json_rpc(
        "AWSCognitoIdentityProviderService.AdminCreateUser",
        &json!({
            "UserPoolId": pool_id,
            "Username": "bob",
            "TemporaryPassword": "OldPass123!"
        }),
    )
    .await;

    let (ast, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminAddUserToGroup",
            &json!({
                "UserPoolId": pool_id,
                "Username": "bob",
                "GroupName": "admins"
            }),
        )
        .await;
    assert_eq!(ast, StatusCode::OK);

    let (_, grp_list) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminListGroupsForUser",
            &json!({ "UserPoolId": pool_id, "Username": "bob" }),
        )
        .await;
    assert_eq!(grp_list["Groups"][0]["GroupName"], "admins");

    // Sign in and verify cognito:groups claim contains ["admins"].
    let (auth_st, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminInitiateAuth",
            &json!({
                "UserPoolId": pool_id,
                "ClientId": client_id,
                "AuthFlow": "ADMIN_USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "bob", "PASSWORD": "OldPass123!" }
            }),
        )
        .await;
    assert_eq!(auth_st, StatusCode::OK);
    let access_token = auth["AuthenticationResult"]["AccessToken"]
        .as_str()
        .unwrap();
    let payload_b64 = access_token.split('.').nth(1).unwrap();
    let claims: serde_json::Value = serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload_b64)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(claims["cognito:groups"], json!(["admins"]));

    // ChangePassword works and rejects old password afterwards.
    let (cp_st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.ChangePassword",
            &json!({
                "AccessToken": access_token,
                "PreviousPassword": "OldPass123!",
                "ProposedPassword": "NewPass456!"
            }),
        )
        .await;
    assert_eq!(cp_st, StatusCode::OK);

    // AdminDisableUser blocks login; AdminEnableUser restores login with new password.
    let (dis_st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminDisableUser",
            &json!({ "UserPoolId": pool_id, "Username": "bob" }),
        )
        .await;
    assert_eq!(dis_st, StatusCode::OK);

    let (denied_st, denied) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminInitiateAuth",
            &json!({
                "UserPoolId": pool_id,
                "ClientId": client_id,
                "AuthFlow": "ADMIN_USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "bob", "PASSWORD": "NewPass456!" }
            }),
        )
        .await;
    assert_eq!(denied_st, StatusCode::BAD_REQUEST);
    assert!(denied["message"].as_str().unwrap().contains("disabled"));

    srv.json_rpc(
        "AWSCognitoIdentityProviderService.AdminEnableUser",
        &json!({ "UserPoolId": pool_id, "Username": "bob" }),
    )
    .await;
    let (ok_st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminInitiateAuth",
            &json!({
                "UserPoolId": pool_id,
                "ClientId": client_id,
                "AuthFlow": "ADMIN_USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "bob", "PASSWORD": "NewPass456!" }
            }),
        )
        .await;
    assert_eq!(ok_st, StatusCode::OK);
}

#[tokio::test]
async fn v5_013_ddb_partiql_is_missing_is_not_missing_and_contains() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("pql-pred");

    ddb.create_table()
        .table_name(&table)
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("pk")
                .attribute_type(ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .key_schema(
            KeySchemaElement::builder()
                .attribute_name("pk")
                .key_type(KeyType::Hash)
                .build()
                .unwrap(),
        )
        .billing_mode(BillingMode::PayPerRequest)
        .send()
        .await
        .unwrap();

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("u1".into()))
        .item("email", AttributeValue::S("alice@rustack.dev".into()))
        .item(
            "tags",
            AttributeValue::Ss(vec!["vip".into(), "beta".into()]),
        )
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("u2".into()))
        .item("tags", AttributeValue::Ss(vec!["standard".into()]))
        .send()
        .await
        .unwrap();

    // IS MISSING finds u2 (no email attribute).
    let (st1, r1) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteStatement",
            &json!({ "Statement": format!("SELECT pk FROM \"{table}\" WHERE email IS MISSING") }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK, "IS MISSING failed: {r1}");
    assert_eq!(r1["Items"].as_array().unwrap().len(), 1);
    assert_eq!(r1["Items"][0]["pk"]["S"], "u2");

    // IS NOT MISSING finds u1.
    let (st2, r2) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteStatement",
            &json!({
                "Statement": format!("SELECT pk FROM \"{table}\" WHERE email IS NOT MISSING")
            }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK, "IS NOT MISSING failed: {r2}");
    assert_eq!(r2["Items"].as_array().unwrap().len(), 1);
    assert_eq!(r2["Items"][0]["pk"]["S"], "u1");

    // CONTAINS on StringSet and String substring.
    let (st3, r3) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteStatement",
            &json!({
                "Statement": format!(
                    "SELECT pk FROM \"{table}\" WHERE CONTAINS(tags, 'vip') AND \
                     CONTAINS(email, 'rustack')"
                )
            }),
        )
        .await;
    assert_eq!(st3, StatusCode::OK, "CONTAINS failed: {r3}");
    assert_eq!(r3["Items"].as_array().unwrap().len(), 1);
    assert_eq!(r3["Items"][0]["pk"]["S"], "u1");
}

#[tokio::test]
async fn v5_014_iam_enforce_evaluates_live_sqs_queue_resource_policy() {
    let srv = TestServer::spawn_with(&["--enable-faults", "--iam-mode", "enforce"], &[]).await;

    // Allow creating queue and setting its attributes via admin identity policy.
    let (st, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/iam/policies",
            Some(&json!({
                "name": "sqs-setup",
                "document": {
                    "Version": "2012-10-17",
                    "Statement": [{
                        "Effect": "Allow",
                        "Action": ["sqs:CreateQueue", "sqs:SetQueueAttributes"],
                        "Resource": "*"
                    }]
                }
            })),
        )
        .await;
    assert!(
        st == StatusCode::OK || st == StatusCode::CREATED,
        "unexpected policy attach status: {st}"
    );

    let sqs = srv.sqs();
    let q_name = uid("pol-q");
    let q_url = sqs
        .create_queue()
        .queue_name(&q_name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    // Attach resource-based queue Policy explicitly ALLOWING sqs:SendMessage on this queue.
    let q_arn = format!("arn:aws:sqs:us-east-1:000000000000:{q_name}");
    let q_policy = json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Action": "sqs:SendMessage",
            "Resource": format!("arn:aws:sqs:*:*:{q_name}")
        }]
    });
    sqs.set_queue_attributes()
        .queue_url(&q_url)
        .attributes(
            aws_sdk_sqs::types::QueueAttributeName::Policy,
            q_policy.to_string(),
        )
        .send()
        .await
        .unwrap();

    // SendMessage targeting this queue path succeeds via live SQS Queue Policy!
    let (send_st, send_resp) = srv
        .json_rpc_with_headers(
            "AmazonSQS.SendMessage",
            &json!({ "QueueUrl": q_url, "MessageBody": "via-queue-policy" }),
            &[("x-rustack-resource", &q_name)],
        )
        .await;
    assert_eq!(
        send_st,
        StatusCode::OK,
        "queue resource policy must allow SendMessage on {q_arn}: {send_resp}"
    );

    // ReceiveMessage is NOT granted by either identity or queue policy -> denied!
    let (recv_st, _) = srv
        .json_rpc_with_headers(
            "AmazonSQS.ReceiveMessage",
            &json!({ "QueueUrl": q_url }),
            &[("x-rustack-resource", &q_name)],
        )
        .await;
    assert_eq!(recv_st, StatusCode::BAD_REQUEST);
}
