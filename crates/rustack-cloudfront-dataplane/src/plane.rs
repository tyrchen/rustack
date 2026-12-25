//! Top-level data-plane entry point.
//!
//! Exposes a single `handle_request` function: the gateway router feeds raw
//! HTTP requests in, and the data plane resolves the distribution, selects a
//! cache behavior, dispatches to origin, and returns the response.

use std::{sync::Arc, time::Duration};

use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Response, StatusCode, Uri};
use rustack_cloudfront_core::RustackCloudFront;
use rustack_cloudfront_model::{CacheBehavior, DistributionConfig};
use rustack_s3_core::RustackS3;
use tracing::debug;

use crate::{
    behavior::select_behavior,
    cache::{CloudFrontCacheSnapshot, ResponseCache, cache_key, method_is_cacheable},
    config::DataPlaneConfig,
    dispatch::{OriginKind, classify_origin, dispatch_s3_origin, extract_s3_bucket},
    divergence::{
        DivergenceTracker, handle_function, handle_lambda_edge, handle_signed_url,
        handle_viewer_protocol,
    },
    error::DataPlaneError,
    host::match_host,
    transform::{
        CacheResult, add_cloudfront_response_headers, apply_response_headers_policy,
        rewrite_path_with_default_root,
    },
};

/// Built data plane, ready to serve requests.
#[derive(Debug, Clone)]
pub struct DataPlane {
    cloudfront: Arc<RustackCloudFront>,
    s3: Option<Arc<RustackS3>>,
    config: Arc<DataPlaneConfig>,
    divergence: Arc<DivergenceTracker>,
    cache: Arc<ResponseCache>,
    #[cfg(feature = "http-origin")]
    http_client: reqwest::Client,
}

/// Builder for `DataPlane`.
#[derive(Debug, Default)]
pub struct DataPlaneBuilder {
    cloudfront: Option<Arc<RustackCloudFront>>,
    s3: Option<Arc<RustackS3>>,
    config: DataPlaneConfig,
    cache: Option<Arc<ResponseCache>>,
}

impl DataPlaneBuilder {
    /// Required: CloudFront management-plane handle.
    #[must_use]
    pub fn cloudfront(mut self, cf: Arc<RustackCloudFront>) -> Self {
        self.cloudfront = Some(cf);
        self
    }

    /// Optional: S3 provider for in-process S3 origin dispatch.
    #[must_use]
    pub fn s3(mut self, s3: Arc<RustackS3>) -> Self {
        self.s3 = Some(s3);
        self
    }

    /// Supply an explicit config.
    #[must_use]
    pub fn config(mut self, c: DataPlaneConfig) -> Self {
        self.config = c;
        self
    }

    /// Supply a shared response cache.
    #[must_use]
    pub fn cache(mut self, cache: Arc<ResponseCache>) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Construct the `DataPlane`.
    pub fn build(self) -> Result<DataPlane, &'static str> {
        let cf = self.cloudfront.ok_or("CloudFront provider is required")?;
        if self.config.max_upstream_body_bytes == 0
            || self.config.max_upstream_body_bytes > 64 * 1024 * 1024
            || self.config.http_origin_timeout.is_zero()
            || self.config.http_origin_timeout > std::time::Duration::from_secs(30)
        {
            return Err("invalid CloudFront upstream byte or time budget");
        }
        let divergence = DivergenceTracker::new(self.config.divergence_log_interval);
        #[cfg(feature = "http-origin")]
        let http_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(
                self.config
                    .http_origin_timeout
                    .min(std::time::Duration::from_secs(
                        rustack_core::settings::budgets().body_total_seconds,
                    )),
            )
            .build()
            .map_err(|_| "failed to build reqwest client")?;
        let cache = self.cache.unwrap_or_else(|| Arc::new(ResponseCache::new()));
        let hook_cache = Arc::clone(&cache);
        cf.set_invalidation_hook(move |dist_id, paths| {
            if dist_id == "*" {
                hook_cache.clear();
            } else {
                hook_cache.invalidate(dist_id, paths);
            }
        });
        Ok(DataPlane {
            cloudfront: cf,
            s3: self.s3,
            config: Arc::new(self.config),
            divergence,
            cache,
            #[cfg(feature = "http-origin")]
            http_client,
        })
    }
}

impl DataPlane {
    /// Begin construction.
    #[must_use]
    pub fn builder() -> DataPlaneBuilder {
        DataPlaneBuilder::default()
    }

    /// Runtime config.
    #[must_use]
    pub fn config(&self) -> &DataPlaneConfig {
        &self.config
    }

    /// Return the number of live cached responses.
    #[must_use]
    pub fn cached_response_count(&self) -> usize {
        self.cache.len()
    }

    /// Export CloudFront data-plane cache state.
    ///
    /// # Errors
    ///
    /// Returns an error when cached response bodies cannot be staged.
    pub async fn export_cache_snapshot(
        &self,
        data_dir: &std::path::Path,
    ) -> Result<CloudFrontCacheSnapshot, crate::CacheSnapshotError> {
        self.cache.export_snapshot(data_dir).await
    }

    /// Import CloudFront data-plane cache state.
    ///
    /// # Errors
    ///
    /// Returns an error when cached response bodies cannot be read.
    pub async fn import_cache_snapshot(
        &self,
        snapshot: CloudFrontCacheSnapshot,
        data_dir: &std::path::Path,
    ) -> Result<(), crate::CacheSnapshotError> {
        self.cache.import_snapshot(snapshot, data_dir).await
    }

    /// Check whether a host maps to a known distribution.
    #[must_use]
    pub fn matches_host(&self, host: &str) -> bool {
        match_host(&self.cloudfront, &self.config.domain_suffix, host).is_some()
    }

    /// Resolve a path-based URL (`/_aws/cloudfront/{id}/...`) to a distribution ID + path.
    #[must_use]
    pub fn parse_path_based(path: &str) -> Option<(String, String)> {
        let rest = path.strip_prefix("/_aws/cloudfront/")?;
        let (id, rest) = rest.split_once('/').map_or((rest, ""), |(a, b)| (a, b));
        let id = id.to_ascii_uppercase();
        if id.is_empty() {
            return None;
        }
        let object_path = if rest.is_empty() {
            "/".to_owned()
        } else {
            format!("/{rest}")
        };
        Some((id, object_path))
    }

    /// Resolve a `(distribution_id, object_path)` from an incoming request.
    ///
    /// Tries path-based URL first, then host-based routing.
    pub fn resolve_request(&self, uri: &Uri, headers: &HeaderMap) -> Option<(String, String)> {
        if let Some(result) = Self::parse_path_based(uri.path()) {
            return Some(result);
        }
        let host = headers
            .get(http::header::HOST)
            .and_then(|v| v.to_str().ok())?;
        let id = match_host(&self.cloudfront, &self.config.domain_suffix, host)?;
        Some((id, uri.path().to_owned()))
    }

    /// Serve a request end-to-end. Returns a fully populated response.
    pub async fn handle_request(
        &self,
        method: Method,
        uri: Uri,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response<Bytes> {
        let (id, object_path) = match self.resolve_request(&uri, &headers) {
            Some(x) => x,
            None => return error_response(&DataPlaneError::NoSuchDistribution(uri.path().into())),
        };
        debug!(distribution_id = %id, object_path = %object_path, "cf dataplane resolved");
        let dist = match self.cloudfront.get_distribution(&id) {
            Ok(d) => d,
            Err(_) => return error_response(&DataPlaneError::NoSuchDistribution(id)),
        };
        if !dist.config.enabled {
            return error_response(&DataPlaneError::DistributionDisabled(id));
        }

        // Apply DefaultRootObject rewrite first.
        let effective_path =
            rewrite_path_with_default_root(&dist.config, &object_path).into_owned();

        // Select the cache behavior.
        let behavior = select_behavior(&dist.config, &effective_path).clone();

        // Enforce AllowedMethods.
        if !method_is_allowed(&behavior, &method) {
            return error_response(&DataPlaneError::MethodNotAllowed(format!(
                "{method} is not in AllowedMethods for behavior {}",
                behavior.path_pattern
            )));
        }

        // Divergence checks (emit warn! or hard-fail).
        if let Err(e) = self.check_divergence(&id, &behavior) {
            return error_response(&e);
        }

        let cacheable = method_is_cacheable(&method, &behavior.cached_methods)
            && !headers.contains_key(http::header::RANGE);
        let cache_key = cache_key(&id, &method, &effective_path, uri.query());
        if cacheable {
            if let Some(mut response) = self.cache.get(&cache_key) {
                add_cloudfront_response_headers(response.headers_mut(), CacheResult::Hit);
                return response;
            }
        }

        // Resolve origin.
        let origin_id = behavior.target_origin_id.clone();
        let origin_opt = dist
            .config
            .origins
            .iter()
            .find(|o| o.id == origin_id)
            .cloned();
        let origin = match origin_opt {
            Some(o) => o,
            None => {
                return error_response(&DataPlaneError::BehaviorResolution(format!(
                    "TargetOriginId {origin_id} does not match any Origin"
                )));
            }
        };

        // Dispatch.
        let kind = classify_origin(&origin);
        let mut response = match kind {
            OriginKind::S3 => {
                let s3 = match self.s3.as_ref() {
                    Some(s) => s,
                    None => {
                        return error_response(&DataPlaneError::BehaviorResolution(
                            "S3 origin requested but no S3 provider configured".into(),
                        ));
                    }
                };
                let bucket = match extract_s3_bucket(&origin.domain_name) {
                    Some(b) => b.to_owned(),
                    None => {
                        return error_response(&DataPlaneError::BehaviorResolution(format!(
                            "cannot parse S3 bucket from {}",
                            origin.domain_name
                        )));
                    }
                };
                match dispatch_s3_origin(
                    s3,
                    &bucket,
                    &origin.origin_path,
                    &effective_path,
                    &method,
                    &headers,
                    &origin.custom_headers,
                    self.config.forward_user_metadata,
                    self.config.max_upstream_body_bytes,
                )
                .await
                {
                    Ok(r) => r,
                    Err(e) => return Self::handle_origin_error(&dist.config, &e),
                }
            }
            #[cfg(feature = "http-origin")]
            OriginKind::Http | OriginKind::ApiGatewayV2 | OriginKind::LambdaUrl => {
                match crate::dispatch::dispatch_http_origin(
                    &self.http_client,
                    &origin,
                    &effective_path,
                    &method,
                    &headers,
                    body,
                    self.config.max_upstream_body_bytes,
                )
                .await
                {
                    Ok(r) => r,
                    Err(e) => return Self::handle_origin_error(&dist.config, &e),
                }
            }
            #[cfg(not(feature = "http-origin"))]
            OriginKind::Http | OriginKind::ApiGatewayV2 | OriginKind::LambdaUrl => {
                return error_response(&DataPlaneError::BehaviorResolution(
                    "custom HTTP origin requires the `http-origin` feature".into(),
                ));
            }
            OriginKind::Unknown => {
                return error_response(&DataPlaneError::BehaviorResolution(format!(
                    "cannot classify origin {}",
                    origin.domain_name
                )));
            }
        };

        // Apply response headers policy.
        if !behavior.response_headers_policy_id.is_empty() {
            if let Ok(policy) = self
                .cloudfront
                .get_response_headers_policy(&behavior.response_headers_policy_id)
            {
                let origin_header = headers.get(http::header::ORIGIN).cloned();
                apply_response_headers_policy(
                    response.headers_mut(),
                    &policy.config,
                    origin_header.as_ref(),
                );
            }
        }

        if cacheable {
            if let Some(ttl) = self.cache_ttl(&behavior) {
                self.cache.insert(cache_key, &response, ttl);
            }
        }

        add_cloudfront_response_headers(response.headers_mut(), CacheResult::Miss);
        let _ = body; // body consumed above in HTTP dispatch path; placate compiler on other paths.
        response
    }

    fn handle_origin_error(config: &DistributionConfig, err: &DataPlaneError) -> Response<Bytes> {
        let status = err.http_status();
        // Check CustomErrorResponses.
        for cer in &config.custom_error_responses {
            if cer.error_code == i32::from(status) && !cer.response_page_path.is_empty() {
                // For simplicity we serve the configured response code with an
                // empty body (real AWS fetches the path from origin again).
                let effective_status = cer
                    .response_code
                    .parse::<u16>()
                    .ok()
                    .and_then(|c| StatusCode::from_u16(c).ok())
                    .unwrap_or(StatusCode::from_u16(status).unwrap_or(StatusCode::NOT_FOUND));
                let mut builder = Response::builder().status(effective_status);
                if cer.error_caching_min_ttl > 0 {
                    builder = builder.header(
                        http::header::CACHE_CONTROL,
                        format!("max-age={}", cer.error_caching_min_ttl),
                    );
                }
                return builder
                    .body(Bytes::from_static(b""))
                    .unwrap_or_else(|_| error_response(err));
            }
        }
        error_response(err)
    }

    fn check_divergence(
        &self,
        distribution_id: &str,
        behavior: &CacheBehavior,
    ) -> Result<(), DataPlaneError> {
        let fail = self.config.fail_on_function;
        if !behavior.lambda_function_associations.is_empty() {
            handle_lambda_edge(&self.divergence, fail, distribution_id)?;
        }
        if !behavior.function_associations.is_empty() {
            handle_function(&self.divergence, fail, distribution_id)?;
        }
        if (behavior.trusted_key_groups_enabled && !behavior.trusted_key_groups.is_empty())
            || (behavior.trusted_signers_enabled && !behavior.trusted_signers.is_empty())
        {
            handle_signed_url(&self.divergence, fail, distribution_id)?;
        }
        if !behavior.viewer_protocol_policy.is_empty() {
            handle_viewer_protocol(
                &self.divergence,
                fail,
                distribution_id,
                &behavior.viewer_protocol_policy,
            )?;
        }
        Ok(())
    }

    fn cache_ttl(&self, behavior: &CacheBehavior) -> Option<Duration> {
        let ttl = if !behavior.cache_policy_id.is_empty() {
            self.cloudfront
                .get_cache_policy(&behavior.cache_policy_id)
                .map_or(behavior.default_ttl, |policy| policy.config.default_ttl)
        } else if behavior.default_ttl > 0 {
            behavior.default_ttl
        } else {
            behavior.min_ttl
        };
        u64::try_from(ttl)
            .ok()
            .filter(|ttl| *ttl > 0)
            .map(Duration::from_secs)
    }
}

fn method_is_allowed(behavior: &CacheBehavior, method: &Method) -> bool {
    if behavior.allowed_methods.is_empty() {
        // Default: GET, HEAD.
        return matches!(*method, Method::GET | Method::HEAD);
    }
    behavior
        .allowed_methods
        .iter()
        .any(|m| m.eq_ignore_ascii_case(method.as_str()))
}

/// Build a tiny HTML error response matching CloudFront's envelope.
pub fn error_response(err: &DataPlaneError) -> Response<Bytes> {
    let status =
        StatusCode::from_u16(err.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = format!(
        "<?xml version=\"1.0\"?>\n<Error><Code>{}</Code><Message>{}</Message></Error>",
        err.error_type(),
        xml_escape(&err.to_string())
    );
    let mut resp = Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "application/xml")
        .body(Bytes::from(body))
        .unwrap_or_else(|_| Response::new(Bytes::new()));
    if let Ok(hv) = HeaderValue::from_str(err.error_type()) {
        resp.headers_mut()
            .insert(HeaderName::from_static("x-amzn-errortype"), hv);
    }
    add_cloudfront_response_headers(resp.headers_mut(), CacheResult::Miss);
    resp
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "http-origin")]
    #[tokio::test]
    async fn test_should_ignore_environment_proxy_in_isolated_process() {
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "plane::tests::test_should_preserve_redirects_and_bound_upstream_chunks",
            ])
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("ALL_PROXY", "http://127.0.0.1:9")
            .env("http_proxy", "http://127.0.0.1:9")
            .env("https_proxy", "http://127.0.0.1:9")
            .env("all_proxy", "http://127.0.0.1:9")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(10), child.output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[cfg(feature = "http-origin")]
    #[tokio::test]
    async fn test_should_preserve_redirects_and_bound_upstream_chunks() {
        use rustack_cloudfront_model::types::{CustomOriginConfig, Origin};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        let cf = Arc::new(RustackCloudFront::new(
            rustack_cloudfront_core::config::CloudFrontConfig::default(),
        ));
        let plane = DataPlane::builder().cloudfront(cf).build().unwrap();
        for status in [301, 302, 303, 307, 308, 200] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let forbidden = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let location = format!("http://{}/secret", forbidden.local_addr().unwrap());
            let origin = Origin {
                domain_name: "127.0.0.1".to_owned(),
                custom_origin_config: Some(CustomOriginConfig {
                    http_port: i32::from(listener.local_addr().unwrap().port()),
                    origin_protocol_policy: "http-only".to_owned(),
                    ..CustomOriginConfig::default()
                }),
                ..Origin::default()
            };
            let wire = format!(
                "HTTP/1.1 {status} Fixture\r\nLocation: {location}\r\nTransfer-Encoding: \
                 chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n1\r\nd\r\n0\r\n\r\n"
            );
            let server = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0; 4096];
                assert!(socket.read(&mut buffer).await.unwrap() > 0);
                socket.write_all(wire.as_bytes()).await.unwrap();
            };
            let headers = HeaderMap::new();
            let limit = if status == 200 { 3 } else { 4 };
            let request = crate::dispatch::dispatch_http_origin(
                &plane.http_client,
                &origin,
                "/",
                &Method::GET,
                &headers,
                Bytes::new(),
                limit,
            );
            let ((), result) = tokio::join!(server, request);
            if status == 200 {
                assert!(matches!(result, Err(DataPlaneError::PayloadTooLarge(_))));
            } else {
                let response = result.unwrap();
                assert_eq!(response.status().as_u16(), status);
                assert_eq!(
                    response.headers().get("location").unwrap(),
                    location.as_str()
                );
                assert_eq!(response.body().as_ref(), b"abcd");
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(2), forbidden.accept())
                    .await
                    .is_err()
            );
        }
    }

    #[test]
    fn test_parse_path_based() {
        let (id, path) = DataPlane::parse_path_based("/_aws/cloudfront/e1abcd/index.html").unwrap();
        assert_eq!(id, "E1ABCD");
        assert_eq!(path, "/index.html");

        let (id, path) = DataPlane::parse_path_based("/_aws/cloudfront/e1abcd").unwrap();
        assert_eq!(id, "E1ABCD");
        assert_eq!(path, "/");

        assert!(DataPlane::parse_path_based("/wrong/prefix").is_none());
    }
}
