//! Suite 20: KMS Crypto/Asymmetric/HMAC/Rotation/Policy, SSM Patterns/Batch/History Decryption,
//! Secrets Manager Binary/Stages/Resource Policy & IAM/STS Dynamic Mode & Session Expiry
//! (18 tests: e2e_217..e2e_234).

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::json;

use super::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_217_kms_re_encrypt_rotates_ciphertext_to_new_cmk() {
    let srv = TestServer::spawn().await;
    let (_, k1) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let (_, k2) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let id1 = k1["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let id2 = k2["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let pt = B64.encode(b"rotate-me-cleanly");
    let (st, enc) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({ "KeyId": id1, "Plaintext": pt }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let ct1 = enc["CiphertextBlob"].as_str().unwrap().to_owned();

    let (st, re) = srv
        .json_rpc(
            "TrentService.ReEncrypt",
            &json!({ "CiphertextBlob": ct1, "DestinationKeyId": id2 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let ct2 = re["CiphertextBlob"].as_str().unwrap().to_owned();
    assert_ne!(ct1, ct2);

    // Disable old key id1 -> ct2 still decrypts via id2, while ct1 fails
    let _ = srv
        .json_rpc("TrentService.DisableKey", &json!({ "KeyId": id1 }))
        .await;
    let (st_old, _) = srv
        .json_rpc("TrentService.Decrypt", &json!({ "CiphertextBlob": ct1 }))
        .await;
    assert!(
        !st_old.is_success(),
        "disabled old key must reject decrypt (got {st_old})"
    );

    let (st_new, dec) = srv
        .json_rpc("TrentService.Decrypt", &json!({ "CiphertextBlob": ct2 }))
        .await;
    assert_eq!(st_new, StatusCode::OK);
    assert_eq!(dec["Plaintext"], pt);
}

#[tokio::test]
async fn e2e_218_kms_generate_data_key_without_plaintext_and_generate_random() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let key_id = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (st, gdk) = srv
        .json_rpc(
            "TrentService.GenerateDataKeyWithoutPlaintext",
            &json!({ "KeyId": key_id, "KeySpec": "AES_256" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(gdk.get("Plaintext").is_none());
    let (st, dec) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({ "CiphertextBlob": gdk["CiphertextBlob"] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        B64.decode(dec["Plaintext"].as_str().unwrap())
            .unwrap()
            .len(),
        32
    );

    let (st, rnd) = srv
        .json_rpc(
            "TrentService.GenerateRandom",
            &json!({ "NumberOfBytes": 48 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let bytes = B64.decode(rnd["Plaintext"].as_str().unwrap()).unwrap();
    assert_eq!(bytes.len(), 48);
    assert!(bytes.iter().any(|&b| b != 0));
}

#[tokio::test]
async fn e2e_219_kms_asymmetric_ecdsa_sign_verify_and_tamper_rejection() {
    let srv = TestServer::spawn().await;
    let (st, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "ECC_NIST_P256", "KeyUsage": "SIGN_VERIFY" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let key_id = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let msg_b64 = B64.encode(b"important-contract-v1");
    let (st, signed) = srv
        .json_rpc(
            "TrentService.Sign",
            &json!({
                "KeyId": key_id,
                "Message": msg_b64,
                "MessageType": "RAW",
                "SigningAlgorithm": "ECDSA_SHA_256"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let sig = signed["Signature"].as_str().unwrap().to_owned();

    // Valid signature verifies true
    let (st, ver_ok) = srv
        .json_rpc(
            "TrentService.Verify",
            &json!({
                "KeyId": key_id,
                "Message": msg_b64,
                "MessageType": "RAW",
                "Signature": sig,
                "SigningAlgorithm": "ECDSA_SHA_256"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ver_ok["SignatureValid"], true);

    // Tampered message rejected (400 KMSInvalidSignatureException)
    let (st_bad, bad_val) = srv
        .json_rpc(
            "TrentService.Verify",
            &json!({
                "KeyId": key_id,
                "Message": B64.encode(b"tampered-contract-v1"),
                "MessageType": "RAW",
                "Signature": sig,
                "SigningAlgorithm": "ECDSA_SHA_256"
            }),
        )
        .await;
    assert!(
        st_bad == StatusCode::BAD_REQUEST || bad_val["SignatureValid"] == false,
        "tampered message must fail signature verification"
    );
}

#[tokio::test]
async fn e2e_220_kms_cancel_deletion_and_alias_update_delete() {
    let srv = TestServer::spawn().await;
    let (_, k1) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let (_, k2) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let id1 = k1["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let id2 = k2["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let alias = format!("alias/{}", uid("rot"));

    let _ = srv
        .json_rpc(
            "TrentService.ScheduleKeyDeletion",
            &json!({ "KeyId": id1, "PendingWindowInDays": 7 }),
        )
        .await;
    let (st, _) = srv
        .json_rpc("TrentService.CancelKeyDeletion", &json!({ "KeyId": id1 }))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, desc) = srv
        .json_rpc("TrentService.DescribeKey", &json!({ "KeyId": id1 }))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(desc["KeyMetadata"]["KeyState"], "Disabled");

    let (st, _) = srv
        .json_rpc(
            "TrentService.CreateAlias",
            &json!({ "AliasName": alias, "TargetKeyId": id1 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "TrentService.UpdateAlias",
            &json!({ "AliasName": alias, "TargetKeyId": id2 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, aliases) = srv
        .json_rpc("TrentService.ListAliases", &json!({ "KeyId": id2 }))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        aliases["Aliases"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["AliasName"] == alias)
    );
    let (st, _) = srv
        .json_rpc("TrentService.DeleteAlias", &json!({ "AliasName": alias }))
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_221_kms_tags_and_key_policy_crud() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let key_id = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (st, _) = srv
        .json_rpc(
            "TrentService.TagResource",
            &json!({
                "KeyId": key_id,
                "Tags": [{ "TagKey": "purpose", "TagValue": "pii" }]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, tags) = srv
        .json_rpc("TrentService.ListResourceTags", &json!({ "KeyId": key_id }))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        tags["Tags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["TagKey"] == "purpose" && t["TagValue"] == "pii")
    );
    let (st, _) = srv
        .json_rpc(
            "TrentService.UntagResource",
            &json!({ "KeyId": key_id, "TagKeys": ["purpose"] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let custom_policy = json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Sid": "AllowAdmin",
            "Effect": "Allow",
            "Principal": { "AWS": "*" },
            "Action": "kms:*",
            "Resource": "*"
        }]
    })
    .to_string();
    let (st, _) = srv
        .json_rpc(
            "TrentService.PutKeyPolicy",
            &json!({ "KeyId": key_id, "PolicyName": "default", "Policy": custom_policy }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, gp) = srv
        .json_rpc(
            "TrentService.GetKeyPolicy",
            &json!({ "KeyId": key_id, "PolicyName": "default" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(gp["Policy"].as_str().unwrap().contains("AllowAdmin"));
}

#[tokio::test]
async fn e2e_222_kms_key_rotation_enable_status_disable() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let key_id = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (st, _) = srv
        .json_rpc(
            "TrentService.EnableKeyRotation",
            &json!({ "KeyId": key_id }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, s1) = srv
        .json_rpc(
            "TrentService.GetKeyRotationStatus",
            &json!({ "KeyId": key_id }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(s1["KeyRotationEnabled"], true);

    let (st, _) = srv
        .json_rpc(
            "TrentService.DisableKeyRotation",
            &json!({ "KeyId": key_id }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, s2) = srv
        .json_rpc(
            "TrentService.GetKeyRotationStatus",
            &json!({ "KeyId": key_id }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(s2["KeyRotationEnabled"], false);
}

#[tokio::test]
async fn e2e_223_ssm_string_list_and_allowed_pattern_validation() {
    let srv = TestServer::spawn().await;
    let p_list = format!("/list/{}", uid("sl"));
    let (st, _) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": p_list, "Type": "StringList", "Value": "a,b,c" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, got) = srv
        .json_rpc("AmazonSSM.GetParameter", &json!({ "Name": p_list }))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(got["Parameter"]["Type"], "StringList");
    assert_eq!(got["Parameter"]["Value"], "a,b,c");

    // AllowedPattern rejects non-matching value and accepts matching value
    let p_pat = format!("/pat/{}", uid("env"));
    let (st_bad, _) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({
                "Name": p_pat,
                "Type": "String",
                "Value": "invalid-123",
                "AllowedPattern": "^(dev|staging|prod)$"
            }),
        )
        .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);

    let (st_ok, _) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({
                "Name": p_pat,
                "Type": "String",
                "Value": "prod",
                "AllowedPattern": "^(dev|staging|prod)$"
            }),
        )
        .await;
    assert_eq!(st_ok, StatusCode::OK);
}

#[tokio::test]
async fn e2e_224_ssm_delete_parameter_and_batch_delete_with_invalid() {
    let srv = TestServer::spawn().await;
    let p1 = format!("/del/{}", uid("one"));
    let p2 = format!("/del/{}", uid("two"));
    let p3 = format!("/del/{}", uid("missing"));

    for p in [&p1, &p2] {
        let _ = srv
            .json_rpc(
                "AmazonSSM.PutParameter",
                &json!({ "Name": p, "Type": "String", "Value": "x" }),
            )
            .await;
    }
    let (st, _) = srv
        .json_rpc("AmazonSSM.DeleteParameter", &json!({ "Name": p1 }))
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, batch) = srv
        .json_rpc("AmazonSSM.DeleteParameters", &json!({ "Names": [p2, p3] }))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(batch["DeletedParameters"].as_array().unwrap().len(), 1);
    assert_eq!(batch["InvalidParameters"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn e2e_225_ssm_describe_parameters_filter_and_unlabel_version() {
    let srv = TestServer::spawn().await;
    let prefix = format!("/desc/{}", uid("d"));
    let p_plain = format!("{prefix}/plain");
    let p_sec = format!("{prefix}/sec");

    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": p_plain, "Type": "String", "Value": "v1" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": p_sec, "Type": "SecureString", "Value": "s1" }),
        )
        .await;

    let (st, desc) = srv
        .json_rpc(
            "AmazonSSM.DescribeParameters",
            &json!({
                "ParameterFilters": [
                    { "Key": "Type", "Option": "Equals", "Values": ["SecureString"] }
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        desc["Parameters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["Name"] == p_sec)
    );
    assert!(
        !desc["Parameters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["Name"] == p_plain)
    );

    let _ = srv
        .json_rpc(
            "AmazonSSM.LabelParameterVersion",
            &json!({ "Name": p_plain, "ParameterVersion": 1, "Labels": ["canary"] }),
        )
        .await;
    let (st, _) = srv
        .json_rpc(
            "AmazonSSM.UnlabelParameterVersion",
            &json!({ "Name": p_plain, "ParameterVersion": 1, "Labels": ["canary"] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st_gone, _) = srv
        .json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": format!("{p_plain}:canary") }),
        )
        .await;
    assert_eq!(st_gone, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_226_ssm_tags_and_get_parameter_history_with_decryption() {
    let srv = TestServer::spawn().await;
    let name = format!("/hist/{}", uid("sec"));

    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": name, "Type": "SecureString", "Value": "secret-v1" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": name, "Type": "SecureString", "Value": "secret-v2", "Overwrite": true }),
        )
        .await;

    // GetParameterHistory with WithDecryption=true must decrypt every historical SecureString
    // version
    let (st, hist) = srv
        .json_rpc(
            "AmazonSSM.GetParameterHistory",
            &json!({ "Name": name, "WithDecryption": true }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let params = hist["Parameters"].as_array().unwrap();
    assert_eq!(params.len(), 2);
    assert!(params.iter().any(|p| p["Value"] == "secret-v1"));
    assert!(params.iter().any(|p| p["Value"] == "secret-v2"));

    // Tags CRUD on SSM parameter
    let (st, _) = srv
        .json_rpc(
            "AmazonSSM.AddTagsToResource",
            &json!({
                "ResourceType": "Parameter",
                "ResourceId": name,
                "Tags": [{ "Key": "tier", "Value": "critical" }]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, listed) = srv
        .json_rpc(
            "AmazonSSM.ListTagsForResource",
            &json!({ "ResourceType": "Parameter", "ResourceId": name }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        listed["TagList"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["Key"] == "tier" && t["Value"] == "critical")
    );
    let (st, _) = srv
        .json_rpc(
            "AmazonSSM.RemoveTagsFromResource",
            &json!({
                "ResourceType": "Parameter",
                "ResourceId": name,
                "TagKeys": ["tier"]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_227_secretsmanager_secret_binary_and_update_secret() {
    let srv = TestServer::spawn().await;
    let name = format!("bin/{}", uid("cert"));
    let bin1 = B64.encode(b"\x00\x01\x02cert-v1");
    let bin2 = B64.encode(b"\x03\x04\x05cert-v2");

    let (st, _) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretBinary": bin1 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, got1) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(got1["SecretBinary"], bin1);

    let (st, _) = srv
        .json_rpc(
            "secretsmanager.UpdateSecret",
            &json!({ "SecretId": name, "Description": "rotated cert", "SecretBinary": bin2 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, got2) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(got2["SecretBinary"], bin2);
}

#[tokio::test]
async fn e2e_228_secretsmanager_update_version_stage_and_list_version_ids() {
    let srv = TestServer::spawn().await;
    let name = format!("stg/{}", uid("api"));

    let (_, c) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "v1" }),
        )
        .await;
    let v1 = c["VersionId"].as_str().unwrap().to_owned();
    let (_, p2) = srv
        .json_rpc(
            "secretsmanager.PutSecretValue",
            &json!({ "SecretId": name, "SecretString": "v2" }),
        )
        .await;
    let v2 = p2["VersionId"].as_str().unwrap().to_owned();

    // Attach custom stage "CANARY" to v1, then move to v2
    let (st, _) = srv
        .json_rpc(
            "secretsmanager.UpdateSecretVersionStage",
            &json!({ "SecretId": name, "VersionStage": "CANARY", "MoveToVersionId": v1 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, got) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name, "VersionStage": "CANARY" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(got["SecretString"], "v1");

    let (st, _) = srv
        .json_rpc(
            "secretsmanager.UpdateSecretVersionStage",
            &json!({
                "SecretId": name,
                "VersionStage": "CANARY",
                "RemoveFromVersionId": v1,
                "MoveToVersionId": v2
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, vers) = srv
        .json_rpc(
            "secretsmanager.ListSecretVersionIds",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(vers["Versions"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn e2e_229_secretsmanager_resource_policy_and_untag() {
    let srv = TestServer::spawn().await;
    let name = format!("pol/{}", uid("sec"));
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({
                "Name": name,
                "SecretString": "top",
                "Tags": [{ "Key": "k", "Value": "v" }]
            }),
        )
        .await;

    let pol = json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Principal": { "AWS": "*" },
            "Action": "secretsmanager:GetSecretValue",
            "Resource": "*"
        }]
    })
    .to_string();
    let (st, _) = srv
        .json_rpc(
            "secretsmanager.PutResourcePolicy",
            &json!({ "SecretId": name, "ResourcePolicy": pol }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, got) = srv
        .json_rpc(
            "secretsmanager.GetResourcePolicy",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        got["ResourcePolicy"]
            .as_str()
            .unwrap()
            .contains("GetSecretValue")
    );

    let (st, _) = srv
        .json_rpc(
            "secretsmanager.DeleteResourcePolicy",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "secretsmanager.UntagResource",
            &json!({ "SecretId": name, "TagKeys": ["k"] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_230_secretsmanager_force_delete_cannot_restore_and_allows_recreate() {
    let srv = TestServer::spawn().await;
    let name = format!("force/{}", uid("del"));
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "v1" }),
        )
        .await;

    let (st, _) = srv
        .json_rpc(
            "secretsmanager.DeleteSecret",
            &json!({ "SecretId": name, "ForceDeleteWithoutRecovery": true }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // RestoreSecret must fail after force delete
    let (st_rest, _) = srv
        .json_rpc("secretsmanager.RestoreSecret", &json!({ "SecretId": name }))
        .await;
    assert_eq!(st_rest, StatusCode::BAD_REQUEST);

    // Recreating with same name succeeds
    let (st_re, _) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "fresh" }),
        )
        .await;
    assert_eq!(st_re, StatusCode::OK);
}

#[tokio::test]
async fn e2e_231_iam_inline_user_and_role_policies_crud() {
    let srv = TestServer::spawn().await;
    let user = uid("inl-u");
    let role = uid("inl-r");

    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!("Action=CreateUser&Version=2010-05-08&UserName={user}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let doc = "%7B%22Version%22%3A%222012-10-17%22%2C%22Statement%22%3A%5B%7B%22Effect%22%3A%\
               22Allow%22%2C%22Action%22%3A%22sqs%3A*%22%2C%22Resource%22%3A%22*%22%7D%5D%7D";
    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=PutUserPolicy&Version=2010-05-08&UserName={user}&PolicyName=inline1&\
                 PolicyDocument={doc}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, got) = srv
        .form_rpc(
            "iam",
            &format!("Action=GetUserPolicy&Version=2010-05-08&UserName={user}&PolicyName=inline1"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(got.contains("inline1"));

    let (st, list_u) = srv
        .form_rpc(
            "iam",
            &format!("Action=ListUserPolicies&Version=2010-05-08&UserName={user}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(list_u.contains("inline1"));

    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=DeleteUserPolicy&Version=2010-05-08&UserName={user}&PolicyName=inline1"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Role inline policy
    let trust = "%7B%22Version%22%3A%222012-10-17%22%2C%22Statement%22%3A%5B%7B%22Effect%22%3A%\
                 22Allow%22%2C%22Principal%22%3A%7B%22Service%22%3A%22ec2.amazonaws.com%22%7D%2C%\
                 22Action%22%3A%22sts%3AAssumeRole%22%7D%5D%7D";
    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=CreateRole&Version=2010-05-08&RoleName={role}&\
                 AssumeRolePolicyDocument={trust}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=PutRolePolicy&Version=2010-05-08&RoleName={role}&PolicyName=rpol&\
                 PolicyDocument={doc}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, got_r) = srv
        .form_rpc(
            "iam",
            &format!("Action=GetRolePolicy&Version=2010-05-08&RoleName={role}&PolicyName=rpol"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(got_r.contains("rpol"));
}

#[tokio::test]
async fn e2e_232_iam_instance_profile_lifecycle_and_role_delete() {
    let srv = TestServer::spawn().await;
    let prof = uid("prof");
    let role = uid("ec2role");
    let trust = "%7B%22Version%22%3A%222012-10-17%22%2C%22Statement%22%3A%5B%7B%22Effect%22%3A%\
                 22Allow%22%2C%22Principal%22%3A%7B%22Service%22%3A%22ec2.amazonaws.com%22%7D%2C%\
                 22Action%22%3A%22sts%3AAssumeRole%22%7D%5D%7D";

    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=CreateRole&Version=2010-05-08&RoleName={role}&\
                 AssumeRolePolicyDocument={trust}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!("Action=CreateInstanceProfile&Version=2010-05-08&InstanceProfileName={prof}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=AddRoleToInstanceProfile&Version=2010-05-08&InstanceProfileName={prof}&\
                 RoleName={role}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, got) = srv
        .form_rpc(
            "iam",
            &format!("Action=GetInstanceProfile&Version=2010-05-08&InstanceProfileName={prof}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(got.contains(&role));

    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=RemoveRoleFromInstanceProfile&Version=2010-05-08&\
                 InstanceProfileName={prof}&RoleName={role}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!("Action=DeleteInstanceProfile&Version=2010-05-08&InstanceProfileName={prof}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .form_rpc(
            "iam",
            &format!("Action=DeleteRole&Version=2010-05-08&RoleName={role}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_233_iam_audit_mode_records_violations_then_live_switch_to_enforce() {
    let srv = TestServer::spawn_with(&["--iam-mode", "audit"], &[]).await;

    // Install deny policy for dynamodb:ListTables
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/iam/policies",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": "deny-list",
                    "document": {
                        "Version": "2012-10-17",
                        "Statement": [{
                            "Effect": "Deny",
                            "Action": ["dynamodb:ListTables"],
                            "Resource": "*"
                        }]
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert!(st.is_success());

    // In audit mode: ListTables still succeeds (200) and records audit entry
    let (st1, _) = srv
        .json_rpc("DynamoDB_20120810.ListTables", &json!({}))
        .await;
    assert_eq!(st1, StatusCode::OK);

    let (st_aud, aud_bytes) = srv
        .raw_http(Method::GET, "/_rustack/iam/audit", &[], None)
        .await
        .unwrap();
    assert_eq!(st_aud, StatusCode::OK);
    assert!(String::from_utf8_lossy(&aud_bytes).contains("ListTables"));

    // Live switch to enforce mode via control plane
    let (st_sw, _) = srv
        .raw_http(
            Method::PUT,
            "/_rustack/iam/mode",
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "mode": "enforce" }).to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st_sw, StatusCode::OK);

    // Same ListTables call is now actively blocked
    let (st2, body2) = srv
        .json_rpc("DynamoDB_20120810.ListTables", &json!({}))
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
    assert!(body2.to_string().contains("AccessDeniedException"));
}

#[tokio::test]
async fn e2e_234_sts_get_session_token_and_assume_role_expiry_under_sim_clock() {
    let srv = TestServer::spawn().await;

    // GetSessionToken returns temporary credentials
    let (st, tok_xml) = srv
        .form_rpc(
            "sts",
            "Action=GetSessionToken&Version=2011-06-15&DurationSeconds=900",
        )
        .await;
    assert_eq!(st, StatusCode::OK, "GetSessionToken failed: {tok_xml}");
    assert!(tok_xml.contains("<AccessKeyId>") && tok_xml.contains("<SessionToken>"));

    // AssumeRole with 900s duration -> enable enforce mode -> advance SimClock past 900s ->
    // rejected
    let (st, assume_xml) = srv
        .form_rpc(
            "sts",
            "Action=AssumeRole&Version=2011-06-15&RoleArn=arn:aws:iam::000000000000:role/\
             temp-role&RoleSessionName=sess1&DurationSeconds=900",
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let ak = assume_xml
        .split("<AccessKeyId>")
        .nth(1)
        .unwrap()
        .split("</AccessKeyId>")
        .next()
        .unwrap()
        .to_owned();
    let st_tok = assume_xml
        .split("<SessionToken>")
        .nth(1)
        .unwrap()
        .split("</SessionToken>")
        .next()
        .unwrap()
        .to_owned();

    // Install allow-all policy & switch to enforce
    let _ = srv
        .raw_http(
            Method::POST,
            "/_rustack/iam/policies",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": "allow-all",
                    "document": {
                        "Version": "2012-10-17",
                        "Statement": [{ "Effect": "Allow", "Action": "*", "Resource": "*" }]
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let _ = srv
        .raw_http(
            Method::PUT,
            "/_rustack/iam/mode",
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "mode": "enforce" }).to_string())),
        )
        .await
        .unwrap();

    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={ak}/20260101/us-east-1/dynamodb/aws4_request, \
         SignedHeaders=host, Signature=00"
    );
    let (st_valid, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.ListTables"),
                ("content-type", "application/x-amz-json-1.0"),
                ("authorization", &auth),
                ("x-amz-security-token", &st_tok),
            ],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st_valid, StatusCode::OK);

    // Advance SimClock past 900s session expiry -> denied!
    srv.advance_clock(950, false).await;
    let (st_exp, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.ListTables"),
                ("content-type", "application/x-amz-json-1.0"),
                ("authorization", &auth),
                ("x-amz-security-token", &st_tok),
            ],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(
        st_exp,
        StatusCode::BAD_REQUEST,
        "expired STS temporary session must be rejected in enforce mode"
    );
}
