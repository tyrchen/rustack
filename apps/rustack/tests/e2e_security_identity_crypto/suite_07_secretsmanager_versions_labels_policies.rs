//! Suite 07: Secrets Manager CRUD, Binary/String Values, Staging Labels, Version History,
//! Deletion/Recovery Windows, Filters & Batch Retrieval (21 tests: e2e_1261..e2e_1281).

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use http::StatusCode;
use serde_json::json;

use crate::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_1261_sm_create_secret_with_string_description_kms_key_and_tags() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let name = uid("sm/app/db");

    let (st, created) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({
                "Name": name,
                "Description": "Primary Postgres credentials",
                "KmsKeyId": kid,
                "SecretString": r#"{"user":"admin","pass":"s3cr3t"}"#,
                "Tags": [
                    { "Key": "env", "Value": "prod" },
                    { "Key": "service", "Value": "billing" }
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "CreateSecret: {created}");
    assert!(created["ARN"].as_str().unwrap().contains(&name));
    assert!(created["VersionId"].as_str().is_some());

    let (st_d, desc) = srv
        .json_rpc(
            "secretsmanager.DescribeSecret",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st_d, StatusCode::OK);
    assert_eq!(desc["Description"], "Primary Postgres credentials");
    assert_eq!(desc["KmsKeyId"], kid);
    assert_eq!(desc["Tags"].as_array().unwrap().len(), 2);

    let (st_g, val) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st_g, StatusCode::OK);
    assert_eq!(val["SecretString"], r#"{"user":"admin","pass":"s3cr3t"}"#);
}

#[tokio::test]
async fn e2e_1262_sm_create_secret_with_binary_payload_and_get_value_roundtrip() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-bin");
    let raw_bytes: Vec<u8> = vec![0x00, 0x01, 0x7F, 0x80, 0xFE, 0xFF, 0x42];
    let b64 = B64.encode(&raw_bytes);

    let (st, created) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretBinary": b64 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "CreateSecret binary: {created}");

    let (st_g, got) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st_g, StatusCode::OK);
    assert!(got.get("SecretString").is_none());
    let decoded = B64.decode(got["SecretBinary"].as_str().unwrap()).unwrap();
    assert_eq!(decoded, raw_bytes);
}

#[tokio::test]
async fn e2e_1263_sm_create_secret_rejects_both_string_and_binary() {
    let srv = TestServer::spawn().await;
    let (st, err) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({
                "Name": uid("sm-both"),
                "SecretString": "text",
                "SecretBinary": B64.encode(b"bin")
            }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "InvalidParameterException");
}

#[tokio::test]
async fn e2e_1264_sm_create_secret_name_and_client_token_validation_errors() {
    let srv = TestServer::spawn().await;
    // Invalid character in secret name (space).
    let (st1, _) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": "bad name!", "SecretString": "v" }),
        )
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);

    // ClientRequestToken shorter than 32 chars rejected.
    let (st2, _) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({
                "Name": uid("sm-tok"),
                "SecretString": "v",
                "ClientRequestToken": "too-short"
            }),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1265_sm_get_secret_value_by_arn_version_id_and_version_stage() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-sel");
    let (_, c) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "v1-val" }),
        )
        .await;
    let arn = c["ARN"].as_str().unwrap().to_owned();
    let v1 = c["VersionId"].as_str().unwrap().to_owned();

    let (_, p) = srv
        .json_rpc(
            "secretsmanager.PutSecretValue",
            &json!({ "SecretId": arn, "SecretString": "v2-val" }),
        )
        .await;
    let v2 = p["VersionId"].as_str().unwrap().to_owned();

    // Default stage (AWSCURRENT) via ARN.
    let (st_cur, cur) = srv
        .json_rpc("secretsmanager.GetSecretValue", &json!({ "SecretId": arn }))
        .await;
    assert_eq!(st_cur, StatusCode::OK);
    assert_eq!(cur["SecretString"], "v2-val");
    assert_eq!(cur["VersionId"], v2);

    // Explicit VersionId for v1.
    let (st_v1, g1) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name, "VersionId": v1 }),
        )
        .await;
    assert_eq!(st_v1, StatusCode::OK);
    assert_eq!(g1["SecretString"], "v1-val");

    // Explicit VersionStage AWSPREVIOUS returns v1.
    let (st_prev, gp) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name, "VersionStage": "AWSPREVIOUS" }),
        )
        .await;
    assert_eq!(st_prev, StatusCode::OK);
    assert_eq!(gp["SecretString"], "v1-val");
}

#[tokio::test]
async fn e2e_1266_sm_put_secret_value_custom_version_stages_and_idempotent_token() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-cstage");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "initial" }),
        )
        .await;

    let token = "11111111-2222-3333-4444-555555555555";
    let (st1, p1) = srv
        .json_rpc(
            "secretsmanager.PutSecretValue",
            &json!({
                "SecretId": name,
                "SecretString": "staged-secret",
                "ClientRequestToken": token,
                "VersionStages": ["CANARY"]
            }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK, "PutSecretValue custom stage: {p1}");
    assert_eq!(p1["VersionId"], token);

    // Repeating with the same ClientRequestToken is idempotent.
    let (st2, p2) = srv
        .json_rpc(
            "secretsmanager.PutSecretValue",
            &json!({
                "SecretId": name,
                "SecretString": "staged-secret",
                "ClientRequestToken": token,
                "VersionStages": ["CANARY"]
            }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(p2["VersionId"], token);

    // AWSCURRENT is still "initial", while CANARY is "staged-secret".
    let (_, cur) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(cur["SecretString"], "initial");
    let (_, can) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name, "VersionStage": "CANARY" }),
        )
        .await;
    assert_eq!(can["SecretString"], "staged-secret");
}

#[tokio::test]
async fn e2e_1267_sm_update_secret_description_kms_key_and_new_value() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let name = uid("sm-upd");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "Description": "v1-desc", "SecretString": "old" }),
        )
        .await;

    let (st, upd) = srv
        .json_rpc(
            "secretsmanager.UpdateSecret",
            &json!({
                "SecretId": name,
                "Description": "v2-desc",
                "KmsKeyId": kid,
                "SecretString": "updated-value"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "UpdateSecret: {upd}");
    assert!(upd["VersionId"].as_str().is_some());

    let (_, desc) = srv
        .json_rpc(
            "secretsmanager.DescribeSecret",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(desc["Description"], "v2-desc");
    assert_eq!(desc["KmsKeyId"], kid);

    let (_, got) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(got["SecretString"], "updated-value");
}

#[tokio::test]
async fn e2e_1268_sm_update_secret_version_stage_add_move_and_remove_custom_label() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-mv");
    let (_, c) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "v1" }),
        )
        .await;
    let v1 = c["VersionId"].as_str().unwrap().to_owned();
    let (_, p) = srv
        .json_rpc(
            "secretsmanager.PutSecretValue",
            &json!({ "SecretId": name, "SecretString": "v2" }),
        )
        .await;
    let v2 = p["VersionId"].as_str().unwrap().to_owned();

    // Attach RELEASE label to v1.
    assert_eq!(
        srv.json_rpc(
            "secretsmanager.UpdateSecretVersionStage",
            &json!({
                "SecretId": name,
                "VersionStage": "RELEASE",
                "MoveToVersionId": v1
            })
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, g1) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name, "VersionStage": "RELEASE" }),
        )
        .await;
    assert_eq!(g1["SecretString"], "v1");

    // Move RELEASE from v1 to v2.
    assert_eq!(
        srv.json_rpc(
            "secretsmanager.UpdateSecretVersionStage",
            &json!({
                "SecretId": name,
                "VersionStage": "RELEASE",
                "RemoveFromVersionId": v1,
                "MoveToVersionId": v2
            })
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, g2) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name, "VersionStage": "RELEASE" }),
        )
        .await;
    assert_eq!(g2["SecretString"], "v2");

    // Remove RELEASE from v2 -> querying RELEASE now fails.
    assert_eq!(
        srv.json_rpc(
            "secretsmanager.UpdateSecretVersionStage",
            &json!({
                "SecretId": name,
                "VersionStage": "RELEASE",
                "RemoveFromVersionId": v2
            })
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st_gone, _) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name, "VersionStage": "RELEASE" }),
        )
        .await;
    assert_eq!(st_gone, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1269_sm_update_secret_version_stage_remove_mismatch_rejected() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-mism");
    let (_, c) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "v1" }),
        )
        .await;
    let v1 = c["VersionId"].as_str().unwrap().to_owned();

    // Trying to remove a label that is not attached to v1 returns 400.
    let (st, err) = srv
        .json_rpc(
            "secretsmanager.UpdateSecretVersionStage",
            &json!({
                "SecretId": name,
                "VersionStage": "NONEXISTENT_STAGE",
                "RemoveFromVersionId": v1
            }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "InvalidParameterException");
}

#[tokio::test]
async fn e2e_1270_sm_list_secret_version_ids_with_and_without_include_deprecated() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-depr");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "v1" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "secretsmanager.PutSecretValue",
            &json!({ "SecretId": name, "SecretString": "v2" }),
        )
        .await;
    // Third write deprecates v1 (only v2=AWSPREVIOUS and v3=AWSCURRENT remain staged).
    let _ = srv
        .json_rpc(
            "secretsmanager.PutSecretValue",
            &json!({ "SecretId": name, "SecretString": "v3" }),
        )
        .await;

    let (st1, active) = srv
        .json_rpc(
            "secretsmanager.ListSecretVersionIds",
            &json!({ "SecretId": name, "IncludeDeprecated": false }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(active["Versions"].as_array().unwrap().len(), 2);

    let (st2, all) = srv
        .json_rpc(
            "secretsmanager.ListSecretVersionIds",
            &json!({ "SecretId": name, "IncludeDeprecated": true }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(all["Versions"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn e2e_1271_sm_delete_secret_recovery_window_7_and_30_valid_and_6_31_rejected() {
    let srv = TestServer::spawn().await;
    let s1 = uid("sm-del7");
    let s2 = uid("sm-del30");
    let s3 = uid("sm-delbad");
    for s in [&s1, &s2, &s3] {
        let _ = srv
            .json_rpc(
                "secretsmanager.CreateSecret",
                &json!({ "Name": s, "SecretString": "val" }),
            )
            .await;
    }

    let (st7, r7) = srv
        .json_rpc(
            "secretsmanager.DeleteSecret",
            &json!({ "SecretId": s1, "RecoveryWindowInDays": 7 }),
        )
        .await;
    assert_eq!(st7, StatusCode::OK);
    assert!(r7["DeletionDate"].is_number());

    let (st30, _) = srv
        .json_rpc(
            "secretsmanager.DeleteSecret",
            &json!({ "SecretId": s2, "RecoveryWindowInDays": 30 }),
        )
        .await;
    assert_eq!(st30, StatusCode::OK);

    for bad in [6, 31] {
        let (st_bad, err) = srv
            .json_rpc(
                "secretsmanager.DeleteSecret",
                &json!({ "SecretId": s3, "RecoveryWindowInDays": bad }),
            )
            .await;
        assert_eq!(st_bad, StatusCode::BAD_REQUEST, "bad days {bad}");
        assert_eq!(err["__type"], "InvalidParameterException");
    }
}

#[tokio::test]
async fn e2e_1272_sm_delete_secret_force_delete_cannot_be_restored() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-force");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "bye" }),
        )
        .await;

    let (st_del, _) = srv
        .json_rpc(
            "secretsmanager.DeleteSecret",
            &json!({ "SecretId": name, "ForceDeleteWithoutRecovery": true }),
        )
        .await;
    assert_eq!(st_del, StatusCode::OK);

    let (st_res, err) = srv
        .json_rpc("secretsmanager.RestoreSecret", &json!({ "SecretId": name }))
        .await;
    assert_eq!(st_res, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "ResourceNotFoundException");
}

#[tokio::test]
async fn e2e_1273_sm_delete_secret_conflict_both_force_and_recovery_window() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-bothdel");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "v" }),
        )
        .await;

    let (st, err) = srv
        .json_rpc(
            "secretsmanager.DeleteSecret",
            &json!({
                "SecretId": name,
                "ForceDeleteWithoutRecovery": true,
                "RecoveryWindowInDays": 7
            }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "InvalidParameterException");
}

#[tokio::test]
async fn e2e_1274_sm_restore_secret_from_pending_deletion_restores_get_and_put() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-rest");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "keepme" }),
        )
        .await;
    assert_eq!(
        srv.json_rpc(
            "secretsmanager.DeleteSecret",
            &json!({ "SecretId": name, "RecoveryWindowInDays": 10 })
        )
        .await
        .0,
        StatusCode::OK
    );

    assert_eq!(
        srv.json_rpc("secretsmanager.RestoreSecret", &json!({ "SecretId": name }))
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
    assert_eq!(got["SecretString"], "keepme");

    assert_eq!(
        srv.json_rpc(
            "secretsmanager.PutSecretValue",
            &json!({ "SecretId": name, "SecretString": "after-restore" })
        )
        .await
        .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn e2e_1275_sm_pending_deletion_blocks_get_and_put_secret_value() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-pblk");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "val" }),
        )
        .await;
    assert_eq!(
        srv.json_rpc(
            "secretsmanager.DeleteSecret",
            &json!({ "SecretId": name, "RecoveryWindowInDays": 7 })
        )
        .await
        .0,
        StatusCode::OK
    );

    let (st_g, err_g) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st_g, StatusCode::BAD_REQUEST);
    assert_eq!(err_g["__type"], "InvalidRequestException");

    let (st_p, err_p) = srv
        .json_rpc(
            "secretsmanager.PutSecretValue",
            &json!({ "SecretId": name, "SecretString": "new" }),
        )
        .await;
    assert_eq!(st_p, StatusCode::BAD_REQUEST);
    assert_eq!(err_p["__type"], "InvalidRequestException");
}

#[tokio::test]
async fn e2e_1276_sm_list_secrets_include_planned_deletion_flag() {
    let srv = TestServer::spawn().await;
    let active = uid("sm-act");
    let deleted = uid("sm-pdel");
    for s in [&active, &deleted] {
        let _ = srv
            .json_rpc(
                "secretsmanager.CreateSecret",
                &json!({ "Name": s, "SecretString": "v" }),
            )
            .await;
    }
    assert_eq!(
        srv.json_rpc(
            "secretsmanager.DeleteSecret",
            &json!({ "SecretId": deleted, "RecoveryWindowInDays": 7 })
        )
        .await
        .0,
        StatusCode::OK
    );

    let (_, l1) = srv.json_rpc("secretsmanager.ListSecrets", &json!({})).await;
    let names1: Vec<&str> = l1["SecretList"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["Name"].as_str())
        .collect();
    assert!(names1.contains(&active.as_str()) && !names1.contains(&deleted.as_str()));

    let (_, l2) = srv
        .json_rpc(
            "secretsmanager.ListSecrets",
            &json!({ "IncludePlannedDeletion": true }),
        )
        .await;
    let names2: Vec<&str> = l2["SecretList"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["Name"].as_str())
        .collect();
    assert!(names2.contains(&active.as_str()) && names2.contains(&deleted.as_str()));
}

#[tokio::test]
async fn e2e_1277_sm_list_secrets_filters_name_prefix_negation_tag_key_value_description() {
    let srv = TestServer::spawn().await;
    let p_a = format!("prod/alpha-{}", uid("s"));
    let p_b = format!("prod/beta-{}", uid("s"));
    let d_c = format!("dev/gamma-{}", uid("s"));

    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({
                "Name": p_a,
                "Description": "payments db",
                "SecretString": "1",
                "Tags": [{ "Key": "tier", "Value": "gold" }]
            }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({
                "Name": p_b,
                "Description": "orders db",
                "SecretString": "2",
                "Tags": [{ "Key": "tier", "Value": "silver" }]
            }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({
                "Name": d_c,
                "Description": "sandbox db",
                "SecretString": "3",
                "Tags": [{ "Key": "other", "Value": "x" }]
            }),
        )
        .await;

    // Name prefix "prod/" AND negated "!prod/beta" -> only p_a.
    let (_, f1) = srv
        .json_rpc(
            "secretsmanager.ListSecrets",
            &json!({
                "Filters": [
                    { "Key": "name", "Values": ["prod/"] },
                    { "Key": "name", "Values": ["!prod/beta"] }
                ]
            }),
        )
        .await;
    let n1: Vec<&str> = f1["SecretList"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["Name"].as_str())
        .collect();
    assert_eq!(n1, vec![p_a.as_str()]);

    // Description filter "orders" -> only p_b.
    let (_, f2) = srv
        .json_rpc(
            "secretsmanager.ListSecrets",
            &json!({ "Filters": [{ "Key": "description", "Values": ["orders"] }] }),
        )
        .await;
    let n2: Vec<&str> = f2["SecretList"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["Name"].as_str())
        .collect();
    assert_eq!(n2, vec![p_b.as_str()]);

    // Tag key + tag value filter -> only p_a.
    let (_, f3) = srv
        .json_rpc(
            "secretsmanager.ListSecrets",
            &json!({
                "Filters": [
                    { "Key": "tag-key", "Values": ["tier"] },
                    { "Key": "tag-value", "Values": ["gold"] }
                ]
            }),
        )
        .await;
    let n3: Vec<&str> = f3["SecretList"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["Name"].as_str())
        .collect();
    assert_eq!(n3, vec![p_a.as_str()]);
}

#[tokio::test]
async fn e2e_1278_sm_list_secrets_pagination_max_results_and_next_token() {
    let srv = TestServer::spawn().await;
    let mut created = Vec::new();
    for i in 0..5 {
        let name = format!("page-{i}-{}", uid("sm"));
        let _ = srv
            .json_rpc(
                "secretsmanager.CreateSecret",
                &json!({ "Name": name, "SecretString": "v" }),
            )
            .await;
        created.push(name);
    }

    let mut seen = Vec::new();
    let mut next_token: Option<String> = None;
    loop {
        let req = match &next_token {
            Some(t) => json!({ "MaxResults": 2, "NextToken": t }),
            None => json!({ "MaxResults": 2 }),
        };
        let (st, page) = srv.json_rpc("secretsmanager.ListSecrets", &req).await;
        assert_eq!(st, StatusCode::OK);
        for item in page["SecretList"].as_array().unwrap() {
            seen.push(item["Name"].as_str().unwrap().to_owned());
        }
        next_token = page["NextToken"].as_str().map(str::to_owned);
        if next_token.is_none() {
            break;
        }
    }
    for name in &created {
        assert!(seen.contains(name), "missing {name}");
    }
}

#[tokio::test]
async fn e2e_1279_sm_batch_get_secret_value_mixed_valid_and_missing_returns_errors() {
    let srv = TestServer::spawn().await;
    let s1 = uid("sm-bg1");
    let s2 = uid("sm-bg2");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": s1, "SecretString": "one" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": s2, "SecretString": "two" }),
        )
        .await;

    let (st, resp) = srv
        .json_rpc(
            "secretsmanager.BatchGetSecretValue",
            &json!({ "SecretIdList": [s1, "does-not-exist", s2] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "BatchGetSecretValue: {resp}");
    assert_eq!(resp["SecretValues"].as_array().unwrap().len(), 2);
    let errs = resp["Errors"].as_array().unwrap();
    assert_eq!(errs.len(), 1);
    assert_eq!(errs[0]["SecretId"], "does-not-exist");
    assert_eq!(errs[0]["ErrorCode"], "ResourceNotFoundException");
}

#[tokio::test]
async fn e2e_1280_sm_batch_get_secret_value_by_tag_and_all_filters() {
    let srv = TestServer::spawn().await;
    let s1 = uid("sm-bf1");
    let s2 = uid("sm-bf2");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({
                "Name": s1,
                "Description": "needle-token",
                "SecretString": "matched",
                "Tags": [{ "Key": "batch", "Value": "yes" }]
            }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({
                "Name": s2,
                "Description": "other",
                "SecretString": "skipped",
                "Tags": [{ "Key": "batch", "Value": "no" }]
            }),
        )
        .await;

    let (st, resp) = srv
        .json_rpc(
            "secretsmanager.BatchGetSecretValue",
            &json!({
                "Filters": [
                    { "Key": "all", "Values": ["needle-token"] },
                    { "Key": "tag-value", "Values": ["yes"] }
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let vals = resp["SecretValues"].as_array().unwrap();
    assert_eq!(vals.len(), 1);
    assert_eq!(vals[0]["SecretString"], "matched");
}

#[tokio::test]
async fn e2e_1281_sm_describe_secret_tracks_version_ids_to_stages_map() {
    let srv = TestServer::spawn().await;
    let name = uid("sm-vmap");
    let (_, c) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "v1" }),
        )
        .await;
    let v1 = c["VersionId"].as_str().unwrap().to_owned();
    let (_, p) = srv
        .json_rpc(
            "secretsmanager.PutSecretValue",
            &json!({ "SecretId": name, "SecretString": "v2" }),
        )
        .await;
    let v2 = p["VersionId"].as_str().unwrap().to_owned();

    let (st, desc) = srv
        .json_rpc(
            "secretsmanager.DescribeSecret",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let map = desc["VersionIdsToStages"].as_object().unwrap();
    assert_eq!(map[&v1], json!(["AWSPREVIOUS"]));
    assert_eq!(map[&v2], json!(["AWSCURRENT"]));
}
