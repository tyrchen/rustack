//! Suite 27: Cognito Multi-Client/JWKS Kid/OIDC/Concurrency + API Gateway v2 Multi-Level
//! Path Params, URL Decoding, Non-JSON & 204 Proxy, Authorizer Context, CRUD & WebSocket Multi-Conn
//! (18 tests: e2e_343..e2e_360).

use aws_sdk_lambda::{
    primitives::Blob,
    types::{Environment, FunctionCode, Runtime},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64URL};
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};

use super::harness::{TestServer, minimal_lambda_zip, spawn_mock_http_server, uid};

async fn make_fn(lambda: &aws_sdk_lambda::Client, dev_url: &str, pfx: &str) -> String {
    lambda
        .create_function()
        .function_name(uid(pfx))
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

async fn make_http_api(srv: &TestServer, name: &str) -> String {
    let (st, b) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": name, "protocolType": "HTTP" }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    serde_json::from_slice::<Value>(&b).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn e2e_343_cognito_multi_client_same_pool_distinct_audience_claims() {
    let srv = TestServer::spawn().await;
    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("mc") }),
        )
        .await;
    let pool_id = pool["UserPool"]["Id"].as_str().unwrap().to_owned();
    let (_, c1) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pool_id, "ClientName": "web" }),
        )
        .await;
    let (_, c2) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pool_id, "ClientName": "ios" }),
        )
        .await;
    let cid1 = c1["UserPoolClient"]["ClientId"]
        .as_str()
        .unwrap()
        .to_owned();
    let cid2 = c2["UserPoolClient"]["ClientId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(cid1, cid2);

    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.SignUp",
            &json!({ "ClientId": cid1, "Username": "u", "Password": "Password1!" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminConfirmSignUp",
            &json!({ "UserPoolId": pool_id, "Username": "u" }),
        )
        .await;

    let (_, a1) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": cid1,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "u", "PASSWORD": "Password1!" }
            }),
        )
        .await;
    let (_, a2) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": cid2,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "u", "PASSWORD": "Password1!" }
            }),
        )
        .await;

    let decode_aud = |tok: &str| -> String {
        let seg = tok.split('.').nth(1).unwrap();
        let bytes = B64URL.decode(seg).unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()["aud"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(
        decode_aud(a1["AuthenticationResult"]["IdToken"].as_str().unwrap()),
        cid1
    );
    assert_eq!(
        decode_aud(a2["AuthenticationResult"]["IdToken"].as_str().unwrap()),
        cid2
    );
}

#[tokio::test]
async fn e2e_344_cognito_jwt_header_kid_matches_jwks_endpoint() {
    let srv = TestServer::spawn().await;
    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("kid") }),
        )
        .await;
    let pool_id = pool["UserPool"]["Id"].as_str().unwrap().to_owned();
    let (_, c) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pool_id, "ClientName": "app" }),
        )
        .await;
    let cid = c["UserPoolClient"]["ClientId"].as_str().unwrap().to_owned();
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.SignUp",
            &json!({ "ClientId": cid, "Username": "kiduser", "Password": "Password1!" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminConfirmSignUp",
            &json!({ "UserPoolId": pool_id, "Username": "kiduser" }),
        )
        .await;
    let (_, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": cid,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "kiduser", "PASSWORD": "Password1!" }
            }),
        )
        .await;
    let id_tok = auth["AuthenticationResult"]["IdToken"].as_str().unwrap();
    let hdr_bytes = B64URL.decode(id_tok.split('.').next().unwrap()).unwrap();
    let hdr: Value = serde_json::from_slice(&hdr_bytes).unwrap();

    let (st, jwks_b) = srv
        .raw_http(
            Method::GET,
            &format!("/{pool_id}/.well-known/jwks.json"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let jwks: Value = serde_json::from_slice(&jwks_b).unwrap();
    assert_eq!(hdr["kid"], jwks["keys"][0]["kid"]);
    assert_eq!(hdr["alg"], "RS256");
}

#[tokio::test]
async fn e2e_345_cognito_invalid_refresh_token_rejected() {
    let srv = TestServer::spawn().await;
    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("badrt") }),
        )
        .await;
    let pool_id = pool["UserPool"]["Id"].as_str().unwrap().to_owned();
    let (_, c) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pool_id, "ClientName": "app" }),
        )
        .await;
    let cid = c["UserPoolClient"]["ClientId"].as_str().unwrap().to_owned();

    let (st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": cid,
                "AuthFlow": "REFRESH_TOKEN_AUTH",
                "AuthParameters": { "REFRESH_TOKEN": "totally-invalid-refresh-token" }
            }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_346_cognito_oidc_discovery_required_fields_complete() {
    let srv = TestServer::spawn().await;
    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("oidc") }),
        )
        .await;
    let pool_id = pool["UserPool"]["Id"].as_str().unwrap().to_owned();

    let (st, b) = srv
        .raw_http(
            Method::GET,
            &format!("/{pool_id}/.well-known/openid-configuration"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let doc: Value = serde_json::from_slice(&b).unwrap();
    assert!(doc["issuer"].as_str().unwrap().contains(&pool_id));
    assert!(doc["jwks_uri"].as_str().unwrap().contains("jwks.json"));
    assert!(
        doc["id_token_signing_alg_values_supported"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "RS256")
    );
}

#[tokio::test]
async fn e2e_347_apigw_multi_level_path_params_extraction() {
    let srv = TestServer::spawn().await;
    let (dev_url, _c, _t) = spawn_mock_http_server(|req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        (
            200,
            vec![],
            json!({ "statusCode": 200, "body": ev["pathParameters"].to_string() }).to_string(),
        )
    })
    .await;
    let fn_arn = make_fn(&srv.lambda(), &dev_url, "mpath").await;
    let api_id = make_http_api(&srv, &uid("mpath-api")).await;

    let (_, ib) = srv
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
    let iid = serde_json::from_slice::<Value>(&ib).unwrap()["integrationId"]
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
                    "routeKey": "GET /orgs/{orgId}/repos/{repoId}/issues/{num}",
                    "target": format!("integrations/{iid}")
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
            Some(Bytes::from(json!({ "stageName": "v1" }).to_string())),
        )
        .await
        .unwrap();

    let (st, body) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/v1/orgs/acme/repos/core/issues/404"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let p: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(p["orgId"], "acme");
    assert_eq!(p["repoId"], "core");
    assert_eq!(p["num"], "404");
}

#[tokio::test]
async fn e2e_348_apigw_query_string_percent_and_plus_decoding() {
    let srv = TestServer::spawn().await;
    let (dev_url, _c, _t) = spawn_mock_http_server(|req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        (
            200,
            vec![],
            json!({
                "statusCode": 200,
                "body": json!({
                    "raw": ev["rawQueryString"],
                    "params": ev["queryStringParameters"]
                }).to_string()
            })
            .to_string(),
        )
    })
    .await;
    let fn_arn = make_fn(&srv.lambda(), &dev_url, "qdec").await;
    let api_id = make_http_api(&srv, &uid("qdec-api")).await;

    let (_, ib) = srv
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
    let iid = serde_json::from_slice::<Value>(&ib).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "routeKey": "GET /search", "target": format!("integrations/{iid}") })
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

    let (st, b) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/search?q=hello+world&tag=a%2Fb"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["params"]["q"], "hello world");
    assert_eq!(v["params"]["tag"], "a/b");
}

#[tokio::test]
async fn e2e_349_apigw_lambda_proxy_custom_422_and_204_no_content() {
    let srv = TestServer::spawn().await;
    let (dev_url, _c, _t) = spawn_mock_http_server(|req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        if ev["rawPath"] == "/empty" {
            (200, vec![], json!({ "statusCode": 204 }).to_string())
        } else {
            (
                200,
                vec![],
                json!({
                    "statusCode": 422,
                    "headers": { "content-type": "text/plain" },
                    "body": "unprocessable entity"
                })
                .to_string(),
            )
        }
    })
    .await;
    let fn_arn = make_fn(&srv.lambda(), &dev_url, "stcodes").await;
    let api_id = make_http_api(&srv, &uid("stcodes-api")).await;

    let (_, ib) = srv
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
    let iid = serde_json::from_slice::<Value>(&ib).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();
    for rk in ["GET /empty", "POST /validate"] {
        let _ = srv
            .raw_http(
                Method::POST,
                &format!("/v2/apis/{api_id}/routes"),
                &[("content-type", "application/json")],
                Some(Bytes::from(
                    json!({ "routeKey": rk, "target": format!("integrations/{iid}") }).to_string(),
                )),
            )
            .await
            .unwrap();
    }
    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/stages"),
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "stageName": "prod" }).to_string())),
        )
        .await
        .unwrap();

    let (st204, b204) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/empty"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st204, StatusCode::NO_CONTENT);
    assert!(b204.is_empty());

    let (st422, b422) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/prod/validate"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st422, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(b422.as_ref(), b"unprocessable entity");
}

#[tokio::test]
async fn e2e_350_apigw_lambda_authorizer_context_injected_into_downstream_lambda() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();

    let (auth_url, _c1, _t1) = spawn_mock_http_server(|_req| {
        (
            200,
            vec![],
            json!({ "isAuthorized": true, "context": { "org": "deepmind", "tier": "vip" } })
                .to_string(),
        )
    })
    .await;
    let (biz_url, _c2, _t2) = spawn_mock_http_server(|req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        (
            200,
            vec![],
            json!({
                "statusCode": 200,
                "body": ev["requestContext"]["authorizer"].to_string()
            })
            .to_string(),
        )
    })
    .await;
    let auth_arn = make_fn(&lambda, &auth_url, "actx-a").await;
    let biz_arn = make_fn(&lambda, &biz_url, "actx-b").await;
    let api_id = make_http_api(&srv, &uid("actx-api")).await;

    let (_, ib) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/integrations"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "integrationType": "AWS_PROXY",
                    "integrationUri": biz_arn,
                    "payloadFormatVersion": "2.0"
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let iid = serde_json::from_slice::<Value>(&ib).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, ab) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/authorizers"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": "ctx-auth",
                    "authorizerType": "REQUEST",
                    "authorizerUri": auth_arn,
                    "authorizerPayloadFormatVersion": "2.0",
                    "enableSimpleResponses": true,
                    "identitySource": ["$request.header.Authorization"]
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let aid = serde_json::from_slice::<Value>(&ab).unwrap()["authorizerId"]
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
                    "routeKey": "GET /ctx",
                    "authorizationType": "CUSTOM",
                    "authorizerId": aid,
                    "target": format!("integrations/{iid}")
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

    let (st, b) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/ctx"),
            &[("authorization", "Bearer any")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let body_str = String::from_utf8_lossy(&b);
    assert!(body_str.contains("deepmind") && body_str.contains("vip"));
}

#[tokio::test]
async fn e2e_351_apigw_integration_get_update_delete_crud() {
    let srv = TestServer::spawn().await;
    let api_id = make_http_api(&srv, &uid("int-crud")).await;

    let (st, ib) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/integrations"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "integrationType": "MOCK", "description": "d1" }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let iid = serde_json::from_slice::<Value>(&ib).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();

    let (st, _) = srv
        .raw_http(
            Method::PATCH,
            &format!("/v2/apis/{api_id}/integrations/{iid}"),
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "description": "d2" }).to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st, list_b) = srv
        .raw_http(
            Method::GET,
            &format!("/v2/apis/{api_id}/integrations"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&list_b).contains("d2"));

    let (st, _) = srv
        .raw_http(
            Method::DELETE,
            &format!("/v2/apis/{api_id}/integrations/{iid}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn e2e_352_apigw_authorizer_get_update_delete_crud() {
    let srv = TestServer::spawn().await;
    let api_id = make_http_api(&srv, &uid("auth-crud")).await;

    let (st, ab) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/authorizers"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": "a1",
                    "authorizerType": "JWT",
                    "identitySource": ["$request.header.Authorization"],
                    "jwtConfiguration": { "issuer": "https://issuer.test", "audience": ["c1"] }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let aid = serde_json::from_slice::<Value>(&ab).unwrap()["authorizerId"]
        .as_str()
        .unwrap()
        .to_owned();

    let (st, _) = srv
        .raw_http(
            Method::PATCH,
            &format!("/v2/apis/{api_id}/authorizers/{aid}"),
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "name": "a2" }).to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st, list_b) = srv
        .raw_http(
            Method::GET,
            &format!("/v2/apis/{api_id}/authorizers"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&list_b).contains("a2"));

    let (st, _) = srv
        .raw_http(
            Method::DELETE,
            &format!("/v2/apis/{api_id}/authorizers/{aid}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn e2e_353_apigw_http_proxy_forwards_custom_headers() {
    let srv = TestServer::spawn().await;
    let (up_url, _cap, _t) = spawn_mock_http_server(|req| {
        let trace = req
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-trace-id"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        (200, vec![], json!({ "seenTrace": trace }).to_string())
    })
    .await;
    let api_id = make_http_api(&srv, &uid("hp-hdr")).await;
    let (_, ib) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/integrations"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "integrationType": "HTTP_PROXY",
                    "integrationMethod": "GET",
                    "integrationUri": format!("{up_url}/check")
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let iid = serde_json::from_slice::<Value>(&ib).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "routeKey": "GET /check", "target": format!("integrations/{iid}") })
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

    let (st, b) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/check"),
            &[("x-trace-id", "tr-353")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["seenTrace"],
        "tr-353"
    );
}

#[tokio::test]
async fn e2e_354_apigw_websocket_multiple_connections_isolated_mailboxes() {
    let srv = TestServer::spawn().await;
    let (_, ab) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": uid("ws-multi"),
                    "protocolType": "WEBSOCKET",
                    "routeSelectionExpression": "$request.body.action"
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let api_id = serde_json::from_slice::<Value>(&ab).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/stages"),
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "stageName": "live" }).to_string())),
        )
        .await
        .unwrap();

    for cid in ["c-1", "c-2", "c-3"] {
        let (st, _) = srv
            .raw_http(
                Method::POST,
                &format!("/_aws/execute-api/{api_id}/live/"),
                &[
                    ("x-rustack-ws-event", "connect"),
                    ("x-rustack-connection-id", cid),
                ],
                None,
            )
            .await
            .unwrap();
        assert_eq!(st, StatusCode::OK);
        let (st, _) = srv
            .raw_http(
                Method::POST,
                &format!("/_aws/execute-api/{api_id}/live/@connections/{cid}"),
                &[],
                Some(Bytes::from(format!("hello-{cid}"))),
            )
            .await
            .unwrap();
        assert_eq!(st, StatusCode::OK);
    }

    for cid in ["c-1", "c-2", "c-3"] {
        let (st, b) = srv
            .raw_http(
                Method::GET,
                &format!("/_aws/execute-api/{api_id}/live/@connections/{cid}"),
                &[],
                None,
            )
            .await
            .unwrap();
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["messages"], json!([format!("hello-{cid}")]));
    }
}

#[tokio::test]
async fn e2e_355_apigw_missing_stage_returns_404() {
    let srv = TestServer::spawn().await;
    let api_id = make_http_api(&srv, &uid("nostage")).await;
    let (st, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/nonexistent/path"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_356_apigw_get_apis_lists_multiple_apis() {
    let srv = TestServer::spawn().await;
    let a1 = make_http_api(&srv, &uid("la1")).await;
    let a2 = make_http_api(&srv, &uid("la2")).await;
    let (st, b) = srv
        .raw_http(Method::GET, "/v2/apis", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let s = String::from_utf8_lossy(&b);
    assert!(s.contains(&a1) && s.contains(&a2));
}

#[tokio::test]
async fn e2e_357_apigw_jwt_authorizer_multiple_audiences_accepts_second() {
    let srv = TestServer::spawn().await;
    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("maud") }),
        )
        .await;
    let pool_id = pool["UserPool"]["Id"].as_str().unwrap().to_owned();
    let (_, c) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pool_id, "ClientName": "web" }),
        )
        .await;
    let cid = c["UserPoolClient"]["ClientId"].as_str().unwrap().to_owned();
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.SignUp",
            &json!({ "ClientId": cid, "Username": "u", "Password": "Password1!" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminConfirmSignUp",
            &json!({ "UserPoolId": pool_id, "Username": "u" }),
        )
        .await;
    let (_, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": cid,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "u", "PASSWORD": "Password1!" }
            }),
        )
        .await;
    let tok = auth["AuthenticationResult"]["IdToken"].as_str().unwrap();

    let api_id = make_http_api(&srv, &uid("maud-api")).await;
    let (_, ib) = srv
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
    let iid = serde_json::from_slice::<Value>(&ib).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, ab) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/authorizers"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": "multi-aud",
                    "authorizerType": "JWT",
                    "identitySource": ["$request.header.Authorization"],
                    "jwtConfiguration": {
                        "issuer": format!("{}/{pool_id}", srv.endpoint),
                        "audience": ["other-client-id", cid]
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let aid = serde_json::from_slice::<Value>(&ab).unwrap()["authorizerId"]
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
                    "routeKey": "GET /ok",
                    "authorizationType": "JWT",
                    "authorizerId": aid,
                    "target": format!("integrations/{iid}")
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

    let (st, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/ok"),
            &[("authorization", &format!("Bearer {tok}"))],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_358_apigw_cors_wildcard_origin_echoes_star() {
    let srv = TestServer::spawn().await;
    let (_, ab) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": uid("wild-cors"),
                    "protocolType": "HTTP",
                    "corsConfiguration": {
                        "allowOrigins": ["*"],
                        "allowMethods": ["GET"],
                        "exposeHeaders": ["x-req"]
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let api_id = serde_json::from_slice::<Value>(&ab).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, ib) = srv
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
    let iid = serde_json::from_slice::<Value>(&ib).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "routeKey": "GET /pub", "target": format!("integrations/{iid}") })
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

    let (st, hdrs, _) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/pub"),
            &[("origin", "https://anywhere.test")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        hdrs.get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );
    assert_eq!(
        hdrs.get("access-control-expose-headers")
            .and_then(|v| v.to_str().ok()),
        Some("x-req")
    );
}

#[tokio::test]
async fn e2e_359_apigw_20_concurrent_requests_to_lambda_proxy() {
    let srv = TestServer::spawn().await;
    let (dev_url, _c, _t) = spawn_mock_http_server(|req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        let n = ev["pathParameters"]["n"].as_str().unwrap_or("0").to_owned();
        (
            200,
            vec![],
            json!({ "statusCode": 200, "body": n }).to_string(),
        )
    })
    .await;
    let fn_arn = make_fn(&srv.lambda(), &dev_url, "gwconc").await;
    let api_id = make_http_api(&srv, &uid("gwconc-api")).await;

    let (_, ib) = srv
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
    let iid = serde_json::from_slice::<Value>(&ib).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "routeKey": "GET /n/{n}", "target": format!("integrations/{iid}") })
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

    let srv = std::sync::Arc::new(srv);
    let mut handles = Vec::new();
    for i in 0..20 {
        let s = std::sync::Arc::clone(&srv);
        let aid = api_id.clone();
        handles.push(tokio::spawn(async move {
            let (st, b) = s
                .raw_http(
                    Method::GET,
                    &format!("/_aws/execute-api/{aid}/prod/n/{i}"),
                    &[],
                    None,
                )
                .await
                .unwrap();
            assert_eq!(st, StatusCode::OK);
            assert_eq!(String::from_utf8_lossy(&b), i.to_string());
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
}

#[tokio::test]
async fn e2e_360_cognito_admin_create_user_and_password_auth_flow() {
    let srv = TestServer::spawn().await;
    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("admflow") }),
        )
        .await;
    let pool_id = pool["UserPool"]["Id"].as_str().unwrap().to_owned();
    let (_, c) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pool_id, "ClientName": "srv" }),
        )
        .await;
    let cid = c["UserPoolClient"]["ClientId"].as_str().unwrap().to_owned();

    let (st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminCreateUser",
            &json!({
                "UserPoolId": pool_id,
                "Username": "ops",
                "TemporaryPassword": "TempPassword1!"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminSetUserPassword",
            &json!({
                "UserPoolId": pool_id,
                "Username": "ops",
                "Password": "FinalPassword1!",
                "Permanent": true
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminInitiateAuth",
            &json!({
                "UserPoolId": pool_id,
                "ClientId": cid,
                "AuthFlow": "ADMIN_USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "ops", "PASSWORD": "FinalPassword1!" }
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        auth["AuthenticationResult"]["AccessToken"]
            .as_str()
            .is_some()
    );
}
