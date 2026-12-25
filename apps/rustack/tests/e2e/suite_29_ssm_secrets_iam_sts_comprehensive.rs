//! Suite 29: SSM Pagination/Advanced Tier/Selectors/CMK Batch Decrypt, Secrets Manager
//! Idempotency/CMK Blocking/Filters/Rotation Stages & IAM/STS Extended APIs
//! (18 tests: e2e_379..e2e_396).

use http::StatusCode;
use serde_json::json;

use super::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_379_ssm_get_parameters_by_path_pagination_deep_hierarchy() {
    let srv = TestServer::spawn().await;
    let root = format!("/org/{}", uid("tree"));
    for leaf in ["a/1", "a/2", "b/1", "b/2", "c/deep/3"] {
        let (st, _) = srv
            .json_rpc(
                "AmazonSSM.PutParameter",
                &json!({ "Name": format!("{root}/{leaf}"), "Type": "String", "Value": leaf }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    let mut all = Vec::new();
    let mut next_tok: Option<String> = None;
    let mut pages = 0usize;
    loop {
        let mut req = json!({ "Path": root, "Recursive": true, "MaxResults": 2 });
        if let Some(ref t) = next_tok {
            req["NextToken"] = json!(t);
        }
        let (st, out) = srv.json_rpc("AmazonSSM.GetParametersByPath", &req).await;
        assert_eq!(st, StatusCode::OK);
        pages += 1;
        for p in out["Parameters"].as_array().unwrap() {
            all.push(p["Name"].as_str().unwrap().to_owned());
        }
        next_tok = out["NextToken"].as_str().map(str::to_owned);
        if next_tok.is_none() {
            break;
        }
    }
    assert!(pages >= 3);
    assert_eq!(all.len(), 5);
}

#[tokio::test]
async fn e2e_380_ssm_advanced_tier_stores_over_4kib_and_standard_rejects() {
    let srv = TestServer::spawn().await;
    let big_val = "V".repeat(5_000);
    let p_std = format!("/tier/{}", uid("std"));
    let p_adv = format!("/tier/{}", uid("adv"));

    // Standard tier rejects > 4096 bytes
    let (st_bad, _) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": p_std, "Type": "String", "Tier": "Standard", "Value": big_val }),
        )
        .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);

    // Advanced tier accepts > 4096 bytes
    let (st_ok, _) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": p_adv, "Type": "String", "Tier": "Advanced", "Value": big_val }),
        )
        .await;
    assert_eq!(st_ok, StatusCode::OK);
    let (st, got) = srv
        .json_rpc("AmazonSSM.GetParameter", &json!({ "Name": p_adv }))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(got["Parameter"]["Value"].as_str().unwrap().len(), 5_000);
}

#[tokio::test]
async fn e2e_381_ssm_duplicate_without_overwrite_and_version_selector() {
    let srv = TestServer::spawn().await;
    let name = format!("/ver/{}", uid("sel"));

    let (st, _) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": name, "Type": "String", "Value": "one" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Overwrite=false fails
    let (st_dup, _) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": name, "Type": "String", "Value": "two", "Overwrite": false }),
        )
        .await;
    assert_eq!(st_dup, StatusCode::BAD_REQUEST);

    // Overwrite=true -> v2, while :1 still reads "one"
    let (st, _) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": name, "Type": "String", "Value": "two", "Overwrite": true }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v1) = srv
        .json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": format!("{name}:1") }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v1["Parameter"]["Value"], "one");
    let (st, v2) = srv
        .json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": format!("{name}:2") }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v2["Parameter"]["Value"], "two");
}

#[tokio::test]
async fn e2e_382_ssm_invalid_parameter_name_rejected() {
    let srv = TestServer::spawn().await;
    let (st, _) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": "/bad name with spaces", "Type": "String", "Value": "x" }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_383_ssm_custom_cmk_batch_get_parameters_blocked_when_key_disabled() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let p1 = format!("/cmk/{}", uid("a"));
    let p2 = format!("/cmk/{}", uid("b"));

    for (p, v) in [(&p1, "s-a"), (&p2, "s-b")] {
        let (st, _) = srv
            .json_rpc(
                "AmazonSSM.PutParameter",
                &json!({ "Name": p, "Type": "SecureString", "Value": v, "KeyId": kid }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    let (st, ok) = srv
        .json_rpc(
            "AmazonSSM.GetParameters",
            &json!({ "Names": [p1, p2], "WithDecryption": true }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ok["Parameters"].as_array().unwrap().len(), 2);

    // Disable CMK -> GetParameters(WithDecryption=true) fails
    let _ = srv
        .json_rpc("TrentService.DisableKey", &json!({ "KeyId": kid }))
        .await;
    let (st_fail, _) = srv
        .json_rpc(
            "AmazonSSM.GetParameters",
            &json!({ "Names": [p1, p2], "WithDecryption": true }),
        )
        .await;
    assert!(!st_fail.is_success());
}

#[tokio::test]
async fn e2e_384_secretsmanager_client_request_token_idempotency() {
    let srv = TestServer::spawn().await;
    let name = format!("idemp/{}", uid("sec"));
    let tok = format!("token-{}", uuid::Uuid::new_v4());

    let (st1, c1) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "v1", "ClientRequestToken": tok }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    let tok2 = format!("put-{}", uuid::Uuid::new_v4());
    let (st2, p1) = srv
        .json_rpc(
            "secretsmanager.PutSecretValue",
            &json!({ "SecretId": name, "SecretString": "v2", "ClientRequestToken": tok2 }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    let (st3, p2) = srv
        .json_rpc(
            "secretsmanager.PutSecretValue",
            &json!({ "SecretId": name, "SecretString": "v2", "ClientRequestToken": tok2 }),
        )
        .await;
    assert_eq!(st3, StatusCode::OK);
    assert_eq!(p1["VersionId"], p2["VersionId"]);
    assert_ne!(c1["VersionId"], p1["VersionId"]);
}

#[tokio::test]
async fn e2e_385_secretsmanager_custom_cmk_disabled_blocks_get_and_batch() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let name = format!("cmksec/{}", uid("s"));

    let (st, _) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "sealed", "KmsKeyId": kid }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let _ = srv
        .json_rpc("TrentService.DisableKey", &json!({ "KeyId": kid }))
        .await;

    let (st_get, _) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name }),
        )
        .await;
    assert!(!st_get.is_success());

    let (st_bat, bat) = srv
        .json_rpc(
            "secretsmanager.BatchGetSecretValue",
            &json!({ "SecretIdList": [name] }),
        )
        .await;
    assert_eq!(st_bat, StatusCode::OK);
    assert!(!bat["Errors"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn e2e_386_secretsmanager_awsprevious_stage_tracks_rotation_automatically() {
    let srv = TestServer::spawn().await;
    let name = format!("rot/{}", uid("s"));
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "val-1" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "secretsmanager.PutSecretValue",
            &json!({ "SecretId": name, "SecretString": "val-2" }),
        )
        .await;

    let (st_cur, cur) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name, "VersionStage": "AWSCURRENT" }),
        )
        .await;
    assert_eq!(st_cur, StatusCode::OK);
    assert_eq!(cur["SecretString"], "val-2");

    let (st_prev, prev) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name, "VersionStage": "AWSPREVIOUS" }),
        )
        .await;
    assert_eq!(st_prev, StatusCode::OK);
    assert_eq!(prev["SecretString"], "val-1");
}

#[tokio::test]
async fn e2e_387_secretsmanager_list_secrets_filters_and_duplicate_name_error() {
    let srv = TestServer::spawn().await;
    let prefix = uid("fltsec");
    let s1 = format!("{prefix}/db");
    let s2 = format!("{prefix}/cache");

    let (st, _) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": s1, "SecretString": "1", "Description": "primary db" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": s2, "SecretString": "2", "Description": "redis" }),
        )
        .await;

    // Duplicate CreateSecret fails
    let (st_dup, _) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": s1, "SecretString": "dup" }),
        )
        .await;
    assert_eq!(st_dup, StatusCode::BAD_REQUEST);

    // Filter by name
    let (st, listed) = srv
        .json_rpc(
            "secretsmanager.ListSecrets",
            &json!({ "Filters": [{ "Key": "name", "Values": [s1] }] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(listed["SecretList"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn e2e_388_secretsmanager_batch_get_by_filters() {
    let srv = TestServer::spawn().await;
    let tag_val = uid("batchgrp");
    for i in 1..=2 {
        let _ = srv
            .json_rpc(
                "secretsmanager.CreateSecret",
                &json!({
                    "Name": format!("bg/{tag_val}/{i}"),
                    "SecretString": format!("secret-{i}"),
                    "Tags": [{ "Key": "group", "Value": tag_val }]
                }),
            )
            .await;
    }

    let (st, out) = srv
        .json_rpc(
            "secretsmanager.BatchGetSecretValue",
            &json!({ "Filters": [{ "Key": "tag-value", "Values": [tag_val] }] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let vals = out["SecretValues"].as_array().unwrap();
    assert_eq!(vals.len(), 2);
    assert!(vals.iter().any(|v| v["SecretString"] == "secret-1"));
    assert!(vals.iter().any(|v| v["SecretString"] == "secret-2"));
}

#[tokio::test]
async fn e2e_389_iam_user_get_update_delete_lifecycle() {
    let srv = TestServer::spawn().await;
    let u1 = uid("u-orig");
    let u2 = uid("u-ren");

    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!("Action=CreateUser&Version=2010-05-08&UserName={u1}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, got) = srv
        .form_rpc(
            "iam",
            &format!("Action=GetUser&Version=2010-05-08&UserName={u1}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(got.contains(&u1));

    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!("Action=UpdateUser&Version=2010-05-08&UserName={u1}&NewUserName={u2}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, got2) = srv
        .form_rpc(
            "iam",
            &format!("Action=GetUser&Version=2010-05-08&UserName={u2}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(got2.contains(&u2));

    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!("Action=DeleteUser&Version=2010-05-08&UserName={u2}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st_gone, _) = srv
        .form_rpc(
            "iam",
            &format!("Action=GetUser&Version=2010-05-08&UserName={u2}"),
        )
        .await;
    assert!(!st_gone.is_success());
}

#[tokio::test]
async fn e2e_390_iam_policy_versions_create_set_default_and_delete() {
    let srv = TestServer::spawn().await;
    let pname = uid("pver");
    let doc1 = "%7B%22Version%22%3A%222012-10-17%22%2C%22Statement%22%3A%5B%7B%22Effect%22%3A%\
                22Allow%22%2C%22Action%22%3A%22s3%3AGetObject%22%2C%22Resource%22%3A%22*%22%7D%5D%\
                7D";
    let doc2 = "%7B%22Version%22%3A%222012-10-17%22%2C%22Statement%22%3A%5B%7B%22Effect%22%3A%\
                22Allow%22%2C%22Action%22%3A%22s3%3A*%22%2C%22Resource%22%3A%22*%22%7D%5D%7D";

    let (st, p_xml) = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=CreatePolicy&Version=2010-05-08&PolicyName={pname}&PolicyDocument={doc1}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let arn = p_xml
        .split("<Arn>")
        .nth(1)
        .unwrap()
        .split("</Arn>")
        .next()
        .unwrap()
        .to_owned();

    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=CreatePolicyVersion&Version=2010-05-08&PolicyArn={arn}&\
                 PolicyDocument={doc2}&SetAsDefault=true"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, vers) = srv
        .form_rpc(
            "iam",
            &format!("Action=ListPolicyVersions&Version=2010-05-08&PolicyArn={arn}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        vers.contains("<VersionId>v1</VersionId>") && vers.contains("<VersionId>v2</VersionId>")
    );

    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!("Action=DeletePolicyVersion&Version=2010-05-08&PolicyArn={arn}&VersionId=v1"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_391_iam_access_key_update_list_and_delete() {
    let srv = TestServer::spawn().await;
    let user = uid("ak-u");
    let _ = srv
        .form_rpc(
            "iam",
            &format!("Action=CreateUser&Version=2010-05-08&UserName={user}"),
        )
        .await;
    let (st, ak_xml) = srv
        .form_rpc(
            "iam",
            &format!("Action=CreateAccessKey&Version=2010-05-08&UserName={user}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let ak_id = ak_xml
        .split("<AccessKeyId>")
        .nth(1)
        .unwrap()
        .split("</AccessKeyId>")
        .next()
        .unwrap()
        .to_owned();

    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=UpdateAccessKey&Version=2010-05-08&UserName={user}&AccessKeyId={ak_id}&\
                 Status=Inactive"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, list_xml) = srv
        .form_rpc(
            "iam",
            &format!("Action=ListAccessKeys&Version=2010-05-08&UserName={user}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(list_xml.contains("<Status>Inactive</Status>"));

    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=DeleteAccessKey&Version=2010-05-08&UserName={user}&AccessKeyId={ak_id}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_392_iam_group_policies_and_membership_management() {
    let srv = TestServer::spawn().await;
    let user = uid("gu");
    let group = uid("gg");
    let pol = uid("gp");
    let doc = "%7B%22Version%22%3A%222012-10-17%22%2C%22Statement%22%3A%5B%7B%22Effect%22%3A%\
               22Allow%22%2C%22Action%22%3A%22dynamodb%3A*%22%2C%22Resource%22%3A%22*%22%7D%5D%7D";

    let _ = srv
        .form_rpc(
            "iam",
            &format!("Action=CreateUser&Version=2010-05-08&UserName={user}"),
        )
        .await;
    let _ = srv
        .form_rpc(
            "iam",
            &format!("Action=CreateGroup&Version=2010-05-08&GroupName={group}"),
        )
        .await;
    let _ = srv
        .form_rpc(
            "iam",
            &format!("Action=AddUserToGroup&Version=2010-05-08&GroupName={group}&UserName={user}"),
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

    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=AttachGroupPolicy&Version=2010-05-08&GroupName={group}&PolicyArn={p_arn}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, grp_xml) = srv
        .form_rpc(
            "iam",
            &format!("Action=GetGroup&Version=2010-05-08&GroupName={group}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(grp_xml.contains(&user));

    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=DetachGroupPolicy&Version=2010-05-08&GroupName={group}&PolicyArn={p_arn}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=RemoveUserFromGroup&Version=2010-05-08&GroupName={group}&UserName={user}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_393_iam_attach_list_detach_user_and_role_policies() {
    let srv = TestServer::spawn().await;
    let user = uid("au");
    let role = uid("ar");
    let pol = uid("ap");
    let doc = "%7B%22Version%22%3A%222012-10-17%22%2C%22Statement%22%3A%5B%7B%22Effect%22%3A%\
               22Allow%22%2C%22Action%22%3A%22*%22%2C%22Resource%22%3A%22*%22%7D%5D%7D";
    let trust = "%7B%22Version%22%3A%222012-10-17%22%2C%22Statement%22%3A%5B%7B%22Effect%22%3A%\
                 22Allow%22%2C%22Principal%22%3A%7B%22Service%22%3A%22lambda.amazonaws.com%22%7D%\
                 2C%22Action%22%3A%22sts%3AAssumeRole%22%7D%5D%7D";

    let _ = srv
        .form_rpc(
            "iam",
            &format!("Action=CreateUser&Version=2010-05-08&UserName={user}"),
        )
        .await;
    let _ = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=CreateRole&Version=2010-05-08&RoleName={role}&\
                 AssumeRolePolicyDocument={trust}"
            ),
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
    let arn = p_xml
        .split("<Arn>")
        .nth(1)
        .unwrap()
        .split("</Arn>")
        .next()
        .unwrap()
        .to_owned();

    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!("Action=AttachUserPolicy&Version=2010-05-08&UserName={user}&PolicyArn={arn}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, lu) = srv
        .form_rpc(
            "iam",
            &format!("Action=ListAttachedUserPolicies&Version=2010-05-08&UserName={user}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(lu.contains(&arn));
    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!("Action=DetachUserPolicy&Version=2010-05-08&UserName={user}&PolicyArn={arn}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!("Action=AttachRolePolicy&Version=2010-05-08&RoleName={role}&PolicyArn={arn}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, lr) = srv
        .form_rpc(
            "iam",
            &format!("Action=ListAttachedRolePolicies&Version=2010-05-08&RoleName={role}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(lr.contains(&arn));
    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!("Action=DetachRolePolicy&Version=2010-05-08&RoleName={role}&PolicyArn={arn}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_394_sts_get_access_key_info_and_get_federation_token() {
    let srv = TestServer::spawn().await;

    let (st, info) = srv
        .form_rpc(
            "sts",
            "Action=GetAccessKeyInfo&Version=2011-06-15&AccessKeyId=AKIAIOSFODNN7EXAMPLE",
        )
        .await;
    assert_eq!(st, StatusCode::OK, "GetAccessKeyInfo failed: {info}");
    assert!(info.contains("<Account>"));

    let (st, fed) = srv
        .form_rpc(
            "sts",
            "Action=GetFederationToken&Version=2011-06-15&Name=fed-user&DurationSeconds=900",
        )
        .await;
    assert_eq!(st, StatusCode::OK, "GetFederationToken failed: {fed}");
    assert!(fed.contains("<AccessKeyId>") && fed.contains("<SessionToken>"));
}

#[tokio::test]
async fn e2e_395_sts_assume_role_with_web_identity_and_decode_auth_msg() {
    let srv = TestServer::spawn().await;

    let (st, web_xml) = srv
        .form_rpc(
            "sts",
            "Action=AssumeRoleWithWebIdentity&Version=2011-06-15&RoleArn=arn:aws:\
             iam::000000000000:role/oidc-role&RoleSessionName=oidc-sess&\
             WebIdentityToken=eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ1c2VyLTEifQ.sig",
        )
        .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "AssumeRoleWithWebIdentity failed: {web_xml}"
    );
    assert!(web_xml.contains("<AccessKeyId>") && web_xml.contains("<SessionToken>"));

    let (st, dec_xml) = srv
        .form_rpc(
            "sts",
            "Action=DecodeAuthorizationMessage&Version=2011-06-15&EncodedMessage=test-encoded-msg",
        )
        .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "DecodeAuthorizationMessage failed: {dec_xml}"
    );
    assert!(dec_xml.contains("<DecodedMessage>"));
}

#[tokio::test]
async fn e2e_396_sts_assume_role_with_saml_returns_credentials() {
    let srv = TestServer::spawn().await;
    let saml_b64 = "PHNhbWw+dGVzdDwvc2FtbD4=";
    let (st, xml) = srv
        .form_rpc(
            "sts",
            &format!(
                "Action=AssumeRoleWithSAML&Version=2011-06-15&RoleArn=arn:aws:iam::000000000000:\
                 role/saml-role&PrincipalArn=arn:aws:iam::000000000000:saml-provider/idp&\
                 SAMLAssertion={saml_b64}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "AssumeRoleWithSAML failed: {xml}");
    assert!(xml.contains("<AccessKeyId>") && xml.contains("<SessionToken>"));
}
