//! Suite 08: Secrets Manager Rotation, Resource Policies, Tags, GetRandomPassword Constraints
//! Matrix, KMS Envelope Integration & Replication (21 tests: e2e_1282..e2e_1302).

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use http::StatusCode;
use serde_json::json;

use crate::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_1282_sm_rotate_secret_configures_lambda_rules_and_creates_version() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-rot");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "init-pass" }),
        )
        .await;

    let lambda_arn = "arn:aws:lambda:us-east-1:000000000000:function:rotate-fn";
    let (st, rot) = srv
        .json_rpc(
            "secretsmanager.RotateSecret",
            &json!({
                "SecretId": name,
                "RotationLambdaARN": lambda_arn,
                "RotationRules": { "AutomaticallyAfterDays": 30 },
                "RotateImmediately": true
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "RotateSecret: {rot}");
    assert!(rot["VersionId"].as_str().is_some());

    let (_, desc) = srv
        .json_rpc(
            "secretsmanager.DescribeSecret",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(desc["RotationEnabled"], true);
    assert_eq!(desc["RotationLambdaARN"], lambda_arn);
    assert_eq!(desc["RotationRules"]["AutomaticallyAfterDays"], 30);
}

#[tokio::test]
async fn e2e_1283_sm_rotate_secret_with_rotate_immediately_false_and_cancel_rotate() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-crot");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "keep-me" }),
        )
        .await;

    let (st, rot) = srv
        .json_rpc(
            "secretsmanager.RotateSecret",
            &json!({
                "SecretId": name,
                "RotationRules": { "AutomaticallyAfterDays": 14 },
                "RotateImmediately": false
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "RotateSecret deferred: {rot}");

    let (st_c, canc) = srv
        .json_rpc(
            "secretsmanager.CancelRotateSecret",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st_c, StatusCode::OK, "CancelRotateSecret: {canc}");
    assert_eq!(canc["Name"], name);

    // AWSPENDING label must not exist after cancellation.
    let (_, desc) = srv
        .json_rpc(
            "secretsmanager.DescribeSecret",
            &json!({ "SecretId": name }),
        )
        .await;
    assert!(
        !desc["VersionIdsToStages"]
            .to_string()
            .contains("AWSPENDING")
    );
}

#[tokio::test]
async fn e2e_1284_sm_rotate_secret_rejected_when_pending_deletion() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-rotdel");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "v" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "secretsmanager.DeleteSecret",
            &json!({ "SecretId": name, "RecoveryWindowInDays": 7 }),
        )
        .await;

    let (st, err) = srv
        .json_rpc("secretsmanager.RotateSecret", &json!({ "SecretId": name }))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "InvalidRequestException");
}

#[tokio::test]
async fn e2e_1285_sm_resource_policy_put_get_overwrite_and_delete() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-rpol");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "v" }),
        )
        .await;

    let pol1 = json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Principal": { "AWS": "arn:aws:iam::111122223333:root" },
            "Action": "secretsmanager:GetSecretValue",
            "Resource": "*"
        }]
    })
    .to_string();
    let (st, put1) = srv
        .json_rpc(
            "secretsmanager.PutResourcePolicy",
            &json!({ "SecretId": name, "ResourcePolicy": pol1 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "PutResourcePolicy: {put1}");

    let (st_g, got1) = srv
        .json_rpc(
            "secretsmanager.GetResourcePolicy",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st_g, StatusCode::OK);
    assert!(
        got1["ResourcePolicy"]
            .as_str()
            .unwrap()
            .contains("111122223333")
    );

    // Overwrite policy.
    let pol2 = json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Principal": { "AWS": "arn:aws:iam::999988887777:root" },
            "Action": "secretsmanager:GetSecretValue",
            "Resource": "*"
        }]
    })
    .to_string();
    assert_eq!(
        srv.json_rpc(
            "secretsmanager.PutResourcePolicy",
            &json!({ "SecretId": name, "ResourcePolicy": pol2 })
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, got2) = srv
        .json_rpc(
            "secretsmanager.GetResourcePolicy",
            &json!({ "SecretId": name }),
        )
        .await;
    assert!(
        got2["ResourcePolicy"]
            .as_str()
            .unwrap()
            .contains("999988887777")
    );

    // Delete policy -> GetResourcePolicy omits ResourcePolicy.
    assert_eq!(
        srv.json_rpc(
            "secretsmanager.DeleteResourcePolicy",
            &json!({ "SecretId": name })
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st_g3, got3) = srv
        .json_rpc(
            "secretsmanager.GetResourcePolicy",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st_g3, StatusCode::OK);
    assert!(got3.get("ResourcePolicy").is_none());
}

#[tokio::test]
async fn e2e_1286_sm_validate_resource_policy_returns_passed() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-vpol");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "v" }),
        )
        .await;
    let pol = json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Principal": { "AWS": "arn:aws:iam::000000000000:root" },
            "Action": "secretsmanager:GetSecretValue",
            "Resource": "*"
        }]
    })
    .to_string();

    let (st, res) = srv
        .json_rpc(
            "secretsmanager.ValidateResourcePolicy",
            &json!({ "SecretId": name, "ResourcePolicy": pol }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "ValidateResourcePolicy: {res}");
    assert_eq!(res["PolicyValidationPassed"], true);
}

#[tokio::test]
async fn e2e_1287_sm_tag_resource_overwrite_and_untag_resource_verified_in_describe() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-tags");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({
                "Name": name,
                "SecretString": "v",
                "Tags": [{ "Key": "env", "Value": "dev" }]
            }),
        )
        .await;

    assert_eq!(
        srv.json_rpc(
            "secretsmanager.TagResource",
            &json!({
                "SecretId": name,
                "Tags": [
                    { "Key": "env", "Value": "prod" },
                    { "Key": "team", "Value": "sec" }
                ]
            })
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        srv.json_rpc(
            "secretsmanager.UntagResource",
            &json!({ "SecretId": name, "TagKeys": ["team"] })
        )
        .await
        .0,
        StatusCode::OK
    );

    let (_, desc) = srv
        .json_rpc(
            "secretsmanager.DescribeSecret",
            &json!({ "SecretId": name }),
        )
        .await;
    let tags = desc["Tags"].as_array().unwrap();
    assert_eq!(tags.len(), 1);
    assert_eq!(tags[0]["Key"], "env");
    assert_eq!(tags[0]["Value"], "prod");
}

#[tokio::test]
async fn e2e_1288_sm_tag_validation_rejects_empty_or_oversized_key() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-badtag");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "v" }),
        )
        .await;

    let (st1, _) = srv
        .json_rpc(
            "secretsmanager.TagResource",
            &json!({ "SecretId": name, "Tags": [{ "Key": "", "Value": "v" }] }),
        )
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);

    let long_key = "a".repeat(129);
    let (st2, _) = srv
        .json_rpc(
            "secretsmanager.TagResource",
            &json!({ "SecretId": name, "Tags": [{ "Key": long_key, "Value": "v" }] }),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1289_sm_get_random_password_default_length_32_and_custom_lengths() {
    let srv = TestServer::spawn().await;
    let (st, def) = srv
        .json_rpc("secretsmanager.GetRandomPassword", &json!({}))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(def["RandomPassword"].as_str().unwrap().len(), 32);

    for len in [8usize, 64, 128] {
        let (st, res) = srv
            .json_rpc(
                "secretsmanager.GetRandomPassword",
                &json!({ "PasswordLength": len }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(res["RandomPassword"].as_str().unwrap().len(), len);
    }
}

#[tokio::test]
async fn e2e_1290_sm_get_random_password_exclude_numbers_and_punctuation() {
    let srv = TestServer::spawn().await;
    let (st, res) = srv
        .json_rpc(
            "secretsmanager.GetRandomPassword",
            &json!({
                "PasswordLength": 120,
                "ExcludeNumbers": true,
                "ExcludePunctuation": true
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let pw = res["RandomPassword"].as_str().unwrap();
    assert_eq!(pw.len(), 120);
    assert!(pw.chars().all(|c| c.is_ascii_alphabetic()), "got {pw}");
}

#[tokio::test]
async fn e2e_1291_sm_get_random_password_exclude_uppercase_and_lowercase() {
    let srv = TestServer::spawn().await;
    let (st, res) = srv
        .json_rpc(
            "secretsmanager.GetRandomPassword",
            &json!({
                "PasswordLength": 100,
                "ExcludeUppercase": true,
                "ExcludeLowercase": true,
                "ExcludePunctuation": true
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let pw = res["RandomPassword"].as_str().unwrap();
    assert_eq!(pw.len(), 100);
    assert!(pw.chars().all(|c| c.is_ascii_digit()), "got {pw}");
}

#[tokio::test]
async fn e2e_1292_sm_get_random_password_include_space_and_require_each_included_type() {
    let srv = TestServer::spawn().await;
    let (st, res) = srv
        .json_rpc(
            "secretsmanager.GetRandomPassword",
            &json!({
                "PasswordLength": 40,
                "IncludeSpace": true,
                "RequireEachIncludedType": true
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let pw = res["RandomPassword"].as_str().unwrap();
    assert_eq!(pw.len(), 40);
    assert!(pw.chars().any(|c| c.is_ascii_lowercase()));
    assert!(pw.chars().any(|c| c.is_ascii_uppercase()));
    assert!(pw.chars().any(|c| c.is_ascii_digit()));
    assert!(pw.chars().any(|c| c == ' '));
    assert!(pw.chars().any(|c| c.is_ascii_punctuation()));
}

#[tokio::test]
async fn e2e_1293_sm_get_random_password_exclude_characters_never_emits_excluded() {
    let srv = TestServer::spawn().await;
    let excluded = "0O1lI!@#\"'\\/";
    let (st, res) = srv
        .json_rpc(
            "secretsmanager.GetRandomPassword",
            &json!({
                "PasswordLength": 200,
                "ExcludeCharacters": excluded
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let pw = res["RandomPassword"].as_str().unwrap();
    assert_eq!(pw.len(), 200);
    for ch in excluded.chars() {
        assert!(!pw.contains(ch), "excluded char {ch} appeared in {pw}");
    }
}

#[tokio::test]
async fn e2e_1294_sm_get_random_password_all_types_excluded_rejected() {
    let srv = TestServer::spawn().await;
    let (st, err) = srv
        .json_rpc(
            "secretsmanager.GetRandomPassword",
            &json!({
                "PasswordLength": 16,
                "ExcludeLowercase": true,
                "ExcludeUppercase": true,
                "ExcludeNumbers": true,
                "ExcludePunctuation": true,
                "IncludeSpace": false
            }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "InvalidParameterException");
}

#[tokio::test]
async fn e2e_1295_sm_get_random_password_length_0_and_4097_rejected_1_and_4096_valid() {
    let srv = TestServer::spawn().await;
    for bad in [0, -5, 4097] {
        let (st, _) = srv
            .json_rpc(
                "secretsmanager.GetRandomPassword",
                &json!({ "PasswordLength": bad }),
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "bad len {bad}");
    }
    for ok in [1usize, 4096] {
        let (st, res) = srv
            .json_rpc(
                "secretsmanager.GetRandomPassword",
                &json!({ "PasswordLength": ok }),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "ok len {ok}");
        assert_eq!(res["RandomPassword"].as_str().unwrap().len(), ok);
    }
}

#[tokio::test]
async fn e2e_1296_sm_duplicate_secret_name_conflict_even_when_pending_deletion() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-dupdel");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "v1" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "secretsmanager.DeleteSecret",
            &json!({ "SecretId": name, "RecoveryWindowInDays": 7 }),
        )
        .await;

    let (st, err) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "v2" }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "ResourceExistsException");
}

#[tokio::test]
async fn e2e_1297_sm_secret_binary_large_arbitrary_bytes_kms_envelope_roundtrip() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let name = uid("sm-kmsbin");
    let payload: Vec<u8> = (0u32..2048).map(|i| ((i * 37) % 256) as u8).collect();
    let b64 = B64.encode(&payload);

    let (st, _) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "KmsKeyId": kid, "SecretBinary": b64 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st_g, got) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st_g, StatusCode::OK);
    let out = B64.decode(got["SecretBinary"].as_str().unwrap()).unwrap();
    assert_eq!(out, payload);
}

#[tokio::test]
async fn e2e_1298_sm_get_secret_value_invalid_version_stage_and_version_id_errors() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-badv");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "v1" }),
        )
        .await;

    let (st1, err1) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name, "VersionStage": "NO_SUCH_STAGE" }),
        )
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);
    assert_eq!(err1["__type"], "ResourceNotFoundException");

    let (st2, err2) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({
                "SecretId": name,
                "VersionId": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
            }),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
    assert_eq!(err2["__type"], "ResourceNotFoundException");
}

#[tokio::test]
async fn e2e_1299_sm_kms_key_reenable_restores_secret_decryption() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let name = uid("sm-kmsre");

    assert_eq!(
        srv.json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "KmsKeyId": kid, "SecretString": "encrypted-val" })
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        srv.json_rpc("TrentService.DisableKey", &json!({ "KeyId": kid }))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        srv.json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name })
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    assert_eq!(
        srv.json_rpc("TrentService.EnableKey", &json!({ "KeyId": kid }))
            .await
            .0,
        StatusCode::OK
    );
    let (st_ok, got) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st_ok, StatusCode::OK);
    assert_eq!(got["SecretString"], "encrypted-val");
}

#[tokio::test]
async fn e2e_1300_sm_replication_operations_accept_existing_and_reject_missing_secret() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-repl");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "v" }),
        )
        .await;

    let (st1, r1) = srv
        .json_rpc(
            "secretsmanager.ReplicateSecretToRegions",
            &json!({ "SecretId": name, "AddReplicaRegions": [{ "Region": "us-west-2" }] }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK, "ReplicateSecretToRegions: {r1}");
    assert!(r1["ARN"].as_str().unwrap().contains(&name));

    let (st2, _) = srv
        .json_rpc(
            "secretsmanager.RemoveRegionsFromReplication",
            &json!({ "SecretId": name, "RemoveReplicaRegions": ["us-west-2"] }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);

    let (st3, _) = srv
        .json_rpc(
            "secretsmanager.StopReplicationToReplica",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st3, StatusCode::OK);

    // Missing secret rejected.
    let (st_nf, err) = srv
        .json_rpc(
            "secretsmanager.ReplicateSecretToRegions",
            &json!({
                "SecretId": "missing-repl",
                "AddReplicaRegions": [{ "Region": "eu-west-1" }]
            }),
        )
        .await;
    assert_eq!(st_nf, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "ResourceNotFoundException");
}

#[tokio::test]
async fn e2e_1301_sm_empty_secret_created_without_value_then_populated_by_put() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-empty");
    let (st, created) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "Description": "placeholder" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(created.get("VersionId").is_none());

    // GetSecretValue fails before any version is put.
    assert_eq!(
        srv.json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name })
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    assert_eq!(
        srv.json_rpc(
            "secretsmanager.PutSecretValue",
            &json!({ "SecretId": name, "SecretString": "first-value" })
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st_g, got) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st_g, StatusCode::OK);
    assert_eq!(got["SecretString"], "first-value");
}

#[tokio::test]
async fn e2e_1302_sm_put_secret_value_multiple_rotations_deprecate_oldest_version() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-mrot");
    let (_, c) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "s1" }),
        )
        .await;
    let v1 = c["VersionId"].as_str().unwrap().to_owned();
    let (_, p2) = srv
        .json_rpc(
            "secretsmanager.PutSecretValue",
            &json!({ "SecretId": name, "SecretString": "s2" }),
        )
        .await;
    let v2 = p2["VersionId"].as_str().unwrap().to_owned();
    let (_, p3) = srv
        .json_rpc(
            "secretsmanager.PutSecretValue",
            &json!({ "SecretId": name, "SecretString": "s3" }),
        )
        .await;
    let v3 = p3["VersionId"].as_str().unwrap().to_owned();

    // v1 is deprecated (still readable by VersionId), v2 is AWSPREVIOUS, v3 is AWSCURRENT.
    let (st1, g1) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name, "VersionId": v1 }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(g1["SecretString"], "s1");

    let (_, gp) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name, "VersionStage": "AWSPREVIOUS" }),
        )
        .await;
    assert_eq!(gp["VersionId"], v2);
    assert_eq!(gp["SecretString"], "s2");

    let (_, gc) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name, "VersionStage": "AWSCURRENT" }),
        )
        .await;
    assert_eq!(gc["VersionId"], v3);
    assert_eq!(gc["SecretString"], "s3");
}
