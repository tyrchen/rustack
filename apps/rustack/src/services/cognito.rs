//! Lightweight pure-Rust Amazon Cognito User Pools (`cognito-idp`) provider
//! with real RSA-2048 RS256 JWT signing (`aws-lc-rs`), live JWKS discovery
//! (`GET /{poolId}/.well-known/jwks.json`), and `SimClock`-driven token expiry.

use std::{collections::HashMap, convert::Infallible, future::Future, pin::Pin, sync::Arc};

use aws_lc_rs::{
    encoding::AsDer,
    rand::SystemRandom,
    rsa::{KeySize, OAEP_SHA256_MGF1SHA256, PrivateDecryptingKey, PublicEncryptingKey},
    signature::{
        KeyPair, RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_SHA256, RsaKeyPair, UnparsedPublicKey,
    },
};
use base64::Engine;
use dashmap::DashMap;
use http::StatusCode;
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use crate::service::{GatewayBody, ServiceRouter, gateway_body_from_string};

const MAX_COGNITO_BODY_BYTES: usize = 1024 * 1024;

#[derive(Debug)]
struct PoolKeyMaterial {
    kid: String,
    key_pair: RsaKeyPair,
    public_key_der: Vec<u8>,
    n_b64url: String,
    e_b64url: String,
}

impl PoolKeyMaterial {
    fn generate(pool_id: &str) -> Self {
        Self::generate_with_generation(pool_id, 1)
    }

    fn generate_with_generation(pool_id: &str, generation: u64) -> Self {
        let priv_key =
            PrivateDecryptingKey::generate(KeySize::Rsa2048).expect("RSA-2048 keygen must succeed");
        let pkcs8 = priv_key
            .as_der()
            .expect("PKCS8 DER export must succeed")
            .as_ref()
            .to_vec();
        let pub_key: PublicEncryptingKey = priv_key.public_key();
        let spki_der = pub_key
            .as_der()
            .expect("SPKI DER export must succeed")
            .as_ref()
            .to_vec();
        let key_pair = RsaKeyPair::from_pkcs8(&pkcs8).expect("RsaKeyPair from PKCS8 must succeed");
        let public_key_der = key_pair.public_key().as_ref().to_vec();
        let (n_bytes, e_bytes) = parse_rsa_spki_components(&spki_der);
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let _ = OAEP_SHA256_MGF1SHA256;
        Self {
            kid: format!("{pool_id}-rs256-{generation}"),
            key_pair,
            public_key_der,
            n_b64url: engine.encode(n_bytes),
            e_b64url: engine.encode(e_bytes),
        }
    }

    fn sign_jwt(&self, claims: &Value) -> Result<String, String> {
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header = json!({
            "alg": "RS256",
            "typ": "JWT",
            "kid": self.kid,
        });
        let header_b64 = engine.encode(header.to_string().as_bytes());
        let payload_b64 = engine.encode(claims.to_string().as_bytes());
        let signing_input = format!("{header_b64}.{payload_b64}");
        let mut sig = vec![0u8; self.key_pair.public_modulus_len()];
        let rng = SystemRandom::new();
        self.key_pair
            .sign(&RSA_PKCS1_SHA256, &rng, signing_input.as_bytes(), &mut sig)
            .map_err(|_| "RS256 signing failed".to_owned())?;
        let sig_b64 = engine.encode(&sig);
        Ok(format!("{signing_input}.{sig_b64}"))
    }

    fn verify_jwt(&self, token: &str) -> Result<Value, String> {
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let mut parts = token.split('.');
        let hdr_b64 = parts.next().ok_or("missing header")?;
        let pay_b64 = parts.next().ok_or("missing payload")?;
        let sig_b64 = parts.next().ok_or("missing signature")?;
        if parts.next().is_some() {
            return Err("invalid JWT structure".to_owned());
        }
        let signing_input = format!("{hdr_b64}.{pay_b64}");
        let sig = engine
            .decode(sig_b64)
            .map_err(|e| format!("invalid signature base64url: {e}"))?;
        let verifier = UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, &self.public_key_der);
        verifier
            .verify(signing_input.as_bytes(), &sig)
            .map_err(|_| "RS256 signature verification failed".to_owned())?;
        let pay_bytes = engine
            .decode(pay_b64)
            .map_err(|e| format!("invalid payload base64url: {e}"))?;
        serde_json::from_slice(&pay_bytes).map_err(|e| format!("invalid claims JSON: {e}"))
    }

    fn jwk(&self) -> Value {
        json!({
            "kty": "RSA",
            "alg": "RS256",
            "use": "sig",
            "kid": self.kid,
            "n": self.n_b64url,
            "e": self.e_b64url,
        })
    }
}

/// Minimal ASN.1 DER extractor for RSA modulus `n` and exponent `e` from X.509 SPKI.
fn parse_rsa_spki_components(spki: &[u8]) -> (Vec<u8>, Vec<u8>) {
    fn read_tlv(data: &[u8]) -> Option<(u8, &[u8], &[u8])> {
        let &tag = data.first()?;
        let &len0 = data.get(1)?;
        let (len, hdr_len) = if len0 & 0x80 == 0 {
            (usize::from(len0), 2usize)
        } else {
            let num_bytes = usize::from(len0 & 0x7F);
            if num_bytes == 0 || num_bytes > 4 || data.len() < 2 + num_bytes {
                return None;
            }
            let mut l = 0usize;
            for &b in &data[2..2 + num_bytes] {
                l = (l << 8) | usize::from(b);
            }
            (l, 2 + num_bytes)
        };
        let end = hdr_len.checked_add(len)?;
        if end > data.len() {
            return None;
        }
        Some((tag, &data[hdr_len..end], &data[end..]))
    }

    // SubjectPublicKeyInfo ::= SEQUENCE { algorithm SEQUENCE, subjectPublicKey BIT STRING }
    let inner = read_tlv(spki).map_or(spki, |(_, v, _)| v);
    let after_alg = read_tlv(inner).map_or(&[][..], |(_, _, rem)| rem);
    let bit_str = read_tlv(after_alg).map_or(&[][..], |(_, v, _)| v);
    // BIT STRING starts with 1 unused-bits byte (0x00), followed by RSAPublicKey SEQUENCE
    let rsa_seq_bytes = bit_str.get(1..).unwrap_or(&[]);
    let rsa_seq = read_tlv(rsa_seq_bytes).map_or(&[][..], |(_, v, _)| v);
    let (_, n_raw, rem) = read_tlv(rsa_seq).unwrap_or((0, &[], &[]));
    let (_, e_raw, _) = read_tlv(rem).unwrap_or((0, &[], &[]));
    // Strip leading ASN.1 sign-padding zero byte if present.
    let n = n_raw.strip_prefix(&[0]).unwrap_or(n_raw).to_vec();
    let e = e_raw.strip_prefix(&[0]).unwrap_or(e_raw).to_vec();
    (n, e)
}

#[derive(Debug, Clone)]
struct UserRecord {
    username: String,
    sub: String,
    password: String,
    confirmed: bool,
    enabled: bool,
    attributes: HashMap<String, String>,
    groups: Vec<String>,
    created_epoch: i64,
}

#[derive(Debug, Clone)]
struct GroupRecord {
    group_name: String,
    description: Option<String>,
    precedence: Option<i64>,
    role_arn: Option<String>,
    created_epoch: i64,
}

#[derive(Debug, Clone)]
struct ClientRecord {
    client_id: String,
    client_name: String,
    pool_id: String,
}

#[derive(Debug, Clone)]
struct UserPoolRecord {
    id: String,
    name: String,
    arn: String,
    created_epoch: i64,
    key_generation: u64,
    keys: Arc<PoolKeyMaterial>,
    previous_keys: Vec<Arc<PoolKeyMaterial>>,
    clients: HashMap<String, ClientRecord>,
    users: HashMap<String, UserRecord>,
    groups: HashMap<String, GroupRecord>,
}

/// In-memory hot snapshot of Cognito User Pools state.
#[derive(Debug, Clone)]
pub(crate) struct CognitoSnapshot {
    pools: Vec<(String, UserPoolRecord)>,
    client_to_pool: Vec<(String, String)>,
    refresh_tokens: Vec<(String, (String, String, String))>,
    revoked_tokens: Vec<String>,
}

/// Pure-Rust in-memory Amazon Cognito User Pools provider.
#[derive(Debug)]
pub(crate) struct RustackCognito {
    region: String,
    account_id: String,
    issuer_base: String,
    pools: DashMap<String, UserPoolRecord>,
    client_to_pool: DashMap<String, String>,
    /// Maps active refresh tokens to `(pool_id, client_id, username)`.
    refresh_tokens: DashMap<String, (String, String, String)>,
    /// Revoked access tokens (via `GlobalSignOut`).
    revoked_tokens: DashMap<String, ()>,
    /// Optional shared chaos fault registry for cascading `cognito-idp` dependency outages.
    faults: Option<Arc<rustack_core::faults::FaultRegistry>>,
}

impl RustackCognito {
    pub(crate) fn new(region: String, account_id: String, issuer_base: String) -> Self {
        Self {
            region,
            account_id,
            issuer_base,
            pools: DashMap::new(),
            client_to_pool: DashMap::new(),
            refresh_tokens: DashMap::new(),
            revoked_tokens: DashMap::new(),
            faults: None,
        }
    }

    pub(crate) fn with_faults(mut self, faults: Arc<rustack_core::faults::FaultRegistry>) -> Self {
        self.faults = Some(faults);
        self
    }

    /// Clear all Cognito User Pools, clients, users, refresh tokens, and revocations.
    pub(crate) fn reset(&self) {
        self.pools.clear();
        self.client_to_pool.clear();
        self.refresh_tokens.clear();
        self.revoked_tokens.clear();
    }

    pub(crate) fn export_snapshot(&self) -> CognitoSnapshot {
        CognitoSnapshot {
            pools: self
                .pools
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            client_to_pool: self
                .client_to_pool
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            refresh_tokens: self
                .refresh_tokens
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            revoked_tokens: self
                .revoked_tokens
                .iter()
                .map(|e| e.key().clone())
                .collect(),
        }
    }

    pub(crate) fn import_snapshot(&self, snapshot: CognitoSnapshot) {
        self.reset();
        for (k, v) in snapshot.pools {
            self.pools.insert(k, v);
        }
        for (k, v) in snapshot.client_to_pool {
            self.client_to_pool.insert(k, v);
        }
        for (k, v) in snapshot.refresh_tokens {
            self.refresh_tokens.insert(k, v);
        }
        for k in snapshot.revoked_tokens {
            self.revoked_tokens.insert(k, ());
        }
    }

    /// Cryptographically verify an RS256 JWT issued by any local Cognito User Pool
    /// (checking signature, revocation, and `SimClock` expiration).
    pub(crate) fn verify_rs256_jwt(&self, token: &str) -> Result<Value, String> {
        if let Some(ref faults) = self.faults
            && let Some((code, msg)) = faults.evaluate_dependency("cognito-idp")
        {
            return Err(format!("{code}: {msg}"));
        }
        if self.revoked_tokens.contains_key(token) {
            return Err("token has been revoked".to_owned());
        }
        let header_b64 = token.split('.').next().ok_or("malformed JWT")?;
        let hdr_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(header_b64)
            .map_err(|e| format!("invalid JWT header: {e}"))?;
        let hdr: Value = serde_json::from_slice(&hdr_bytes)
            .map_err(|e| format!("invalid JWT header JSON: {e}"))?;
        let kid = hdr
            .get("kid")
            .and_then(Value::as_str)
            .ok_or("JWT header missing kid")?;
        for pool in &self.pools {
            let matching_key = if pool.keys.kid == kid {
                Some(Arc::clone(&pool.keys))
            } else {
                pool.previous_keys
                    .iter()
                    .find(|k| k.kid == kid)
                    .map(Arc::clone)
            };
            if let Some(key) = matching_key {
                let claims = key.verify_jwt(token)?;
                let now = rustack_core::clock::global().now_secs();
                if let Some(exp) = claims.get("exp").and_then(Value::as_i64)
                    && exp <= now
                {
                    return Err("JWT expired".to_owned());
                }
                return Ok(claims);
            }
        }
        Err(format!("unknown Cognito signing key kid={kid}"))
    }

    /// Hot-rotate the RSA-2048 signing key (`kid`) for `pool_id` to test live JWKS
    /// key rotation resilience. When `revoke_previous` is `false`, the prior key remains
    /// published in `/.well-known/jwks.json` for a grace period; when `true`, all prior
    /// keys are immediately dropped so cached tokens signed by old `kid` fail verification.
    pub(crate) fn rotate_keys(
        &self,
        pool_id: &str,
        revoke_previous: bool,
    ) -> Result<Value, String> {
        let mut pool = self
            .pools
            .get_mut(pool_id)
            .ok_or_else(|| format!("User pool '{pool_id}' does not exist"))?;
        let next_gen = pool.key_generation.saturating_add(1);
        let new_keys = Arc::new(PoolKeyMaterial::generate_with_generation(pool_id, next_gen));
        let prev = Arc::clone(&pool.keys);
        pool.key_generation = next_gen;
        pool.keys = Arc::clone(&new_keys);
        if revoke_previous {
            pool.previous_keys.clear();
        } else {
            pool.previous_keys.push(prev);
        }
        let active_kids: Vec<String> = std::iter::once(pool.keys.kid.clone())
            .chain(pool.previous_keys.iter().map(|k| k.kid.clone()))
            .collect();
        Ok(json!({
            "userPoolId": pool_id,
            "activeKid": new_keys.kid,
            "keyGeneration": next_gen,
            "revokePrevious": revoke_previous,
            "publishedKids": active_kids,
        }))
    }

    pub(crate) fn jwks_for_pool(&self, pool_id: &str) -> Option<Value> {
        let pool = self.pools.get(pool_id)?;
        let mut keys = Vec::with_capacity(1 + pool.previous_keys.len());
        keys.push(pool.keys.jwk());
        for prev in &pool.previous_keys {
            keys.push(prev.jwk());
        }
        Some(json!({ "keys": keys }))
    }

    pub(crate) fn openid_config_for_pool(&self, pool_id: &str) -> Option<Value> {
        let _pool = self.pools.get(pool_id)?;
        let issuer = format!("{}/{pool_id}", self.issuer_base.trim_end_matches('/'));
        Some(json!({
            "issuer": issuer,
            "jwks_uri": format!("{issuer}/.well-known/jwks.json"),
            "id_token_signing_alg_values_supported": ["RS256"],
            "response_types_supported": ["code", "token"],
            "subject_types_supported": ["public"],
        }))
    }

    fn issue_tokens(
        &self,
        pool: &UserPoolRecord,
        client_id: &str,
        user: &UserRecord,
    ) -> Result<Value, (StatusCode, String, String)> {
        let now = rustack_core::clock::global().now_secs();
        let exp = now + 3600;
        let issuer = format!("{}/{}", self.issuer_base.trim_end_matches('/'), pool.id);
        let jti_id = uuid::Uuid::new_v4().to_string();
        let jti_acc = uuid::Uuid::new_v4().to_string();

        let mut id_claims = json!({
            "sub": user.sub,
            "iss": issuer,
            "aud": client_id,
            "cognito:username": user.username,
            "cognito:groups": user.groups,
            "token_use": "id",
            "auth_time": now,
            "iat": now,
            "exp": exp,
            "jti": jti_id,
        });
        if let Some(obj) = id_claims.as_object_mut() {
            for (k, v) in &user.attributes {
                obj.insert(k.clone(), Value::String(v.clone()));
            }
        }
        let access_claims = json!({
            "sub": user.sub,
            "iss": issuer,
            "client_id": client_id,
            "username": user.username,
            "cognito:groups": user.groups,
            "scope": "aws.cognito.signin.user.admin openid email profile",
            "token_use": "access",
            "auth_time": now,
            "iat": now,
            "exp": exp,
            "jti": jti_acc,
        });

        let id_token = pool.keys.sign_jwt(&id_claims).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalErrorException".to_owned(),
                e,
            )
        })?;
        let access_token = pool.keys.sign_jwt(&access_claims).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalErrorException".to_owned(),
                e,
            )
        })?;
        let refresh_token = format!("rt_{}", uuid::Uuid::new_v4().simple());
        self.refresh_tokens.insert(
            refresh_token.clone(),
            (pool.id.clone(), client_id.to_owned(), user.username.clone()),
        );

        Ok(json!({
            "AuthenticationResult": {
                "AccessToken": access_token,
                "IdToken": id_token,
                "RefreshToken": refresh_token,
                "ExpiresIn": 3600,
                "TokenType": "Bearer",
            }
        }))
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn dispatch(
        &self,
        action: &str,
        body: &Value,
    ) -> Result<Value, (StatusCode, String, String)> {
        let now = rustack_core::clock::global().now_secs();
        match action {
            "CreateUserPool" => {
                let name = req_str(body, "PoolName")?;
                let suffix = &uuid::Uuid::new_v4().simple().to_string()[..9];
                let id = format!("{}_{suffix}", self.region);
                let arn = format!(
                    "arn:aws:cognito-idp:{}:{}:userpool/{id}",
                    self.region, self.account_id
                );
                let keys = Arc::new(PoolKeyMaterial::generate(&id));
                let pool = UserPoolRecord {
                    id: id.clone(),
                    name: name.to_owned(),
                    arn: arn.clone(),
                    created_epoch: now,
                    key_generation: 1,
                    keys,
                    previous_keys: Vec::new(),
                    clients: HashMap::new(),
                    users: HashMap::new(),
                    groups: HashMap::new(),
                };
                self.pools.insert(id.clone(), pool);
                Ok(json!({
                    "UserPool": {
                        "Id": id,
                        "Name": name,
                        "Arn": arn,
                        "CreationDate": now,
                        "LastModifiedDate": now,
                        "Status": "Enabled",
                    }
                }))
            }
            "UpdateUserPool" => {
                let id = req_str(body, "UserPoolId")?;
                let mut pool = self
                    .pools
                    .get_mut(id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                if let Some(new_name) = body.get("PoolName").and_then(Value::as_str) {
                    new_name.clone_into(&mut pool.name);
                }
                Ok(json!({}))
            }
            "DeleteUserPool" => {
                let id = req_str(body, "UserPoolId")?;
                if let Some((_, pool)) = self.pools.remove(id) {
                    for cid in pool.clients.keys() {
                        self.client_to_pool.remove(cid);
                    }
                }
                Ok(json!({}))
            }
            "DescribeUserPool" => {
                let id = req_str(body, "UserPoolId")?;
                let pool = self
                    .pools
                    .get(id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                Ok(json!({
                    "UserPool": {
                        "Id": pool.id,
                        "Name": pool.name,
                        "Arn": pool.arn,
                        "CreationDate": pool.created_epoch,
                        "LastModifiedDate": pool.created_epoch,
                        "Status": "Enabled",
                        "EstimatedNumberOfUsers": pool.users.len(),
                    }
                }))
            }
            "ListUserPools" => {
                let list: Vec<Value> = self
                    .pools
                    .iter()
                    .map(|p| {
                        json!({
                            "Id": p.id,
                            "Name": p.name,
                            "CreationDate": p.created_epoch,
                            "LastModifiedDate": p.created_epoch,
                            "Status": "Enabled",
                        })
                    })
                    .collect();
                Ok(json!({ "UserPools": list }))
            }
            "CreateUserPoolClient" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let client_name = req_str(body, "ClientName")?;
                let mut pool = self
                    .pools
                    .get_mut(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                let client_id = uuid::Uuid::new_v4().simple().to_string()[..26].to_owned();
                let rec = ClientRecord {
                    client_id: client_id.clone(),
                    client_name: client_name.to_owned(),
                    pool_id: pool_id.to_owned(),
                };
                pool.clients.insert(client_id.clone(), rec);
                self.client_to_pool
                    .insert(client_id.clone(), pool_id.to_owned());
                Ok(json!({
                    "UserPoolClient": {
                        "UserPoolId": pool_id,
                        "ClientId": client_id,
                        "ClientName": client_name,
                        "CreationDate": now,
                        "LastModifiedDate": now,
                    }
                }))
            }
            "ListUserPoolClients" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let pool = self
                    .pools
                    .get(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                let clients: Vec<Value> = pool
                    .clients
                    .values()
                    .map(|c| {
                        json!({
                            "ClientId": c.client_id,
                            "ClientName": c.client_name,
                            "UserPoolId": c.pool_id,
                        })
                    })
                    .collect();
                Ok(json!({ "UserPoolClients": clients }))
            }
            "SignUp" => {
                let client_id = req_str(body, "ClientId")?;
                let username = req_str(body, "Username")?;
                let password = req_str(body, "Password")?;
                let pool_id = self
                    .client_to_pool
                    .get(client_id)
                    .ok_or_else(|| not_found("User pool client not found"))?
                    .clone();
                let mut pool = self
                    .pools
                    .get_mut(&pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                if pool.users.contains_key(username) {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "UsernameExistsException".to_owned(),
                        "User already exists".to_owned(),
                    ));
                }
                let sub = uuid::Uuid::new_v4().to_string();
                let attrs = extract_user_attributes(body.get("UserAttributes"), &sub);
                pool.users.insert(
                    username.to_owned(),
                    UserRecord {
                        username: username.to_owned(),
                        sub: sub.clone(),
                        password: password.to_owned(),
                        confirmed: false,
                        enabled: true,
                        attributes: attrs,
                        groups: Vec::new(),
                        created_epoch: now,
                    },
                );
                Ok(json!({
                    "UserConfirmed": false,
                    "UserSub": sub,
                }))
            }
            "ConfirmSignUp" => {
                let client_id = req_str(body, "ClientId")?;
                let username = req_str(body, "Username")?;
                let pool_id = self
                    .client_to_pool
                    .get(client_id)
                    .ok_or_else(|| not_found("User pool client not found"))?
                    .clone();
                let mut pool = self
                    .pools
                    .get_mut(&pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                let user = pool
                    .users
                    .get_mut(username)
                    .ok_or_else(|| not_found("User does not exist"))?;
                user.confirmed = true;
                Ok(json!({}))
            }
            "AdminCreateUser" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let username = req_str(body, "Username")?;
                let password = body
                    .get("TemporaryPassword")
                    .and_then(Value::as_str)
                    .unwrap_or("TempPass123!");
                let mut pool = self
                    .pools
                    .get_mut(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                let sub = uuid::Uuid::new_v4().to_string();
                let attrs = extract_user_attributes(body.get("UserAttributes"), &sub);
                let attr_list = format_user_attributes(&attrs);
                pool.users.insert(
                    username.to_owned(),
                    UserRecord {
                        username: username.to_owned(),
                        sub,
                        password: password.to_owned(),
                        confirmed: true,
                        enabled: true,
                        attributes: attrs,
                        groups: Vec::new(),
                        created_epoch: now,
                    },
                );
                Ok(json!({
                    "User": {
                        "Username": username,
                        "Attributes": attr_list,
                        "UserCreateDate": now,
                        "UserLastModifiedDate": now,
                        "Enabled": true,
                        "UserStatus": "CONFIRMED",
                    }
                }))
            }
            "AdminConfirmSignUp" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let username = req_str(body, "Username")?;
                let mut pool = self
                    .pools
                    .get_mut(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                let user = pool
                    .users
                    .get_mut(username)
                    .ok_or_else(|| not_found("User does not exist"))?;
                user.confirmed = true;
                Ok(json!({}))
            }
            "AdminSetUserPassword" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let username = req_str(body, "Username")?;
                let password = req_str(body, "Password")?;
                let mut pool = self
                    .pools
                    .get_mut(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                let user = pool
                    .users
                    .get_mut(username)
                    .ok_or_else(|| not_found("User does not exist"))?;
                password.clone_into(&mut user.password);
                user.confirmed = true;
                Ok(json!({}))
            }
            "AdminInitiateAuth" | "InitiateAuth" => {
                let client_id = req_str(body, "ClientId")?;
                let auth_flow = req_str(body, "AuthFlow")?;
                let params = body.get("AuthParameters").and_then(Value::as_object);
                let pool_id = if let Some(pid) = body.get("UserPoolId").and_then(Value::as_str) {
                    pid.to_owned()
                } else {
                    self.client_to_pool
                        .get(client_id)
                        .ok_or_else(|| not_found("User pool client not found"))?
                        .clone()
                };
                if auth_flow == "REFRESH_TOKEN_AUTH" || auth_flow == "REFRESH_TOKEN" {
                    let rt = params
                        .and_then(|p| p.get("REFRESH_TOKEN"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| bad_req("REFRESH_TOKEN is required"))?;
                    let (rp_pool, rp_client, rp_user) = self
                        .refresh_tokens
                        .get(rt)
                        .ok_or_else(|| not_authorized("Invalid refresh token"))?
                        .clone();
                    if rp_pool != pool_id || rp_client != client_id {
                        return Err(not_authorized("Refresh token mismatch"));
                    }
                    let pool = self
                        .pools
                        .get(&pool_id)
                        .ok_or_else(|| not_found("User pool not found"))?;
                    let user = pool
                        .users
                        .get(&rp_user)
                        .ok_or_else(|| not_authorized("User not found"))?;
                    if !user.enabled {
                        return Err(not_authorized("User is disabled."));
                    }
                    return self.issue_tokens(&pool, client_id, user);
                }
                let username = params
                    .and_then(|p| p.get("USERNAME"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| bad_req("USERNAME is required"))?;
                let password = params
                    .and_then(|p| p.get("PASSWORD"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| bad_req("PASSWORD is required"))?;
                let pool = self
                    .pools
                    .get(&pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                let user = pool
                    .users
                    .get(username)
                    .ok_or_else(|| not_authorized("Incorrect username or password."))?;
                if !user.enabled {
                    return Err(not_authorized("User is disabled."));
                }
                if !user.confirmed {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "UserNotConfirmedException".to_owned(),
                        "User is not confirmed.".to_owned(),
                    ));
                }
                if user
                    .password
                    .as_bytes()
                    .ct_eq(password.as_bytes())
                    .unwrap_u8()
                    != 1
                {
                    return Err(not_authorized("Incorrect username or password."));
                }
                self.issue_tokens(&pool, client_id, user)
            }
            "GetUser" => {
                let token = req_str(body, "AccessToken")?;
                let claims = self.verify_rs256_jwt(token).map_err(not_authorized)?;
                let username = claims
                    .get("username")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let mut attrs = Vec::new();
                for pool in &self.pools {
                    if let Some(u) = pool.users.get(&username) {
                        attrs = format_user_attributes(&u.attributes);
                        break;
                    }
                }
                Ok(json!({
                    "Username": username,
                    "UserAttributes": attrs,
                }))
            }
            "GlobalSignOut" => {
                let token = req_str(body, "AccessToken")?;
                self.revoked_tokens.insert(token.to_owned(), ());
                Ok(json!({}))
            }
            "ChangePassword" => {
                let token = req_str(body, "AccessToken")?;
                let prev = req_str(body, "PreviousPassword")?;
                let proposed = req_str(body, "ProposedPassword")?;
                let claims = self.verify_rs256_jwt(token).map_err(not_authorized)?;
                let username = claims
                    .get("username")
                    .and_then(Value::as_str)
                    .ok_or_else(|| not_authorized("Invalid access token"))?
                    .to_owned();
                for mut pool in self.pools.iter_mut() {
                    if let Some(user) = pool.users.get_mut(&username) {
                        if user.password.as_bytes().ct_eq(prev.as_bytes()).unwrap_u8() != 1 {
                            return Err(not_authorized("Incorrect username or password."));
                        }
                        proposed.clone_into(&mut user.password);
                        return Ok(json!({}));
                    }
                }
                Err(not_found("User does not exist"))
            }
            "AdminDisableUser" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let username = req_str(body, "Username")?;
                let mut pool = self
                    .pools
                    .get_mut(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                let user = pool
                    .users
                    .get_mut(username)
                    .ok_or_else(|| not_found("User does not exist"))?;
                user.enabled = false;
                Ok(json!({}))
            }
            "AdminEnableUser" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let username = req_str(body, "Username")?;
                let mut pool = self
                    .pools
                    .get_mut(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                let user = pool
                    .users
                    .get_mut(username)
                    .ok_or_else(|| not_found("User does not exist"))?;
                user.enabled = true;
                Ok(json!({}))
            }
            "AdminUpdateUserAttributes" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let username = req_str(body, "Username")?;
                let mut pool = self
                    .pools
                    .get_mut(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                let user = pool
                    .users
                    .get_mut(username)
                    .ok_or_else(|| not_found("User does not exist"))?;
                if let Some(list) = body.get("UserAttributes").and_then(Value::as_array) {
                    for entry in list {
                        if let (Some(k), Some(v)) = (
                            entry.get("Name").and_then(Value::as_str),
                            entry.get("Value").and_then(Value::as_str),
                        ) {
                            user.attributes.insert(k.to_owned(), v.to_owned());
                        }
                    }
                }
                Ok(json!({}))
            }
            "CreateGroup" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let group_name = req_str(body, "GroupName")?;
                let description = body
                    .get("Description")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let precedence = body.get("Precedence").and_then(Value::as_i64);
                let role_arn = body
                    .get("RoleArn")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let mut pool = self
                    .pools
                    .get_mut(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                if pool.groups.contains_key(group_name) {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "GroupExistsException".to_owned(),
                        "A group with the name already exists.".to_owned(),
                    ));
                }
                let rec = GroupRecord {
                    group_name: group_name.to_owned(),
                    description: description.clone(),
                    precedence,
                    role_arn: role_arn.clone(),
                    created_epoch: now,
                };
                pool.groups.insert(group_name.to_owned(), rec);
                Ok(json!({
                    "Group": {
                        "GroupName": group_name,
                        "UserPoolId": pool_id,
                        "Description": description,
                        "Precedence": precedence,
                        "RoleArn": role_arn,
                        "CreationDate": now,
                        "LastModifiedDate": now,
                    }
                }))
            }
            "GetGroup" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let group_name = req_str(body, "GroupName")?;
                let pool = self
                    .pools
                    .get(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                let g = pool
                    .groups
                    .get(group_name)
                    .ok_or_else(|| not_found("Group not found"))?;
                Ok(json!({
                    "Group": {
                        "GroupName": g.group_name,
                        "UserPoolId": pool_id,
                        "Description": g.description,
                        "Precedence": g.precedence,
                        "RoleArn": g.role_arn,
                        "CreationDate": g.created_epoch,
                        "LastModifiedDate": g.created_epoch,
                    }
                }))
            }
            "DeleteGroup" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let group_name = req_str(body, "GroupName")?;
                let mut pool = self
                    .pools
                    .get_mut(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                pool.groups.remove(group_name);
                for user in pool.users.values_mut() {
                    user.groups.retain(|g| g != group_name);
                }
                Ok(json!({}))
            }
            "ListGroups" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let pool = self
                    .pools
                    .get(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                let mut groups: Vec<Value> = pool
                    .groups
                    .values()
                    .map(|g| {
                        json!({
                            "GroupName": g.group_name,
                            "UserPoolId": pool_id,
                            "Description": g.description,
                            "Precedence": g.precedence,
                            "RoleArn": g.role_arn,
                            "CreationDate": g.created_epoch,
                            "LastModifiedDate": g.created_epoch,
                        })
                    })
                    .collect();
                groups.sort_by(|a, b| {
                    a["GroupName"]
                        .as_str()
                        .unwrap_or("")
                        .cmp(b["GroupName"].as_str().unwrap_or(""))
                });
                Ok(json!({ "Groups": groups }))
            }
            "AdminAddUserToGroup" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let username = req_str(body, "Username")?;
                let group_name = req_str(body, "GroupName")?;
                let mut pool = self
                    .pools
                    .get_mut(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                if !pool.groups.contains_key(group_name) {
                    return Err(not_found("Group not found"));
                }
                let user = pool
                    .users
                    .get_mut(username)
                    .ok_or_else(|| not_found("User does not exist"))?;
                if !user.groups.iter().any(|g| g == group_name) {
                    user.groups.push(group_name.to_owned());
                }
                Ok(json!({}))
            }
            "AdminRemoveUserFromGroup" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let username = req_str(body, "Username")?;
                let group_name = req_str(body, "GroupName")?;
                let mut pool = self
                    .pools
                    .get_mut(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                let user = pool
                    .users
                    .get_mut(username)
                    .ok_or_else(|| not_found("User does not exist"))?;
                user.groups.retain(|g| g != group_name);
                Ok(json!({}))
            }
            "AdminListGroupsForUser" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let username = req_str(body, "Username")?;
                let pool = self
                    .pools
                    .get(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                let user = pool
                    .users
                    .get(username)
                    .ok_or_else(|| not_found("User does not exist"))?;
                let groups: Vec<Value> = user
                    .groups
                    .iter()
                    .filter_map(|gn| pool.groups.get(gn))
                    .map(|g| {
                        json!({
                            "GroupName": g.group_name,
                            "UserPoolId": pool_id,
                            "Description": g.description,
                            "Precedence": g.precedence,
                        })
                    })
                    .collect();
                Ok(json!({ "Groups": groups }))
            }
            "ListUsersInGroup" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let group_name = req_str(body, "GroupName")?;
                let pool = self
                    .pools
                    .get(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                let users: Vec<Value> = pool
                    .users
                    .values()
                    .filter(|u| u.groups.iter().any(|g| g == group_name))
                    .map(|u| {
                        json!({
                            "Username": u.username,
                            "Attributes": format_user_attributes(&u.attributes),
                            "Enabled": u.enabled,
                            "UserStatus": if u.confirmed { "CONFIRMED" } else { "UNCONFIRMED" },
                        })
                    })
                    .collect();
                Ok(json!({ "Users": users }))
            }
            "ListUsers" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let pool = self
                    .pools
                    .get(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                let users: Vec<Value> = pool
                    .users
                    .values()
                    .map(|u| {
                        json!({
                            "Username": u.username,
                            "Attributes": format_user_attributes(&u.attributes),
                            "UserCreateDate": u.created_epoch,
                            "UserLastModifiedDate": u.created_epoch,
                            "Enabled": u.enabled,
                            "UserStatus": if u.confirmed { "CONFIRMED" } else { "UNCONFIRMED" },
                        })
                    })
                    .collect();
                Ok(json!({ "Users": users }))
            }
            "AdminGetUser" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let username = req_str(body, "Username")?;
                let pool = self
                    .pools
                    .get(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                let u = pool
                    .users
                    .get(username)
                    .ok_or_else(|| not_found("User does not exist"))?;
                Ok(json!({
                    "Username": u.username,
                    "UserAttributes": format_user_attributes(&u.attributes),
                    "UserCreateDate": u.created_epoch,
                    "UserLastModifiedDate": u.created_epoch,
                    "Enabled": u.enabled,
                    "UserStatus": if u.confirmed { "CONFIRMED" } else { "UNCONFIRMED" },
                }))
            }
            "AdminDeleteUser" => {
                let pool_id = req_str(body, "UserPoolId")?;
                let username = req_str(body, "Username")?;
                let mut pool = self
                    .pools
                    .get_mut(pool_id)
                    .ok_or_else(|| not_found("User pool not found"))?;
                pool.users.remove(username);
                Ok(json!({}))
            }
            other => Err((
                StatusCode::BAD_REQUEST,
                "InvalidAction".to_owned(),
                format!("Unsupported Cognito IDP action: {other}"),
            )),
        }
    }
}

#[cfg(feature = "apigatewayv2")]
impl rustack_apigatewayv2_core::provider::JwtVerifier for RustackCognito {
    fn verify_jwt(&self, token: &str) -> Result<Value, String> {
        self.verify_rs256_jwt(token)
    }
}

fn req_str<'a>(body: &'a Value, field: &str) -> Result<&'a str, (StatusCode, String, String)> {
    body.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad_req(&format!("{field} is required")))
}

fn bad_req(msg: &str) -> (StatusCode, String, String) {
    (
        StatusCode::BAD_REQUEST,
        "InvalidParameterException".to_owned(),
        msg.to_owned(),
    )
}

fn not_found(msg: &str) -> (StatusCode, String, String) {
    (
        StatusCode::BAD_REQUEST,
        "ResourceNotFoundException".to_owned(),
        msg.to_owned(),
    )
}

fn not_authorized(msg: impl Into<String>) -> (StatusCode, String, String) {
    (
        StatusCode::BAD_REQUEST,
        "NotAuthorizedException".to_owned(),
        msg.into(),
    )
}

fn extract_user_attributes(raw: Option<&Value>, sub: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    map.insert("sub".to_owned(), sub.to_owned());
    if let Some(arr) = raw.and_then(Value::as_array) {
        for item in arr {
            if let (Some(k), Some(v)) = (
                item.get("Name").and_then(Value::as_str),
                item.get("Value").and_then(Value::as_str),
            ) {
                map.insert(k.to_owned(), v.to_owned());
            }
        }
    }
    map
}

fn format_user_attributes(attrs: &HashMap<String, String>) -> Vec<Value> {
    attrs
        .iter()
        .map(|(k, v)| json!({ "Name": k, "Value": v }))
        .collect()
}

/// Gateway router for Amazon Cognito User Pools (`cognito-idp`) RPCs and JWKS discovery.
pub(crate) struct CognitoServiceRouter {
    provider: Arc<RustackCognito>,
}

impl CognitoServiceRouter {
    pub(crate) fn new(provider: Arc<RustackCognito>) -> Self {
        Self { provider }
    }
}

impl ServiceRouter for CognitoServiceRouter {
    fn service_id(&self) -> rustack_core::ServiceId {
        rustack_core::ServiceId::CognitoIdp
    }

    fn matches(&self, req: &http::Request<Incoming>) -> bool {
        if req
            .headers()
            .get("x-amz-target")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|t| t.starts_with("AWSCognitoIdentityProviderService."))
        {
            return true;
        }
        if req.method() == http::Method::GET {
            let path = req.uri().path();
            if path.ends_with("/.well-known/jwks.json")
                || path.ends_with("/.well-known/openid-configuration")
            {
                let trimmed = path.trim_start_matches('/');
                if let Some((pool_id, _)) = trimmed.split_once("/.well-known/") {
                    return self.provider.pools.contains_key(pool_id);
                }
            }
        }
        false
    }

    fn call(
        &self,
        req: http::Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>> {
        let provider = Arc::clone(&self.provider);
        Box::pin(async move {
            let path = req.uri().path().to_owned();
            if req.method() == http::Method::GET {
                let trimmed = path.trim_start_matches('/');
                if let Some((pool_id, suffix)) = trimmed.split_once("/.well-known/") {
                    let payload = if suffix == "jwks.json" {
                        provider.jwks_for_pool(pool_id)
                    } else {
                        provider.openid_config_for_pool(pool_id)
                    };
                    if let Some(json_val) = payload {
                        return Ok(http::Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "application/json")
                            .body(gateway_body_from_string(json_val.to_string()))
                            .unwrap_or_else(|_| {
                                http::Response::new(gateway_body_from_string("{}"))
                            }));
                    }
                }
                return Ok(http::Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .header("content-type", "application/json")
                    .body(gateway_body_from_string(r#"{"message":"Not Found"}"#))
                    .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("{}"))));
            }

            let action = req
                .headers()
                .get("x-amz-target")
                .and_then(|v| v.to_str().ok())
                .and_then(|t| t.strip_prefix("AWSCognitoIdentityProviderService."))
                .unwrap_or("")
                .to_owned();
            let body_bytes = match Limited::new(req.into_body(), MAX_COGNITO_BODY_BYTES)
                .collect()
                .await
            {
                Ok(collected) => collected.to_bytes(),
                Err(e) => {
                    return Ok(http::Response::builder()
                        .status(StatusCode::BAD_REQUEST)
                        .header("content-type", "application/x-amz-json-1.1")
                        .body(gateway_body_from_string(
                            json!({"__type": "InvalidParameterException", "message": e.to_string()})
                                .to_string(),
                        ))
                        .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("{}"))));
                }
            };
            let body_json: Value = if body_bytes.is_empty() {
                json!({})
            } else {
                serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}))
            };
            let resp = match provider.dispatch(&action, &body_json) {
                Ok(val) => http::Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/x-amz-json-1.1")
                    .body(gateway_body_from_string(val.to_string()))
                    .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("{}"))),
                Err((status, code, msg)) => http::Response::builder()
                    .status(status)
                    .header("content-type", "application/x-amz-json-1.1")
                    .body(gateway_body_from_string(
                        json!({"__type": code, "message": msg}).to_string(),
                    ))
                    .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("{}"))),
            };
            Ok(resp)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_signup_confirm_auth_issue_rs256_jwt_and_verify_with_jwks() {
        let cognito = RustackCognito::new(
            "us-east-1".to_owned(),
            "000000000000".to_owned(),
            "http://127.0.0.1:4566".to_owned(),
        );
        let pool = cognito
            .dispatch("CreateUserPool", &json!({"PoolName": "app-users"}))
            .unwrap();
        let pool_id = pool["UserPool"]["Id"].as_str().unwrap().to_owned();

        let client = cognito
            .dispatch(
                "CreateUserPoolClient",
                &json!({"UserPoolId": pool_id, "ClientName": "web"}),
            )
            .unwrap();
        let client_id = client["UserPoolClient"]["ClientId"]
            .as_str()
            .unwrap()
            .to_owned();

        cognito
            .dispatch(
                "SignUp",
                &json!({
                    "ClientId": client_id,
                    "Username": "alice",
                    "Password": "SecretPassword1!",
                    "UserAttributes": [{"Name": "email", "Value": "alice@example.com"}]
                }),
            )
            .unwrap();
        cognito
            .dispatch(
                "ConfirmSignUp",
                &json!({"ClientId": client_id, "Username": "alice", "ConfirmationCode": "123456"}),
            )
            .unwrap();

        let auth = cognito
            .dispatch(
                "InitiateAuth",
                &json!({
                    "ClientId": client_id,
                    "AuthFlow": "USER_PASSWORD_AUTH",
                    "AuthParameters": {"USERNAME": "alice", "PASSWORD": "SecretPassword1!"}
                }),
            )
            .unwrap();
        let id_token = auth["AuthenticationResult"]["IdToken"].as_str().unwrap();
        let access_token = auth["AuthenticationResult"]["AccessToken"]
            .as_str()
            .unwrap();

        let claims = cognito.verify_rs256_jwt(id_token).unwrap();
        assert_eq!(claims["cognito:username"], "alice");
        assert_eq!(claims["email"], "alice@example.com");
        assert_eq!(claims["aud"], client_id);

        let jwks = cognito.jwks_for_pool(&pool_id).unwrap();
        assert_eq!(jwks["keys"][0]["kty"], "RSA");
        assert_eq!(jwks["keys"][0]["alg"], "RS256");
        assert_ne!(jwks["keys"][0]["n"].as_str().unwrap(), "");

        let user = cognito
            .dispatch("GetUser", &json!({"AccessToken": access_token}))
            .unwrap();
        assert_eq!(user["Username"], "alice");

        // GlobalSignOut revokes the access token immediately.
        cognito
            .dispatch("GlobalSignOut", &json!({"AccessToken": access_token}))
            .unwrap();
        assert!(cognito.verify_rs256_jwt(access_token).is_err());
    }
}
