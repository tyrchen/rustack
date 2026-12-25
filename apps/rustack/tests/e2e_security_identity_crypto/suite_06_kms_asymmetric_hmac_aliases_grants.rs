//! Suite 06: KMS Asymmetric Signing/Verification, RSA OAEP Encryption, Data Key Pairs,
//! HMAC, Aliases, Grants, Key Policies & Resource Tagging (21 tests: e2e_1240..e2e_1260).

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use http::StatusCode;
use serde_json::json;

use crate::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_1240_kms_rsa_3072_pss_sha384_sign_verify_and_tamper_rejected() {
    let srv = TestServer::spawn().await;
    let (st, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "RSA_3072", "KeyUsage": "SIGN_VERIFY" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "CreateKey RSA_3072: {k}");
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let msg = B64.encode(b"rsa-3072-pss-384-doc");

    let (st, sig) = srv
        .json_rpc(
            "TrentService.Sign",
            &json!({
                "KeyId": kid,
                "Message": msg,
                "MessageType": "RAW",
                "SigningAlgorithm": "RSASSA_PSS_SHA_384"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let sig_b64 = sig["Signature"].as_str().unwrap().to_owned();

    let (st, ver) = srv
        .json_rpc(
            "TrentService.Verify",
            &json!({
                "KeyId": kid,
                "Message": msg,
                "MessageType": "RAW",
                "Signature": sig_b64,
                "SigningAlgorithm": "RSASSA_PSS_SHA_384"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ver["SignatureValid"], true);

    // Tampered message rejected.
    let (st_bad, ver_bad) = srv
        .json_rpc(
            "TrentService.Verify",
            &json!({
                "KeyId": kid,
                "Message": B64.encode(b"tampered-doc"),
                "MessageType": "RAW",
                "Signature": sig_b64,
                "SigningAlgorithm": "RSASSA_PSS_SHA_384"
            }),
        )
        .await;
    assert!(!st_bad.is_success() || ver_bad["SignatureValid"] == false);
}

#[tokio::test]
async fn e2e_1241_kms_rsa_4096_pkcs1_sha512_sign_verify_and_tamper_rejected() {
    let srv = TestServer::spawn().await;
    let (st, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "RSA_4096", "KeyUsage": "SIGN_VERIFY" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "CreateKey RSA_4096: {k}");
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let msg = B64.encode(b"rsa-4096-pkcs1-512-doc");

    let (st, sig) = srv
        .json_rpc(
            "TrentService.Sign",
            &json!({
                "KeyId": kid,
                "Message": msg,
                "MessageType": "RAW",
                "SigningAlgorithm": "RSASSA_PKCS1_V1_5_SHA_512"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let sig_b64 = sig["Signature"].as_str().unwrap().to_owned();

    let (st, ver) = srv
        .json_rpc(
            "TrentService.Verify",
            &json!({
                "KeyId": kid,
                "Message": msg,
                "MessageType": "RAW",
                "Signature": sig_b64,
                "SigningAlgorithm": "RSASSA_PKCS1_V1_5_SHA_512"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ver["SignatureValid"], true);

    // Corrupted signature byte rejected.
    let mut sig_bytes = B64.decode(&sig_b64).unwrap();
    sig_bytes[0] ^= 0xFF;
    let (st_bad, ver_bad) = srv
        .json_rpc(
            "TrentService.Verify",
            &json!({
                "KeyId": kid,
                "Message": msg,
                "MessageType": "RAW",
                "Signature": B64.encode(sig_bytes),
                "SigningAlgorithm": "RSASSA_PKCS1_V1_5_SHA_512"
            }),
        )
        .await;
    assert!(!st_bad.is_success() || ver_bad["SignatureValid"] == false);
}

#[tokio::test]
async fn e2e_1242_kms_ecc_nist_p256_ecdsa_sha256_sign_verify_and_tamper_rejected() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "ECC_NIST_P256", "KeyUsage": "SIGN_VERIFY" }),
        )
        .await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let msg = B64.encode(b"p256-payload");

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
    let sig_b64 = sig["Signature"].as_str().unwrap().to_owned();

    let (st, ver) = srv
        .json_rpc(
            "TrentService.Verify",
            &json!({
                "KeyId": kid,
                "Message": msg,
                "MessageType": "RAW",
                "Signature": sig_b64,
                "SigningAlgorithm": "ECDSA_SHA_256"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ver["SignatureValid"], true);

    let (st_bad, ver_bad) = srv
        .json_rpc(
            "TrentService.Verify",
            &json!({
                "KeyId": kid,
                "Message": B64.encode(b"p256-altered"),
                "MessageType": "RAW",
                "Signature": sig_b64,
                "SigningAlgorithm": "ECDSA_SHA_256"
            }),
        )
        .await;
    assert!(!st_bad.is_success() || ver_bad["SignatureValid"] == false);
}

#[tokio::test]
async fn e2e_1243_kms_ecc_nist_p521_ecdsa_sha512_sign_verify() {
    let srv = TestServer::spawn().await;
    let (st, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "ECC_NIST_P521", "KeyUsage": "SIGN_VERIFY" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "CreateKey P521: {k}");
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let msg = B64.encode(b"p521-signed-msg");

    let (st, sig) = srv
        .json_rpc(
            "TrentService.Sign",
            &json!({
                "KeyId": kid,
                "Message": msg,
                "MessageType": "RAW",
                "SigningAlgorithm": "ECDSA_SHA_512"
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
                "SigningAlgorithm": "ECDSA_SHA_512"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ver["SignatureValid"], true);
}

#[tokio::test]
async fn e2e_1244_kms_secp256k1_invalid_digest_length_rejected_for_sign_and_verify() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "ECC_SECG_P256K1", "KeyUsage": "SIGN_VERIFY" }),
        )
        .await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    // 16-byte digest instead of 32-byte SHA-256 digest must fail with ValidationException.
    let short_digest = B64.encode([7u8; 16]);
    let (st_s, err_s) = srv
        .json_rpc(
            "TrentService.Sign",
            &json!({
                "KeyId": kid,
                "Message": short_digest,
                "MessageType": "DIGEST",
                "SigningAlgorithm": "ECDSA_SHA_256"
            }),
        )
        .await;
    assert_eq!(st_s, StatusCode::BAD_REQUEST);
    assert_eq!(err_s["__type"], "ValidationException");

    let (st_v, err_v) = srv
        .json_rpc(
            "TrentService.Verify",
            &json!({
                "KeyId": kid,
                "Message": short_digest,
                "MessageType": "DIGEST",
                "Signature": B64.encode(b"sig"),
                "SigningAlgorithm": "ECDSA_SHA_256"
            }),
        )
        .await;
    assert_eq!(st_v, StatusCode::BAD_REQUEST);
    assert_eq!(err_v["__type"], "ValidationException");
}

#[tokio::test]
async fn e2e_1245_kms_rsa_2048_oaep_sha256_asymmetric_encrypt_and_decrypt() {
    let srv = TestServer::spawn().await;
    let (st, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "RSA_2048", "KeyUsage": "ENCRYPT_DECRYPT" }),
        )
        .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "CreateKey RSA_2048 ENCRYPT_DECRYPT: {k}"
    );
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let pt = B64.encode(b"oaep-sha256-secret-payload");

    let (st_e, enc) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({
                "KeyId": kid,
                "Plaintext": pt,
                "EncryptionAlgorithm": "RSAES_OAEP_SHA_256"
            }),
        )
        .await;
    assert_eq!(st_e, StatusCode::OK, "Encrypt RSAES_OAEP_SHA_256: {enc}");
    assert_eq!(enc["EncryptionAlgorithm"], "RSAES_OAEP_SHA_256");

    let (st_d, dec) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({
                "KeyId": kid,
                "CiphertextBlob": enc["CiphertextBlob"],
                "EncryptionAlgorithm": "RSAES_OAEP_SHA_256"
            }),
        )
        .await;
    assert_eq!(st_d, StatusCode::OK, "Decrypt RSAES_OAEP_SHA_256: {dec}");
    assert_eq!(dec["Plaintext"], pt);
}

#[tokio::test]
async fn e2e_1246_kms_rsa_2048_oaep_sha1_asymmetric_encrypt_and_decrypt() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "RSA_2048", "KeyUsage": "ENCRYPT_DECRYPT" }),
        )
        .await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let pt = B64.encode(b"oaep-sha1-secret");

    let (st_e, enc) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({
                "KeyId": kid,
                "Plaintext": pt,
                "EncryptionAlgorithm": "RSAES_OAEP_SHA_1"
            }),
        )
        .await;
    assert_eq!(st_e, StatusCode::OK);
    let (st_d, dec) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({
                "KeyId": kid,
                "CiphertextBlob": enc["CiphertextBlob"],
                "EncryptionAlgorithm": "RSAES_OAEP_SHA_1"
            }),
        )
        .await;
    assert_eq!(st_d, StatusCode::OK);
    assert_eq!(dec["Plaintext"], pt);
}

#[tokio::test]
async fn e2e_1247_kms_invalid_key_spec_usage_combination_rejected() {
    let srv = TestServer::spawn().await;
    for (spec, usage) in [
        ("SYMMETRIC_DEFAULT", "SIGN_VERIFY"),
        ("ECC_NIST_P256", "ENCRYPT_DECRYPT"),
        ("HMAC_256", "ENCRYPT_DECRYPT"),
        ("RSA_2048", "GENERATE_VERIFY_MAC"),
    ] {
        let (st, err) = srv
            .json_rpc(
                "TrentService.CreateKey",
                &json!({ "KeySpec": spec, "KeyUsage": usage }),
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{spec}/{usage}");
        assert_eq!(err["__type"], "InvalidKeyUsageException");
    }
}

#[tokio::test]
async fn e2e_1248_kms_sign_on_encrypt_decrypt_key_rejected_with_invalid_key_usage() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "RSA_2048", "KeyUsage": "ENCRYPT_DECRYPT" }),
        )
        .await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (st, err) = srv
        .json_rpc(
            "TrentService.Sign",
            &json!({
                "KeyId": kid,
                "Message": B64.encode(b"nope"),
                "MessageType": "RAW",
                "SigningAlgorithm": "RSASSA_PSS_SHA_256"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "InvalidKeyUsageException");
}

#[tokio::test]
async fn e2e_1249_kms_get_public_key_on_rsa_and_rejected_on_symmetric_key() {
    let srv = TestServer::spawn().await;
    let (_, rsa) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "RSA_2048", "KeyUsage": "SIGN_VERIFY" }),
        )
        .await;
    let rsa_id = rsa["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let (st_ok, pk) = srv
        .json_rpc("TrentService.GetPublicKey", &json!({ "KeyId": rsa_id }))
        .await;
    assert_eq!(st_ok, StatusCode::OK);
    let der = B64.decode(pk["PublicKey"].as_str().unwrap()).unwrap();
    assert!(der.len() > 200 && der[0] == 0x30);
    assert_eq!(pk["KeySpec"], "RSA_2048");
    assert!(!pk["SigningAlgorithms"].as_array().unwrap().is_empty());

    let (_, sym) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let sym_id = sym["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let (st_err, _) = srv
        .json_rpc("TrentService.GetPublicKey", &json!({ "KeyId": sym_id }))
        .await;
    assert_eq!(st_err, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1250_kms_generate_data_key_pair_rsa_2048_and_ecc_p384() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    for spec in ["RSA_2048", "ECC_NIST_P384"] {
        let (st, kp) = srv
            .json_rpc(
                "TrentService.GenerateDataKeyPair",
                &json!({ "KeyId": kid, "KeyPairSpec": spec }),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "GenerateDataKeyPair {spec}: {kp}");
        assert_eq!(kp["KeyPairSpec"], spec);
        let pub_bytes = B64.decode(kp["PublicKey"].as_str().unwrap()).unwrap();
        assert!(!pub_bytes.is_empty());
        if spec == "RSA_2048" {
            assert_eq!(pub_bytes[0], 0x30);
        } else {
            assert!(pub_bytes.len() >= 97);
        }

        let (st_d, dec) = srv
            .json_rpc(
                "TrentService.Decrypt",
                &json!({ "CiphertextBlob": kp["PrivateKeyCiphertextBlob"] }),
            )
            .await;
        assert_eq!(st_d, StatusCode::OK);
        assert_eq!(dec["Plaintext"], kp["PrivateKeyPlaintext"]);
    }
}

#[tokio::test]
async fn e2e_1251_kms_hmac_384_generate_and_verify_mac_tamper_rejected() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "HMAC_384", "KeyUsage": "GENERATE_VERIFY_MAC" }),
        )
        .await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let msg = B64.encode(b"hmac-384-data");

    let (st, gm) = srv
        .json_rpc(
            "TrentService.GenerateMac",
            &json!({ "KeyId": kid, "Message": msg, "MacAlgorithm": "HMAC_SHA_384" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let mac = gm["Mac"].as_str().unwrap().to_owned();
    assert_eq!(B64.decode(&mac).unwrap().len(), 48);

    let (st, vm) = srv
        .json_rpc(
            "TrentService.VerifyMac",
            &json!({
                "KeyId": kid,
                "Message": msg,
                "Mac": mac,
                "MacAlgorithm": "HMAC_SHA_384"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(vm["MacValid"], true);

    let mut bad_mac = B64.decode(&mac).unwrap();
    bad_mac[0] ^= 1;
    let (st_bad, v_bad) = srv
        .json_rpc(
            "TrentService.VerifyMac",
            &json!({
                "KeyId": kid,
                "Message": msg,
                "Mac": B64.encode(bad_mac),
                "MacAlgorithm": "HMAC_SHA_384"
            }),
        )
        .await;
    assert!(!st_bad.is_success() || v_bad["MacValid"] == false);
}

#[tokio::test]
async fn e2e_1252_kms_hmac_224_generate_and_verify_mac() {
    let srv = TestServer::spawn().await;
    let (st, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "HMAC_224", "KeyUsage": "GENERATE_VERIFY_MAC" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let msg = B64.encode(b"hmac-224-data");

    let (st, gm) = srv
        .json_rpc(
            "TrentService.GenerateMac",
            &json!({ "KeyId": kid, "Message": msg, "MacAlgorithm": "HMAC_SHA_224" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(B64.decode(gm["Mac"].as_str().unwrap()).unwrap().len(), 28);

    let (st, vm) = srv
        .json_rpc(
            "TrentService.VerifyMac",
            &json!({
                "KeyId": kid,
                "Message": msg,
                "Mac": gm["Mac"],
                "MacAlgorithm": "HMAC_SHA_224"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(vm["MacValid"], true);
}

#[tokio::test]
async fn e2e_1253_kms_hmac_wrong_algorithm_for_key_spec_rejected() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "HMAC_256", "KeyUsage": "GENERATE_VERIFY_MAC" }),
        )
        .await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (st, _) = srv
        .json_rpc(
            "TrentService.GenerateMac",
            &json!({
                "KeyId": kid,
                "Message": B64.encode(b"mismatch"),
                "MacAlgorithm": "HMAC_SHA_512"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1254_kms_alias_create_update_target_list_by_key_id_and_delete() {
    let srv = TestServer::spawn().await;
    let (_, k1) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let (_, k2) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid1 = k1["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let kid2 = k2["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let alias = format!("alias/{}", uid("rot-al"));

    assert_eq!(
        srv.json_rpc(
            "TrentService.CreateAlias",
            &json!({ "AliasName": alias, "TargetKeyId": kid1 })
        )
        .await
        .0,
        StatusCode::OK
    );

    // Re-point alias from kid1 to kid2.
    assert_eq!(
        srv.json_rpc(
            "TrentService.UpdateAlias",
            &json!({ "AliasName": alias, "TargetKeyId": kid2 })
        )
        .await
        .0,
        StatusCode::OK
    );

    let (_, list1) = srv
        .json_rpc("TrentService.ListAliases", &json!({ "KeyId": kid1 }))
        .await;
    assert!(
        list1
            .get("Aliases")
            .and_then(|v| v.as_array())
            .is_none_or(Vec::is_empty)
    );

    let (_, list2) = srv
        .json_rpc("TrentService.ListAliases", &json!({ "KeyId": kid2 }))
        .await;
    let aliases2 = list2["Aliases"].as_array().unwrap();
    assert_eq!(aliases2.len(), 1);
    assert_eq!(aliases2[0]["AliasName"], alias);

    assert_eq!(
        srv.json_rpc("TrentService.DeleteAlias", &json!({ "AliasName": alias }))
            .await
            .0,
        StatusCode::OK
    );
    let (_, list3) = srv
        .json_rpc("TrentService.ListAliases", &json!({ "KeyId": kid2 }))
        .await;
    assert!(
        list3
            .get("Aliases")
            .and_then(|v| v.as_array())
            .is_none_or(Vec::is_empty)
    );
}

#[tokio::test]
async fn e2e_1255_kms_alias_invalid_prefix_duplicate_and_missing_target_rejected() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (st_pre, err_pre) = srv
        .json_rpc(
            "TrentService.CreateAlias",
            &json!({ "AliasName": "missing-prefix", "TargetKeyId": kid }),
        )
        .await;
    assert_eq!(st_pre, StatusCode::BAD_REQUEST);
    assert_eq!(err_pre["__type"], "InvalidAliasNameException");

    let alias = format!("alias/{}", uid("dup-al"));
    assert_eq!(
        srv.json_rpc(
            "TrentService.CreateAlias",
            &json!({ "AliasName": alias, "TargetKeyId": kid })
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st_dup, err_dup) = srv
        .json_rpc(
            "TrentService.CreateAlias",
            &json!({ "AliasName": alias, "TargetKeyId": kid }),
        )
        .await;
    assert_eq!(st_dup, StatusCode::CONFLICT);
    assert_eq!(err_dup["__type"], "AlreadyExistsException");

    let (st_nf, err_nf) = srv
        .json_rpc(
            "TrentService.CreateAlias",
            &json!({ "AliasName": format!("alias/{}", uid("nf")), "TargetKeyId": "nonexistent" }),
        )
        .await;
    assert_eq!(st_nf, StatusCode::NOT_FOUND);
    assert_eq!(err_nf["__type"], "NotFoundException");
}

#[tokio::test]
async fn e2e_1256_kms_grants_create_with_retiring_principal_and_list_retirable_grants() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let ret_principal = "arn:aws:iam::000000000000:role/grant-cleaner";

    let (st, g) = srv
        .json_rpc(
            "TrentService.CreateGrant",
            &json!({
                "KeyId": kid,
                "GranteePrincipal": "arn:aws:iam::000000000000:role/app",
                "RetiringPrincipal": ret_principal,
                "Operations": ["Encrypt", "Decrypt"],
                "Name": "app-grant"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "CreateGrant: {g}");
    let gid = g["GrantId"].as_str().unwrap().to_owned();

    let (st_lr, lr) = srv
        .json_rpc(
            "TrentService.ListRetirableGrants",
            &json!({ "RetiringPrincipal": ret_principal }),
        )
        .await;
    assert_eq!(st_lr, StatusCode::OK);
    let grants = lr["Grants"].as_array().unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0]["GrantId"], gid);
    assert_eq!(grants[0]["Name"], "app-grant");
}

#[tokio::test]
async fn e2e_1257_kms_grants_retire_by_grant_id_and_key_id_removes_from_list() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (_, g) = srv
        .json_rpc(
            "TrentService.CreateGrant",
            &json!({
                "KeyId": kid,
                "GranteePrincipal": "arn:aws:iam::000000000000:role/ret-by-id",
                "Operations": ["Decrypt"]
            }),
        )
        .await;
    let gid = g["GrantId"].as_str().unwrap().to_owned();

    let (st, _) = srv
        .json_rpc(
            "TrentService.RetireGrant",
            &json!({ "KeyId": kid, "GrantId": gid }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (_, listed) = srv
        .json_rpc("TrentService.ListGrants", &json!({ "KeyId": kid }))
        .await;
    assert!(listed["Grants"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn e2e_1258_kms_key_policy_get_default_put_custom_and_list_key_policies() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (st_lp, lp) = srv
        .json_rpc("TrentService.ListKeyPolicies", &json!({ "KeyId": kid }))
        .await;
    assert_eq!(st_lp, StatusCode::OK);
    assert_eq!(lp["PolicyNames"], json!(["default"]));

    let (st_gp, gp) = srv
        .json_rpc(
            "TrentService.GetKeyPolicy",
            &json!({ "KeyId": kid, "PolicyName": "default" }),
        )
        .await;
    assert_eq!(st_gp, StatusCode::OK);
    assert!(gp["Policy"].as_str().unwrap().contains("Statement"));

    let custom = json!({
        "Version": "2012-10-17",
        "Id": "custom-key-policy",
        "Statement": [{
            "Sid": "EnableRoot",
            "Effect": "Allow",
            "Principal": { "AWS": "arn:aws:iam::000000000000:root" },
            "Action": "kms:*",
            "Resource": "*"
        }]
    })
    .to_string();
    assert_eq!(
        srv.json_rpc(
            "TrentService.PutKeyPolicy",
            &json!({ "KeyId": kid, "PolicyName": "default", "Policy": custom })
        )
        .await
        .0,
        StatusCode::OK
    );

    let (_, gp2) = srv
        .json_rpc(
            "TrentService.GetKeyPolicy",
            &json!({ "KeyId": kid, "PolicyName": "default" }),
        )
        .await;
    assert!(
        gp2["Policy"]
            .as_str()
            .unwrap()
            .contains("custom-key-policy")
    );
}

#[tokio::test]
async fn e2e_1259_kms_tag_untag_overwrite_and_list_resource_tags() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    assert_eq!(
        srv.json_rpc(
            "TrentService.TagResource",
            &json!({
                "KeyId": kid,
                "Tags": [
                    { "TagKey": "env", "TagValue": "dev" },
                    { "TagKey": "owner", "TagValue": "alice" }
                ]
            })
        )
        .await
        .0,
        StatusCode::OK
    );
    // Overwrite env tag.
    assert_eq!(
        srv.json_rpc(
            "TrentService.TagResource",
            &json!({
                "KeyId": kid,
                "Tags": [{ "TagKey": "env", "TagValue": "prod" }]
            })
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        srv.json_rpc(
            "TrentService.UntagResource",
            &json!({ "KeyId": kid, "TagKeys": ["owner"] })
        )
        .await
        .0,
        StatusCode::OK
    );

    let (st, tags) = srv
        .json_rpc("TrentService.ListResourceTags", &json!({ "KeyId": kid }))
        .await;
    assert_eq!(st, StatusCode::OK);
    let arr = tags["Tags"].as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["TagKey"], "env");
    assert_eq!(arr[0]["TagValue"], "prod");
}

#[tokio::test]
async fn e2e_1260_kms_tag_length_validation_rejects_oversized_key_and_value() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let long_key = "k".repeat(129);
    let (st1, err1) = srv
        .json_rpc(
            "TrentService.TagResource",
            &json!({ "KeyId": kid, "Tags": [{ "TagKey": long_key, "TagValue": "v" }] }),
        )
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);
    assert_eq!(err1["__type"], "TagException");

    let long_val = "v".repeat(257);
    let (st2, err2) = srv
        .json_rpc(
            "TrentService.TagResource",
            &json!({ "KeyId": kid, "Tags": [{ "TagKey": "k", "TagValue": long_val }] }),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
    assert_eq!(err2["__type"], "TagException");
}
