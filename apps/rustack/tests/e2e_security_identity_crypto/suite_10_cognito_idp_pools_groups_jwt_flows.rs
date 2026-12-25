//! Suite 10: Cognito IDP User Pools, Clients, SignUp/Admin User Flows, Auth/Refresh/SignOut,
//! JWKS RSA Key Material, OpenID Discovery, JWT Claims & SimClock Expiry
//! (21 tests: e2e_1324..e2e_1344).

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::{
    harness::{TestServer, uid},
    helpers::decode_jwt_segment,
};

async fn create_pool_and_client(srv: &TestServer, prefix: &str) -> (String, String) {
    let (st, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid(prefix) }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "CreateUserPool: {pool}");
    let pool_id = pool["UserPool"]["Id"].as_str().unwrap().to_owned();

    let (st, client) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pool_id, "ClientName": "app-client" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "CreateUserPoolClient: {client}");
    let client_id = client["UserPoolClient"]["ClientId"]
        .as_str()
        .unwrap()
        .to_owned();
    (pool_id, client_id)
}

#[tokio::test]
async fn e2e_1324_cognito_user_pool_create_describe_list_delete_and_not_found() {
    let srv = TestServer::spawn().await;
    let pname = uid("pool-crud");
    let (st, c) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": pname }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let pid = c["UserPool"]["Id"].as_str().unwrap().to_owned();
    assert!(pid.starts_with("us-east-1_"));
    assert!(c["UserPool"]["Arn"].as_str().unwrap().contains(&pid));
    assert_eq!(c["UserPool"]["Status"], "Enabled");

    let (st_d, desc) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.DescribeUserPool",
            &json!({ "UserPoolId": pid }),
        )
        .await;
    assert_eq!(st_d, StatusCode::OK);
    assert_eq!(desc["UserPool"]["Name"], pname);

    let (st_l, listed) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.ListUserPools",
            &json!({ "MaxResults": 10 }),
        )
        .await;
    assert_eq!(st_l, StatusCode::OK);
    assert!(
        listed["UserPools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["Id"] == pid)
    );

    assert_eq!(
        srv.json_rpc(
            "AWSCognitoIdentityProviderService.DeleteUserPool",
            &json!({ "UserPoolId": pid })
        )
        .await
        .0,
        StatusCode::OK
    );

    let (st_nf, err) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.DescribeUserPool",
            &json!({ "UserPoolId": pid }),
        )
        .await;
    assert_eq!(st_nf, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "ResourceNotFoundException");
}

#[tokio::test]
async fn e2e_1325_cognito_describe_user_pool_tracks_estimated_number_of_users() {
    let srv = TestServer::spawn().await;
    let (pool_id, _) = create_pool_and_client(&srv, "est-cnt").await;

    let (_, d0) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.DescribeUserPool",
            &json!({ "UserPoolId": pool_id }),
        )
        .await;
    assert_eq!(d0["UserPool"]["EstimatedNumberOfUsers"], 0);

    for u in ["u1", "u2", "u3"] {
        assert_eq!(
            srv.json_rpc(
                "AWSCognitoIdentityProviderService.AdminCreateUser",
                &json!({ "UserPoolId": pool_id, "Username": u })
            )
            .await
            .0,
            StatusCode::OK
        );
    }
    let (_, d3) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.DescribeUserPool",
            &json!({ "UserPoolId": pool_id }),
        )
        .await;
    assert_eq!(d3["UserPool"]["EstimatedNumberOfUsers"], 3);

    assert_eq!(
        srv.json_rpc(
            "AWSCognitoIdentityProviderService.AdminDeleteUser",
            &json!({ "UserPoolId": pool_id, "Username": "u2" })
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, d2) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.DescribeUserPool",
            &json!({ "UserPoolId": pool_id }),
        )
        .await;
    assert_eq!(d2["UserPool"]["EstimatedNumberOfUsers"], 2);
}

#[tokio::test]
async fn e2e_1326_cognito_delete_user_pool_invalidates_clients_and_jwks_endpoint() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id) = create_pool_and_client(&srv, "del-pool").await;

    // JWKS returns 200 before delete.
    let (st_before, _) = srv
        .raw_http(
            Method::GET,
            &format!("/{pool_id}/.well-known/jwks.json"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_before, StatusCode::OK);

    assert_eq!(
        srv.json_rpc(
            "AWSCognitoIdentityProviderService.DeleteUserPool",
            &json!({ "UserPoolId": pool_id })
        )
        .await
        .0,
        StatusCode::OK
    );

    // Client lookup fails and JWKS no longer serves 200.
    let (st_su, err) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.SignUp",
            &json!({ "ClientId": client_id, "Username": "alice", "Password": "Password1!" }),
        )
        .await;
    assert_eq!(st_su, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "ResourceNotFoundException");

    let (st_after, _) = srv
        .raw_http(
            Method::GET,
            &format!("/{pool_id}/.well-known/jwks.json"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_ne!(st_after, StatusCode::OK);
}

#[tokio::test]
async fn e2e_1327_cognito_multiple_clients_per_pool_listed_and_isolated() {
    let srv = TestServer::spawn().await;
    let (pool_id, c1) = create_pool_and_client(&srv, "multi-cli").await;
    let (st, c2_resp) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pool_id, "ClientName": "mobile-client" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let c2 = c2_resp["UserPoolClient"]["ClientId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(c1, c2);

    let (st_l, listed) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.ListUserPoolClients",
            &json!({ "UserPoolId": pool_id }),
        )
        .await;
    assert_eq!(st_l, StatusCode::OK);
    let ids: Vec<&str> = listed["UserPoolClients"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["ClientId"].as_str())
        .collect();
    assert!(ids.contains(&c1.as_str()) && ids.contains(&c2.as_str()));
}

#[tokio::test]
async fn e2e_1328_cognito_signup_unconfirmed_user_blocked_from_initiate_auth() {
    let srv = TestServer::spawn().await;
    let (_, client_id) = create_pool_and_client(&srv, "unconf").await;

    let (st_su, su) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.SignUp",
            &json!({
                "ClientId": client_id,
                "Username": "pending-bob",
                "Password": "SecretPassword1!"
            }),
        )
        .await;
    assert_eq!(st_su, StatusCode::OK);
    assert_eq!(su["UserConfirmed"], false);
    assert!(su["UserSub"].as_str().is_some());

    // InitiateAuth before confirmation returns UserNotConfirmedException.
    let (st_auth, err) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "pending-bob", "PASSWORD": "SecretPassword1!" }
            }),
        )
        .await;
    assert_eq!(st_auth, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "UserNotConfirmedException");
}

#[tokio::test]
async fn e2e_1329_cognito_confirm_signup_enables_user_password_auth_and_id_claims() {
    let srv = TestServer::spawn().await;
    let (_, client_id) = create_pool_and_client(&srv, "conf-ok").await;

    let (_, su) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.SignUp",
            &json!({
                "ClientId": client_id,
                "Username": "carol",
                "Password": "StrongPassword1!",
                "UserAttributes": [
                    { "Name": "email", "Value": "carol@example.com" },
                    { "Name": "custom:tenant", "Value": "acme" }
                ]
            }),
        )
        .await;
    let sub = su["UserSub"].as_str().unwrap().to_owned();

    assert_eq!(
        srv.json_rpc(
            "AWSCognitoIdentityProviderService.ConfirmSignUp",
            &json!({
                "ClientId": client_id,
                "Username": "carol",
                "ConfirmationCode": "000000"
            })
        )
        .await
        .0,
        StatusCode::OK
    );

    let (st_auth, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "carol", "PASSWORD": "StrongPassword1!" }
            }),
        )
        .await;
    assert_eq!(st_auth, StatusCode::OK);
    let id_tok = auth["AuthenticationResult"]["IdToken"].as_str().unwrap();
    let claims = decode_jwt_segment(id_tok, 1);
    assert_eq!(claims["sub"], sub);
    assert_eq!(claims["email"], "carol@example.com");
    assert_eq!(claims["custom:tenant"], "acme");
    assert_eq!(claims["aud"], client_id);
}

#[tokio::test]
async fn e2e_1330_cognito_admin_create_user_default_and_custom_temp_password_auth() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id) = create_pool_and_client(&srv, "adm-cr").await;

    // Default temporary password when TemporaryPassword omitted is "TempPass123!".
    let (st1, u1) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminCreateUser",
            &json!({ "UserPoolId": pool_id, "Username": "def-user" }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(u1["User"]["UserStatus"], "CONFIRMED");

    let (st_a1, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminInitiateAuth",
            &json!({
                "UserPoolId": pool_id,
                "ClientId": client_id,
                "AuthFlow": "ADMIN_USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "def-user", "PASSWORD": "TempPass123!" }
            }),
        )
        .await;
    assert_eq!(st_a1, StatusCode::OK);

    // Custom TemporaryPassword works too.
    assert_eq!(
        srv.json_rpc(
            "AWSCognitoIdentityProviderService.AdminCreateUser",
            &json!({
                "UserPoolId": pool_id,
                "Username": "cust-user",
                "TemporaryPassword": "MyCustom#99"
            })
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st_a2, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "cust-user", "PASSWORD": "MyCustom#99" }
            }),
        )
        .await;
    assert_eq!(st_a2, StatusCode::OK);
}

#[tokio::test]
async fn e2e_1331_cognito_admin_confirm_signup_and_admin_get_user_status_transition() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id) = create_pool_and_client(&srv, "adm-conf").await;

    assert_eq!(
        srv.json_rpc(
            "AWSCognitoIdentityProviderService.SignUp",
            &json!({ "ClientId": client_id, "Username": "dave", "Password": "Password1!" })
        )
        .await
        .0,
        StatusCode::OK
    );

    let (_, g1) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminGetUser",
            &json!({ "UserPoolId": pool_id, "Username": "dave" }),
        )
        .await;
    assert_eq!(g1["UserStatus"], "UNCONFIRMED");

    assert_eq!(
        srv.json_rpc(
            "AWSCognitoIdentityProviderService.AdminConfirmSignUp",
            &json!({ "UserPoolId": pool_id, "Username": "dave" })
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, g2) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminGetUser",
            &json!({ "UserPoolId": pool_id, "Username": "dave" }),
        )
        .await;
    assert_eq!(g2["UserStatus"], "CONFIRMED");
}

#[tokio::test]
async fn e2e_1332_cognito_admin_set_user_password_auto_confirms_and_rotates_secret() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id) = create_pool_and_client(&srv, "set-pw").await;

    // Unconfirmed SignUp user becomes confirmed after AdminSetUserPassword.
    assert_eq!(
        srv.json_rpc(
            "AWSCognitoIdentityProviderService.SignUp",
            &json!({ "ClientId": client_id, "Username": "erin", "Password": "OldPassword1!" })
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        srv.json_rpc(
            "AWSCognitoIdentityProviderService.AdminSetUserPassword",
            &json!({
                "UserPoolId": pool_id,
                "Username": "erin",
                "Password": "NewPassword2!",
                "Permanent": true
            })
        )
        .await
        .0,
        StatusCode::OK
    );

    // Old password rejected, new password succeeds.
    assert_eq!(
        srv.json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "erin", "PASSWORD": "OldPassword1!" }
            })
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        srv.json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "erin", "PASSWORD": "NewPassword2!" }
            })
        )
        .await
        .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn e2e_1333_cognito_admin_initiate_auth_with_explicit_pool_id_and_wrong_password() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id) = create_pool_and_client(&srv, "adm-auth").await;
    assert_eq!(
        srv.json_rpc(
            "AWSCognitoIdentityProviderService.AdminCreateUser",
            &json!({
                "UserPoolId": pool_id,
                "Username": "frank",
                "TemporaryPassword": "RightPass1!"
            })
        )
        .await
        .0,
        StatusCode::OK
    );

    let (st_bad, err) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminInitiateAuth",
            &json!({
                "UserPoolId": pool_id,
                "ClientId": client_id,
                "AuthFlow": "ADMIN_USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "frank", "PASSWORD": "WrongPassword!" }
            }),
        )
        .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "NotAuthorizedException");

    let (st_ok, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminInitiateAuth",
            &json!({
                "UserPoolId": pool_id,
                "ClientId": client_id,
                "AuthFlow": "ADMIN_USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "frank", "PASSWORD": "RightPass1!" }
            }),
        )
        .await;
    assert_eq!(st_ok, StatusCode::OK);
    assert_eq!(auth["AuthenticationResult"]["TokenType"], "Bearer");
    assert_eq!(auth["AuthenticationResult"]["ExpiresIn"], 3600);
}

#[tokio::test]
async fn e2e_1334_cognito_refresh_token_auth_issues_fresh_tokens_and_rejects_bad_token() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id) = create_pool_and_client(&srv, "ref-tok").await;
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminCreateUser",
            &json!({
                "UserPoolId": pool_id,
                "Username": "grace",
                "TemporaryPassword": "Password1!"
            }),
        )
        .await;

    let (_, auth1) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "grace", "PASSWORD": "Password1!" }
            }),
        )
        .await;
    let rt1 = auth1["AuthenticationResult"]["RefreshToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let acc1 = auth1["AuthenticationResult"]["AccessToken"]
        .as_str()
        .unwrap()
        .to_owned();

    let (st2, auth2) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "REFRESH_TOKEN_AUTH",
                "AuthParameters": { "REFRESH_TOKEN": rt1 }
            }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    let acc2 = auth2["AuthenticationResult"]["AccessToken"]
        .as_str()
        .unwrap();
    assert_ne!(acc1, acc2);

    // Invalid refresh token rejected.
    let (st_bad, err) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "REFRESH_TOKEN_AUTH",
                "AuthParameters": { "REFRESH_TOKEN": "rt_invalid_token_xyz" }
            }),
        )
        .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "NotAuthorizedException");
}

#[tokio::test]
async fn e2e_1335_cognito_refresh_token_cross_client_mismatch_rejected() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_a) = create_pool_and_client(&srv, "rt-iso").await;
    let (_, c_b) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pool_id, "ClientName": "client-b" }),
        )
        .await;
    let client_b = c_b["UserPoolClient"]["ClientId"]
        .as_str()
        .unwrap()
        .to_owned();

    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminCreateUser",
            &json!({
                "UserPoolId": pool_id,
                "Username": "heidi",
                "TemporaryPassword": "Password1!"
            }),
        )
        .await;
    let (_, auth_a) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_a,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "heidi", "PASSWORD": "Password1!" }
            }),
        )
        .await;
    let rt_a = auth_a["AuthenticationResult"]["RefreshToken"]
        .as_str()
        .unwrap();

    // Using client_a's refresh token against client_b must fail with NotAuthorizedException.
    let (st, err) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_b,
                "AuthFlow": "REFRESH_TOKEN_AUTH",
                "AuthParameters": { "REFRESH_TOKEN": rt_a }
            }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "NotAuthorizedException");
}

#[tokio::test]
async fn e2e_1336_cognito_get_user_with_access_token_returns_sub_and_custom_attributes() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id) = create_pool_and_client(&srv, "getu").await;
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminCreateUser",
            &json!({
                "UserPoolId": pool_id,
                "Username": "ivan",
                "TemporaryPassword": "Password1!",
                "UserAttributes": [
                    { "Name": "email", "Value": "ivan@corp.io" },
                    { "Name": "department", "Value": "security" }
                ]
            }),
        )
        .await;
    let (_, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "ivan", "PASSWORD": "Password1!" }
            }),
        )
        .await;
    let acc = auth["AuthenticationResult"]["AccessToken"]
        .as_str()
        .unwrap();

    let (st, u) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": acc }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(u["Username"], "ivan");
    let attrs = u["UserAttributes"].as_array().unwrap();
    assert!(attrs.iter().any(|a| a["Name"] == "sub"));
    assert!(
        attrs
            .iter()
            .any(|a| a["Name"] == "email" && a["Value"] == "ivan@corp.io")
    );
    assert!(
        attrs
            .iter()
            .any(|a| a["Name"] == "department" && a["Value"] == "security")
    );
}

#[tokio::test]
async fn e2e_1337_cognito_global_sign_out_revokes_access_token_for_get_user() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id) = create_pool_and_client(&srv, "signout").await;
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminCreateUser",
            &json!({
                "UserPoolId": pool_id,
                "Username": "judy",
                "TemporaryPassword": "Password1!"
            }),
        )
        .await;
    let (_, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "judy", "PASSWORD": "Password1!" }
            }),
        )
        .await;
    let acc = auth["AuthenticationResult"]["AccessToken"]
        .as_str()
        .unwrap();

    assert_eq!(
        srv.json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": acc })
        )
        .await
        .0,
        StatusCode::OK
    );

    assert_eq!(
        srv.json_rpc(
            "AWSCognitoIdentityProviderService.GlobalSignOut",
            &json!({ "AccessToken": acc })
        )
        .await
        .0,
        StatusCode::OK
    );

    let (st_rev, err) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": acc }),
        )
        .await;
    assert_eq!(st_rev, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "NotAuthorizedException");
}

#[tokio::test]
async fn e2e_1338_cognito_admin_delete_user_removes_from_list_and_blocks_relogin() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id) = create_pool_and_client(&srv, "delu").await;
    for u in ["keep", "remove"] {
        let _ = srv
            .json_rpc(
                "AWSCognitoIdentityProviderService.AdminCreateUser",
                &json!({
                    "UserPoolId": pool_id,
                    "Username": u,
                    "TemporaryPassword": "Password1!"
                }),
            )
            .await;
    }

    assert_eq!(
        srv.json_rpc(
            "AWSCognitoIdentityProviderService.AdminDeleteUser",
            &json!({ "UserPoolId": pool_id, "Username": "remove" })
        )
        .await
        .0,
        StatusCode::OK
    );

    let (_, list) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.ListUsers",
            &json!({ "UserPoolId": pool_id }),
        )
        .await;
    let names: Vec<&str> = list["Users"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|u| u["Username"].as_str())
        .collect();
    assert_eq!(names, vec!["keep"]);

    // Deleted user cannot log in.
    assert_eq!(
        srv.json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "remove", "PASSWORD": "Password1!" }
            })
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_1339_cognito_jwks_json_rsa_modulus_exponent_and_kid_match_jwt_header() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id) = create_pool_and_client(&srv, "jwks-rsa").await;
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminCreateUser",
            &json!({
                "UserPoolId": pool_id,
                "Username": "mallory",
                "TemporaryPassword": "Password1!"
            }),
        )
        .await;
    let (_, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "mallory", "PASSWORD": "Password1!" }
            }),
        )
        .await;
    let id_tok = auth["AuthenticationResult"]["IdToken"].as_str().unwrap();
    let hdr = decode_jwt_segment(id_tok, 0);
    assert_eq!(hdr["alg"], "RS256");
    assert_eq!(hdr["typ"], "JWT");

    let (st, raw) = srv
        .raw_http(
            Method::GET,
            &format!("/{pool_id}/.well-known/jwks.json"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let jwks: Value = serde_json::from_slice(&raw).unwrap();
    let jwk = &jwks["keys"][0];
    assert_eq!(jwk["kty"], "RSA");
    assert_eq!(jwk["alg"], "RS256");
    assert_eq!(jwk["use"], "sig");
    assert_eq!(jwk["kid"], hdr["kid"]);

    // RSA-2048 modulus is 256 bytes and standard public exponent is 65537 (AQAB).
    let n = URL_SAFE_NO_PAD.decode(jwk["n"].as_str().unwrap()).unwrap();
    let e = URL_SAFE_NO_PAD.decode(jwk["e"].as_str().unwrap()).unwrap();
    assert_eq!(n.len(), 256);
    assert_eq!(e, vec![0x01, 0x00, 0x01]);
}

#[tokio::test]
async fn e2e_1340_cognito_openid_configuration_discovery_matches_issuer_and_jwks_uri() {
    let srv = TestServer::spawn().await;
    let (pool_id, _) = create_pool_and_client(&srv, "oidc-disc").await;

    let (st, raw) = srv
        .raw_http(
            Method::GET,
            &format!("/{pool_id}/.well-known/openid-configuration"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let cfg: Value = serde_json::from_slice(&raw).unwrap();
    let issuer = cfg["issuer"].as_str().unwrap();
    assert!(issuer.ends_with(&format!("/{pool_id}")));
    assert_eq!(
        cfg["jwks_uri"].as_str().unwrap(),
        format!("{issuer}/.well-known/jwks.json")
    );
    assert_eq!(
        cfg["id_token_signing_alg_values_supported"],
        json!(["RS256"])
    );
}

#[tokio::test]
async fn e2e_1341_cognito_jwt_id_and_access_token_claims_structure_and_token_use() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id) = create_pool_and_client(&srv, "claims").await;
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminCreateUser",
            &json!({
                "UserPoolId": pool_id,
                "Username": "oscar",
                "TemporaryPassword": "Password1!"
            }),
        )
        .await;
    let (_, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "oscar", "PASSWORD": "Password1!" }
            }),
        )
        .await;

    let id_claims =
        decode_jwt_segment(auth["AuthenticationResult"]["IdToken"].as_str().unwrap(), 1);
    assert_eq!(id_claims["token_use"], "id");
    assert_eq!(id_claims["aud"], client_id);
    assert_eq!(id_claims["cognito:username"], "oscar");
    assert!(id_claims["iss"].as_str().unwrap().ends_with(&pool_id));
    assert!(id_claims["cognito:groups"].is_array());
    assert_eq!(
        id_claims["exp"].as_i64().unwrap() - id_claims["iat"].as_i64().unwrap(),
        3600
    );

    let acc_claims = decode_jwt_segment(
        auth["AuthenticationResult"]["AccessToken"]
            .as_str()
            .unwrap(),
        1,
    );
    assert_eq!(acc_claims["token_use"], "access");
    assert_eq!(acc_claims["client_id"], client_id);
    assert_eq!(acc_claims["username"], "oscar");
    assert_eq!(acc_claims["sub"], id_claims["sub"]);
    assert!(acc_claims["scope"].as_str().unwrap().contains("openid"));
}

#[tokio::test]
async fn e2e_1342_cognito_jwt_verifies_cryptographically_with_jwks_rsa_key() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id) = create_pool_and_client(&srv, "sig-tamper").await;
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminCreateUser",
            &json!({
                "UserPoolId": pool_id,
                "Username": "peggy",
                "TemporaryPassword": "Password1!"
            }),
        )
        .await;
    let (_, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "peggy", "PASSWORD": "Password1!" }
            }),
        )
        .await;
    let acc = auth["AuthenticationResult"]["AccessToken"]
        .as_str()
        .unwrap();

    // Verify RSA-2048 signature is 256 bytes.
    let parts: Vec<&str> = acc.split('.').collect();
    assert_eq!(parts.len(), 3);
    let mut sig = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
    assert_eq!(sig.len(), 256);

    // Tampering a single bit of the signature must fail RS256 verification on GetUser.
    sig[0] ^= 0x01;
    let tampered_sig_tok = format!("{}.{}.{}", parts[0], parts[1], URL_SAFE_NO_PAD.encode(&sig));
    let (st_bad_sig, err1) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": tampered_sig_tok }),
        )
        .await;
    assert_eq!(st_bad_sig, StatusCode::BAD_REQUEST);
    assert_eq!(err1["__type"], "NotAuthorizedException");

    // Tampering the payload while keeping the original signature must also fail.
    let mut claims = decode_jwt_segment(acc, 1);
    claims["username"] = json!("admin");
    let forged_payload = URL_SAFE_NO_PAD.encode(claims.to_string().as_bytes());
    let forged_tok = format!("{}.{}.{}", parts[0], forged_payload, parts[2]);
    let (st_forged, err2) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": forged_tok }),
        )
        .await;
    assert_eq!(st_forged, StatusCode::BAD_REQUEST);
    assert_eq!(err2["__type"], "NotAuthorizedException");
}

#[tokio::test]
async fn e2e_1343_cognito_simclock_expires_access_token_while_refresh_reissues_valid() {
    let srv = TestServer::spawn().await;
    let (pool_id, client_id) = create_pool_and_client(&srv, "clk-ref").await;
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminCreateUser",
            &json!({
                "UserPoolId": pool_id,
                "Username": "sybil",
                "TemporaryPassword": "Password1!"
            }),
        )
        .await;
    let (_, auth1) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "sybil", "PASSWORD": "Password1!" }
            }),
        )
        .await;
    let acc1 = auth1["AuthenticationResult"]["AccessToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let rt1 = auth1["AuthenticationResult"]["RefreshToken"]
        .as_str()
        .unwrap()
        .to_owned();

    // Advance SimClock past 3600s -> old access token expires.
    srv.advance_clock(3610, false).await;
    let (st_exp, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": acc1 }),
        )
        .await;
    assert_eq!(st_exp, StatusCode::BAD_REQUEST);

    // Refresh token mints a new access token valid under the advanced SimClock.
    let (st_ref, auth2) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "REFRESH_TOKEN_AUTH",
                "AuthParameters": { "REFRESH_TOKEN": rt1 }
            }),
        )
        .await;
    assert_eq!(st_ref, StatusCode::OK);
    let acc2 = auth2["AuthenticationResult"]["AccessToken"]
        .as_str()
        .unwrap();
    let (st_ok, u) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": acc2 }),
        )
        .await;
    assert_eq!(st_ok, StatusCode::OK);
    assert_eq!(u["Username"], "sybil");
}

#[tokio::test]
async fn e2e_1344_cognito_missing_required_fields_and_unsupported_action_return_400() {
    let srv = TestServer::spawn().await;
    let (st1, e1) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({}),
        )
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);
    assert_eq!(e1["__type"], "InvalidParameterException");

    let (st2, e2) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.NonExistentOperation",
            &json!({}),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
    assert_eq!(e2["__type"], "InvalidAction");
}
