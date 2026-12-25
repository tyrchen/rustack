//! Suite 12: Identity, API Gateway v2, KMS/SSM/SecretsManager & Live IAM Enforcement
//! Deep Coverage (10 tests: e2e_93..e2e_102).

use aws_sdk_lambda::{
    primitives::Blob,
    types::{Environment, FunctionCode, Runtime},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};

use super::harness::{TestServer, minimal_lambda_zip, spawn_mock_http_server, uid};

#[tokio::test]
async fn e2e_93_cognito_admin_user_lifecycle_and_duplicate_signup_rejection() {
    let srv = TestServer::spawn().await;

    let (st, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("admin-pool") }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let pool_id = pool["UserPool"]["Id"].as_str().unwrap().to_owned();

    let (st, client) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pool_id, "ClientName": "admin-app" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let client_id = client["UserPoolClient"]["ClientId"]
        .as_str()
        .unwrap()
        .to_owned();

    // AdminCreateUser + AdminSetUserPassword
    let (st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminCreateUser",
            &json!({
                "UserPoolId": pool_id,
                "Username": "bob",
                "UserAttributes": [{ "Name": "email", "Value": "bob@example.com" }]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminSetUserPassword",
            &json!({
                "UserPoolId": pool_id,
                "Username": "bob",
                "Password": "BobPassword1!",
                "Permanent": true
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // AdminInitiateAuth succeeds
    let (st, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminInitiateAuth",
            &json!({
                "UserPoolId": pool_id,
                "ClientId": client_id,
                "AuthFlow": "ADMIN_USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "bob", "PASSWORD": "BobPassword1!" }
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(auth["AuthenticationResult"]["IdToken"].as_str().is_some());

    // AdminGetUser + ListUsers
    let (st, got) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminGetUser",
            &json!({ "UserPoolId": pool_id, "Username": "bob" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(got["Username"], "bob");

    let (st, listed) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.ListUsers",
            &json!({ "UserPoolId": pool_id }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(listed["Users"].as_array().unwrap().len(), 1);

    // Negative: duplicate SignUp for existing username fails
    let (st_dup, err_dup) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.SignUp",
            &json!({
                "ClientId": client_id,
                "Username": "bob",
                "Password": "AnotherPassword1!"
            }),
        )
        .await;
    assert_eq!(st_dup, StatusCode::BAD_REQUEST);
    assert!(
        err_dup.to_string().contains("UsernameExists"),
        "expected UsernameExistsException: {err_dup}"
    );

    // AdminDeleteUser -> AdminGetUser fails
    let (st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminDeleteUser",
            &json!({ "UserPoolId": pool_id, "Username": "bob" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st_gone, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminGetUser",
            &json!({ "UserPoolId": pool_id, "Username": "bob" }),
        )
        .await;
    assert_eq!(st_gone, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_94_apigw_http_api_path_params_cors_preflight_and_404() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();

    let (dev_url, captured, _task) = spawn_mock_http_server(|req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        let id = ev["pathParameters"]["id"]
            .as_str()
            .unwrap_or("missing")
            .to_owned();
        (
            200,
            vec![],
            json!({
                "statusCode": 200,
                "headers": { "x-handler": "rustack" },
                "body": json!({ "itemId": id }).to_string()
            })
            .to_string(),
        )
    })
    .await;

    let fn_name = uid("apigw-item-fn");
    let fn_arn = lambda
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
                .variables("RUSTACK_DEV_ENDPOINT", &dev_url)
                .build(),
        )
        .send()
        .await
        .unwrap()
        .function_arn()
        .unwrap()
        .to_owned();

    let (st, api_bytes) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": uid("cors-api"),
                    "protocolType": "HTTP",
                    "corsConfiguration": {
                        "allowOrigins": ["https://app.example.com"],
                        "allowMethods": ["GET", "POST", "OPTIONS"],
                        "allowHeaders": ["authorization", "content-type"]
                    }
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

    let (_, int_bytes) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/integrations"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "integrationType": "AWS_PROXY",
                    "integrationUri": fn_arn,
                    "payloadFormatVersion": "2.0"
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let int_id = serde_json::from_slice::<Value>(&int_bytes).unwrap()["integrationId"]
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
                    "routeKey": "GET /items/{id}",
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
            Some(Bytes::from(
                json!({ "stageName": "v1", "autoDeploy": true }).to_string(),
            )),
        )
        .await
        .unwrap();

    // 1. CORS Preflight OPTIONS returns Access-Control-Allow-Origin
    let (st_opt, hdrs_opt, _) = srv
        .raw_http_with_headers(
            Method::OPTIONS,
            &format!("/_aws/execute-api/{api_id}/v1/items/42"),
            &[
                ("origin", "https://app.example.com"),
                ("access-control-request-method", "GET"),
            ],
            None,
        )
        .await
        .unwrap();
    assert!(st_opt.is_success());
    assert_eq!(
        hdrs_opt
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("https://app.example.com")
    );

    // 2. GET /items/42 invokes Lambda with pathParameters.id == "42"
    let (st_get, body_get) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/v1/items/42"),
            &[("origin", "https://app.example.com")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_get, StatusCode::OK);
    let parsed: Value = serde_json::from_slice(&body_get).unwrap();
    assert_eq!(parsed["itemId"], "42");
    assert_eq!(captured.lock().await.len(), 1);

    // 3. Unmatched route returns 404
    let (st_404, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/v1/unknown/path"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_404, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_95_apigw_http_api_jwt_scope_enforcement_403_and_wrong_audience_401() {
    let srv = TestServer::spawn().await;

    // Create Cognito user and get real RS256 ID token
    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("scope-pool") }),
        )
        .await;
    let pool_id = pool["UserPool"]["Id"].as_str().unwrap().to_owned();
    let (_, client) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pool_id, "ClientName": "web" }),
        )
        .await;
    let client_id = client["UserPoolClient"]["ClientId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.SignUp",
            &json!({ "ClientId": client_id, "Username": "scoped", "Password": "StrongPassword1!" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.ConfirmSignUp",
            &json!({ "ClientId": client_id, "Username": "scoped", "ConfirmationCode": "123456" }),
        )
        .await;
    let (_, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "scoped", "PASSWORD": "StrongPassword1!" }
            }),
        )
        .await;
    let id_token = auth["AuthenticationResult"]["IdToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let issuer = format!("{}/{pool_id}", srv.endpoint);

    let (_, api_bytes) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": uid("scope-api"), "protocolType": "HTTP" }).to_string(),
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
            Some(Bytes::from(
                json!({ "integrationType": "MOCK" }).to_string(),
            )),
        )
        .await
        .unwrap();
    let int_id = serde_json::from_slice::<Value>(&int_bytes).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();

    // Authorizer 1: matching audience, route requires missing scope "admin:write" -> 403
    let (_, auth1_bytes) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/authorizers"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": "good-aud",
                    "authorizerType": "JWT",
                    "identitySource": ["$request.header.Authorization"],
                    "jwtConfiguration": { "issuer": issuer, "audience": [client_id] }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let auth1_id = serde_json::from_slice::<Value>(&auth1_bytes).unwrap()["authorizerId"]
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
                    "routeKey": "GET /scoped",
                    "authorizationType": "JWT",
                    "authorizerId": auth1_id,
                    "authorizationScopes": ["admin:write"],
                    "target": format!("integrations/{int_id}")
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();

    // Authorizer 2: wrong audience -> 401
    let (_, auth2_bytes) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/authorizers"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": "wrong-aud",
                    "authorizerType": "JWT",
                    "identitySource": ["$request.header.Authorization"],
                    "jwtConfiguration": { "issuer": issuer, "audience": ["wrong-client-id"] }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let auth2_id = serde_json::from_slice::<Value>(&auth2_bytes).unwrap()["authorizerId"]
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
                    "routeKey": "GET /wrong-aud",
                    "authorizationType": "JWT",
                    "authorizerId": auth2_id,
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
            Some(Bytes::from(json!({ "stageName": "prod" }).to_string())),
        )
        .await
        .unwrap();

    let auth_hdr = format!("Bearer {id_token}");
    let (st_scope, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/scoped"),
            &[("authorization", &auth_hdr)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_scope, StatusCode::FORBIDDEN);

    let (st_aud, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/wrong-aud"),
            &[("authorization", &auth_hdr)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_aud, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn e2e_96_apigw_http_proxy_integration_end_to_end() {
    let srv = TestServer::spawn().await;
    let (upstream_url, captured, _task) = spawn_mock_http_server(|req| {
        (
            201,
            vec![("x-upstream".to_owned(), "echoed".to_owned())],
            json!({ "echoedBody": req.body, "upstreamPath": req.path }).to_string(),
        )
    })
    .await;

    let (_, api_bytes) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": uid("proxy-api"), "protocolType": "HTTP" }).to_string(),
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
            Some(Bytes::from(
                json!({
                    "integrationType": "HTTP_PROXY",
                    "integrationMethod": "POST",
                    "integrationUri": format!("{upstream_url}/backend")
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let int_id = serde_json::from_slice::<Value>(&int_bytes).unwrap()["integrationId"]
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
                    "routeKey": "POST /forward",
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
            Some(Bytes::from(json!({ "stageName": "prod" }).to_string())),
        )
        .await
        .unwrap();

    let (st, hdrs, body) = srv
        .raw_http_with_headers(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/prod/forward"),
            &[("content-type", "application/json")],
            Some(Bytes::from_static(br#"{"hello":"upstream"}"#)),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(
        hdrs.get("x-upstream").and_then(|v| v.to_str().ok()),
        Some("echoed")
    );
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["echoedBody"], r#"{"hello":"upstream"}"#);
    assert_eq!(captured.lock().await.len(), 1);
}

#[tokio::test]
async fn e2e_97_apigw_websocket_message_routing_to_lambda_with_connection_id() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();

    let (dev_url, captured, _task) = spawn_mock_http_server(|req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        let conn_id = ev["requestContext"]["connectionId"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let ev_type = ev["requestContext"]["eventType"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        (
            200,
            vec![],
            json!({
                "statusCode": 200,
                "body": json!({ "seenConn": conn_id, "eventType": ev_type }).to_string()
            })
            .to_string(),
        )
    })
    .await;

    let fn_arn = lambda
        .create_function()
        .function_name(uid("ws-lambda"))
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
                .variables("RUSTACK_DEV_ENDPOINT", &dev_url)
                .build(),
        )
        .send()
        .await
        .unwrap()
        .function_arn()
        .unwrap()
        .to_owned();

    let (_, api_bytes) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": uid("ws-lambda-api"),
                    "protocolType": "WEBSOCKET",
                    "routeSelectionExpression": "$request.body.action"
                })
                .to_string(),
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
            Some(Bytes::from(
                json!({
                    "integrationType": "AWS_PROXY",
                    "integrationUri": fn_arn
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let int_id = serde_json::from_slice::<Value>(&int_bytes).unwrap()["integrationId"]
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
                    "routeKey": "$default",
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
            Some(Bytes::from(json!({ "stageName": "live" }).to_string())),
        )
        .await
        .unwrap();

    // Connect then send MESSAGE routed to $default Lambda
    let (st_conn, _) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/live/"),
            &[
                ("x-rustack-ws-event", "connect"),
                ("x-rustack-connection-id", "ws-msg-42"),
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_conn, StatusCode::OK);

    let (st_msg, body_msg) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/live/"),
            &[
                ("x-rustack-ws-event", "message"),
                ("x-rustack-connection-id", "ws-msg-42"),
                ("content-type", "application/json"),
            ],
            Some(Bytes::from_static(br#"{"action":"chat","text":"hi"}"#)),
        )
        .await
        .unwrap();
    assert_eq!(st_msg, StatusCode::OK);
    let parsed: Value = serde_json::from_slice(&body_msg).unwrap();
    assert_eq!(parsed["seenConn"], "ws-msg-42");
    assert_eq!(parsed["eventType"], "MESSAGE");
    assert!(!captured.lock().await.is_empty());
}

#[tokio::test]
async fn e2e_98_kms_direct_encrypt_decrypt_generate_data_key_and_aliases() {
    let srv = TestServer::spawn().await;

    let (st, key) = srv
        .json_rpc(
            "TrentService.CreateKey",
            &json!({ "Description": "envelope-cmk" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let key_id = key["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let alias_name = format!("alias/{}", uid("env"));

    let (st, _) = srv
        .json_rpc(
            "TrentService.CreateAlias",
            &json!({ "AliasName": alias_name, "TargetKeyId": key_id }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Direct Encrypt with EncryptionContext via Alias
    let plaintext_b64 = B64.encode(b"envelope-secret-payload");
    let (st, enc) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({
                "KeyId": alias_name,
                "Plaintext": plaintext_b64,
                "EncryptionContext": { "tenant": "acme" }
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let ct = enc["CiphertextBlob"].as_str().unwrap().to_owned();

    // Negative: wrong EncryptionContext fails to decrypt
    let (st_bad_ctx, _) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({
                "CiphertextBlob": ct,
                "EncryptionContext": { "tenant": "evil" }
            }),
        )
        .await;
    assert_eq!(st_bad_ctx, StatusCode::BAD_REQUEST);

    // Valid EncryptionContext decrypts to exact original plaintext
    let (st, dec) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({
                "CiphertextBlob": ct,
                "EncryptionContext": { "tenant": "acme" }
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(dec["Plaintext"], plaintext_b64);

    // GenerateDataKey (AES_256 -> 32-byte plaintext + decryptable ciphertext)
    let (st, gdk) = srv
        .json_rpc(
            "TrentService.GenerateDataKey",
            &json!({ "KeyId": key_id, "KeySpec": "AES_256" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let dk_plain = B64.decode(gdk["Plaintext"].as_str().unwrap()).unwrap();
    assert_eq!(dk_plain.len(), 32);

    let (st, dk_dec) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({ "CiphertextBlob": gdk["CiphertextBlob"] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(dk_dec["Plaintext"], gdk["Plaintext"]);

    // ScheduleKeyDeletion -> PendingDeletion
    let (st, del) = srv
        .json_rpc(
            "TrentService.ScheduleKeyDeletion",
            &json!({ "KeyId": key_id, "PendingWindowInDays": 7 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(del["KeyState"], "PendingDeletion");
}

#[tokio::test]
async fn e2e_99_ssm_hierarchy_get_parameters_by_path_history_and_labels() {
    let srv = TestServer::spawn().await;
    let prefix = format!("/svc/{}", uid("cfg"));
    let p_a = format!("{prefix}/a");
    let p_b = format!("{prefix}/b");
    let p_sub = format!("{prefix}/sub/c");

    for (name, typ, val) in [
        (&p_a, "String", "alpha-v1"),
        (&p_b, "String", "beta"),
        (&p_sub, "SecureString", "gamma-secret"),
    ] {
        let (st, _) = srv
            .json_rpc(
                "AmazonSSM.PutParameter",
                &json!({ "Name": name, "Type": typ, "Value": val }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    // Overwrite p_a -> version 2
    let (st, _) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": p_a, "Type": "String", "Value": "alpha-v2", "Overwrite": true }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Non-recursive GetParametersByPath returns 2 (a, b)
    let (st, non_rec) = srv
        .json_rpc(
            "AmazonSSM.GetParametersByPath",
            &json!({ "Path": prefix, "Recursive": false }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(non_rec["Parameters"].as_array().unwrap().len(), 2);

    // Recursive + WithDecryption=true returns all 3 with decrypted SecureString
    let (st, rec) = srv
        .json_rpc(
            "AmazonSSM.GetParametersByPath",
            &json!({ "Path": prefix, "Recursive": true, "WithDecryption": true }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let rec_params = rec["Parameters"].as_array().unwrap();
    assert_eq!(rec_params.len(), 3);
    assert!(
        rec_params
            .iter()
            .any(|p| p["Name"] == p_sub && p["Value"] == "gamma-secret")
    );

    // GetParameters batch with one invalid name
    let (st, batch) = srv
        .json_rpc(
            "AmazonSSM.GetParameters",
            &json!({ "Names": [p_a, format!("{prefix}/missing")] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(batch["Parameters"].as_array().unwrap().len(), 1);
    assert_eq!(batch["InvalidParameters"].as_array().unwrap().len(), 1);

    // GetParameterHistory sees 2 versions
    let (st, hist) = srv
        .json_rpc("AmazonSSM.GetParameterHistory", &json!({ "Name": p_a }))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hist["Parameters"].as_array().unwrap().len(), 2);

    // LabelParameterVersion on version 1, then fetch via `:stable`
    let (st, _) = srv
        .json_rpc(
            "AmazonSSM.LabelParameterVersion",
            &json!({ "Name": p_a, "ParameterVersion": 1, "Labels": ["stable"] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, labeled) = srv
        .json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": format!("{p_a}:stable") }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(labeled["Parameter"]["Value"], "alpha-v1");
}

#[tokio::test]
async fn e2e_100_secretsmanager_batch_get_random_password_tags_and_describe() {
    let srv = TestServer::spawn().await;

    // GetRandomPassword
    let (st, pwd) = srv
        .json_rpc(
            "secretsmanager.GetRandomPassword",
            &json!({ "PasswordLength": 24, "ExcludePunctuation": true }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(pwd["RandomPassword"].as_str().unwrap().len(), 24);

    let s1 = format!("app/{}", uid("s1"));
    let s2 = format!("app/{}", uid("s2"));
    for (name, val) in [(&s1, "secret-one"), (&s2, "secret-two")] {
        let (st, _) = srv
            .json_rpc(
                "secretsmanager.CreateSecret",
                &json!({ "Name": name, "SecretString": val }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    // TagResource + DescribeSecret
    let (st, _) = srv
        .json_rpc(
            "secretsmanager.TagResource",
            &json!({
                "SecretId": s1,
                "Tags": [{ "Key": "owner", "Value": "secops" }]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, desc) = srv
        .json_rpc("secretsmanager.DescribeSecret", &json!({ "SecretId": s1 }))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        desc["Tags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["Key"] == "owner" && t["Value"] == "secops")
    );

    // ListSecrets + BatchGetSecretValue
    let (st, listed) = srv.json_rpc("secretsmanager.ListSecrets", &json!({})).await;
    assert_eq!(st, StatusCode::OK);
    assert!(listed["SecretList"].as_array().unwrap().len() >= 2);

    let (st, batch) = srv
        .json_rpc(
            "secretsmanager.BatchGetSecretValue",
            &json!({ "SecretIdList": [s1, s2] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let vals = batch["SecretValues"].as_array().unwrap();
    assert_eq!(vals.len(), 2);
    assert!(vals.iter().any(|v| v["SecretString"] == "secret-one"));
    assert!(vals.iter().any(|v| v["SecretString"] == "secret-two"));
}

#[tokio::test]
async fn e2e_101_iam_user_group_policy_access_key_and_sts_get_caller_identity() {
    let srv = TestServer::spawn().await;
    let user = uid("devuser");
    let group = uid("devs");
    let pol_name = uid("readpol");

    let (st, xml) = srv
        .form_rpc(
            "iam",
            &format!("Action=CreateUser&Version=2010-05-08&UserName={user}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "CreateUser failed: {xml}");

    let (st, xml) = srv
        .form_rpc(
            "iam",
            &format!("Action=CreateGroup&Version=2010-05-08&GroupName={group}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "CreateGroup failed: {xml}");

    let (st, xml) = srv
        .form_rpc(
            "iam",
            &format!("Action=AddUserToGroup&Version=2010-05-08&GroupName={group}&UserName={user}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "AddUserToGroup failed: {xml}");

    let doc = "%7B%22Version%22%3A%222012-10-17%22%2C%22Statement%22%3A%5B%7B%22Effect%22%3A%\
               22Allow%22%2C%22Action%22%3A%22s3%3AGetObject%22%2C%22Resource%22%3A%22*%22%7D%5D%\
               7D";
    let (st, pol_xml) = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=CreatePolicy&Version=2010-05-08&PolicyName={pol_name}&PolicyDocument={doc}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "CreatePolicy failed: {pol_xml}");
    let pol_arn = pol_xml
        .split("<Arn>")
        .nth(1)
        .unwrap()
        .split("</Arn>")
        .next()
        .unwrap()
        .to_owned();

    let (st, xml) = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=AttachUserPolicy&Version=2010-05-08&UserName={user}&PolicyArn={pol_arn}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "AttachUserPolicy failed: {xml}");

    let (st, ak_xml) = srv
        .form_rpc(
            "iam",
            &format!("Action=CreateAccessKey&Version=2010-05-08&UserName={user}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "CreateAccessKey failed: {ak_xml}");
    assert!(ak_xml.contains("<AccessKeyId>"));

    let (st, list_xml) = srv
        .form_rpc("iam", "Action=ListUsers&Version=2010-05-08")
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(list_xml.contains(&user));

    // STS GetCallerIdentity
    let (st, sts_xml) = srv
        .form_rpc("sts", "Action=GetCallerIdentity&Version=2011-06-15")
        .await;
    assert_eq!(st, StatusCode::OK, "GetCallerIdentity failed: {sts_xml}");
    assert!(sts_xml.contains("<Account>000000000000</Account>"));
}

#[tokio::test]
async fn e2e_102_iam_enforce_mode_blocks_explicit_deny_and_allows_permitted() {
    // Boot server in strict IAM enforce mode
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;

    // Install policy via `/_rustack/iam/policies` allowing ListTables and explicitly denying
    // CreateTable
    let (st_pol, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/iam/policies",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": "strict-ddb-policy",
                    "document": {
                        "Version": "2012-10-17",
                        "Statement": [
                            {
                                "Effect": "Allow",
                                "Action": ["dynamodb:ListTables"],
                                "Resource": "*"
                            },
                            {
                                "Effect": "Deny",
                                "Action": ["dynamodb:CreateTable"],
                                "Resource": "*"
                            }
                        ]
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert!(
        st_pol.is_success(),
        "installing IAM policy via /_rustack/iam/policies failed: {st_pol}"
    );

    let auth_hdr = "AWS4-HMAC-SHA256 \
                    Credential=AKIA_RESTRICTED_USER/20260101/us-east-1/dynamodb/aws4_request, \
                    SignedHeaders=host, Signature=00";

    // Permitted action (dynamodb:ListTables) -> 200 OK
    let (st_allow, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.ListTables"),
                ("content-type", "application/x-amz-json-1.0"),
                ("authorization", auth_hdr),
            ],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st_allow, StatusCode::OK, "allowed action must succeed");

    // Explicitly denied action (dynamodb:CreateTable) -> 400 AccessDeniedException in enforce mode
    let (st_deny, body_deny) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.CreateTable"),
                ("content-type", "application/x-amz-json-1.0"),
                ("authorization", auth_hdr),
            ],
            Some(Bytes::from(
                json!({
                    "TableName": uid("blocked"),
                    "BillingMode": "PAY_PER_REQUEST",
                    "AttributeDefinitions": [{"AttributeName": "pk", "AttributeType": "S"}],
                    "KeySchema": [{"AttributeName": "pk", "KeyType": "HASH"}]
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(
        st_deny,
        StatusCode::BAD_REQUEST,
        "explicitly denied DynamoDB action must return 400 AccessDeniedException in enforce mode"
    );
    assert!(
        String::from_utf8_lossy(&body_deny).contains("AccessDeniedException"),
        "expected AccessDeniedException body, got: {}",
        String::from_utf8_lossy(&body_deny)
    );
}
