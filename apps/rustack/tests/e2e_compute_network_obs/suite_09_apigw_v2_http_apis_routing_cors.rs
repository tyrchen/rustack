//! Suite 09: API Gateway v2 HTTP APIs, Routes, Integrations, Stages,
//! Deployments, Models, Domain Names, API Mappings, VPC Links, Tags,
//! Live Routing Precedence & CORS Matrix (21 tests: e2e_1093..e2e_1113).

use aws_sdk_lambda::{
    primitives::Blob,
    types::{Environment, FunctionCode, Runtime},
};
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

async fn create_http_api(srv: &TestServer, name: &str) -> String {
    let (st, v) = apigw_req(
        srv,
        Method::POST,
        "/v2/apis",
        Some(&json!({ "name": name, "protocolType": "HTTP" })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "CreateApi: {v}");
    v["apiId"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn e2e_1093_apigw_api_crud_create_get_list_update_delete() {
    let srv = TestServer::spawn().await;
    let name1 = uid("api-a");
    let name2 = uid("api-b");

    let (st, created) = apigw_req(
        &srv,
        Method::POST,
        "/v2/apis",
        Some(&json!({
            "name": name1,
            "protocolType": "HTTP",
            "description": "v1 description",
            "version": "1.0",
            "corsConfiguration": { "allowOrigins": ["https://a.test"] }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let id1 = created["apiId"].as_str().unwrap().to_owned();
    assert_eq!(created["description"], "v1 description");
    assert_eq!(created["version"], "1.0");
    let _id2 = create_http_api(&srv, &name2).await;

    let (st_g, got) = apigw_req(&srv, Method::GET, &format!("/v2/apis/{id1}"), None).await;
    assert_eq!(st_g, StatusCode::OK);
    assert_eq!(got["name"], name1);

    let (st_ls, listed) = apigw_req(&srv, Method::GET, "/v2/apis", None).await;
    assert_eq!(st_ls, StatusCode::OK);
    assert_eq!(listed["items"].as_array().unwrap().len(), 2);

    let (st_u, upd) = apigw_req(
        &srv,
        Method::PATCH,
        &format!("/v2/apis/{id1}"),
        Some(&json!({
            "name": "renamed-api",
            "description": "v2 description",
            "disableExecuteApiEndpoint": true
        })),
    )
    .await;
    assert_eq!(st_u, StatusCode::OK);
    assert_eq!(upd["name"], "renamed-api");
    assert_eq!(upd["description"], "v2 description");
    assert_eq!(upd["disableExecuteApiEndpoint"], true);

    let (st_d, _) = apigw_req(&srv, Method::DELETE, &format!("/v2/apis/{id1}"), None).await;
    assert_eq!(st_d, StatusCode::NO_CONTENT);

    let (st_gone, _) = apigw_req(&srv, Method::GET, &format!("/v2/apis/{id1}"), None).await;
    assert_eq!(st_gone, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1094_apigw_route_crud_and_list_routes() {
    let srv = TestServer::spawn().await;
    let api_id = create_http_api(&srv, &uid("rt-api")).await;

    let (st1, r1) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/routes"),
        Some(&json!({ "routeKey": "GET /items", "operationName": "ListItems" })),
    )
    .await;
    assert_eq!(st1, StatusCode::CREATED);
    let r1_id = r1["routeId"].as_str().unwrap().to_owned();

    let (st2, _) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/routes"),
        Some(&json!({ "routeKey": "POST /items" })),
    )
    .await;
    assert_eq!(st2, StatusCode::CREATED);

    let (st_g, got) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/routes/{r1_id}"),
        None,
    )
    .await;
    assert_eq!(st_g, StatusCode::OK);
    assert_eq!(got["operationName"], "ListItems");

    let (st_ls, listed) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/routes"),
        None,
    )
    .await;
    assert_eq!(st_ls, StatusCode::OK);
    assert_eq!(listed["items"].as_array().unwrap().len(), 2);

    let (st_u, upd) = apigw_req(
        &srv,
        Method::PATCH,
        &format!("/v2/apis/{api_id}/routes/{r1_id}"),
        Some(&json!({ "routeKey": "GET /v2/items", "operationName": "ListItemsV2" })),
    )
    .await;
    assert_eq!(st_u, StatusCode::OK);
    assert_eq!(upd["routeKey"], "GET /v2/items");
    assert_eq!(upd["operationName"], "ListItemsV2");

    let (st_d, _) = apigw_req(
        &srv,
        Method::DELETE,
        &format!("/v2/apis/{api_id}/routes/{r1_id}"),
        None,
    )
    .await;
    assert_eq!(st_d, StatusCode::NO_CONTENT);

    let (st_gone, _) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/routes/{r1_id}"),
        None,
    )
    .await;
    assert_eq!(st_gone, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1095_apigw_integration_crud_and_list_integrations() {
    let srv = TestServer::spawn().await;
    let api_id = create_http_api(&srv, &uid("int-api")).await;

    let (st1, i1) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/integrations"),
        Some(&json!({
            "integrationType": "HTTP_PROXY",
            "integrationMethod": "ANY",
            "integrationUri": "https://backend.example.test",
            "payloadFormatVersion": "1.0",
            "description": "upstream proxy",
            "timeoutInMillis": 5000
        })),
    )
    .await;
    assert_eq!(st1, StatusCode::CREATED);
    let i1_id = i1["integrationId"].as_str().unwrap().to_owned();

    let (st2, _) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/integrations"),
        Some(&json!({ "integrationType": "MOCK" })),
    )
    .await;
    assert_eq!(st2, StatusCode::CREATED);

    let (_, got) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/integrations/{i1_id}"),
        None,
    )
    .await;
    assert_eq!(got["timeoutInMillis"], 5000);

    let (_, listed) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/integrations"),
        None,
    )
    .await;
    assert_eq!(listed["items"].as_array().unwrap().len(), 2);

    let (st_u, upd) = apigw_req(
        &srv,
        Method::PATCH,
        &format!("/v2/apis/{api_id}/integrations/{i1_id}"),
        Some(&json!({
            "description": "updated proxy",
            "timeoutInMillis": 12000
        })),
    )
    .await;
    assert_eq!(st_u, StatusCode::OK);
    assert_eq!(upd["description"], "updated proxy");
    assert_eq!(upd["timeoutInMillis"], 12000);

    let (st_d, _) = apigw_req(
        &srv,
        Method::DELETE,
        &format!("/v2/apis/{api_id}/integrations/{i1_id}"),
        None,
    )
    .await;
    assert_eq!(st_d, StatusCode::NO_CONTENT);

    let (st_gone, _) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/integrations/{i1_id}"),
        None,
    )
    .await;
    assert_eq!(st_gone, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1096_apigw_stage_crud_variables_and_auto_deploy() {
    let srv = TestServer::spawn().await;
    let api_id = create_http_api(&srv, &uid("stg-api")).await;

    let (st1, s1) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/stages"),
        Some(&json!({
            "stageName": "prod",
            "autoDeploy": true,
            "description": "production",
            "stageVariables": { "env": "prod", "region": "us-east-1" }
        })),
    )
    .await;
    assert_eq!(st1, StatusCode::CREATED);
    assert_eq!(s1["autoDeploy"], true);
    assert_eq!(s1["stageVariables"]["env"], "prod");

    let (_, got) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/stages/prod"),
        None,
    )
    .await;
    assert_eq!(got["stageName"], "prod");

    let (_, listed) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/stages"),
        None,
    )
    .await;
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);

    let (st_u, upd) = apigw_req(
        &srv,
        Method::PATCH,
        &format!("/v2/apis/{api_id}/stages/prod"),
        Some(&json!({
            "description": "prod-v2",
            "stageVariables": { "env": "prod-v2" }
        })),
    )
    .await;
    assert_eq!(st_u, StatusCode::OK);
    assert_eq!(upd["description"], "prod-v2");
    assert_eq!(upd["stageVariables"]["env"], "prod-v2");

    let (st_d, _) = apigw_req(
        &srv,
        Method::DELETE,
        &format!("/v2/apis/{api_id}/stages/prod"),
        None,
    )
    .await;
    assert_eq!(st_d, StatusCode::NO_CONTENT);

    let (st_gone, _) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/stages/prod"),
        None,
    )
    .await;
    assert_eq!(st_gone, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1097_apigw_deployment_crud_and_list_deployments() {
    let srv = TestServer::spawn().await;
    let api_id = create_http_api(&srv, &uid("dep-api")).await;

    let (st1, d1) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/deployments"),
        Some(&json!({ "description": "release-1" })),
    )
    .await;
    assert_eq!(st1, StatusCode::CREATED);
    let dep1 = d1["deploymentId"].as_str().unwrap().to_owned();

    let (st2, _) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/deployments"),
        Some(&json!({ "description": "release-2" })),
    )
    .await;
    assert_eq!(st2, StatusCode::CREATED);

    let (st_g, got) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/deployments/{dep1}"),
        None,
    )
    .await;
    assert_eq!(st_g, StatusCode::OK);
    assert_eq!(got["description"], "release-1");

    let (_, listed) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/deployments"),
        None,
    )
    .await;
    assert_eq!(listed["items"].as_array().unwrap().len(), 2);

    let (st_d, _) = apigw_req(
        &srv,
        Method::DELETE,
        &format!("/v2/apis/{api_id}/deployments/{dep1}"),
        None,
    )
    .await;
    assert_eq!(st_d, StatusCode::NO_CONTENT);

    let (st_gone, _) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/deployments/{dep1}"),
        None,
    )
    .await;
    assert_eq!(st_gone, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1098_apigw_model_crud_and_get_model_template() {
    let srv = TestServer::spawn().await;
    let api_id = create_http_api(&srv, &uid("mod-api")).await;
    let schema = json!({
        "$schema": "http://json-schema.org/draft-04/schema#",
        "type": "object",
        "properties": { "id": { "type": "string" } }
    })
    .to_string();

    let (st, m) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/models"),
        Some(&json!({
            "name": "UserModel",
            "contentType": "application/json",
            "description": "user payload",
            "schema": schema
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "CreateModel: {m}");
    let mid = m["modelId"].as_str().unwrap().to_owned();

    let (st_g, got) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/models/{mid}"),
        None,
    )
    .await;
    assert_eq!(st_g, StatusCode::OK);
    assert_eq!(got["name"], "UserModel");

    let (st_tpl, tpl) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/models/{mid}/template"),
        None,
    )
    .await;
    assert_eq!(st_tpl, StatusCode::OK);
    assert!(tpl["value"].is_string());

    let (st_u, upd) = apigw_req(
        &srv,
        Method::PATCH,
        &format!("/v2/apis/{api_id}/models/{mid}"),
        Some(&json!({ "description": "updated model" })),
    )
    .await;
    assert_eq!(st_u, StatusCode::OK);
    assert_eq!(upd["description"], "updated model");

    let (_, listed) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/models"),
        None,
    )
    .await;
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);

    let (st_d, _) = apigw_req(
        &srv,
        Method::DELETE,
        &format!("/v2/apis/{api_id}/models/{mid}"),
        None,
    )
    .await;
    assert_eq!(st_d, StatusCode::NO_CONTENT);

    let (st_gone, _) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/apis/{api_id}/models/{mid}"),
        None,
    )
    .await;
    assert_eq!(st_gone, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1099_apigw_domain_name_crud_and_list() {
    let srv = TestServer::spawn().await;
    let domain = format!("{}.example.test", uid("api"));

    let (st, created) = apigw_req(
        &srv,
        Method::POST,
        "/v2/domainnames",
        Some(&json!({
            "domainName": domain,
            "domainNameConfigurations": [{
                "certificateArn": "arn:aws:acm:us-east-1:000000000000:certificate/cert-1",
                "endpointType": "REGIONAL"
            }]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "CreateDomainName: {created}");
    assert_eq!(created["domainName"], domain);

    let (st_g, got) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/domainnames/{domain}"),
        None,
    )
    .await;
    assert_eq!(st_g, StatusCode::OK);
    assert_eq!(got["domainName"], domain);

    let (_, listed) = apigw_req(&srv, Method::GET, "/v2/domainnames", None).await;
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);

    let (st_u, _) = apigw_req(
        &srv,
        Method::PATCH,
        &format!("/v2/domainnames/{domain}"),
        Some(&json!({
            "domainNameConfigurations": [{
                "certificateArn": "arn:aws:acm:us-east-1:000000000000:certificate/cert-2",
                "endpointType": "REGIONAL"
            }]
        })),
    )
    .await;
    assert_eq!(st_u, StatusCode::OK);

    let (st_d, _) = apigw_req(
        &srv,
        Method::DELETE,
        &format!("/v2/domainnames/{domain}"),
        None,
    )
    .await;
    assert_eq!(st_d, StatusCode::NO_CONTENT);

    let (st_gone, _) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/domainnames/{domain}"),
        None,
    )
    .await;
    assert_eq!(st_gone, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1100_apigw_api_mapping_crud_under_domain_name() {
    let srv = TestServer::spawn().await;
    let api_id = create_http_api(&srv, &uid("map-api")).await;
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/stages"),
        Some(&json!({ "stageName": "prod" })),
    )
    .await;

    let domain = format!("{}.map.test", uid("d"));
    let (st_dn, _) = apigw_req(
        &srv,
        Method::POST,
        "/v2/domainnames",
        Some(&json!({ "domainName": domain })),
    )
    .await;
    assert_eq!(st_dn, StatusCode::CREATED);

    let (st_m, m) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/domainnames/{domain}/apimappings"),
        Some(&json!({
            "apiId": api_id,
            "stage": "prod",
            "apiMappingKey": "v1"
        })),
    )
    .await;
    assert_eq!(st_m, StatusCode::CREATED, "CreateApiMapping: {m}");
    let map_id = m["apiMappingId"].as_str().unwrap().to_owned();
    assert_eq!(m["apiMappingKey"], "v1");

    let (st_g, got) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/domainnames/{domain}/apimappings/{map_id}"),
        None,
    )
    .await;
    assert_eq!(st_g, StatusCode::OK);
    assert_eq!(got["apiId"], api_id);

    let (st_u, upd) = apigw_req(
        &srv,
        Method::PATCH,
        &format!("/v2/domainnames/{domain}/apimappings/{map_id}"),
        Some(&json!({
            "apiId": api_id,
            "stage": "prod",
            "apiMappingKey": "v2"
        })),
    )
    .await;
    assert_eq!(st_u, StatusCode::OK);
    assert_eq!(upd["apiMappingKey"], "v2");

    let (_, listed) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/domainnames/{domain}/apimappings"),
        None,
    )
    .await;
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);

    let (st_d, _) = apigw_req(
        &srv,
        Method::DELETE,
        &format!("/v2/domainnames/{domain}/apimappings/{map_id}"),
        None,
    )
    .await;
    assert_eq!(st_d, StatusCode::NO_CONTENT);

    let (st_gone, _) = apigw_req(
        &srv,
        Method::GET,
        &format!("/v2/domainnames/{domain}/apimappings/{map_id}"),
        None,
    )
    .await;
    assert_eq!(st_gone, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1101_apigw_vpc_link_crud_and_202_delete() {
    let srv = TestServer::spawn().await;

    let (st, created) = apigw_req(
        &srv,
        Method::POST,
        "/v2/vpclinks",
        Some(&json!({
            "name": "priv-link",
            "subnetIds": ["subnet-1111", "subnet-2222"],
            "securityGroupIds": ["sg-1234"]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "CreateVpcLink: {created}");
    let vl_id = created["vpcLinkId"].as_str().unwrap().to_owned();
    assert_eq!(created["name"], "priv-link");

    let (st_g, got) = apigw_req(&srv, Method::GET, &format!("/v2/vpclinks/{vl_id}"), None).await;
    assert_eq!(st_g, StatusCode::OK);
    assert_eq!(got["subnetIds"].as_array().unwrap().len(), 2);

    let (_, listed) = apigw_req(&srv, Method::GET, "/v2/vpclinks", None).await;
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);

    let (st_u, upd) = apigw_req(
        &srv,
        Method::PATCH,
        &format!("/v2/vpclinks/{vl_id}"),
        Some(&json!({ "name": "priv-link-v2" })),
    )
    .await;
    assert_eq!(st_u, StatusCode::OK);
    assert_eq!(upd["name"], "priv-link-v2");

    // DeleteVpcLink returns 202 Accepted per AWS spec.
    let (st_d, _) = apigw_req(&srv, Method::DELETE, &format!("/v2/vpclinks/{vl_id}"), None).await;
    assert_eq!(st_d, StatusCode::ACCEPTED);

    let (st_gone, _) = apigw_req(&srv, Method::GET, &format!("/v2/vpclinks/{vl_id}"), None).await;
    assert_eq!(st_gone, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1102_apigw_tags_create_get_update_untag_resource() {
    let srv = TestServer::spawn().await;
    let api_id = create_http_api(&srv, &uid("tag-api")).await;
    let arn_enc = format!("arn%3Aaws%3Aapigateway%3Aus-east-1%3A%3A%2Fapis%2F{api_id}");

    let (st1, _) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/tags/{arn_enc}"),
        Some(&json!({ "tags": { "env": "dev", "team": "edge", "drop": "me" } })),
    )
    .await;
    assert_eq!(st1, StatusCode::CREATED);

    // Overwrite env tag.
    let (st2, _) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/tags/{arn_enc}"),
        Some(&json!({ "tags": { "env": "prod" } })),
    )
    .await;
    assert_eq!(st2, StatusCode::CREATED);

    let (st_u, _) = apigw_req(
        &srv,
        Method::DELETE,
        &format!("/v2/tags/{arn_enc}?tagKeys=drop&tagKeys=team"),
        None,
    )
    .await;
    assert_eq!(st_u, StatusCode::NO_CONTENT);

    let (st_g, got) = apigw_req(&srv, Method::GET, &format!("/v2/tags/{arn_enc}"), None).await;
    assert_eq!(st_g, StatusCode::OK);
    let map = got["tags"].as_object().unwrap();
    assert_eq!(map.len(), 1);
    assert_eq!(map["env"], "prod");
}

#[tokio::test]
async fn e2e_1103_apigw_routing_precedence_exact_param_greedy_default() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();

    let (dev_url, _cap, _task) = spawn_mock_http_server(|req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        let body = json!({
            "routeKey": ev["routeKey"],
            "pathParameters": ev["pathParameters"]
        })
        .to_string();
        (
            200,
            vec![],
            json!({ "statusCode": 200, "body": body }).to_string(),
        )
    })
    .await;
    let fn_arn = make_dev_lambda(&lambda, &dev_url, "prec-fn").await;
    let api_id = create_http_api(&srv, &uid("prec-api")).await;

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
    let int_id = int["integrationId"].as_str().unwrap();

    for rk in ["$default", "GET /a/{proxy+}", "GET /a/{id}", "GET /a/b"] {
        let (st, _) = apigw_req(
            &srv,
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            Some(&json!({ "routeKey": rk, "target": format!("integrations/{int_id}") })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
    }
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/stages"),
        Some(&json!({ "stageName": "prod" })),
    )
    .await;

    for (path, expected_rk) in [
        ("/a/b", "GET /a/b"),
        ("/a/42", "GET /a/{id}"),
        ("/a/42/deep/nested", "GET /a/{proxy+}"),
        ("/completely/other", "$default"),
    ] {
        let (st, body) = srv
            .raw_http(
                Method::GET,
                &format!("/_aws/execute-api/{api_id}/prod{path}"),
                &[],
                None,
            )
            .await
            .unwrap();
        assert_eq!(st, StatusCode::OK);
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["routeKey"], expected_rk, "path={path}");
    }
}

#[tokio::test]
async fn e2e_1104_apigw_routing_any_method_vs_specific_method_and_mismatch_404() {
    let srv = TestServer::spawn().await;
    let api_id = create_http_api(&srv, &uid("meth-api")).await;
    let (_, int) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/integrations"),
        Some(&json!({ "integrationType": "MOCK" })),
    )
    .await;
    let target = format!("integrations/{}", int["integrationId"].as_str().unwrap());

    for rk in ["POST /submit", "ANY /health"] {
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
        Some(&json!({ "stageName": "prod" })),
    )
    .await;

    // GET /submit must 404; POST /submit succeeds.
    let (st_get, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/submit"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_get, StatusCode::NOT_FOUND);

    let (st_post, _) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/prod/submit"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_post, StatusCode::OK);

    // ANY /health matches GET, POST, PUT, DELETE.
    for m in [Method::GET, Method::POST, Method::PUT, Method::DELETE] {
        let (st, _) = srv
            .raw_http(
                m,
                &format!("/_aws/execute-api/{api_id}/prod/health"),
                &[],
                None,
            )
            .await
            .unwrap();
        assert_eq!(st, StatusCode::OK);
    }
}

#[tokio::test]
async fn e2e_1105_apigw_query_string_and_custom_header_forwarding_to_lambda() {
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
    let fn_arn = make_dev_lambda(&lambda, &dev_url, "qhf-fn").await;
    let api_id = create_http_api(&srv, &uid("qhf-api")).await;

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
    let target = format!("integrations/{}", int["integrationId"].as_str().unwrap());
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/routes"),
        Some(&json!({ "routeKey": "GET /echo", "target": target })),
    )
    .await;
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/stages"),
        Some(&json!({ "stageName": "prod" })),
    )
    .await;

    let (st, body) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/echo?a=1&b=hello%20world&flag="),
            &[("x-trace-id", "tr-999"), ("x-tenant", "acme")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let ev: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(ev["rawQueryString"], "a=1&b=hello%20world&flag=");
    assert_eq!(ev["queryStringParameters"]["a"], "1");
    assert_eq!(ev["queryStringParameters"]["b"], "hello world");
    assert_eq!(ev["headers"]["x-trace-id"], "tr-999");
    assert_eq!(ev["headers"]["x-tenant"], "acme");
}

#[tokio::test]
async fn e2e_1106_apigw_cors_preflight_options_returns_204_with_all_headers() {
    let srv = TestServer::spawn().await;
    let (st, api) = apigw_req(
        &srv,
        Method::POST,
        "/v2/apis",
        Some(&json!({
            "name": uid("cors-pf"),
            "protocolType": "HTTP",
            "corsConfiguration": {
                "allowOrigins": ["https://web.example.test"],
                "allowMethods": ["GET", "POST", "DELETE"],
                "allowHeaders": ["Authorization", "Content-Type"],
                "exposeHeaders": ["X-Request-Id"],
                "maxAge": 7200,
                "allowCredentials": true
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let api_id = api["apiId"].as_str().unwrap();
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/stages"),
        Some(&json!({ "stageName": "prod" })),
    )
    .await;

    let (st_opt, hdrs, _) = srv
        .raw_http_with_headers(
            Method::OPTIONS,
            &format!("/_aws/execute-api/{api_id}/prod/anything"),
            &[("origin", "https://web.example.test")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_opt, StatusCode::NO_CONTENT);
    assert_eq!(
        hdrs.get("access-control-allow-origin").unwrap(),
        "https://web.example.test"
    );
    assert_eq!(
        hdrs.get("access-control-allow-methods").unwrap(),
        "GET, POST, DELETE"
    );
    assert_eq!(
        hdrs.get("access-control-allow-headers").unwrap(),
        "Authorization, Content-Type"
    );
    assert_eq!(
        hdrs.get("access-control-expose-headers").unwrap(),
        "X-Request-Id"
    );
    assert_eq!(hdrs.get("access-control-max-age").unwrap(), "7200");
    assert_eq!(
        hdrs.get("access-control-allow-credentials").unwrap(),
        "true"
    );
}

#[tokio::test]
async fn e2e_1107_apigw_cors_actual_request_allowed_vs_disallowed_origin() {
    let srv = TestServer::spawn().await;
    let (_, api) = apigw_req(
        &srv,
        Method::POST,
        "/v2/apis",
        Some(&json!({
            "name": uid("cors-act"),
            "protocolType": "HTTP",
            "corsConfiguration": {
                "allowOrigins": ["https://allowed.test"],
                "exposeHeaders": ["X-Req-Id"],
                "allowCredentials": true
            }
        })),
    )
    .await;
    let api_id = api["apiId"].as_str().unwrap();
    let (_, int) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/integrations"),
        Some(&json!({ "integrationType": "MOCK" })),
    )
    .await;
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/routes"),
        Some(&json!({
            "routeKey": "GET /ping",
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

    // Allowed origin receives CORS headers.
    let (st1, h1, _) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/ping"),
            &[("origin", "https://allowed.test")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(
        h1.get("access-control-allow-origin").unwrap(),
        "https://allowed.test"
    );
    assert_eq!(h1.get("access-control-expose-headers").unwrap(), "X-Req-Id");
    assert_eq!(h1.get("access-control-allow-credentials").unwrap(), "true");

    // Disallowed origin must NOT receive access-control-allow-origin.
    let (st2, h2, _) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/ping"),
            &[("origin", "https://evil.test")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st2, StatusCode::OK);
    assert!(h2.get("access-control-allow-origin").is_none());
}

#[tokio::test]
async fn e2e_1108_apigw_cors_preflight_bypasses_jwt_authorizer() {
    let srv = TestServer::spawn().await;
    let (_, api) = apigw_req(
        &srv,
        Method::POST,
        "/v2/apis",
        Some(&json!({
            "name": uid("cors-auth"),
            "protocolType": "HTTP",
            "corsConfiguration": {
                "allowOrigins": ["*"],
                "allowMethods": ["GET"],
                "allowHeaders": ["Authorization"]
            }
        })),
    )
    .await;
    let api_id = api["apiId"].as_str().unwrap();
    let (_, int) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/integrations"),
        Some(&json!({ "integrationType": "MOCK" })),
    )
    .await;
    let (_, auth) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/authorizers"),
        Some(&json!({
            "name": "jwt",
            "authorizerType": "JWT",
            "identitySource": ["$request.header.Authorization"],
            "jwtConfiguration": { "issuer": "https://issuer.test", "audience": ["aud"] }
        })),
    )
    .await;
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/routes"),
        Some(&json!({
            "routeKey": "GET /secret",
            "authorizationType": "JWT",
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

    // OPTIONS preflight succeeds 204 without Authorization header.
    let (st_opt, _) = srv
        .raw_http(
            Method::OPTIONS,
            &format!("/_aws/execute-api/{api_id}/prod/secret"),
            &[("origin", "https://ui.test")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_opt, StatusCode::NO_CONTENT);

    // Actual GET without Authorization still returns 401.
    let (st_get, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/secret"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_get, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn e2e_1109_apigw_mock_integration_execution_returns_200() {
    let srv = TestServer::spawn().await;
    let api_id = create_http_api(&srv, &uid("mock-api")).await;
    let (_, int) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/integrations"),
        Some(&json!({ "integrationType": "MOCK" })),
    )
    .await;
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/routes"),
        Some(&json!({
            "routeKey": "GET /mock",
            "target": format!("integrations/{}", int["integrationId"].as_str().unwrap())
        })),
    )
    .await;
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/stages"),
        Some(&json!({ "stageName": "v1" })),
    )
    .await;

    let (st, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/v1/mock"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_1110_apigw_stage_variables_isolated_across_multiple_stages() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let (dev_url, _cap, _task) = spawn_mock_http_server(|req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        let out = json!({
            "stage": ev["requestContext"]["stage"],
            "vars": ev["stageVariables"]
        })
        .to_string();
        (
            200,
            vec![],
            json!({ "statusCode": 200, "body": out }).to_string(),
        )
    })
    .await;
    let fn_arn = make_dev_lambda(&lambda, &dev_url, "stgvar-fn").await;
    let api_id = create_http_api(&srv, &uid("stgvar-api")).await;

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
            "routeKey": "GET /env",
            "target": format!("integrations/{}", int["integrationId"].as_str().unwrap())
        })),
    )
    .await;

    for (stg, val) in [("dev", "sandbox"), ("prod", "live")] {
        let _ = apigw_req(
            &srv,
            Method::POST,
            &format!("/v2/apis/{api_id}/stages"),
            Some(&json!({
                "stageName": stg,
                "stageVariables": { "mode": val }
            })),
        )
        .await;
    }

    for (stg, val) in [("dev", "sandbox"), ("prod", "live")] {
        let (st, bytes) = srv
            .raw_http(
                Method::GET,
                &format!("/_aws/execute-api/{api_id}/{stg}/env"),
                &[],
                None,
            )
            .await
            .unwrap();
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["stage"], stg);
        assert_eq!(v["vars"]["mode"], val);
    }
}

#[tokio::test]
async fn e2e_1111_apigw_missing_api_or_stage_execution_returns_404() {
    let srv = TestServer::spawn().await;
    let api_id = create_http_api(&srv, &uid("miss-exec")).await;

    let (st_api, _) = srv
        .raw_http(
            Method::GET,
            "/_aws/execute-api/no-such-api/prod/hello",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_api, StatusCode::NOT_FOUND);

    let (st_stg, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/no-such-stage/hello"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_stg, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1112_apigw_delete_route_immediately_stops_live_traffic() {
    let srv = TestServer::spawn().await;
    let api_id = create_http_api(&srv, &uid("del-rt")).await;
    let (_, int) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/integrations"),
        Some(&json!({ "integrationType": "MOCK" })),
    )
    .await;
    let (_, rt) = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/routes"),
        Some(&json!({
            "routeKey": "GET /live",
            "target": format!("integrations/{}", int["integrationId"].as_str().unwrap())
        })),
    )
    .await;
    let rt_id = rt["routeId"].as_str().unwrap();
    let _ = apigw_req(
        &srv,
        Method::POST,
        &format!("/v2/apis/{api_id}/stages"),
        Some(&json!({ "stageName": "prod" })),
    )
    .await;

    let (st1, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/live"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st1, StatusCode::OK);

    let (st_del, _) = apigw_req(
        &srv,
        Method::DELETE,
        &format!("/v2/apis/{api_id}/routes/{rt_id}"),
        None,
    )
    .await;
    assert_eq!(st_del, StatusCode::NO_CONTENT);

    let (st2, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/live"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st2, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1113_apigw_get_apis_and_routes_pagination_max_results() {
    let srv = TestServer::spawn().await;
    let api_id = create_http_api(&srv, &uid("pg-rt")).await;
    for i in 0..4 {
        let (st, _) = apigw_req(
            &srv,
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            Some(&json!({ "routeKey": format!("GET /r{i}") })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
    }

    let mut seen = Vec::new();
    let mut token: Option<String> = None;
    let mut pages = 0;
    loop {
        let path = match token {
            Some(ref t) => format!("/v2/apis/{api_id}/routes?maxResults=2&nextToken={t}"),
            None => format!("/v2/apis/{api_id}/routes?maxResults=2"),
        };
        let (st, resp) = apigw_req(&srv, Method::GET, &path, None).await;
        assert_eq!(st, StatusCode::OK);
        pages += 1;
        for item in resp["items"].as_array().unwrap() {
            seen.push(item["routeKey"].as_str().unwrap().to_owned());
        }
        token = resp["nextToken"].as_str().map(str::to_owned);
        if token.is_none() {
            break;
        }
    }
    assert_eq!(pages, 2);
    assert_eq!(seen.len(), 4);

    // Ensure Bytes import is used cleanly via raw POST check.
    let (st_empty, _) = srv
        .raw_http(
            Method::GET,
            "/v2/apis?maxResults=1",
            &[],
            Some(Bytes::new()),
        )
        .await
        .unwrap();
    assert_eq!(st_empty, StatusCode::OK);
}
