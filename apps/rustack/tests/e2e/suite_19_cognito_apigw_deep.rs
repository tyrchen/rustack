//! Suite 19: Cognito Multi-Pool Isolation & User Flows + API Gateway v2 Routing,
//! Stage Variables, Proxy Encoding, IAM Authorizer, Deployments & WebSocket Routes
//! (18 tests: e2e_199..e2e_216).

use aws_sdk_lambda::{
    primitives::Blob,
    types::{Environment, FunctionCode, Runtime},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};

use super::harness::{TestServer, minimal_lambda_zip, spawn_mock_http_server, uid};

async fn create_pool_and_token(
    srv: &TestServer,
    username: &str,
) -> (String, String, String, String) {
    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("p") }),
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
                    { "Name": "email", "Value": format!("{username}@acme.test") },
                    { "Name": "custom:tenant", "Value": "t-99" }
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

async fn make_lambda(lambda: &aws_sdk_lambda::Client, dev_url: &str, prefix: &str) -> String {
    lambda
        .create_function()
        .function_name(uid(prefix))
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

#[tokio::test]
async fn e2e_199_cognito_pool_and_client_list_describe_delete() {
    let srv = TestServer::spawn().await;
    let name = uid("pool-crud");
    let (st, created) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": name }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let pool_id = created["UserPool"]["Id"].as_str().unwrap().to_owned();

    let (st, desc) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.DescribeUserPool",
            &json!({ "UserPoolId": pool_id }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(desc["UserPool"]["Name"], name);

    let (st, listed) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.ListUserPools",
            &json!({ "MaxResults": 20 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        listed["UserPools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["Id"] == pool_id)
    );

    let (st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pool_id, "ClientName": "mobile" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, clients) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.ListUserPoolClients",
            &json!({ "UserPoolId": pool_id }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(clients["UserPoolClients"].as_array().unwrap().len(), 1);

    let (st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.DeleteUserPool",
            &json!({ "UserPoolId": pool_id }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st_gone, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.DescribeUserPool",
            &json!({ "UserPoolId": pool_id }),
        )
        .await;
    assert_eq!(st_gone, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_200_cognito_admin_confirm_signup_and_custom_attributes_in_get_user() {
    let srv = TestServer::spawn().await;
    let (_pool_id, _client_id, _id_token, access_token) =
        create_pool_and_token(&srv, "attruser").await;

    let (st, user) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": access_token }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let attrs = user["UserAttributes"].as_array().unwrap();
    assert!(
        attrs
            .iter()
            .any(|a| a["Name"] == "email" && a["Value"] == "attruser@acme.test")
    );
    assert!(
        attrs
            .iter()
            .any(|a| a["Name"] == "custom:tenant" && a["Value"] == "t-99")
    );
}

#[tokio::test]
async fn e2e_201_cognito_admin_set_password_overwrites_old_password() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id, _, _) = create_pool_and_token(&srv, "pwrot").await;

    let (st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminSetUserPassword",
            &json!({
                "UserPoolId": pool_id,
                "Username": "pwrot",
                "Password": "NewPassword99!",
                "Permanent": true
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Old password rejected
    let (st_old, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "pwrot", "PASSWORD": "Password1!" }
            }),
        )
        .await;
    assert_eq!(st_old, StatusCode::BAD_REQUEST);

    // New password succeeds
    let (st_new, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "pwrot", "PASSWORD": "NewPassword99!" }
            }),
        )
        .await;
    assert_eq!(st_new, StatusCode::OK);
}

#[tokio::test]
async fn e2e_202_cognito_cross_pool_rsa_key_isolation_blocks_forged_jwt() {
    let srv = TestServer::spawn().await;
    let (_pool_a, _client_a, id_token_a, _) = create_pool_and_token(&srv, "alice-a").await;
    let (pool_b, client_b, id_token_b, _) = create_pool_and_token(&srv, "bob-b").await;

    let (_, api_b) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": uid("iso-api"), "protocolType": "HTTP" }).to_string(),
            )),
        )
        .await
        .unwrap();
    let api_id = serde_json::from_slice::<Value>(&api_b).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, int_b) = srv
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
    let int_id = serde_json::from_slice::<Value>(&int_b).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, auth_b) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/authorizers"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": "pool-b-only",
                    "authorizerType": "JWT",
                    "identitySource": ["$request.header.Authorization"],
                    "jwtConfiguration": {
                        "issuer": format!("{}/{pool_b}", srv.endpoint),
                        "audience": [client_b]
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let auth_id = serde_json::from_slice::<Value>(&auth_b).unwrap()["authorizerId"]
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
                    "routeKey": "GET /b-only",
                    "authorizationType": "JWT",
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
            Some(Bytes::from(json!({ "stageName": "prod" }).to_string())),
        )
        .await
        .unwrap();

    // Token signed by Pool A's RSA key MUST fail on Pool B's authorizer
    let (st_a, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/b-only"),
            &[("authorization", &format!("Bearer {id_token_a}"))],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_a, StatusCode::UNAUTHORIZED);

    // Token signed by Pool B's RSA key succeeds
    let (st_b, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/b-only"),
            &[("authorization", &format!("Bearer {id_token_b}"))],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_b, StatusCode::OK);
}

#[tokio::test]
async fn e2e_203_cognito_unknown_client_and_missing_user_errors() {
    let srv = TestServer::spawn().await;
    let (st1, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": "nonexistent-client-id",
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "nobody", "PASSWORD": "x" }
            }),
        )
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);

    let (st2, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": "not.a.valid.jwt" }),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_204_cognito_multiple_users_list_and_selective_delete() {
    let srv = TestServer::spawn().await;
    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("multi") }),
        )
        .await;
    let pool_id = pool["UserPool"]["Id"].as_str().unwrap().to_owned();

    for u in ["u1", "u2", "u3"] {
        let (st, _) = srv
            .json_rpc(
                "AWSCognitoIdentityProviderService.AdminCreateUser",
                &json!({ "UserPoolId": pool_id, "Username": u }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }
    let (st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminDeleteUser",
            &json!({ "UserPoolId": pool_id, "Username": "u2" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, listed) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.ListUsers",
            &json!({ "UserPoolId": pool_id }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(listed["Users"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn e2e_205_apigw_api_and_route_full_crud_update_delete() {
    let srv = TestServer::spawn().await;
    let (st, created) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": uid("crud-api"), "protocolType": "HTTP" }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let api_id = serde_json::from_slice::<Value>(&created).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();

    // UpdateApi + GetApi
    let (st, _) = srv
        .raw_http(
            Method::PATCH,
            &format!("/v2/apis/{api_id}"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "description": "updated desc" }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let (st, got) = srv
        .raw_http(Method::GET, &format!("/v2/apis/{api_id}"), &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&got).unwrap()["description"],
        "updated desc"
    );

    // CreateRoute -> UpdateRoute -> GetRoutes -> DeleteRoute
    let (st, rt_b) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "routeKey": "GET /v1" }).to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let rt_id = serde_json::from_slice::<Value>(&rt_b).unwrap()["routeId"]
        .as_str()
        .unwrap()
        .to_owned();

    let (st, _) = srv
        .raw_http(
            Method::PATCH,
            &format!("/v2/apis/{api_id}/routes/{rt_id}"),
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "routeKey": "GET /v2" }).to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st, rts) = srv
        .raw_http(Method::GET, &format!("/v2/apis/{api_id}/routes"), &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&rts).contains("GET /v2"));

    let (st, _) = srv
        .raw_http(
            Method::DELETE,
            &format!("/v2/apis/{api_id}/routes/{rt_id}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::NO_CONTENT);

    // DeleteApi -> GetApi returns 404
    let (st, _) = srv
        .raw_http(Method::DELETE, &format!("/v2/apis/{api_id}"), &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (st_gone, _) = srv
        .raw_http(Method::GET, &format!("/v2/apis/{api_id}"), &[], None)
        .await
        .unwrap();
    assert_eq!(st_gone, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_206_apigw_route_specificity_static_over_param_over_greedy_proxy() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();

    let (dev_url, _cap, _task) = spawn_mock_http_server(|req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        let route_key = ev["routeKey"].as_str().unwrap_or("").to_owned();
        let params = ev["pathParameters"].clone();
        (
            200,
            vec![],
            json!({
                "statusCode": 200,
                "body": json!({ "routeKey": route_key, "params": params }).to_string()
            })
            .to_string(),
        )
    })
    .await;
    let fn_arn = make_lambda(&lambda, &dev_url, "prio").await;

    let (_, api_b) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": uid("prio-api"), "protocolType": "HTTP" }).to_string(),
            )),
        )
        .await
        .unwrap();
    let api_id = serde_json::from_slice::<Value>(&api_b).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, int_b) = srv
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
    let int_id = serde_json::from_slice::<Value>(&int_b).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();

    for rk in ["GET /users/{proxy+}", "GET /users/{id}", "GET /users/me"] {
        let _ = srv
            .raw_http(
                Method::POST,
                &format!("/v2/apis/{api_id}/routes"),
                &[("content-type", "application/json")],
                Some(Bytes::from(
                    json!({ "routeKey": rk, "target": format!("integrations/{int_id}") })
                        .to_string(),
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

    // 1. Exact static wins over {id}
    let (st1, b1) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/users/me"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&b1).unwrap()["routeKey"],
        "GET /users/me"
    );

    // 2. Single param {id} wins over {proxy+}
    let (st2, b2) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/users/99"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st2, StatusCode::OK);
    let v2: Value = serde_json::from_slice(&b2).unwrap();
    assert_eq!(v2["routeKey"], "GET /users/{id}");
    assert_eq!(v2["params"]["id"], "99");

    // 3. Nested path matches greedy {proxy+}
    let (st3, b3) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/users/99/orders/7"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st3, StatusCode::OK);
    let v3: Value = serde_json::from_slice(&b3).unwrap();
    assert_eq!(v3["routeKey"], "GET /users/{proxy+}");
}

#[tokio::test]
async fn e2e_207_apigw_any_method_and_query_string_headers_passthrough() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();

    let (dev_url, _cap, _task) = spawn_mock_http_server(|req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        let method = ev["requestContext"]["http"]["method"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let q = ev["queryStringParameters"].clone();
        let hdr = ev["headers"]["x-custom-id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        (
            200,
            vec![],
            json!({
                "statusCode": 200,
                "body": json!({ "method": method, "q": q, "hdr": hdr }).to_string()
            })
            .to_string(),
        )
    })
    .await;
    let fn_arn = make_lambda(&lambda, &dev_url, "anyfn").await;

    let (_, api_b) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": uid("any-api"), "protocolType": "HTTP" }).to_string(),
            )),
        )
        .await
        .unwrap();
    let api_id = serde_json::from_slice::<Value>(&api_b).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, int_b) = srv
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
    let int_id = serde_json::from_slice::<Value>(&int_b).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "routeKey": "ANY /echo", "target": format!("integrations/{int_id}") })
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

    for m in [Method::GET, Method::POST, Method::PUT, Method::DELETE] {
        let m_str = m.as_str().to_owned();
        let (st, b) = srv
            .raw_http(
                m,
                &format!("/_aws/execute-api/{api_id}/prod/echo?page=3&sort=asc"),
                &[("x-custom-id", "cid-7")],
                None,
            )
            .await
            .unwrap();
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["method"], m_str);
        assert_eq!(v["q"]["page"], "3");
        assert_eq!(v["hdr"], "cid-7");
    }
}

#[tokio::test]
async fn e2e_208_apigw_stage_variables_injected_into_lambda_event() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();

    let (dev_url, _cap, _task) = spawn_mock_http_server(|req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        (
            200,
            vec![],
            json!({
                "statusCode": 200,
                "body": json!({ "sv": ev["stageVariables"] }).to_string()
            })
            .to_string(),
        )
    })
    .await;
    let fn_arn = make_lambda(&lambda, &dev_url, "svfn").await;

    let (_, api_b) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": uid("sv-api"), "protocolType": "HTTP" }).to_string(),
            )),
        )
        .await
        .unwrap();
    let api_id = serde_json::from_slice::<Value>(&api_b).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, int_b) = srv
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
    let int_id = serde_json::from_slice::<Value>(&int_b).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "routeKey": "GET /env", "target": format!("integrations/{int_id}") })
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
                json!({
                    "stageName": "canary",
                    "stageVariables": { "featureFlag": "beta-on" }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();

    let (st, b) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/canary/env"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["sv"]["featureFlag"], "beta-on");
}

#[tokio::test]
async fn e2e_209_apigw_lambda_proxy_base64_binary_response_and_cookies() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let raw_bytes = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    let b64_body = B64.encode(&raw_bytes);

    let (dev_url, _cap, _task) = spawn_mock_http_server(move |_req| {
        (
            200,
            vec![],
            json!({
                "statusCode": 200,
                "headers": { "content-type": "image/png" },
                "cookies": ["sid=abc; Path=/; HttpOnly"],
                "isBase64Encoded": true,
                "body": b64_body
            })
            .to_string(),
        )
    })
    .await;
    let fn_arn = make_lambda(&lambda, &dev_url, "binfn").await;

    let (_, api_b) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": uid("bin-api"), "protocolType": "HTTP" }).to_string(),
            )),
        )
        .await
        .unwrap();
    let api_id = serde_json::from_slice::<Value>(&api_b).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, int_b) = srv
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
    let int_id = serde_json::from_slice::<Value>(&int_b).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "routeKey": "GET /img", "target": format!("integrations/{int_id}") })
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
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/img"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body.as_ref(), raw_bytes.as_slice());
    assert!(
        hdrs.get_all("set-cookie")
            .iter()
            .any(|v| v.to_str().unwrap_or("").contains("sid=abc"))
    );
}

#[tokio::test]
async fn e2e_210_apigw_lambda_authorizer_iam_policy_document_allow_and_deny() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();

    let (auth_url, _cap, _task) = spawn_mock_http_server(|req| {
        let effect = if req.body.contains("good-key") {
            "Allow"
        } else {
            "Deny"
        };
        (
            200,
            vec![],
            json!({
                "principalId": "user-123",
                "policyDocument": {
                    "Version": "2012-10-17",
                    "Statement": [{
                        "Action": "execute-api:Invoke",
                        "Effect": effect,
                        "Resource": "*"
                    }]
                }
            })
            .to_string(),
        )
    })
    .await;
    let fn_arn = make_lambda(&lambda, &auth_url, "iamauth").await;

    let (_, api_b) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": uid("pol-auth-api"), "protocolType": "HTTP" }).to_string(),
            )),
        )
        .await
        .unwrap();
    let api_id = serde_json::from_slice::<Value>(&api_b).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, int_b) = srv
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
    let int_id = serde_json::from_slice::<Value>(&int_b).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, auth_b) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/authorizers"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": "iam-doc-auth",
                    "authorizerType": "REQUEST",
                    "authorizerUri": fn_arn,
                    "authorizerPayloadFormatVersion": "2.0",
                    "enableSimpleResponses": false,
                    "identitySource": ["$request.header.x-api-key"]
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let auth_id = serde_json::from_slice::<Value>(&auth_b).unwrap()["authorizerId"]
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
                    "routeKey": "GET /private",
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
            Some(Bytes::from(json!({ "stageName": "prod" }).to_string())),
        )
        .await
        .unwrap();

    let (st_deny, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/private"),
            &[("x-api-key", "bad-key")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_deny, StatusCode::FORBIDDEN);

    let (st_ok, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/private"),
            &[("x-api-key", "good-key")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);
}

#[tokio::test]
async fn e2e_211_apigw_deployments_and_stages_crud() {
    let srv = TestServer::spawn().await;
    let (_, api_b) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": uid("dep-api"), "protocolType": "HTTP" }).to_string(),
            )),
        )
        .await
        .unwrap();
    let api_id = serde_json::from_slice::<Value>(&api_b).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();

    let (st, dep_b) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/deployments"),
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "description": "rel-1" }).to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let dep_id = serde_json::from_slice::<Value>(&dep_b).unwrap()["deploymentId"]
        .as_str()
        .unwrap()
        .to_owned();

    let (st, deps) = srv
        .raw_http(
            Method::GET,
            &format!("/v2/apis/{api_id}/deployments"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&deps).contains(&dep_id));

    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/stages"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "stageName": "beta", "deploymentId": dep_id }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let (st, _) = srv
        .raw_http(
            Method::PATCH,
            &format!("/v2/apis/{api_id}/stages/beta"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "description": "beta stage" }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st, _) = srv
        .raw_http(
            Method::DELETE,
            &format!("/v2/apis/{api_id}/stages/beta"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn e2e_212_apigw_websocket_custom_route_selection_expression() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();

    let (ping_url, _c1, _t1) = spawn_mock_http_server(|_req| {
        (
            200,
            vec![],
            json!({ "statusCode": 200, "body": "{\"reply\":\"pong\"}" }).to_string(),
        )
    })
    .await;
    let (def_url, _c2, _t2) = spawn_mock_http_server(|_req| {
        (
            200,
            vec![],
            json!({ "statusCode": 200, "body": "{\"reply\":\"fallback\"}" }).to_string(),
        )
    })
    .await;
    let ping_arn = make_lambda(&lambda, &ping_url, "wsping").await;
    let def_arn = make_lambda(&lambda, &def_url, "wsdef").await;

    let (_, api_b) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": uid("ws-sel"),
                    "protocolType": "WEBSOCKET",
                    "routeSelectionExpression": "$request.body.action"
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let api_id = serde_json::from_slice::<Value>(&api_b).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();

    for (rk, arn) in [("ping", ping_arn), ("$default", def_arn)] {
        let (_, ib) = srv
            .raw_http(
                Method::POST,
                &format!("/v2/apis/{api_id}/integrations"),
                &[("content-type", "application/json")],
                Some(Bytes::from(
                    json!({ "integrationType": "AWS_PROXY", "integrationUri": arn }).to_string(),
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
            Some(Bytes::from(json!({ "stageName": "live" }).to_string())),
        )
        .await
        .unwrap();

    // Connect
    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/live/"),
            &[
                ("x-rustack-ws-event", "connect"),
                ("x-rustack-connection-id", "c-sel-1"),
            ],
            None,
        )
        .await
        .unwrap();

    // action == "ping" routes to ping Lambda
    let (st1, b1) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/live/"),
            &[
                ("x-rustack-ws-event", "message"),
                ("x-rustack-connection-id", "c-sel-1"),
            ],
            Some(Bytes::from_static(br#"{"action":"ping"}"#)),
        )
        .await
        .unwrap();
    assert_eq!(st1, StatusCode::OK);
    assert!(String::from_utf8_lossy(&b1).contains("pong"));

    // unknown action falls back to $default
    let (st2, b2) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/live/"),
            &[
                ("x-rustack-ws-event", "message"),
                ("x-rustack-connection-id", "c-sel-1"),
            ],
            Some(Bytes::from_static(br#"{"action":"other"}"#)),
        )
        .await
        .unwrap();
    assert_eq!(st2, StatusCode::OK);
    assert!(String::from_utf8_lossy(&b2).contains("fallback"));
}

#[tokio::test]
async fn e2e_213_apigw_websocket_disconnect_event_marks_connection_gone() {
    let srv = TestServer::spawn().await;
    let (_, api_b) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": uid("ws-disc"),
                    "protocolType": "WEBSOCKET",
                    "routeSelectionExpression": "$request.body.action"
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let api_id = serde_json::from_slice::<Value>(&api_b).unwrap()["apiId"]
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

    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/live/"),
            &[
                ("x-rustack-ws-event", "connect"),
                ("x-rustack-connection-id", "c-bye"),
            ],
            None,
        )
        .await
        .unwrap();
    let (st_disc, _) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/live/"),
            &[
                ("x-rustack-ws-event", "disconnect"),
                ("x-rustack-connection-id", "c-bye"),
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_disc, StatusCode::OK);

    let (st_gone, _) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/live/@connections/c-bye"),
            &[],
            Some(Bytes::from_static(b"hi")),
        )
        .await
        .unwrap();
    assert_eq!(st_gone, StatusCode::GONE);
}

#[tokio::test]
async fn e2e_214_apigw_cors_disallowed_origin_omits_header_and_allow_credentials() {
    let srv = TestServer::spawn().await;
    let (_, api_b) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": uid("cors-strict"),
                    "protocolType": "HTTP",
                    "corsConfiguration": {
                        "allowOrigins": ["https://trusted.io"],
                        "allowMethods": ["GET"],
                        "allowCredentials": true
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let api_id = serde_json::from_slice::<Value>(&api_b).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, int_b) = srv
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
    let int_id = serde_json::from_slice::<Value>(&int_b).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "routeKey": "GET /ping", "target": format!("integrations/{int_id}") })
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

    let (_, h_ok, _) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/ping"),
            &[("origin", "https://trusted.io")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        h_ok.get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("https://trusted.io")
    );
    assert_eq!(
        h_ok.get("access-control-allow-credentials")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );

    let (_, h_bad, _) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/ping"),
            &[("origin", "https://attacker.io")],
            None,
        )
        .await
        .unwrap();
    assert!(h_bad.get("access-control-allow-origin").is_none());
}

#[tokio::test]
async fn e2e_215_apigw_default_stage_and_default_route_fallback() {
    let srv = TestServer::spawn().await;
    let (_, api_b) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": uid("def-api"), "protocolType": "HTTP" }).to_string(),
            )),
        )
        .await
        .unwrap();
    let api_id = serde_json::from_slice::<Value>(&api_b).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, int_b) = srv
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
    let int_id = serde_json::from_slice::<Value>(&int_b).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "routeKey": "$default", "target": format!("integrations/{int_id}") })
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
            Some(Bytes::from(json!({ "stageName": "$default" }).to_string())),
        )
        .await
        .unwrap();

    let (st, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/$default/anything/here"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_216_apigw_tag_get_untag_resource() {
    let srv = TestServer::spawn().await;
    let (_, api_b) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": uid("tag-api"), "protocolType": "HTTP" }).to_string(),
            )),
        )
        .await
        .unwrap();
    let api_id = serde_json::from_slice::<Value>(&api_b).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();
    let arn_enc = format!("arn%3Aaws%3Aapigateway%3Aus-east-1%3A%3A%2Fapis%2F{api_id}");

    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/tags/{arn_enc}"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "tags": { "stage": "prod", "owner": "api" } }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert!(st.is_success());

    let (st, got) = srv
        .raw_http(Method::GET, &format!("/v2/tags/{arn_enc}"), &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let v: Value = serde_json::from_slice(&got).unwrap();
    assert_eq!(v["tags"]["owner"], "api");

    let (st, _) = srv
        .raw_http(
            Method::DELETE,
            &format!("/v2/tags/{arn_enc}?tagKeys=owner"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert!(st.is_success());
}
