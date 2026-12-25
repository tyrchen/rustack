//! Suite 10: API Gateway v2 JWT Authorizers (Cognito RS256 Matrix, Scopes,
//! SimClock Expiry), Lambda Request Authorizer, HTTP_PROXY, AWS_PROXY v2.0
//! Payloads & WebSocket APIs + `@connections` Management API
//! (21 tests: e2e_1114..e2e_1134).

use std::net::TcpListener;

use aws_sdk_lambda::{
    primitives::Blob,
    types::{Environment, FunctionCode, Runtime},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::harness::{TestServer, minimal_lambda_zip, spawn_mock_http_server, uid};

async fn apigw_req(
    srv: &TestServer,
    method: Method,
    path: &str,
    payload: Option<&Value>,
) -> (StatusCode, Value) {
    srv.rest_json("apigateway", method, path, payload).await
}

async fn make_dev_lambda(lambda: &aws_sdk_lambda::Client, dev_url: &str, prefix: &str) -> String {
    lambda
        .create_function()
        .function_name(uid(prefix))
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/apigw")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .environment(
            Environment::builder()
                .variables("RUSTACK_DEV_ENDPOINT", dev_url)
                .build(),
        )
        .send()
        .await
        .unwrap()
        .function_arn()
        .unwrap()
        .to_owned()
}

async fn create_cognito_tokens(
    srv: &TestServer,
    username: &str,
) -> (String, String, String, String) {
    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("pool") }),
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
            &json!({
                "ClientId": client_id,
                "Username": username,
                "Password": "Password1!",
                "UserAttributes": [
                    { "Name": "email", "Value": format!("{username}@acme.test") }
                ]
            }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminConfirmSignUp",
            &json!({ "UserPoolId": pool_id, "Username": username }),
        )
        .await;
    let (_, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": username, "PASSWORD": "Password1!" }
            }),
        )
        .await;
    let id_token = auth["AuthenticationResult"]["IdToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let access_token = auth["AuthenticationResult"]["AccessToken"]
        .as_str()
        .unwrap()
        .to_owned();
    (pool_id, client_id, id_token, access_token)
}

async fn setup_jwt_route(
    srv: &TestServer,
    issuer: &str,
    audience: &[&str],
    scopes: &[&str],
    integration_body: Value,
    identity_source: &str,
) -> String {
    let (_, api) = apigw_req(
        srv,
        Method::POST,
        "/v2/apis",
        Some(&json!({ "name": uid("jwt-api"), "protocolType": "HTTP" })),
    )
    .await;
    let api_id = api["apiId"].as_str().unwrap().to_owned();
    let (_, int) = apigw_req(
        srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/integrations"),
        Some(&integration_body),
    )
    .await;
    let int_id = int["integrationId"].as_str().unwrap().to_owned();
    let (_, auth) = apigw_req(
        srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/authorizers"),
        Some(&json!({
            "name": "jwt-auth",
            "authorizerType": "JWT",
            "identitySource": [identity_source],
            "jwtConfiguration": { "issuer": issuer, "audience": audience }
        })),
    )
    .await;
    let auth_id = auth["authorizerId"].as_str().unwrap().to_owned();
    let _ = apigw_req(
        srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/routes"),
        Some(&json!({
            "routeKey": "GET /protected",
            "authorizationType": "JWT",
            "authorizerId": auth_id,
            "authorizationScopes": scopes,
            "target": format!("integrations/{int_id}")
        })),
    )
    .await;
    let _ = apigw_req(
        srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/stages"),
        Some(&json!({ "stageName": "prod" })),
    )
    .await;
    api_id
}

#[tokio::test]
async fn e2e_1114_apigw_jwt_auth_valid_cognito_rs256_token_200_with_claims() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let (pool_id, client_id, id_token, _) = create_cognito_tokens(&srv, "jwt-ok").await;

    let (dev_url, _cap, _task) = spawn_mock_http_server(|req| {
        (
            200,
            vec![],
            json!({ "statusCode": 200, "body": req.body }).to_string(),
        )
    })
    .await;
    let fn_arn = make_dev_lambda(&lambda, &dev_url, "jwt-claims-fn").await;

    let issuer = format!("{}/{pool_id}", srv.endpoint);
    let api_id = setup_jwt_route(
        &srv,
        &issuer,
        &[&client_id],
        &[],
        json!({
            "integrationType": "AWS_PROXY",
            "integrationUri": fn_arn,
            "payloadFormatVersion": "2.0"
        }),
        "$request.header.Authorization",
    )
    .await;

    let (st, bytes) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/protected"),
            &[("authorization", &format!("Bearer {id_token}"))],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let ev: Value = serde_json::from_slice(&bytes).unwrap();
    let claims = &ev["requestContext"]["authorizer"]["jwt"]["claims"];
    assert_eq!(claims["email"], "jwt-ok@acme.test");
    assert!(claims["sub"].is_string());
}

#[tokio::test]
async fn e2e_1115_apigw_jwt_auth_missing_authorization_header_401() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id, _, _) = create_cognito_tokens(&srv, "jwt-miss").await;
    let issuer = format!("{}/{pool_id}", srv.endpoint);
    let api_id = setup_jwt_route(
        &srv,
        &issuer,
        &[&client_id],
        &[],
        json!({ "integrationType": "MOCK" }),
        "$request.header.Authorization",
    )
    .await;

    let (st, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/protected"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn e2e_1116_apigw_jwt_auth_malformed_token_and_tampered_signature_401() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id, id_token, _) = create_cognito_tokens(&srv, "jwt-bad").await;
    let issuer = format!("{}/{pool_id}", srv.endpoint);
    let api_id = setup_jwt_route(
        &srv,
        &issuer,
        &[&client_id],
        &[],
        json!({ "integrationType": "MOCK" }),
        "$request.header.Authorization",
    )
    .await;

    let mut tampered = id_token.clone();
    let last = tampered.pop().unwrap();
    tampered.push(if last == 'A' { 'B' } else { 'A' });

    for bad in ["not-a-jwt", "only.two", "a.b.c.d", &tampered] {
        let (st, _) = srv
            .raw_http(
                Method::GET,
                &format!("/_aws/execute-api/{api_id}/prod/protected"),
                &[("authorization", &format!("Bearer {bad}"))],
                None,
            )
            .await
            .unwrap();
        assert_eq!(st, StatusCode::UNAUTHORIZED, "token={bad}");
    }
}

#[tokio::test]
async fn e2e_1117_apigw_jwt_auth_wrong_issuer_401() {
    let srv = TestServer::spawn().await;
    let (_pool_id, client_id, id_token, _) = create_cognito_tokens(&srv, "jwt-iss").await;
    let api_id = setup_jwt_route(
        &srv,
        "https://different-issuer.example.test/pool-x",
        &[&client_id],
        &[],
        json!({ "integrationType": "MOCK" }),
        "$request.header.Authorization",
    )
    .await;

    let (st, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/protected"),
            &[("authorization", &format!("Bearer {id_token}"))],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn e2e_1118_apigw_jwt_auth_wrong_audience_401() {
    let srv = TestServer::spawn().await;
    let (pool_id, _client_id, id_token, _) = create_cognito_tokens(&srv, "jwt-aud").await;
    let issuer = format!("{}/{pool_id}", srv.endpoint);
    let api_id = setup_jwt_route(
        &srv,
        &issuer,
        &["different-client-id"],
        &[],
        json!({ "integrationType": "MOCK" }),
        "$request.header.Authorization",
    )
    .await;

    let (st, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/protected"),
            &[("authorization", &format!("Bearer {id_token}"))],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn e2e_1119_apigw_jwt_auth_expired_token_via_simclock_401() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id, id_token, _) = create_cognito_tokens(&srv, "jwt-exp").await;
    let issuer = format!("{}/{pool_id}", srv.endpoint);
    let api_id = setup_jwt_route(
        &srv,
        &issuer,
        &[&client_id],
        &[],
        json!({ "integrationType": "MOCK" }),
        "$request.header.Authorization",
    )
    .await;

    let path = format!("/_aws/execute-api/{api_id}/prod/protected");
    let hdr = format!("Bearer {id_token}");

    let (st_ok, _) = srv
        .raw_http(Method::GET, &path, &[("authorization", &hdr)], None)
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);

    // Advance SimClock by 2 hours past the 1-hour JWT expiration.
    let _ = srv.advance_clock(7200, false).await;

    let (st_exp, _) = srv
        .raw_http(Method::GET, &path, &[("authorization", &hdr)], None)
        .await
        .unwrap();
    assert_eq!(st_exp, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn e2e_1120_apigw_jwt_auth_required_scope_present_200_vs_missing_403() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id, _, access_token) = create_cognito_tokens(&srv, "jwt-scp").await;
    let issuer = format!("{}/{pool_id}", srv.endpoint);

    // Cognito access token carries `aws.cognito.signin.user.admin openid email profile`.
    let api_ok = setup_jwt_route(
        &srv,
        &issuer,
        &[&client_id],
        &["aws.cognito.signin.user.admin"],
        json!({ "integrationType": "MOCK" }),
        "$request.header.Authorization",
    )
    .await;
    let (st_ok, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_ok}/prod/protected"),
            &[("authorization", &format!("Bearer {access_token}"))],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);

    let api_deny = setup_jwt_route(
        &srv,
        &issuer,
        &[&client_id],
        &["billing:write"],
        json!({ "integrationType": "MOCK" }),
        "$request.header.Authorization",
    )
    .await;
    let (st_403, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_deny}/prod/protected"),
            &[("authorization", &format!("Bearer {access_token}"))],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_403, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn e2e_1121_apigw_jwt_auth_multiple_scopes_any_match_200() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id, _, access_token) = create_cognito_tokens(&srv, "jwt-mscp").await;
    let issuer = format!("{}/{pool_id}", srv.endpoint);

    let api_any = setup_jwt_route(
        &srv,
        &issuer,
        &[&client_id],
        &["billing:write", "openid"],
        json!({ "integrationType": "MOCK" }),
        "$request.header.Authorization",
    )
    .await;
    let (st_ok, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_any}/prod/protected"),
            &[("authorization", &format!("Bearer {access_token}"))],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);

    let api_none = setup_jwt_route(
        &srv,
        &issuer,
        &[&client_id],
        &["scope:a", "scope:b"],
        json!({ "integrationType": "MOCK" }),
        "$request.header.Authorization",
    )
    .await;
    let (st_403, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_none}/prod/protected"),
            &[("authorization", &format!("Bearer {access_token}"))],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_403, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn e2e_1122_apigw_authorizer_crud_create_get_list_update_delete() {
    let srv = TestServer::spawn().await;
    let (_, api) = apigw_req(
        &srv,
        Method::POST,
        "/v2/apis",
        Some(&json!({ "name": uid("acrud"), "protocolType": "HTTP" })),
    )
    .await;
    let api_id = api["apiId"].as_str().unwrap();

    let (st, created) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/authorizers"),
        Some(&json!({
            "name": "auth-v1",
            "authorizerType": "JWT",
            "identitySource": ["$request.header.Authorization"],
            "jwtConfiguration": { "issuer": "https://iss.test", "audience": ["c1"] }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let aid = created["authorizerId"].as_str().unwrap().to_owned();

    let (st_g, got) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/authorizers/{aid}"),
        None,
    )
    .await;
    assert_eq!(st_g, StatusCode::OK);
    assert_eq!(got["name"], "auth-v1");

    let (_, listed) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/authorizers"),
        None,
    )
    .await;
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);

    let (st_u, upd) = apigw_req(
        &srv,
        Method::PATCH,
        &format!("/v2/apis/{api_id}/authorizers/{aid}"),
        Some(&json!({
            "name": "auth-v2",
            "jwtConfiguration": { "issuer": "https://iss.test", "audience": ["c1", "c2"] }
        })),
    )
    .await;
    assert_eq!(st_u, StatusCode::OK);
    assert_eq!(upd["name"], "auth-v2");
    assert_eq!(
        upd["jwtConfiguration"]["audience"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let (st_d, _) = apigw_req(
        &srv,
        Method::DELETE,
        &format!("/v2/apis/{api_id}/authorizers/{aid}"),
        None,
    )
    .await;
    assert_eq!(st_d, StatusCode::NO_CONTENT);

    let (st_gone, _) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/authorizers/{aid}"),
        None,
    )
    .await;
    assert_eq!(st_gone, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1123_apigw_lambda_request_authorizer_simple_response_allow_and_deny() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();

    let (auth_url, _cap1, _t1) = spawn_mock_http_server(|req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        let tok = ev["identitySource"][0].as_str().unwrap_or("");
        let resp = if tok == "secret-ok" {
            json!({ "isAuthorized": true, "context": { "role": "admin" } })
        } else {
            json!({ "isAuthorized": false })
        };
        (200, vec![], resp.to_string())
    })
    .await;
    let auth_fn = make_dev_lambda(&lambda, &auth_url, "req-auth-fn").await;

    let (app_url, _cap2, _t2) = spawn_mock_http_server(|req| {
        (
            200,
            vec![],
            json!({ "statusCode": 200, "body": req.body }).to_string(),
        )
    })
    .await;
    let app_fn = make_dev_lambda(&lambda, &app_url, "req-app-fn").await;

    let (_, api) = apigw_req(
        &srv,
        Method::POST,
        "/v2/apis",
        Some(&json!({ "name": uid("lauth"), "protocolType": "HTTP" })),
    )
    .await;
    let api_id = api["apiId"].as_str().unwrap();
    let (_, int) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/integrations"),
        Some(&json!({
            "integrationType": "AWS_PROXY",
            "integrationUri": app_fn,
            "payloadFormatVersion": "2.0"
        })),
    )
    .await;
    let (_, auth) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/authorizers"),
        Some(&json!({
            "name": "custom-lambda",
            "authorizerType": "REQUEST",
            "authorizerUri": auth_fn,
            "authorizerPayloadFormatVersion": "2.0",
            "enableSimpleResponses": true,
            "identitySource": ["$request.header.Authorization"]
        })),
    )
    .await;
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/routes"),
        Some(&json!({
            "routeKey": "GET /admin",
            "authorizationType": "CUSTOM",
            "authorizerId": auth["authorizerId"],
            "target": format!("integrations/{}", int["integrationId"].as_str().unwrap())
        })),
    )
    .await;
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/stages"),
        Some(&json!({ "stageName": "prod" })),
    )
    .await;

    let path = format!("/_aws/execute-api/{api_id}/prod/admin");
    let (st_none, _) = srv.raw_http(Method::GET, &path, &[], None).await.unwrap();
    assert_eq!(st_none, StatusCode::UNAUTHORIZED);

    let (st_bad, _) = srv
        .raw_http(Method::GET, &path, &[("authorization", "wrong")], None)
        .await
        .unwrap();
    assert_eq!(st_bad, StatusCode::FORBIDDEN);

    let (st_ok, bytes) = srv
        .raw_http(Method::GET, &path, &[("authorization", "secret-ok")], None)
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);
    let ev: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        ev["requestContext"]["authorizer"]["lambda"]["role"],
        "admin"
    );
}

#[tokio::test]
async fn e2e_1124_apigw_http_proxy_forwards_method_path_headers_and_body() {
    let srv = TestServer::spawn().await;
    let (upstream_url, captured, _task) = spawn_mock_http_server(|req| {
        (
            201,
            vec![("x-upstream-ack".to_owned(), "yes".to_owned())],
            json!({ "receivedPath": req.path, "echoBody": req.body }).to_string(),
        )
    })
    .await;

    let (_, api) = apigw_req(
        &srv,
        Method::POST,
        "/v2/apis",
        Some(&json!({ "name": uid("hp-api"), "protocolType": "HTTP" })),
    )
    .await;
    let api_id = api["apiId"].as_str().unwrap();
    let (_, int) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/integrations"),
        Some(&json!({
            "integrationType": "HTTP_PROXY",
            "integrationMethod": "ANY",
            "integrationUri": upstream_url,
            "payloadFormatVersion": "1.0"
        })),
    )
    .await;
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/routes"),
        Some(&json!({
            "routeKey": "POST /orders/new",
            "target": format!("integrations/{}", int["integrationId"].as_str().unwrap())
        })),
    )
    .await;
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/stages"),
        Some(&json!({ "stageName": "prod" })),
    )
    .await;

    let payload = r#"{"sku":"widget","qty":3}"#;
    let (st, hdrs, body) = srv
        .raw_http_with_headers(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/prod/orders/new"),
            &[
                ("x-client-tag", "cli-1"),
                ("content-type", "application/json"),
            ],
            Some(Bytes::from(payload)),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(hdrs.get("x-upstream-ack").unwrap(), "yes");
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["receivedPath"], "/orders/new");
    assert_eq!(v["echoBody"], payload);

    let cap = captured.lock().await;
    assert_eq!(cap.len(), 1);
    assert!(
        cap[0]
            .headers
            .iter()
            .any(|(k, v)| k == "x-client-tag" && v == "cli-1")
    );
}

#[tokio::test]
async fn e2e_1125_apigw_http_proxy_upstream_404_and_unreachable_502() {
    let srv = TestServer::spawn().await;
    let (upstream_404, _cap, _task) =
        spawn_mock_http_server(|_| (404, vec![], r#"{"error":"item missing"}"#.to_owned())).await;

    // Grab and immediately drop a port so connecting to it reliably fails.
    let dead_port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();

    let (_, api) = apigw_req(
        &srv,
        Method::POST,
        "/v2/apis",
        Some(&json!({ "name": uid("hp-err"), "protocolType": "HTTP" })),
    )
    .await;
    let api_id = api["apiId"].as_str().unwrap();

    for (rk, uri) in [
        ("GET /notfound", upstream_404),
        ("GET /down", format!("http://127.0.0.1:{dead_port}")),
    ] {
        let (_, int) = apigw_req(
            &srv,
            Method::POST,
            &format!("/v2/apis/{api_id}/integrations"),
            Some(&json!({
                "integrationType": "HTTP_PROXY",
                "integrationMethod": "GET",
                "integrationUri": uri,
                "timeoutInMillis": 2000
            })),
        )
        .await;
        let _ = apigw_req(
            &srv,
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            Some(&json!({
                "routeKey": rk,
                "target": format!("integrations/{}", int["integrationId"].as_str().unwrap())
            })),
        )
        .await;
    }
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/stages"),
        Some(&json!({ "stageName": "prod" })),
    )
    .await;

    let (st_404, body_404) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/notfound"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_404, StatusCode::NOT_FOUND);
    assert!(String::from_utf8_lossy(&body_404).contains("item missing"));

    let (st_down, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/down"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_down, StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn e2e_1126_apigw_http_proxy_preserves_redirect_without_following() {
    let srv = TestServer::spawn().await;
    let (upstream, _cap, _task) = spawn_mock_http_server(|_| {
        (
            302,
            vec![(
                "location".to_owned(),
                "https://elsewhere.test/login".to_owned(),
            )],
            "redirecting".to_owned(),
        )
    })
    .await;

    let (_, api) = apigw_req(
        &srv,
        Method::POST,
        "/v2/apis",
        Some(&json!({ "name": uid("hp-302"), "protocolType": "HTTP" })),
    )
    .await;
    let api_id = api["apiId"].as_str().unwrap();
    let (_, int) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/integrations"),
        Some(&json!({
            "integrationType": "HTTP_PROXY",
            "integrationMethod": "GET",
            "integrationUri": upstream
        })),
    )
    .await;
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/routes"),
        Some(&json!({
            "routeKey": "GET /go",
            "target": format!("integrations/{}", int["integrationId"].as_str().unwrap())
        })),
    )
    .await;
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/stages"),
        Some(&json!({ "stageName": "prod" })),
    )
    .await;

    let (st, hdrs, _) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/go"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::FOUND);
    assert_eq!(
        hdrs.get("location").unwrap(),
        "https://elsewhere.test/login"
    );
}

#[tokio::test]
async fn e2e_1127_apigw_lambda_proxy_v2_event_full_structure() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let (dev_url, _cap, _task) = spawn_mock_http_server(|req| {
        (
            200,
            vec![],
            json!({ "statusCode": 200, "body": req.body }).to_string(),
        )
    })
    .await;
    let fn_arn = make_dev_lambda(&lambda, &dev_url, "v2ev-fn").await;

    let (_, api) = apigw_req(
        &srv,
        Method::POST,
        "/v2/apis",
        Some(&json!({ "name": uid("v2ev-api"), "protocolType": "HTTP" })),
    )
    .await;
    let api_id = api["apiId"].as_str().unwrap();
    let (_, int) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/integrations"),
        Some(&json!({
            "integrationType": "AWS_PROXY",
            "integrationUri": fn_arn,
            "payloadFormatVersion": "2.0"
        })),
    )
    .await;
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/routes"),
        Some(&json!({
            "routeKey": "POST /tenants/{tid}/items/{iid}",
            "target": format!("integrations/{}", int["integrationId"].as_str().unwrap())
        })),
    )
    .await;
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/stages"),
        Some(&json!({
            "stageName": "v2",
            "stageVariables": { "env": "canary" }
        })),
    )
    .await;

    let (st, bytes) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/v2/tenants/t7/items/i9?dry=true"),
            &[
                ("content-type", "application/json"),
                ("user-agent", "rustack-e2e"),
            ],
            Some(Bytes::from(r#"{"name":"bolt"}"#)),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let ev: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(ev["version"], "2.0");
    assert_eq!(ev["routeKey"], "POST /tenants/{tid}/items/{iid}");
    assert_eq!(ev["rawPath"], "/tenants/t7/items/i9");
    assert_eq!(ev["rawQueryString"], "dry=true");
    assert_eq!(ev["pathParameters"]["tid"], "t7");
    assert_eq!(ev["pathParameters"]["iid"], "i9");
    assert_eq!(ev["queryStringParameters"]["dry"], "true");
    assert_eq!(ev["stageVariables"]["env"], "canary");
    assert_eq!(ev["body"], r#"{"name":"bolt"}"#);
    assert_eq!(ev["isBase64Encoded"], false);

    let rc = &ev["requestContext"];
    assert_eq!(rc["apiId"], api_id);
    assert_eq!(rc["stage"], "v2");
    assert_eq!(rc["http"]["method"], "POST");
    assert_eq!(rc["http"]["path"], "/tenants/t7/items/i9");
    assert_eq!(rc["http"]["userAgent"], "rustack-e2e");
    assert!(rc["requestId"].is_string());
    assert!(rc["timeEpoch"].is_i64());
}

#[tokio::test]
async fn e2e_1128_apigw_lambda_proxy_custom_status_headers_cookies_and_base64() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let binary_payload: Vec<u8> = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    let b64_payload = B64.encode(&binary_payload);

    let (dev_url, _cap, _task) = spawn_mock_http_server(move |_| {
        let resp = json!({
            "statusCode": 201,
            "headers": {
                "content-type": "application/octet-stream",
                "x-custom-resp": "magic"
            },
            "cookies": ["sid=abc; HttpOnly", "theme=dark"],
            "body": b64_payload,
            "isBase64Encoded": true
        });
        (200, vec![], resp.to_string())
    })
    .await;
    let fn_arn = make_dev_lambda(&lambda, &dev_url, "b64resp-fn").await;

    let (_, api) = apigw_req(
        &srv,
        Method::POST,
        "/v2/apis",
        Some(&json!({ "name": uid("b64r"), "protocolType": "HTTP" })),
    )
    .await;
    let api_id = api["apiId"].as_str().unwrap();
    let (_, int) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/integrations"),
        Some(&json!({
            "integrationType": "AWS_PROXY",
            "integrationUri": fn_arn,
            "payloadFormatVersion": "2.0"
        })),
    )
    .await;
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/routes"),
        Some(&json!({
            "routeKey": "GET /bin",
            "target": format!("integrations/{}", int["integrationId"].as_str().unwrap())
        })),
    )
    .await;
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/stages"),
        Some(&json!({ "stageName": "prod" })),
    )
    .await;

    let (st, hdrs, body) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/bin"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(hdrs.get("x-custom-resp").unwrap(), "magic");
    let cookies: Vec<&str> = hdrs
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    assert_eq!(cookies, vec!["sid=abc; HttpOnly", "theme=dark"]);
    assert_eq!(body.as_ref(), binary_payload.as_slice());
}

#[tokio::test]
async fn e2e_1129_apigw_lambda_proxy_binary_request_body_base64_encoded() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let (dev_url, _cap, _task) = spawn_mock_http_server(|req| {
        (
            200,
            vec![],
            json!({ "statusCode": 200, "body": req.body }).to_string(),
        )
    })
    .await;
    let fn_arn = make_dev_lambda(&lambda, &dev_url, "binreq-fn").await;

    let (_, api) = apigw_req(
        &srv,
        Method::POST,
        "/v2/apis",
        Some(&json!({ "name": uid("binreq"), "protocolType": "HTTP" })),
    )
    .await;
    let api_id = api["apiId"].as_str().unwrap();
    let (_, int) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/integrations"),
        Some(&json!({
            "integrationType": "AWS_PROXY",
            "integrationUri": fn_arn,
            "payloadFormatVersion": "2.0"
        })),
    )
    .await;
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/routes"),
        Some(&json!({
            "routeKey": "POST /upload",
            "target": format!("integrations/{}", int["integrationId"].as_str().unwrap())
        })),
    )
    .await;
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/stages"),
        Some(&json!({ "stageName": "prod" })),
    )
    .await;

    let raw = vec![0x00, 0x01, 0xFF, 0xFE, 0x42];
    let (st, bytes) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/prod/upload"),
            &[("content-type", "application/octet-stream")],
            Some(Bytes::from(raw.clone())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let ev: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(ev["isBase64Encoded"], true);
    let decoded = B64.decode(ev["body"].as_str().unwrap()).unwrap();
    assert_eq!(decoded, raw);
}

#[tokio::test]
async fn e2e_1130_apigw_websocket_api_create_route_response_crud() {
    let srv = TestServer::spawn().await;
    let (st, api) = apigw_req(
        &srv,
        Method::POST,
        "/v2/apis",
        Some(&json!({
            "name": uid("ws-crud"),
            "protocolType": "WEBSOCKET",
            "routeSelectionExpression": "$request.body.action"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let api_id = api["apiId"].as_str().unwrap();
    assert_eq!(api["protocolType"], "WEBSOCKET");
    assert_eq!(api["routeSelectionExpression"], "$request.body.action");

    let (_, rt) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/routes"),
        Some(&json!({ "routeKey": "chat" })),
    )
    .await;
    let rt_id = rt["routeId"].as_str().unwrap();

    let (st_rr, rr) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/routes/{rt_id}/routeresponses"),
        Some(&json!({ "routeResponseKey": "$default" })),
    )
    .await;
    assert_eq!(st_rr, StatusCode::CREATED);
    let rr_id = rr["routeResponseId"].as_str().unwrap();

    let (st_g, got) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/routes/{rt_id}/routeresponses/{rr_id}"),
        None,
    )
    .await;
    assert_eq!(st_g, StatusCode::OK);
    assert_eq!(got["routeResponseKey"], "$default");

    let (_, listed) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/routes/{rt_id}/routeresponses"),
        None,
    )
    .await;
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);

    let (st_d, _) = apigw_req(
        &srv,
        Method::DELETE,
        &format!("/v2/apis/{api_id}/routes/{rt_id}/routeresponses/{rr_id}"),
        None,
    )
    .await;
    assert_eq!(st_d, StatusCode::NO_CONTENT);

    let (st_gone, _) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/routes/{rt_id}/routeresponses/{rr_id}"),
        None,
    )
    .await;
    assert_eq!(st_gone, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1131_apigw_websocket_connect_message_custom_action_and_default() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let (dev_url, _cap, _task) = spawn_mock_http_server(|req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        let out = json!({
            "routeKey": ev["routeKey"],
            "eventType": ev["requestContext"]["eventType"],
            "connectionId": ev["requestContext"]["connectionId"]
        })
        .to_string();
        (
            200,
            vec![],
            json!({ "statusCode": 200, "body": out }).to_string(),
        )
    })
    .await;
    let fn_arn = make_dev_lambda(&lambda, &dev_url, "ws-rt-fn").await;

    let (_, api) = apigw_req(
        &srv,
        Method::POST,
        "/v2/apis",
        Some(&json!({
            "name": uid("ws-rt"),
            "protocolType": "WEBSOCKET",
            "routeSelectionExpression": "$request.body.action"
        })),
    )
    .await;
    let api_id = api["apiId"].as_str().unwrap();
    let (_, int) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/integrations"),
        Some(&json!({
            "integrationType": "AWS_PROXY",
            "integrationUri": fn_arn
        })),
    )
    .await;
    let target = format!("integrations/{}", int["integrationId"].as_str().unwrap());

    for rk in ["$connect", "$default", "chat"] {
        let _ = apigw_req(
            &srv,
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            Some(&json!({ "routeKey": rk, "target": target })),
        )
        .await;
    }
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/stages"),
        Some(&json!({ "stageName": "live" })),
    )
    .await;

    let ws_path = format!("/_aws/execute-api/{api_id}/live/");
    let (st_c, b_c) = srv
        .raw_http(
            Method::POST,
            &ws_path,
            &[
                ("x-rustack-ws-event", "connect"),
                ("x-rustack-connection-id", "c-10"),
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_c, StatusCode::OK);
    let v_c: Value = serde_json::from_slice(&b_c).unwrap();
    assert_eq!(v_c["routeKey"], "$connect");
    assert_eq!(v_c["eventType"], "CONNECT");
    assert_eq!(v_c["connectionId"], "c-10");

    // Custom action "chat".
    let (st_m, b_m) = srv
        .raw_http(
            Method::POST,
            &ws_path,
            &[
                ("x-rustack-ws-event", "message"),
                ("x-rustack-connection-id", "c-10"),
            ],
            Some(Bytes::from(r#"{"action":"chat","text":"hello"}"#)),
        )
        .await
        .unwrap();
    assert_eq!(st_m, StatusCode::OK);
    let v_m: Value = serde_json::from_slice(&b_m).unwrap();
    assert_eq!(v_m["routeKey"], "chat");
    assert_eq!(v_m["eventType"], "MESSAGE");

    // Unknown action falls back to $default.
    let (st_d, b_d) = srv
        .raw_http(
            Method::POST,
            &ws_path,
            &[
                ("x-rustack-ws-event", "message"),
                ("x-rustack-connection-id", "c-10"),
            ],
            Some(Bytes::from(r#"{"action":"unmapped"}"#)),
        )
        .await
        .unwrap();
    assert_eq!(st_d, StatusCode::OK);
    let v_d: Value = serde_json::from_slice(&b_d).unwrap();
    assert_eq!(v_d["routeKey"], "$default");
}

#[tokio::test]
async fn e2e_1132_apigw_websocket_connections_post_get_delete_and_410_gone() {
    let srv = TestServer::spawn().await;
    let (_, api) = apigw_req(
        &srv,
        Method::POST,
        "/v2/apis",
        Some(&json!({
            "name": uid("ws-conn"),
            "protocolType": "WEBSOCKET",
            "routeSelectionExpression": "$request.body.action"
        })),
    )
    .await;
    let api_id = api["apiId"].as_str().unwrap();
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/stages"),
        Some(&json!({ "stageName": "live" })),
    )
    .await;

    let (st_c, _) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/live/"),
            &[
                ("x-rustack-ws-event", "connect"),
                ("x-rustack-connection-id", "conn-1"),
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_c, StatusCode::OK);

    let mgmt = format!("/_aws/execute-api/{api_id}/live/@connections/conn-1");
    for msg in [r#"{"seq":1}"#, r#"{"seq":2}"#] {
        let (st, _) = srv
            .raw_http(Method::POST, &mgmt, &[], Some(Bytes::from(msg)))
            .await
            .unwrap();
        assert_eq!(st, StatusCode::OK);
    }

    let (st_g, info_b) = srv.raw_http(Method::GET, &mgmt, &[], None).await.unwrap();
    assert_eq!(st_g, StatusCode::OK);
    let info: Value = serde_json::from_slice(&info_b).unwrap();
    assert!(info["connectedAt"].is_string());
    assert!(info["lastActiveAt"].is_string());
    assert_eq!(info["identity"]["sourceIp"], "127.0.0.1");
    assert_eq!(info["messages"][0], r#"{"seq":1}"#);
    assert_eq!(info["messages"][1], r#"{"seq":2}"#);

    let (st_d, _) = srv
        .raw_http(Method::DELETE, &mgmt, &[], None)
        .await
        .unwrap();
    assert_eq!(st_d, StatusCode::NO_CONTENT);

    // After disconnect, POST, GET, and DELETE all return 410 Gone.
    for m in [Method::POST, Method::GET, Method::DELETE] {
        let (st_gone, _) = srv.raw_http(m, &mgmt, &[], None).await.unwrap();
        assert_eq!(st_gone, StatusCode::GONE);
    }
}

#[tokio::test]
async fn e2e_1133_apigw_websocket_disconnect_event_invokes_lambda_and_removes_conn() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let (dev_url, captured, _task) = spawn_mock_http_server(|req| {
        (
            200,
            vec![],
            json!({ "statusCode": 200, "body": req.body }).to_string(),
        )
    })
    .await;
    let fn_arn = make_dev_lambda(&lambda, &dev_url, "ws-disc-fn").await;

    let (_, api) = apigw_req(
        &srv,
        Method::POST,
        "/v2/apis",
        Some(&json!({
            "name": uid("ws-disc"),
            "protocolType": "WEBSOCKET",
            "routeSelectionExpression": "$request.body.action"
        })),
    )
    .await;
    let api_id = api["apiId"].as_str().unwrap();
    let (_, int) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/integrations"),
        Some(&json!({ "integrationType": "AWS_PROXY", "integrationUri": fn_arn })),
    )
    .await;
    let target = format!("integrations/{}", int["integrationId"].as_str().unwrap());
    for rk in ["$connect", "$disconnect"] {
        let _ = apigw_req(
            &srv,
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            Some(&json!({ "routeKey": rk, "target": target })),
        )
        .await;
    }
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/stages"),
        Some(&json!({ "stageName": "live" })),
    )
    .await;

    let ws_path = format!("/_aws/execute-api/{api_id}/live/");
    let mgmt = format!("/_aws/execute-api/{api_id}/live/@connections/conn-2");

    let (st_c, _) = srv
        .raw_http(
            Method::POST,
            &ws_path,
            &[
                ("x-rustack-ws-event", "connect"),
                ("x-rustack-connection-id", "conn-2"),
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_c, StatusCode::OK);

    let (st_get1, _) = srv.raw_http(Method::GET, &mgmt, &[], None).await.unwrap();
    assert_eq!(st_get1, StatusCode::OK);

    let (st_disc, disc_b) = srv
        .raw_http(
            Method::POST,
            &ws_path,
            &[
                ("x-rustack-ws-event", "disconnect"),
                ("x-rustack-connection-id", "conn-2"),
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_disc, StatusCode::OK);
    let ev: Value = serde_json::from_slice(&disc_b).unwrap();
    assert_eq!(ev["routeKey"], "$disconnect");
    assert_eq!(ev["requestContext"]["eventType"], "DISCONNECT");
    assert_eq!(captured.lock().await.len(), 2);

    let (st_get2, _) = srv.raw_http(Method::GET, &mgmt, &[], None).await.unwrap();
    assert_eq!(st_get2, StatusCode::GONE);
}

#[tokio::test]
async fn e2e_1134_apigw_jwt_auth_custom_identity_source_header() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id, id_token, _) = create_cognito_tokens(&srv, "jwt-hdr").await;
    let issuer = format!("{}/{pool_id}", srv.endpoint);
    let api_id = setup_jwt_route(
        &srv,
        &issuer,
        &[&client_id],
        &[],
        json!({ "integrationType": "MOCK" }),
        "$request.header.X-Api-Token",
    )
    .await;

    let path = format!("/_aws/execute-api/{api_id}/prod/protected");
    // Passing in Authorization instead of X-Api-Token returns 401.
    let (st_wrong_hdr, _) = srv
        .raw_http(
            Method::GET,
            &path,
            &[("authorization", &format!("Bearer {id_token}"))],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_wrong_hdr, StatusCode::UNAUTHORIZED);

    // Passing in X-Api-Token succeeds with 200.
    let (st_ok, _) = srv
        .raw_http(Method::GET, &path, &[("x-api-token", &id_token)], None)
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);
}
