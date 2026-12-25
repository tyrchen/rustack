//! Suite 05: KMS Symmetric Encryption, EncryptionContext AAD, ReEncrypt, Data Keys,
//! GenerateRandom, Key Rotation, Disable/Enable & Deletion Scheduling
//! (21 tests: e2e_1219..e2e_1239).

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use http::StatusCode;
use serde_json::json;

use crate::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_1219_kms_create_symmetric_key_with_description_origin_multiregion_and_tags() {
    let srv = TestServer::spawn().await;
    let (st, k) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({
                "KeySpec": "SYMMETRIC_DEFAULT",
                "KeyUsage": "ENCRYPT_DECRYPT",
                "Description": "Primary payment CMK",
                "Origin": "AWS_KMS",
                "MultiRegion": true,
                "Tags": [
                    { "TagKey": "env", "TagValue": "prod" },
                    { "TagKey": "app", "TagValue": "payments" }
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "CreateKey: {k}");
    let meta = &k["KeyMetadata"];
    let kid = meta["KeyId"].as_str().unwrap().to_owned();
    assert_eq!(meta["KeySpec"], "SYMMETRIC_DEFAULT");
    assert_eq!(meta["Description"], "Primary payment CMK");
    assert_eq!(meta["Origin"], "AWS_KMS");
    assert_eq!(meta["MultiRegion"], true);
    assert_eq!(meta["KeyState"], "Enabled");
    assert_eq!(meta["Enabled"], true);

    let (st_t, tags) = srv
        .json_rpc("TrentService.ListResourceTags", &json!({ "KeyId": kid }))
        .await;
    assert_eq!(st_t, StatusCode::OK);
    assert_eq!(tags["Tags"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn e2e_1220_kms_encrypt_decrypt_empty_and_large_binary_payloads() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    // Binary payload with NUL bytes and high bytes (4096 bytes = KMS max plaintext).
    let binary_payload: Vec<u8> = (0u32..4096).map(|i| (i % 256) as u8).collect();
    let pt_b64 = B64.encode(&binary_payload);

    let (st_enc, enc) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({ "KeyId": kid, "Plaintext": pt_b64 }),
        )
        .await;
    assert_eq!(st_enc, StatusCode::OK, "Encrypt 4KiB: {enc}");

    let (st_dec, dec) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({ "CiphertextBlob": enc["CiphertextBlob"] }),
        )
        .await;
    assert_eq!(st_dec, StatusCode::OK);
    assert_eq!(
        B64.decode(dec["Plaintext"].as_str().unwrap()).unwrap(),
        binary_payload
    );

    // 1-byte NUL payload roundtrips cleanly.
    let nul_b64 = B64.encode([0u8]);
    let (st_n, enc_n) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({ "KeyId": kid, "Plaintext": nul_b64 }),
        )
        .await;
    assert_eq!(st_n, StatusCode::OK);
    let (st_dn, dec_n) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({ "CiphertextBlob": enc_n["CiphertextBlob"] }),
        )
        .await;
    assert_eq!(st_dn, StatusCode::OK);
    assert_eq!(dec_n["Plaintext"], nul_b64);
}

#[tokio::test]
async fn e2e_1221_kms_encrypt_decrypt_by_key_id_arn_and_alias_name() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let arn = k["KeyMetadata"]["Arn"].as_str().unwrap().to_owned();
    let alias = format!("alias/{}", uid("enc-ref"));
    assert_eq!(
        srv.json_rpc(
            "TrentService.CreateAlias",
            &json!({ "AliasName": alias, "TargetKeyId": kid })
        )
        .await
        .0,
        StatusCode::OK
    );

    let pt = B64.encode(b"cross-reference-secret");
    for ref_id in [&kid, &arn, &alias] {
        let (st_e, enc) = srv
            .json_rpc(
                "TrentService.Encrypt",
                &json!({ "KeyId": ref_id, "Plaintext": pt }),
            )
            .await;
        assert_eq!(st_e, StatusCode::OK, "Encrypt via {ref_id}: {enc}");
        let (st_d, dec) = srv
            .json_rpc(
                "TrentService.Decrypt",
                &json!({ "KeyId": ref_id, "CiphertextBlob": enc["CiphertextBlob"] }),
            )
            .await;
        assert_eq!(st_d, StatusCode::OK, "Decrypt via {ref_id}: {dec}");
        assert_eq!(dec["Plaintext"], pt);
        assert_eq!(dec["KeyId"], arn);
    }
}

#[tokio::test]
async fn e2e_1222_kms_encryption_context_exact_match_required_missing_extra_wrong_rejected() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let pt = B64.encode(b"aad-bound-secret");

    let (_, enc) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({
                "KeyId": kid,
                "Plaintext": pt,
                "EncryptionContext": { "tenant": "acme", "purpose": "billing" }
            }),
        )
        .await;
    let blob = enc["CiphertextBlob"].clone();

    // Missing context rejected.
    assert!(
        !srv.json_rpc("TrentService.Decrypt", &json!({ "CiphertextBlob": blob }))
            .await
            .0
            .is_success()
    );
    // Missing one key rejected.
    assert!(
        !srv.json_rpc(
            "TrentService.Decrypt",
            &json!({
                "CiphertextBlob": blob,
                "EncryptionContext": { "tenant": "acme" }
            })
        )
        .await
        .0
        .is_success()
    );
    // Wrong value rejected.
    assert!(
        !srv.json_rpc(
            "TrentService.Decrypt",
            &json!({
                "CiphertextBlob": blob,
                "EncryptionContext": { "tenant": "evil", "purpose": "billing" }
            })
        )
        .await
        .0
        .is_success()
    );
    // Extra key rejected.
    assert!(
        !srv.json_rpc(
            "TrentService.Decrypt",
            &json!({
                "CiphertextBlob": blob,
                "EncryptionContext": { "tenant": "acme", "purpose": "billing", "extra": "1" }
            })
        )
        .await
        .0
        .is_success()
    );
    // Exact match succeeds.
    let (st_ok, dec) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({
                "CiphertextBlob": blob,
                "EncryptionContext": { "tenant": "acme", "purpose": "billing" }
            }),
        )
        .await;
    assert_eq!(st_ok, StatusCode::OK);
    assert_eq!(dec["Plaintext"], pt);
}

#[tokio::test]
async fn e2e_1223_kms_encryption_context_key_order_independent_canonical_aad() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let pt = B64.encode(b"order-independent");

    let (_, enc) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({
                "KeyId": kid,
                "Plaintext": pt,
                "EncryptionContext": { "z_key": "last", "a_key": "first", "m_key": "mid" }
            }),
        )
        .await;
    let (st, dec) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({
                "CiphertextBlob": enc["CiphertextBlob"],
                "EncryptionContext": { "a_key": "first", "m_key": "mid", "z_key": "last" }
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(dec["Plaintext"], pt);
}

#[tokio::test]
async fn e2e_1224_kms_decrypt_with_wrong_explicit_key_id_returns_incorrect_key_exception() {
    let srv = TestServer::spawn().await;
    let (_, k1) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let (_, k2) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid1 = k1["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let kid2 = k2["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (_, enc) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({ "KeyId": kid1, "Plaintext": B64.encode(b"key1-only") }),
        )
        .await;

    let (st, err) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({ "KeyId": kid2, "CiphertextBlob": enc["CiphertextBlob"] }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "IncorrectKeyException");
}

#[tokio::test]
async fn e2e_1225_kms_re_encrypt_across_two_distinct_cmks_and_contexts() {
    let srv = TestServer::spawn().await;
    let (_, k1) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let (_, k2) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid1 = k1["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let arn1 = k1["KeyMetadata"]["Arn"].as_str().unwrap().to_owned();
    let kid2 = k2["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let arn2 = k2["KeyMetadata"]["Arn"].as_str().unwrap().to_owned();
    let pt = B64.encode(b"cross-cmk-reencrypt");

    let (_, enc) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({
                "KeyId": kid1,
                "Plaintext": pt,
                "EncryptionContext": { "stage": "v1" }
            }),
        )
        .await;

    let (st_re, re) = srv
        .json_rpc(
            "TrentService.ReEncrypt",
            &json!({
                "CiphertextBlob": enc["CiphertextBlob"],
                "DestinationKeyId": kid2,
                "SourceEncryptionContext": { "stage": "v1" },
                "DestinationEncryptionContext": { "stage": "v2" }
            }),
        )
        .await;
    assert_eq!(st_re, StatusCode::OK, "ReEncrypt: {re}");
    assert_eq!(re["SourceKeyId"], arn1);
    assert_eq!(re["KeyId"], arn2);

    // Decrypting new blob with key2 + v2 context returns exact plaintext.
    let (st_d, dec) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({
                "KeyId": kid2,
                "CiphertextBlob": re["CiphertextBlob"],
                "EncryptionContext": { "stage": "v2" }
            }),
        )
        .await;
    assert_eq!(st_d, StatusCode::OK);
    assert_eq!(dec["Plaintext"], pt);
}

#[tokio::test]
async fn e2e_1226_kms_re_encrypt_fails_with_wrong_source_context_or_disabled_dest_key() {
    let srv = TestServer::spawn().await;
    let (_, k1) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let (_, k2) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid1 = k1["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let kid2 = k2["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (_, enc) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({
                "KeyId": kid1,
                "Plaintext": B64.encode(b"reenc-err"),
                "EncryptionContext": { "k": "right" }
            }),
        )
        .await;

    // Wrong source context fails.
    let (st1, _) = srv
        .json_rpc(
            "TrentService.ReEncrypt",
            &json!({
                "CiphertextBlob": enc["CiphertextBlob"],
                "DestinationKeyId": kid2,
                "SourceEncryptionContext": { "k": "wrong" }
            }),
        )
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);

    // Disabled destination key fails.
    assert_eq!(
        srv.json_rpc("TrentService.DisableKey", &json!({ "KeyId": kid2 }))
            .await
            .0,
        StatusCode::OK
    );
    let (st2, err2) = srv
        .json_rpc(
            "TrentService.ReEncrypt",
            &json!({
                "CiphertextBlob": enc["CiphertextBlob"],
                "DestinationKeyId": kid2,
                "SourceEncryptionContext": { "k": "right" }
            }),
        )
        .await;
    assert_eq!(st2, StatusCode::CONFLICT);
    assert_eq!(err2["__type"], "DisabledException");
}

#[tokio::test]
async fn e2e_1227_kms_generate_data_key_aes_256_and_number_of_bytes_custom_len() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (st1, d256) = srv
        .json_rpc(
            "TrentService.GenerateDataKey",
            &json!({ "KeyId": kid, "KeySpec": "AES_256" }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    let pt256 = B64.decode(d256["Plaintext"].as_str().unwrap()).unwrap();
    assert_eq!(pt256.len(), 32);

    let (st2, d64) = srv
        .json_rpc(
            "TrentService.GenerateDataKey",
            &json!({ "KeyId": kid, "NumberOfBytes": 64 }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    let pt64 = B64.decode(d64["Plaintext"].as_str().unwrap()).unwrap();
    assert_eq!(pt64.len(), 64);

    // Decrypting CiphertextBlob yields the exact generated plaintext key.
    let (st3, dec) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({ "CiphertextBlob": d64["CiphertextBlob"] }),
        )
        .await;
    assert_eq!(st3, StatusCode::OK);
    assert_eq!(dec["Plaintext"], d64["Plaintext"]);
}

#[tokio::test]
async fn e2e_1228_kms_generate_data_key_with_encryption_context_bound_to_ciphertext() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (st, gdk) = srv
        .json_rpc(
            "TrentService.GenerateDataKey",
            &json!({
                "KeyId": kid,
                "KeySpec": "AES_256",
                "EncryptionContext": { "table": "orders" }
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Decrypt without context fails; with matching context succeeds.
    assert!(
        !srv.json_rpc(
            "TrentService.Decrypt",
            &json!({ "CiphertextBlob": gdk["CiphertextBlob"] })
        )
        .await
        .0
        .is_success()
    );
    let (st_ok, dec) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({
                "CiphertextBlob": gdk["CiphertextBlob"],
                "EncryptionContext": { "table": "orders" }
            }),
        )
        .await;
    assert_eq!(st_ok, StatusCode::OK);
    assert_eq!(dec["Plaintext"], gdk["Plaintext"]);
}

#[tokio::test]
async fn e2e_1229_kms_generate_data_key_without_plaintext_decrypts_cleanly() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (st, gdk) = srv
        .json_rpc(
            "TrentService.GenerateDataKeyWithoutPlaintext",
            &json!({ "KeyId": kid, "KeySpec": "AES_128" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(gdk.get("Plaintext").is_none());

    let (st_d, dec) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({ "CiphertextBlob": gdk["CiphertextBlob"] }),
        )
        .await;
    assert_eq!(st_d, StatusCode::OK);
    assert_eq!(
        B64.decode(dec["Plaintext"].as_str().unwrap())
            .unwrap()
            .len(),
        16
    );
}

#[tokio::test]
async fn e2e_1230_kms_generate_random_valid_bounds_1_32_1024_and_uniqueness() {
    let srv = TestServer::spawn().await;
    for n in [1usize, 32, 1024] {
        let (st, r) = srv
            .json_rpc(
                "TrentService.GenerateRandom",
                &json!({ "NumberOfBytes": n }),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "GenerateRandom({n}): {r}");
        let raw = B64.decode(r["Plaintext"].as_str().unwrap()).unwrap();
        assert_eq!(raw.len(), n);
    }

    // Two 32-byte random outputs must differ.
    let (_, a) = srv
        .json_rpc(
            "TrentService.GenerateRandom",
            &json!({ "NumberOfBytes": 32 }),
        )
        .await;
    let (_, b) = srv
        .json_rpc(
            "TrentService.GenerateRandom",
            &json!({ "NumberOfBytes": 32 }),
        )
        .await;
    assert_ne!(a["Plaintext"], b["Plaintext"]);
}

#[tokio::test]
async fn e2e_1231_kms_generate_random_zero_negative_and_over_1024_rejected() {
    let srv = TestServer::spawn().await;
    for bad in [0, -1, 1025] {
        let (st, _) = srv
            .json_rpc(
                "TrentService.GenerateRandom",
                &json!({ "NumberOfBytes": bad }),
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "expected 400 for {bad}");
    }
}

#[tokio::test]
async fn e2e_1232_kms_key_rotation_enable_custom_period_status_and_disable() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (st0, s0) = srv
        .json_rpc(
            "TrentService.GetKeyRotationStatus",
            &json!({ "KeyId": kid }),
        )
        .await;
    assert_eq!(st0, StatusCode::OK);
    assert_eq!(s0["KeyRotationEnabled"], false);

    assert_eq!(
        srv.json_rpc(
            "TrentService.EnableKeyRotation",
            &json!({ "KeyId": kid, "RotationPeriodInDays": 90 })
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st1, s1) = srv
        .json_rpc(
            "TrentService.GetKeyRotationStatus",
            &json!({ "KeyId": kid }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(s1["KeyRotationEnabled"], true);
    assert_eq!(s1["RotationPeriodInDays"], 90);

    assert_eq!(
        srv.json_rpc("TrentService.DisableKeyRotation", &json!({ "KeyId": kid }))
            .await
            .0,
        StatusCode::OK
    );
    let (_, s2) = srv
        .json_rpc(
            "TrentService.GetKeyRotationStatus",
            &json!({ "KeyId": kid }),
        )
        .await;
    assert_eq!(s2["KeyRotationEnabled"], false);
}

#[tokio::test]
async fn e2e_1233_kms_key_rotation_rejected_on_asymmetric_and_hmac_keys() {
    let srv = TestServer::spawn().await;
    let (_, rsa) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "RSA_2048", "KeyUsage": "SIGN_VERIFY" }),
        )
        .await;
    let rsa_id = rsa["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let (st_rsa, err_rsa) = srv
        .json_rpc(
            "TrentService.EnableKeyRotation",
            &json!({ "KeyId": rsa_id }),
        )
        .await;
    assert_eq!(st_rsa, StatusCode::BAD_REQUEST);
    assert_eq!(err_rsa["__type"], "UnsupportedOperationException");

    let (_, hmac) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "KeySpec": "HMAC_256", "KeyUsage": "GENERATE_VERIFY_MAC" }),
        )
        .await;
    let hmac_id = hmac["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let (st_h, err_h) = srv
        .json_rpc(
            "TrentService.EnableKeyRotation",
            &json!({ "KeyId": hmac_id }),
        )
        .await;
    assert_eq!(st_h, StatusCode::BAD_REQUEST);
    assert_eq!(err_h["__type"], "UnsupportedOperationException");
}

#[tokio::test]
async fn e2e_1234_kms_disable_enable_key_blocks_and_restores_encrypt_decrypt() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let pt = B64.encode(b"toggle-state");

    let (_, enc) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({ "KeyId": kid, "Plaintext": pt }),
        )
        .await;

    assert_eq!(
        srv.json_rpc("TrentService.DisableKey", &json!({ "KeyId": kid }))
            .await
            .0,
        StatusCode::OK
    );
    let (st_d, err_d) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({ "CiphertextBlob": enc["CiphertextBlob"] }),
        )
        .await;
    assert_eq!(st_d, StatusCode::CONFLICT);
    assert_eq!(err_d["__type"], "DisabledException");

    assert_eq!(
        srv.json_rpc("TrentService.EnableKey", &json!({ "KeyId": kid }))
            .await
            .0,
        StatusCode::OK
    );
    let (st_ok, dec) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({ "CiphertextBlob": enc["CiphertextBlob"] }),
        )
        .await;
    assert_eq!(st_ok, StatusCode::OK);
    assert_eq!(dec["Plaintext"], pt);
}

#[tokio::test]
async fn e2e_1235_kms_schedule_key_deletion_min_7_and_max_30_days_valid() {
    let srv = TestServer::spawn().await;
    let (_, k1) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let (_, k2) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid1 = k1["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let kid2 = k2["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let (st1, r1) = srv
        .json_rpc(
            "TrentService.ScheduleKeyDeletion",
            &json!({ "KeyId": kid1, "PendingWindowInDays": 7 }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(r1["KeyState"], "PendingDeletion");
    assert_eq!(r1["PendingWindowInDays"], 7);

    let (st2, r2) = srv
        .json_rpc(
            "TrentService.ScheduleKeyDeletion",
            &json!({ "KeyId": kid2, "PendingWindowInDays": 30 }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(r2["PendingWindowInDays"], 30);
}

#[tokio::test]
async fn e2e_1236_kms_schedule_key_deletion_6_and_31_days_rejected() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    for bad_days in [0, 6, 31] {
        let (st, _) = srv
            .json_rpc(
                "TrentService.ScheduleKeyDeletion",
                &json!({ "KeyId": kid, "PendingWindowInDays": bad_days }),
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "bad days {bad_days}");
    }
}

#[tokio::test]
async fn e2e_1237_kms_cancel_key_deletion_leaves_key_disabled_until_re_enabled() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    assert_eq!(
        srv.json_rpc(
            "TrentService.ScheduleKeyDeletion",
            &json!({ "KeyId": kid, "PendingWindowInDays": 7 })
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st_c, _) = srv
        .json_rpc("TrentService.CancelKeyDeletion", &json!({ "KeyId": kid }))
        .await;
    assert_eq!(st_c, StatusCode::OK);

    // After cancellation, AWS KMS leaves the key in Disabled state.
    let (_, desc) = srv
        .json_rpc("TrentService.DescribeKey", &json!({ "KeyId": kid }))
        .await;
    assert_eq!(desc["KeyMetadata"]["KeyState"], "Disabled");
    assert_eq!(desc["KeyMetadata"]["Enabled"], false);

    // Encrypt still fails until EnableKey is called.
    let (st_blk, err_blk) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({ "KeyId": kid, "Plaintext": B64.encode(b"x") }),
        )
        .await;
    assert_eq!(st_blk, StatusCode::CONFLICT);
    assert_eq!(err_blk["__type"], "DisabledException");

    assert_eq!(
        srv.json_rpc("TrentService.EnableKey", &json!({ "KeyId": kid }))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        srv.json_rpc(
            "TrentService.Encrypt",
            &json!({ "KeyId": kid, "Plaintext": B64.encode(b"x") })
        )
        .await
        .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn e2e_1238_kms_pending_deletion_key_blocks_encrypt_decrypt_and_double_schedule() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let (_, enc) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({ "KeyId": kid, "Plaintext": B64.encode(b"pending") }),
        )
        .await;

    assert_eq!(
        srv.json_rpc("TrentService.ScheduleKeyDeletion", &json!({ "KeyId": kid }))
            .await
            .0,
        StatusCode::OK
    );

    let (st_e, err_e) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({ "KeyId": kid, "Plaintext": B64.encode(b"x") }),
        )
        .await;
    assert_eq!(st_e, StatusCode::CONFLICT);
    assert_eq!(err_e["__type"], "KMSInvalidStateException");

    let (st_d, err_d) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({ "CiphertextBlob": enc["CiphertextBlob"] }),
        )
        .await;
    assert_eq!(st_d, StatusCode::CONFLICT);
    assert_eq!(err_d["__type"], "KMSInvalidStateException");

    // Scheduling deletion twice returns KMSInvalidStateException.
    let (st_dup, err_dup) = srv
        .json_rpc("TrentService.ScheduleKeyDeletion", &json!({ "KeyId": kid }))
        .await;
    assert_eq!(st_dup, StatusCode::CONFLICT);
    assert_eq!(err_dup["__type"], "KMSInvalidStateException");
}

#[tokio::test]
async fn e2e_1239_kms_list_keys_full_pagination_marker_traversal() {
    let srv = TestServer::spawn().await;
    let mut created = Vec::new();
    for _ in 0..5 {
        let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
        created.push(k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned());
    }

    let mut seen = Vec::new();
    let mut marker: Option<String> = None;
    loop {
        let req = match &marker {
            Some(m) => json!({ "Limit": 2, "Marker": m }),
            None => json!({ "Limit": 2 }),
        };
        let (st, page) = srv.json_rpc("TrentService.ListKeys", &req).await;
        assert_eq!(st, StatusCode::OK);
        for item in page["Keys"].as_array().unwrap() {
            seen.push(item["KeyId"].as_str().unwrap().to_owned());
        }
        if page["Truncated"] == true {
            marker = page["NextMarker"].as_str().map(str::to_owned);
            assert!(marker.is_some());
        } else {
            break;
        }
    }
    for kid in &created {
        assert!(seen.contains(kid), "missing {kid} in paginated ListKeys");
    }
}
