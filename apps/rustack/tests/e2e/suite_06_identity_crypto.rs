//! Suite 06: Cognito RS256 IDP, API Gateway v2 Live JWT/Lambda Authorizers & WebSockets,
//! and KMS ↔ SSM SecureString / Secrets Manager Crypto Boundaries (7 tests).

use aws_sdk_lambda::{
    primitives::Blob,
    types::{Environment, FunctionCode, Runtime},
};
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};

use super::harness::{TestServer, minimal_lambda_zip, spawn_mock_http_server, uid};

async fn create_cognito_user_and_tokens(
    srv: &TestServer,
    username: &str,
) -> (String, String, String, String, String) {
    let (st, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("pool") }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let pool_id = pool["UserPool"]["Id"].as_str().unwrap().to_owned();

    let (st, client) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pool_id, "ClientName": "web" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let client_id = client["UserPoolClient"]["ClientId"]
        .as_str()
        .unwrap()
        .to_owned();

    let (st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.SignUp",
            &json!({
                "ClientId": client_id,
                "Username": username,
                "Password": "StrongPassword1!",
                "UserAttributes": [{"Name": "email", "Value": format!("{username}@example.com")}]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Negative: unconfirmed user cannot sign in
    let (st_unconf, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": {"USERNAME": username, "PASSWORD": "StrongPassword1!"}
            }),
        )
        .await;
    assert_eq!(st_unconf, StatusCode::BAD_REQUEST);

    let (st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.ConfirmSignUp",
            &json!({ "ClientId": client_id, "Username": username, "ConfirmationCode": "123456" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Negative: wrong password rejected
    let (st_badpw, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": {"USERNAME": username, "PASSWORD": "WrongPassword!"}
            }),
        )
        .await;
    assert_eq!(st_badpw, StatusCode::BAD_REQUEST);

    // Valid auth -> real RS256 tokens
    let (st, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": {"USERNAME": username, "PASSWORD": "StrongPassword1!"}
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let id_token = auth["AuthenticationResult"]["IdToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let access_token = auth["AuthenticationResult"]["AccessToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let refresh_token = auth["AuthenticationResult"]["RefreshToken"]
        .as_str()
        .unwrap()
        .to_owned();
    (pool_id, client_id, id_token, access_token, refresh_token)
}

#[tokio::test]
async fn e2e_34_cognito_full_auth_lifecycle_jwks_refresh_and_revocation() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id, _id_token, access_token, refresh_token) =
        create_cognito_user_and_tokens(&srv, "alice").await;

    // Live JWKS & OIDC discovery
    let (st, jwks_bytes) = srv
        .raw_http(
            Method::GET,
            &format!("/{pool_id}/.well-known/jwks.json"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let jwks: Value = serde_json::from_slice(&jwks_bytes).unwrap();
    assert_eq!(jwks["keys"][0]["kty"], "RSA");
    assert_eq!(jwks["keys"][0]["alg"], "RS256");

    let (st, oidc_bytes) = srv
        .raw_http(
            Method::GET,
            &format!("/{pool_id}/.well-known/openid-configuration"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let oidc: Value = serde_json::from_slice(&oidc_bytes).unwrap();
    assert!(
        oidc["jwks_uri"]
            .as_str()
            .unwrap()
            .ends_with("/.well-known/jwks.json")
    );

    // GetUser succeeds
    let (st, user) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": access_token }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(user["Username"], "alice");

    // Refresh token issues new tokens
    let (st, refreshed) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "REFRESH_TOKEN_AUTH",
                "AuthParameters": {"REFRESH_TOKEN": refresh_token}
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        refreshed["AuthenticationResult"]["AccessToken"]
            .as_str()
            .is_some()
    );

    // GlobalSignOut revokes original access token
    let (st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GlobalSignOut",
            &json!({ "AccessToken": access_token }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st_revoked, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": access_token }),
        )
        .await;
    assert_eq!(st_revoked, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_35_cognito_jwt_expiry_via_sim_clock() {
    let srv = TestServer::spawn().await;
    let (_pool_id, _client_id, _id_token, access_token, _rt) =
        create_cognito_user_and_tokens(&srv, "timed").await;

    let (st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": access_token }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Advance SimClock past 3600s token lifetime
    srv.advance_clock(3700, false).await;
    let (st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": access_token }),
        )
        .await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "expired Cognito JWT must be rejected"
    );
}

#[tokio::test]
async fn e2e_36_apigw_http_api_with_live_cognito_rs256_jwt_authorizer() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id, id_token, _access_token, _rt) =
        create_cognito_user_and_tokens(&srv, "apiuser").await;
    let issuer = format!("{}/{pool_id}", srv.endpoint);

    // Create HTTP API
    let (st, api_bytes) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": uid("httpapi"), "protocolType": "HTTP" }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let api_id = serde_json::from_slice::<Value>(&api_bytes).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();

    // Create Mock Integration
    let (st, int_bytes) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/integrations"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "integrationType": "MOCK" }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let int_id = serde_json::from_slice::<Value>(&int_bytes).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();

    // Create JWT Authorizer pointing at Cognito User Pool issuer + client_id audience
    let (st, auth_bytes) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/authorizers"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": "cognito-jwt",
                    "authorizerType": "JWT",
                    "identitySource": ["$request.header.Authorization"],
                    "jwtConfiguration": {
                        "issuer": issuer,
                        "audience": [client_id]
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let auth_id = serde_json::from_slice::<Value>(&auth_bytes).unwrap()["authorizerId"]
        .as_str()
        .unwrap()
        .to_owned();

    // Create Protected Route + Stage
    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "routeKey": "GET /secret",
                    "authorizationType": "JWT",
                    "authorizerId": auth_id,
                    "target": format!("integrations/{int_id}")
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/stages"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "stageName": "prod", "autoDeploy": true }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let exec_path = format!("/_aws/execute-api/{api_id}/prod/secret");

    // 1. Missing Authorization header -> 401
    let (st, _) = srv
        .raw_http(Method::GET, &exec_path, &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 2. Tampered signature JWT -> 401
    let tampered = format!("{id_token}tampered");
    let (st, _) = srv
        .raw_http(
            Method::GET,
            &exec_path,
            &[("authorization", &format!("Bearer {tampered}"))],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 3. Real Cognito RS256 JWT -> 200 OK
    let (st, _) = srv
        .raw_http(
            Method::GET,
            &exec_path,
            &[("authorization", &format!("Bearer {id_token}"))],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    // 4. Advance SimClock past expiry -> 401 Unauthorized
    srv.advance_clock(3700, false).await;
    let (st, _) = srv
        .raw_http(
            Method::GET,
            &exec_path,
            &[("authorization", &format!("Bearer {id_token}"))],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn e2e_37_apigw_http_api_lambda_authorizer_allow_and_deny() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();

    let (auth_dev_url, _cap, _task) = spawn_mock_http_server(|req| {
        let allowed = req.body.contains("allow-token");
        (
            200,
            vec![],
            json!({ "isAuthorized": allowed, "context": { "role": "editor" } }).to_string(),
        )
    })
    .await;

    let fn_name = uid("authfn");
    let created_fn = lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/dev")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .environment(
            Environment::builder()
                .variables("RUSTACK_DEV_ENDPOINT", &auth_dev_url)
                .build(),
        )
        .send()
        .await
        .unwrap();
    let fn_arn = created_fn.function_arn().unwrap().to_owned();

    let (_, api_bytes) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({"name": uid("lapi"), "protocolType": "HTTP"}).to_string(),
            )),
        )
        .await
        .unwrap();
    let api_id = serde_json::from_slice::<Value>(&api_bytes).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, int_bytes) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/integrations"),
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({"integrationType": "MOCK"}).to_string())),
        )
        .await
        .unwrap();
    let int_id = serde_json::from_slice::<Value>(&int_bytes).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, auth_bytes) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/authorizers"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": "lambda-auth",
                    "authorizerType": "REQUEST",
                    "authorizerUri": fn_arn,
                    "authorizerPayloadFormatVersion": "2.0",
                    "enableSimpleResponses": true,
                    "identitySource": ["$request.header.Authorization"]
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let auth_id = serde_json::from_slice::<Value>(&auth_bytes).unwrap()["authorizerId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "routeKey": "GET /admin",
                    "authorizationType": "CUSTOM",
                    "authorizerId": auth_id,
                    "target": format!("integrations/{int_id}")
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/stages"),
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({"stageName": "prod"}).to_string())),
        )
        .await
        .unwrap();

    // Denied token -> 403 Forbidden
    let (st_deny, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/admin"),
            &[("authorization", "Bearer deny-token")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_deny, StatusCode::FORBIDDEN);

    // Allowed token -> 200 OK
    let (st_ok, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/admin"),
            &[("authorization", "Bearer allow-token")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);
}

#[tokio::test]
async fn e2e_38_apigw_websocket_connect_connections_api_and_gone() {
    let srv = TestServer::spawn().await;
    let (st, api_bytes) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": uid("wsapi"),
                    "protocolType": "WEBSOCKET",
                    "routeSelectionExpression": "$request.body.action"
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let api_id = serde_json::from_slice::<Value>(&api_bytes).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/stages"),
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({"stageName": "live"}).to_string())),
        )
        .await
        .unwrap();

    // Simulate $connect
    let (st, conn_bytes) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/live/"),
            &[
                ("x-rustack-ws-event", "connect"),
                ("x-rustack-connection-id", "ws-conn-99"),
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&conn_bytes).unwrap()["connectionId"],
        "ws-conn-99"
    );

    // Push message via Management API POST /@connections/{id}
    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/live/@connections/ws-conn-99"),
            &[],
            Some(Bytes::from_static(b"{\"msg\":\"welcome\"}")),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    // Inspect via GET /@connections/{id}
    let (st, info_bytes) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/live/@connections/ws-conn-99"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let info: Value = serde_json::from_slice(&info_bytes).unwrap();
    assert_eq!(info["messages"][0], "{\"msg\":\"welcome\"}");

    // Disconnect via DELETE /@connections/{id}
    let (st, _) = srv
        .raw_http(
            Method::DELETE,
            &format!("/_aws/execute-api/{api_id}/live/@connections/ws-conn-99"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::NO_CONTENT);

    // Subsequent POST returns 410 Gone
    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/live/@connections/ws-conn-99"),
            &[],
            Some(Bytes::from_static(b"too-late")),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::GONE);
}

#[tokio::test]
async fn e2e_39_kms_cmk_ssm_secure_string_and_disabled_key_rejection() {
    let srv = TestServer::spawn().await;

    // Create dedicated KMS CMK
    let (st, key_out) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "Description": "ssm-cmk" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let key_id = key_out["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let param_name = format!("/sec/{}", uid("dbpw"));
    let (st, _) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({
                "Name": param_name,
                "Type": "SecureString",
                "Value": "top-secret-password",
                "KeyId": key_id
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // WithDecryption=false -> ciphertext != plaintext
    let (st, enc) = srv
        .json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": param_name, "WithDecryption": false }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_ne!(enc["Parameter"]["Value"], "top-secret-password");

    // WithDecryption=true -> exact plaintext
    let (st, dec) = srv
        .json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": param_name, "WithDecryption": true }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(dec["Parameter"]["Value"], "top-secret-password");

    // Disable KMS key -> WithDecryption=true MUST FAIL!
    let (st, _) = srv
        .json_rpc("TrentService.DisableKey", &json!({ "KeyId": key_id }))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st_fail, _) = srv
        .json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": param_name, "WithDecryption": true }),
        )
        .await;
    assert!(
        !st_fail.is_success(),
        "disabled KMS key must block SecureString decryption"
    );

    // Re-enable key -> decryption succeeds again
    let (st, _) = srv
        .json_rpc("TrentService.EnableKey", &json!({ "KeyId": key_id }))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st_ok, dec2) = srv
        .json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": param_name, "WithDecryption": true }),
        )
        .await;
    assert_eq!(st_ok, StatusCode::OK);
    assert_eq!(dec2["Parameter"]["Value"], "top-secret-password");
}

#[tokio::test]
async fn e2e_40_kms_secretsmanager_versions_delete_and_restore() {
    let srv = TestServer::spawn().await;
    let name = format!("prod/{}", uid("token"));

    let (st, created) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "{\"key\":\"v1\"}" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let v1 = created["VersionId"].as_str().unwrap().to_owned();

    // Rotate to v2
    let (st, _) = srv
        .json_rpc(
            "secretsmanager.PutSecretValue",
            &json!({ "SecretId": name, "SecretString": "{\"key\":\"v2\"}" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Read AWSCURRENT (v2) and historical v1
    let (st, cur) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cur["SecretString"], "{\"key\":\"v2\"}");

    let (st, prev) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name, "VersionId": v1 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(prev["SecretString"], "{\"key\":\"v1\"}");

    // DeleteSecret -> GetSecretValue fails -> RestoreSecret -> succeeds again
    let (st, _) = srv
        .json_rpc("secretsmanager.DeleteSecret", &json!({ "SecretId": name }))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st_del, _) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st_del, StatusCode::BAD_REQUEST);

    let (st, _) = srv
        .json_rpc("secretsmanager.RestoreSecret", &json!({ "SecretId": name }))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st_restored, val) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st_restored, StatusCode::OK);
    assert_eq!(val["SecretString"], "{\"key\":\"v2\"}");
}
