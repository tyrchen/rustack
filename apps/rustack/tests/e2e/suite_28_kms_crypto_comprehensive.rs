//! Suite 28: KMS Comprehensive Cryptography — HMAC, RSA/ECDSA/secp256k1 Sign & Verify,
//! Digest Mode, Data Key Pairs, Public Key Export, Grants, Context ReEncrypt & Key States
//! (18 tests: e2e_361..e2e_378).

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use http::StatusCode;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_361_kms_hmac_256_generate_verify_and_tamper_rejection() {
    let srv = TestServer::spawn().await;
    let (st, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "HMAC_256", "KeyUsage": "GENERATE_VERIFY_MAC" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "CreateKey HMAC_256 failed: {k}");
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let msg = B64.encode(b"webhook-payload-v1");
    let (st, gm) = srv
        .json_rpc(
            "TrentService.GenerateMac",
            &json!({ "KeyId": kid, "Message": msg, "MacAlgorithm": "HMAC_SHA_256" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let mac = gm["Mac"].as_str().unwrap().to_owned();

    let (st, vm) = srv
        .json_rpc(
            "TrentService.VerifyMac",
            &json!({ "KeyId": kid, "Message": msg, "Mac": mac, "MacAlgorithm": "HMAC_SHA_256" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(vm["MacValid"], true);

    // Tampered message rejected
    let (st_bad, v_bad) = srv
        .json_rpc(
            "TrentService.VerifyMac",
            &json!({
                "KeyId": kid,
                "Message": B64.encode(b"webhook-payload-TAMPERED"),
                "Mac": mac,
                "MacAlgorithm": "HMAC_SHA_256"
            }),
        )
        .await;
    assert!(!st_bad.is_success() || v_bad["MacValid"] == false);
}

#[tokio::test]
async fn e2e_362_kms_hmac_512_generate_and_verify() {
    let srv = TestServer::spawn().await;
    let (st, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "HMAC_512", "KeyUsage": "GENERATE_VERIFY_MAC" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let msg = B64.encode(b"sha512-message");

    let (st, gm) = srv
        .json_rpc(
            "TrentService.GenerateMac",
            &json!({ "KeyId": kid, "Message": msg, "MacAlgorithm": "HMAC_SHA_512" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(B64.decode(gm["Mac"].as_str().unwrap()).unwrap().len(), 64);

    let (st, vm) = srv
        .json_rpc(
            "TrentService.VerifyMac",
            &json!({ "KeyId": kid, "Message": msg, "Mac": gm["Mac"], "MacAlgorithm": "HMAC_SHA_512" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(vm["MacValid"], true);
}

#[tokio::test]
async fn e2e_363_kms_rsa_2048_pss_sha256_sign_and_verify() {
    let srv = TestServer::spawn().await;
    let (st, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "RSA_2048", "KeyUsage": "SIGN_VERIFY" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let msg = B64.encode(b"rsa-pss-document");

    let (st, sig) = srv
        .json_rpc(
            "TrentService.Sign",
            &json!({
                "KeyId": kid,
                "Message": msg,
                "MessageType": "RAW",
                "SigningAlgorithm": "RSASSA_PSS_SHA_256"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, ver) = srv
        .json_rpc(
            "TrentService.Verify",
            &json!({
                "KeyId": kid,
                "Message": msg,
                "MessageType": "RAW",
                "Signature": sig["Signature"],
                "SigningAlgorithm": "RSASSA_PSS_SHA_256"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ver["SignatureValid"], true);
}

#[tokio::test]
async fn e2e_364_kms_rsa_2048_pkcs1_v1_5_sign_and_verify() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "RSA_2048", "KeyUsage": "SIGN_VERIFY" }),
        )
        .await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let msg = B64.encode(b"rsa-pkcs1-document");

    let (st, sig) = srv
        .json_rpc(
            "TrentService.Sign",
            &json!({
                "KeyId": kid,
                "Message": msg,
                "MessageType": "RAW",
                "SigningAlgorithm": "RSASSA_PKCS1_V1_5_SHA_256"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, ver) = srv
        .json_rpc(
            "TrentService.Verify",
            &json!({
                "KeyId": kid,
                "Message": msg,
                "MessageType": "RAW",
                "Signature": sig["Signature"],
                "SigningAlgorithm": "RSASSA_PKCS1_V1_5_SHA_256"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ver["SignatureValid"], true);
}

#[tokio::test]
async fn e2e_365_kms_ecdsa_p384_sign_and_verify() {
    let srv = TestServer::spawn().await;
    let (st, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "ECC_NIST_P384", "KeyUsage": "SIGN_VERIFY" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let msg = B64.encode(b"p384-msg");

    let (st, sig) = srv
        .json_rpc(
            "TrentService.Sign",
            &json!({
                "KeyId": kid,
                "Message": msg,
                "MessageType": "RAW",
                "SigningAlgorithm": "ECDSA_SHA_384"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, ver) = srv
        .json_rpc(
            "TrentService.Verify",
            &json!({
                "KeyId": kid,
                "Message": msg,
                "MessageType": "RAW",
                "Signature": sig["Signature"],
                "SigningAlgorithm": "ECDSA_SHA_384"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ver["SignatureValid"], true);
}

#[tokio::test]
async fn e2e_366_kms_secp256k1_sign_and_verify() {
    let srv = TestServer::spawn().await;
    let (st, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "ECC_SECG_P256K1", "KeyUsage": "SIGN_VERIFY" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let msg = B64.encode(b"blockchain-tx-hash");

    let (st, sig) = srv
        .json_rpc(
            "TrentService.Sign",
            &json!({
                "KeyId": kid,
                "Message": msg,
                "MessageType": "RAW",
                "SigningAlgorithm": "ECDSA_SHA_256"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, ver) = srv
        .json_rpc(
            "TrentService.Verify",
            &json!({
                "KeyId": kid,
                "Message": msg,
                "MessageType": "RAW",
                "Signature": sig["Signature"],
                "SigningAlgorithm": "ECDSA_SHA_256"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ver["SignatureValid"], true);
}

#[tokio::test]
async fn e2e_367_kms_sign_digest_verifies_against_raw_message() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "ECC_SECG_P256K1", "KeyUsage": "SIGN_VERIFY" }),
        )
        .await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let raw_bytes = b"prehashed-payload";
    let digest = Sha256::digest(raw_bytes);

    let (st, sig) = srv
        .json_rpc(
            "TrentService.Sign",
            &json!({
                "KeyId": kid,
                "Message": B64.encode(digest),
                "MessageType": "DIGEST",
                "SigningAlgorithm": "ECDSA_SHA_256"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Verify using RAW message cross-checks digest equivalence
    let (st, ver) = srv
        .json_rpc(
            "TrentService.Verify",
            &json!({
                "KeyId": kid,
                "Message": B64.encode(raw_bytes),
                "MessageType": "RAW",
                "Signature": sig["Signature"],
                "SigningAlgorithm": "ECDSA_SHA_256"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ver["SignatureValid"], true);
}

#[tokio::test]
async fn e2e_368_kms_get_public_key_returns_der_spki() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "ECC_NIST_P256", "KeyUsage": "SIGN_VERIFY" }),
        )
        .await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (st, pk) = srv
        .json_rpc("TrentService.GetPublicKey", &json!({ "KeyId": kid }))
        .await;
    assert_eq!(st, StatusCode::OK);
    let der = B64.decode(pk["PublicKey"].as_str().unwrap()).unwrap();
    // ASN.1 SEQUENCE header 0x30
    assert!(!der.is_empty() && der[0] == 0x30);
    assert_eq!(pk["KeySpec"], "ECC_NIST_P256");
}

#[tokio::test]
async fn e2e_369_kms_generate_data_key_pair_and_without_plaintext() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (st, kp) = srv
        .json_rpc(
            "TrentService.GenerateDataKeyPair",
            &json!({ "KeyId": kid, "KeyPairSpec": "ECC_NIST_P256" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(kp["PublicKey"].as_str().is_some());
    assert!(kp["PrivateKeyPlaintext"].as_str().is_some());
    let (st, dec) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({ "CiphertextBlob": kp["PrivateKeyCiphertextBlob"] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(dec["Plaintext"], kp["PrivateKeyPlaintext"]);

    let (st, kp_no) = srv
        .json_rpc(
            "TrentService.GenerateDataKeyPairWithoutPlaintext",
            &json!({ "KeyId": kid, "KeyPairSpec": "ECC_NIST_P256" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(kp_no.get("PrivateKeyPlaintext").is_none());
    assert!(kp_no["PrivateKeyCiphertextBlob"].as_str().is_some());
}

#[tokio::test]
async fn e2e_370_kms_generate_data_key_aes_128_is_16_bytes() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (st, gdk) = srv
        .json_rpc(
            "TrentService.GenerateDataKey",
            &json!({ "KeyId": kid, "KeySpec": "AES_128" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        B64.decode(gdk["Plaintext"].as_str().unwrap())
            .unwrap()
            .len(),
        16
    );
}

#[tokio::test]
async fn e2e_371_kms_re_encrypt_changes_encryption_context() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let pt = B64.encode(b"ctx-migration");

    let (_, enc) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({
                "KeyId": kid,
                "Plaintext": pt,
                "EncryptionContext": { "env": "staging" }
            }),
        )
        .await;
    let (st, re) = srv
        .json_rpc(
            "TrentService.ReEncrypt",
            &json!({
                "CiphertextBlob": enc["CiphertextBlob"],
                "DestinationKeyId": kid,
                "SourceEncryptionContext": { "env": "staging" },
                "DestinationEncryptionContext": { "env": "prod" }
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Old context fails on re-encrypted ciphertext; new context succeeds
    let (st_old, _) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({
                "CiphertextBlob": re["CiphertextBlob"],
                "EncryptionContext": { "env": "staging" }
            }),
        )
        .await;
    assert!(!st_old.is_success());

    let (st_new, dec) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({
                "CiphertextBlob": re["CiphertextBlob"],
                "EncryptionContext": { "env": "prod" }
            }),
        )
        .await;
    assert_eq!(st_new, StatusCode::OK);
    assert_eq!(dec["Plaintext"], pt);
}

#[tokio::test]
async fn e2e_372_kms_update_key_description_and_list_keys_pagination() {
    let srv = TestServer::spawn().await;
    let mut ids = Vec::new();
    for i in 0..3 {
        let (_, k) = srv
            .json_rpc(
                "TrentService.CreateKey",
                &json!({ "Description": format!("k{i}") }),
            )
            .await;
        ids.push(k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned());
    }

    let (st, _) = srv
        .json_rpc(
            "TrentService.UpdateKeyDescription",
            &json!({ "KeyId": ids[0], "Description": "updated-desc" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (_, desc) = srv
        .json_rpc("TrentService.DescribeKey", &json!({ "KeyId": ids[0] }))
        .await;
    assert_eq!(desc["KeyMetadata"]["Description"], "updated-desc");

    let (st, page) = srv
        .json_rpc("TrentService.ListKeys", &json!({ "Limit": 2 }))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(page["Keys"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn e2e_373_kms_grants_create_list_and_revoke() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (st, g) = srv
        .json_rpc(
            "TrentService.CreateGrant",
            &json!({
                "KeyId": kid,
                "GranteePrincipal": "arn:aws:iam::000000000000:role/worker",
                "Operations": ["Decrypt", "GenerateDataKey"]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let gid = g["GrantId"].as_str().unwrap().to_owned();

    let (st, listed) = srv
        .json_rpc("TrentService.ListGrants", &json!({ "KeyId": kid }))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(listed["Grants"].as_array().unwrap().len(), 1);

    let (st, _) = srv
        .json_rpc(
            "TrentService.RevokeGrant",
            &json!({ "KeyId": kid, "GrantId": gid }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (_, listed2) = srv
        .json_rpc("TrentService.ListGrants", &json!({ "KeyId": kid }))
        .await;
    assert!(listed2["Grants"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn e2e_374_kms_retire_grant_by_token() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let (_, g) = srv
        .json_rpc(
            "TrentService.CreateGrant",
            &json!({
                "KeyId": kid,
                "GranteePrincipal": "arn:aws:iam::000000000000:role/w2",
                "Operations": ["Encrypt"]
            }),
        )
        .await;
    let tok = g["GrantToken"].as_str().unwrap().to_owned();

    let (st, _) = srv
        .json_rpc("TrentService.RetireGrant", &json!({ "GrantToken": tok }))
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_375_kms_disabled_key_blocks_encrypt_and_generate_data_key() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let _ = srv
        .json_rpc("TrentService.DisableKey", &json!({ "KeyId": kid }))
        .await;

    let (st_enc, _) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({ "KeyId": kid, "Plaintext": B64.encode(b"x") }),
        )
        .await;
    assert!(!st_enc.is_success());

    let (st_gdk, _) = srv
        .json_rpc(
            "TrentService.GenerateDataKey",
            &json!({ "KeyId": kid, "KeySpec": "AES_256" }),
        )
        .await;
    assert!(!st_gdk.is_success());
}

#[tokio::test]
async fn e2e_376_kms_corrupted_ciphertext_decrypt_rejected() {
    let srv = TestServer::spawn().await;
    let (st, _) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({ "CiphertextBlob": B64.encode(b"not-a-valid-kms-ciphertext") }),
        )
        .await;
    assert!(!st.is_success());
}

#[tokio::test]
async fn e2e_377_kms_multiple_aliases_point_to_same_key() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let a1 = format!("alias/{}", uid("ma1"));
    let a2 = format!("alias/{}", uid("ma2"));

    for a in [&a1, &a2] {
        let (st, _) = srv
            .json_rpc(
                "TrentService.CreateAlias",
                &json!({ "AliasName": a, "TargetKeyId": kid }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    let (_, d1) = srv
        .json_rpc("TrentService.DescribeKey", &json!({ "KeyId": a1 }))
        .await;
    let (_, d2) = srv
        .json_rpc("TrentService.DescribeKey", &json!({ "KeyId": a2 }))
        .await;
    assert_eq!(d1["KeyMetadata"]["KeyId"], kid);
    assert_eq!(d2["KeyMetadata"]["KeyId"], kid);
}

#[tokio::test]
async fn e2e_378_kms_describe_key_by_arn_key_id_and_alias_consistent() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let arn = k["KeyMetadata"]["Arn"].as_str().unwrap().to_owned();
    let alias = format!("alias/{}", uid("cons"));
    let _ = srv
        .json_rpc(
            "TrentService.CreateAlias",
            &json!({ "AliasName": alias, "TargetKeyId": kid }),
        )
        .await;

    for ident in [&kid, &arn, &alias] {
        let (st, d) = srv
            .json_rpc("TrentService.DescribeKey", &json!({ "KeyId": ident }))
            .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(d["KeyMetadata"]["KeyId"], kid);
        assert_eq!(d["KeyMetadata"]["Arn"], arn);
    }
}
