//! Suite 10: CloudFront Control Plane & Data Plane (`e2e_694` – `e2e_714`, 21 tests).

use aws_sdk_s3::primitives::ByteStream;
use bytes::Bytes;
use http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

use crate::harness::{TestServer, uid};

/// Send an HTTP/1.1 request with a single explicit `Host` header (needed because
/// `TestServer::raw_http_with_headers` prepends its own `host: 127.0.0.1:<port>`).
async fn raw_http_with_host(
    host_port: &str,
    method: Method,
    path: &str,
    host_header: &str,
) -> (StatusCode, HeaderMap, Bytes) {
    let stream = TcpStream::connect(host_port).await.expect("tcp connect");
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("h1 handshake");
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("host", host_header)
        .body(Full::new(Bytes::new()))
        .expect("build req");
    let resp = sender.send_request(req).await.expect("send req");
    let status = resp.status();
    let hdrs = resp.headers().clone();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    conn_task.abort();
    (status, hdrs, body)
}

fn xml_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(&xml[start..end])
}

fn s3_dist_config_xml(
    caller_ref: &str,
    bucket: &str,
    enabled: bool,
    extra: &str,
    default_ttl: i64,
) -> String {
    format!(
        "<DistributionConfig xmlns=\"http://cloudfront.amazonaws.com/doc/2020-05-31/\">\
            <CallerReference>{caller_ref}</CallerReference>\
            <Comment>dist-{caller_ref}</Comment>\
            <Enabled>{enabled}</Enabled>\
            {extra}\
            <Origins><Quantity>1</Quantity><Items><Origin>\
                <Id>s3-origin</Id>\
                <DomainName>{bucket}.s3.amazonaws.com</DomainName>\
                <S3OriginConfig><OriginAccessIdentity/></S3OriginConfig>\
            </Origin></Items></Origins>\
            <DefaultCacheBehavior>\
                <TargetOriginId>s3-origin</TargetOriginId>\
                <ViewerProtocolPolicy>allow-all</ViewerProtocolPolicy>\
                <DefaultTTL>{default_ttl}</DefaultTTL>\
                <MinTTL>0</MinTTL>\
                <MaxTTL>86400</MaxTTL>\
            </DefaultCacheBehavior>\
        </DistributionConfig>"
    )
}

async fn create_dist(srv: &TestServer, xml: String) -> (String, String, String, String) {
    let (st, hdrs, body) = srv
        .raw_http_with_headers(
            Method::POST,
            "/2020-05-31/distribution",
            &[("content-type", "application/xml")],
            Some(Bytes::from(xml)),
        )
        .await
        .unwrap();
    let s = String::from_utf8_lossy(&body).into_owned();
    assert_eq!(st, StatusCode::CREATED, "create_dist failed: {s}");
    let id = xml_tag(&s, "Id").expect("Id").to_owned();
    let arn = xml_tag(&s, "ARN").expect("ARN").to_owned();
    let domain = xml_tag(&s, "DomainName").expect("DomainName").to_owned();
    let etag = hdrs
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .expect("ETag header")
        .to_owned();
    (id, arn, domain, etag)
}

#[tokio::test]
async fn e2e_694_cf_create_distribution_and_get_config() {
    let srv = TestServer::spawn().await;
    let cref = uid("cf-get");
    let (id, arn, domain, etag) =
        create_dist(&srv, s3_dist_config_xml(&cref, "my-bucket", true, "", 0)).await;
    assert!(arn.contains(&id));
    assert!(domain.contains(&id.to_ascii_lowercase()) || domain.contains(&id));

    let (st_g, h_g, b_g) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/2020-05-31/distribution/{id}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_g, StatusCode::OK);
    assert_eq!(
        h_g.get("etag").and_then(|v| v.to_str().ok()),
        Some(etag.as_str())
    );
    assert!(String::from_utf8_lossy(&b_g).contains(&cref));

    let (st_c, h_c, b_c) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/2020-05-31/distribution/{id}/config"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_c, StatusCode::OK);
    assert_eq!(
        h_c.get("etag").and_then(|v| v.to_str().ok()),
        Some(etag.as_str())
    );
    let cfg_str = String::from_utf8_lossy(&b_c);
    assert!(cfg_str.contains("<DistributionConfig"));
    assert!(cfg_str.contains(&cref));
}

#[tokio::test]
async fn e2e_695_cf_create_distribution_with_tags_and_list_tags() {
    let srv = TestServer::spawn().await;
    let cref = uid("cf-tags");
    let cfg = s3_dist_config_xml(&cref, "tag-bucket", true, "", 0);
    let body_xml = format!(
        "<DistributionConfigWithTags xmlns=\"http://cloudfront.amazonaws.com/doc/2020-05-31/\">\
            {cfg}\
            <Tags><Items>\
                <Tag><Key>env</Key><Value>prod</Value></Tag>\
                <Tag><Key>team</Key><Value>edge</Value></Tag>\
            </Items></Tags>\
        </DistributionConfigWithTags>"
    );

    let (st, body) = srv
        .raw_http(
            Method::POST,
            "/2020-05-31/distribution?WithTags",
            &[("content-type", "application/xml")],
            Some(Bytes::from(body_xml)),
        )
        .await
        .unwrap();
    let s = String::from_utf8_lossy(&body);
    assert_eq!(st, StatusCode::CREATED, "create with tags: {s}");
    let arn = xml_tag(&s, "ARN").expect("ARN").to_owned();

    let (st_t, tags_b) = srv
        .raw_http(
            Method::GET,
            &format!("/2020-05-31/tagging?Resource={arn}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_t, StatusCode::OK);
    let tags_s = String::from_utf8_lossy(&tags_b);
    assert!(
        tags_s.contains("<Key>env</Key>") && tags_s.contains("<Value>prod</Value>"),
        "expected initial tags from CreateDistributionWithTags, got: {tags_s}"
    );
}

#[tokio::test]
async fn e2e_696_cf_update_distribution_etag_precondition_and_stale_412() {
    let srv = TestServer::spawn().await;
    let cref = uid("cf-upd");
    let (id, _, _, etag1) = create_dist(&srv, s3_dist_config_xml(&cref, "b1", true, "", 0)).await;

    let upd_xml = s3_dist_config_xml(
        &cref,
        "b2",
        true,
        "<DefaultRootObject>home.html</DefaultRootObject>",
        0,
    );
    let (st_ok, h2, b2) = srv
        .raw_http_with_headers(
            Method::PUT,
            &format!("/2020-05-31/distribution/{id}/config"),
            &[("content-type", "application/xml"), ("if-match", &etag1)],
            Some(Bytes::from(upd_xml.clone())),
        )
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);
    assert!(String::from_utf8_lossy(&b2).contains("home.html"));
    let etag2 = h2.get("etag").unwrap().to_str().unwrap().to_owned();
    assert_ne!(etag1, etag2);

    // Replaying stale etag1 must return 412 PreconditionFailed
    let (st_stale, b_stale) = srv
        .raw_http(
            Method::PUT,
            &format!("/2020-05-31/distribution/{id}/config"),
            &[("content-type", "application/xml"), ("if-match", &etag1)],
            Some(Bytes::from(upd_xml)),
        )
        .await
        .unwrap();
    assert_eq!(st_stale, StatusCode::PRECONDITION_FAILED);
    assert!(String::from_utf8_lossy(&b_stale).contains("PreconditionFailed"));
}

#[tokio::test]
async fn e2e_697_cf_delete_enabled_rejected_and_disabled_succeeds() {
    let srv = TestServer::spawn().await;
    let cref = uid("cf-del");
    let (id, _, _, etag1) =
        create_dist(&srv, s3_dist_config_xml(&cref, "b-del", true, "", 0)).await;

    // Deleting an enabled distribution must fail with 409 DistributionNotDisabled
    let (st_en, b_en) = srv
        .raw_http(
            Method::DELETE,
            &format!("/2020-05-31/distribution/{id}"),
            &[("if-match", &etag1)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_en, StatusCode::CONFLICT);
    assert!(String::from_utf8_lossy(&b_en).contains("DistributionNotDisabled"));

    // Disable it first
    let (_, h2, _) = srv
        .raw_http_with_headers(
            Method::PUT,
            &format!("/2020-05-31/distribution/{id}/config"),
            &[("content-type", "application/xml"), ("if-match", &etag1)],
            Some(Bytes::from(s3_dist_config_xml(
                &cref, "b-del", false, "", 0,
            ))),
        )
        .await
        .unwrap();
    let etag2 = h2.get("etag").unwrap().to_str().unwrap().to_owned();

    // Now delete succeeds
    let (st_del, _) = srv
        .raw_http(
            Method::DELETE,
            &format!("/2020-05-31/distribution/{id}"),
            &[("if-match", &etag2)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_del, StatusCode::NO_CONTENT);

    // Subsequent GetDistribution returns 404
    let (st_gone, _) = srv
        .raw_http(
            Method::GET,
            &format!("/2020-05-31/distribution/{id}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_gone, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_698_cf_list_distributions_and_copy_distribution() {
    let srv = TestServer::spawn().await;
    let (id1, _, _, _) = create_dist(&srv, s3_dist_config_xml(&uid("c1"), "b1", true, "", 0)).await;

    let copy_xml = format!(
        "<CopyDistributionRequest xmlns=\"http://cloudfront.amazonaws.com/doc/2020-05-31/\">\
            <CallerReference>{}</CallerReference>\
        </CopyDistributionRequest>",
        uid("c2")
    );
    let (st_cp, cp_b) = srv
        .raw_http(
            Method::POST,
            &format!("/2020-05-31/distribution/{id1}/copy"),
            &[("content-type", "application/xml")],
            Some(Bytes::from(copy_xml)),
        )
        .await
        .unwrap();
    assert_eq!(st_cp, StatusCode::CREATED);
    let id2 = xml_tag(&String::from_utf8_lossy(&cp_b), "Id")
        .expect("copied id")
        .to_owned();
    assert_ne!(id1, id2);

    let (st_list, list_b) = srv
        .raw_http(Method::GET, "/2020-05-31/distribution", &[], None)
        .await
        .unwrap();
    assert_eq!(st_list, StatusCode::OK);
    let s = String::from_utf8_lossy(&list_b);
    assert!(s.contains(&id1) && s.contains(&id2));
}

#[tokio::test]
async fn e2e_699_cf_invalidation_create_get_list_and_errors() {
    let srv = TestServer::spawn().await;
    let (id, _, _, _) = create_dist(
        &srv,
        s3_dist_config_xml(&uid("cf-inv"), "b-inv", true, "", 0),
    )
    .await;

    let batch_xml = format!(
        "<InvalidationBatch><Paths><Quantity>2</Quantity><Items><Path>/index.html</Path><Path>/\
         static/*</Path></Items></Paths><CallerReference>{}</CallerReference></InvalidationBatch>",
        uid("invref")
    );
    let (st_c, cb) = srv
        .raw_http(
            Method::POST,
            &format!("/2020-05-31/distribution/{id}/invalidation"),
            &[("content-type", "application/xml")],
            Some(Bytes::from(batch_xml)),
        )
        .await
        .unwrap();
    assert_eq!(st_c, StatusCode::CREATED);
    let inv_id = xml_tag(&String::from_utf8_lossy(&cb), "Id")
        .expect("inv id")
        .to_owned();

    let (st_g, gb) = srv
        .raw_http(
            Method::GET,
            &format!("/2020-05-31/distribution/{id}/invalidation/{inv_id}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_g, StatusCode::OK);
    let gs = String::from_utf8_lossy(&gb);
    assert!(gs.contains("/index.html") && gs.contains("/static/*"));

    let (st_l, lb) = srv
        .raw_http(
            Method::GET,
            &format!("/2020-05-31/distribution/{id}/invalidation"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_l, StatusCode::OK);
    assert!(String::from_utf8_lossy(&lb).contains(&inv_id));

    // Empty paths batch rejected
    let empty_xml = format!(
        "<InvalidationBatch><Paths><Quantity>0</Quantity><Items/></Paths><CallerReference>{}</\
         CallerReference></InvalidationBatch>",
        uid("invempty")
    );
    let (st_bad, _) = srv
        .raw_http(
            Method::POST,
            &format!("/2020-05-31/distribution/{id}/invalidation"),
            &[("content-type", "application/xml")],
            Some(Bytes::from(empty_xml)),
        )
        .await
        .unwrap();
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);

    // Unknown distribution returns 404
    let (st_404, _) = srv
        .raw_http(
            Method::GET,
            "/2020-05-31/distribution/ENONEXISTENT/invalidation/I123",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_404, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_700_cf_oac_full_crud_and_stale_etag_412() {
    let srv = TestServer::spawn().await;
    let name = uid("oac");
    let create_xml = format!(
        "<OriginAccessControlConfig xmlns=\"http://cloudfront.amazonaws.com/doc/2020-05-31/\">\
            <Name>{name}</Name>\
            <Description>v1</Description>\
            <SigningProtocol>sigv4</SigningProtocol>\
            <SigningBehavior>always</SigningBehavior>\
            <OriginAccessControlOriginType>s3</OriginAccessControlOriginType>\
        </OriginAccessControlConfig>"
    );

    let (st_c, hc, bc) = srv
        .raw_http_with_headers(
            Method::POST,
            "/2020-05-31/origin-access-control",
            &[("content-type", "application/xml")],
            Some(Bytes::from(create_xml)),
        )
        .await
        .unwrap();
    assert_eq!(st_c, StatusCode::CREATED);
    let oac_id = xml_tag(&String::from_utf8_lossy(&bc), "Id")
        .expect("oac id")
        .to_owned();
    let etag1 = hc.get("etag").unwrap().to_str().unwrap().to_owned();

    // Get & GetConfig
    let (st_g, bg) = srv
        .raw_http(
            Method::GET,
            &format!("/2020-05-31/origin-access-control/{oac_id}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_g, StatusCode::OK);
    assert!(String::from_utf8_lossy(&bg).contains(&name));

    let (st_gc, _) = srv
        .raw_http(
            Method::GET,
            &format!("/2020-05-31/origin-access-control/{oac_id}/config"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_gc, StatusCode::OK);

    // Update
    let upd_xml = format!(
        "<OriginAccessControlConfig xmlns=\"http://cloudfront.amazonaws.com/doc/2020-05-31/\">\
            <Name>{name}</Name>\
            <Description>v2-updated</Description>\
            <SigningProtocol>sigv4</SigningProtocol>\
            <SigningBehavior>no-override</SigningBehavior>\
            <OriginAccessControlOriginType>s3</OriginAccessControlOriginType>\
        </OriginAccessControlConfig>"
    );
    let (st_u, hu, bu) = srv
        .raw_http_with_headers(
            Method::PUT,
            &format!("/2020-05-31/origin-access-control/{oac_id}/config"),
            &[("content-type", "application/xml"), ("if-match", &etag1)],
            Some(Bytes::from(upd_xml.clone())),
        )
        .await
        .unwrap();
    assert_eq!(st_u, StatusCode::OK);
    assert!(String::from_utf8_lossy(&bu).contains("v2-updated"));
    let etag2 = hu.get("etag").unwrap().to_str().unwrap().to_owned();

    // Stale ETag rejected
    let (st_stale, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/2020-05-31/origin-access-control/{oac_id}/config"),
            &[("content-type", "application/xml"), ("if-match", &etag1)],
            Some(Bytes::from(upd_xml)),
        )
        .await
        .unwrap();
    assert_eq!(st_stale, StatusCode::PRECONDITION_FAILED);

    // List
    let (st_l, bl) = srv
        .raw_http(Method::GET, "/2020-05-31/origin-access-control", &[], None)
        .await
        .unwrap();
    assert_eq!(st_l, StatusCode::OK);
    assert!(String::from_utf8_lossy(&bl).contains(&oac_id));

    // Delete
    let (st_d, _) = srv
        .raw_http(
            Method::DELETE,
            &format!("/2020-05-31/origin-access-control/{oac_id}"),
            &[("if-match", &etag2)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_d, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn e2e_701_cf_oai_full_crud_lifecycle() {
    let srv = TestServer::spawn().await;
    let cref = uid("oai");
    let xml = format!(
        "<CloudFrontOriginAccessIdentityConfig \
         xmlns=\"http://cloudfront.amazonaws.com/doc/2020-05-31/\">\
            <CallerReference>{cref}</CallerReference>\
            <Comment>initial</Comment>\
        </CloudFrontOriginAccessIdentityConfig>"
    );

    let (st_c, hc, bc) = srv
        .raw_http_with_headers(
            Method::POST,
            "/2020-05-31/origin-access-identity/cloudfront",
            &[("content-type", "application/xml")],
            Some(Bytes::from(xml)),
        )
        .await
        .unwrap();
    assert_eq!(st_c, StatusCode::CREATED);
    let oai_id = xml_tag(&String::from_utf8_lossy(&bc), "Id")
        .expect("oai id")
        .to_owned();
    let etag1 = hc.get("etag").unwrap().to_str().unwrap().to_owned();

    let upd_xml = format!(
        "<CloudFrontOriginAccessIdentityConfig \
         xmlns=\"http://cloudfront.amazonaws.com/doc/2020-05-31/\">\
            <CallerReference>{cref}</CallerReference>\
            <Comment>updated-oai</Comment>\
        </CloudFrontOriginAccessIdentityConfig>"
    );
    let (st_u, hu, bu) = srv
        .raw_http_with_headers(
            Method::PUT,
            &format!("/2020-05-31/origin-access-identity/cloudfront/{oai_id}/config"),
            &[("content-type", "application/xml"), ("if-match", &etag1)],
            Some(Bytes::from(upd_xml)),
        )
        .await
        .unwrap();
    assert_eq!(st_u, StatusCode::OK);
    assert!(String::from_utf8_lossy(&bu).contains("updated-oai"));
    let etag2 = hu.get("etag").unwrap().to_str().unwrap().to_owned();

    let (st_l, bl) = srv
        .raw_http(
            Method::GET,
            "/2020-05-31/origin-access-identity/cloudfront",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_l, StatusCode::OK);
    assert!(String::from_utf8_lossy(&bl).contains(&oai_id));

    let (st_d, _) = srv
        .raw_http(
            Method::DELETE,
            &format!("/2020-05-31/origin-access-identity/cloudfront/{oai_id}"),
            &[("if-match", &etag2)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_d, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn e2e_702_cf_cache_policy_crud_and_managed_policies() {
    let srv = TestServer::spawn().await;

    // Pre-seeded AWS managed cache policies exist
    let (st_m, bm) = srv
        .raw_http(Method::GET, "/2020-05-31/cache-policy", &[], None)
        .await
        .unwrap();
    assert_eq!(st_m, StatusCode::OK);
    assert!(String::from_utf8_lossy(&bm).contains("Managed-CachingOptimized"));

    let name = uid("cp");
    let xml = format!(
        "<CachePolicyConfig xmlns=\"http://cloudfront.amazonaws.com/doc/2020-05-31/\">\
            <Name>{name}</Name>\
            <Comment>custom</Comment>\
            <DefaultTTL>300</DefaultTTL>\
            <MaxTTL>3600</MaxTTL>\
            <MinTTL>10</MinTTL>\
        </CachePolicyConfig>"
    );
    let (st_c, hc, bc) = srv
        .raw_http_with_headers(
            Method::POST,
            "/2020-05-31/cache-policy",
            &[("content-type", "application/xml")],
            Some(Bytes::from(xml)),
        )
        .await
        .unwrap();
    assert_eq!(st_c, StatusCode::CREATED);
    let pid = xml_tag(&String::from_utf8_lossy(&bc), "Id")
        .expect("policy id")
        .to_owned();
    let etag1 = hc.get("etag").unwrap().to_str().unwrap().to_owned();

    let (st_g, bg) = srv
        .raw_http(
            Method::GET,
            &format!("/2020-05-31/cache-policy/{pid}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_g, StatusCode::OK);
    assert!(String::from_utf8_lossy(&bg).contains("<DefaultTTL>300</DefaultTTL>"));

    let (st_d, _) = srv
        .raw_http(
            Method::DELETE,
            &format!("/2020-05-31/cache-policy/{pid}"),
            &[("if-match", &etag1)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_d, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn e2e_703_cf_origin_request_and_response_headers_policy_crud() {
    let srv = TestServer::spawn().await;

    let orp_xml = format!(
        "<OriginRequestPolicyConfig xmlns=\"http://cloudfront.amazonaws.com/doc/2020-05-31/\">\
            <Name>{}</Name><Comment>orp</Comment>\
        </OriginRequestPolicyConfig>",
        uid("orp")
    );
    let (st_o, ho, bo) = srv
        .raw_http_with_headers(
            Method::POST,
            "/2020-05-31/origin-request-policy",
            &[("content-type", "application/xml")],
            Some(Bytes::from(orp_xml)),
        )
        .await
        .unwrap();
    assert_eq!(st_o, StatusCode::CREATED);
    let orp_id = xml_tag(&String::from_utf8_lossy(&bo), "Id")
        .unwrap()
        .to_owned();
    let orp_etag = ho.get("etag").unwrap().to_str().unwrap().to_owned();

    let (st_ol, bol) = srv
        .raw_http(Method::GET, "/2020-05-31/origin-request-policy", &[], None)
        .await
        .unwrap();
    assert_eq!(st_ol, StatusCode::OK);
    assert!(String::from_utf8_lossy(&bol).contains(&orp_id));

    let (st_od, _) = srv
        .raw_http(
            Method::DELETE,
            &format!("/2020-05-31/origin-request-policy/{orp_id}"),
            &[("if-match", &orp_etag)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_od, StatusCode::NO_CONTENT);

    // ResponseHeadersPolicy
    let rhp_xml = format!(
        "<ResponseHeadersPolicyConfig xmlns=\"http://cloudfront.amazonaws.com/doc/2020-05-31/\">\
            <Name>{}</Name><Comment>rhp</Comment>\
        </ResponseHeadersPolicyConfig>",
        uid("rhp")
    );
    let (st_r, hr, br) = srv
        .raw_http_with_headers(
            Method::POST,
            "/2020-05-31/response-headers-policy",
            &[("content-type", "application/xml")],
            Some(Bytes::from(rhp_xml)),
        )
        .await
        .unwrap();
    assert_eq!(st_r, StatusCode::CREATED);
    let rhp_id = xml_tag(&String::from_utf8_lossy(&br), "Id")
        .unwrap()
        .to_owned();
    let rhp_etag = hr.get("etag").unwrap().to_str().unwrap().to_owned();

    let (st_rd, _) = srv
        .raw_http(
            Method::DELETE,
            &format!("/2020-05-31/response-headers-policy/{rhp_id}"),
            &[("if-match", &rhp_etag)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_rd, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn e2e_704_cf_tag_untag_list_tags_on_distribution() {
    let srv = TestServer::spawn().await;
    let (_, arn, _, _) =
        create_dist(&srv, s3_dist_config_xml(&uid("cf-t"), "b-tag", true, "", 0)).await;

    // AWS CloudFront TagResource XML: <Tags><Items><Tag>...</Tag></Items></Tags>
    let tag_xml = "<Tags xmlns=\"http://cloudfront.amazonaws.com/doc/2020-05-31/\">\
        <Items>\
            <Tag><Key>env</Key><Value>staging</Value></Tag>\
            <Tag><Key>cost</Key><Value>c42</Value></Tag>\
        </Items>\
    </Tags>";
    let (st_tag, _) = srv
        .raw_http(
            Method::POST,
            &format!("/2020-05-31/tagging?Operation=Tag&Resource={arn}"),
            &[("content-type", "application/xml")],
            Some(Bytes::from_static(tag_xml.as_bytes())),
        )
        .await
        .unwrap();
    assert_eq!(st_tag, StatusCode::NO_CONTENT);

    let (st_l1, b1) = srv
        .raw_http(
            Method::GET,
            &format!("/2020-05-31/tagging?Resource={arn}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_l1, StatusCode::OK);
    let s1 = String::from_utf8_lossy(&b1);
    assert!(
        s1.contains("<Key>env</Key>") && s1.contains("<Key>cost</Key>"),
        "expected both tags after TagResource, got: {s1}"
    );

    // UntagResource XML: <TagKeys><Items><Key>...</Key></Items></TagKeys>
    let untag_xml = "<TagKeys xmlns=\"http://cloudfront.amazonaws.com/doc/2020-05-31/\">\
        <Items><Key>cost</Key></Items>\
    </TagKeys>";
    let (st_untag, _) = srv
        .raw_http(
            Method::POST,
            &format!("/2020-05-31/tagging?Operation=Untag&Resource={arn}"),
            &[("content-type", "application/xml")],
            Some(Bytes::from_static(untag_xml.as_bytes())),
        )
        .await
        .unwrap();
    assert_eq!(st_untag, StatusCode::NO_CONTENT);

    let (st_l2, b2) = srv
        .raw_http(
            Method::GET,
            &format!("/2020-05-31/tagging?Resource={arn}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_l2, StatusCode::OK);
    let s2 = String::from_utf8_lossy(&b2);
    assert!(s2.contains("<Key>env</Key>"));
    assert!(
        !s2.contains("<Key>cost</Key>"),
        "cost tag should be removed after UntagResource, got: {s2}"
    );
}

#[tokio::test]
async fn e2e_705_cf_dataplane_s3_path_routing_and_headers() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cfdp-path");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("assets/app.js")
        .content_type("application/javascript")
        .cache_control("public, max-age=600")
        .body(ByteStream::from_static(b"console.log('edge');"))
        .send()
        .await
        .unwrap();

    let (id, _, _, _) =
        create_dist(&srv, s3_dist_config_xml(&uid("dp1"), &bucket, true, "", 0)).await;

    let (st, hdrs, body) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/_aws/cloudfront/{id}/assets/app.js"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body.as_ref(), b"console.log('edge');");
    assert_eq!(
        hdrs.get("content-type").and_then(|v| v.to_str().ok()),
        Some("application/javascript")
    );
    assert_eq!(
        hdrs.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("public, max-age=600")
    );
    assert!(hdrs.contains_key("etag"));
    assert!(hdrs.contains_key("x-amz-cf-id"));
    assert!(hdrs.contains_key("via"));
    assert!(
        hdrs.get("x-cache")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .contains("Miss")
    );
}

#[tokio::test]
async fn e2e_706_cf_dataplane_host_header_routing_and_head_method() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cfdp-host");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("hello.txt")
        .content_type("text/plain")
        .body(ByteStream::from_static(b"served-by-host"))
        .send()
        .await
        .unwrap();

    let (_, _, domain, _) =
        create_dist(&srv, s3_dist_config_xml(&uid("dp2"), &bucket, true, "", 0)).await;

    // GET via Host header
    let (st_g, _, body_g) =
        raw_http_with_host(&srv.host_port, Method::GET, "/hello.txt", &domain).await;
    assert_eq!(st_g, StatusCode::OK);
    assert_eq!(body_g.as_ref(), b"served-by-host");

    // HEAD via Host header returns empty body with Content-Length & ETag
    let (st_h, h_h, body_h) =
        raw_http_with_host(&srv.host_port, Method::HEAD, "/hello.txt", &domain).await;
    assert_eq!(st_h, StatusCode::OK);
    assert!(body_h.is_empty());
    assert_eq!(
        h_h.get("content-length").and_then(|v| v.to_str().ok()),
        Some("14")
    );
    assert!(h_h.contains_key("etag"));
}

#[tokio::test]
async fn e2e_707_cf_dataplane_origin_path_prefix_concatenation() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cfdp-op");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("releases/v2/bundle.css")
        .content_type("text/css")
        .body(ByteStream::from_static(b"body{margin:0}"))
        .send()
        .await
        .unwrap();

    let xml = format!(
        "<DistributionConfig xmlns=\"http://cloudfront.amazonaws.com/doc/2020-05-31/\">\
            <CallerReference>{}</CallerReference>\
            <Comment>origin-path</Comment>\
            <Enabled>true</Enabled>\
            <Origins><Quantity>1</Quantity><Items><Origin>\
                <Id>orig</Id>\
                <DomainName>{bucket}.s3.amazonaws.com</DomainName>\
                <OriginPath>/releases/v2</OriginPath>\
            </Origin></Items></Origins>\
            <DefaultCacheBehavior>\
                <TargetOriginId>orig</TargetOriginId>\
                <ViewerProtocolPolicy>allow-all</ViewerProtocolPolicy>\
            </DefaultCacheBehavior>\
        </DistributionConfig>",
        uid("opref")
    );
    let (id, _, _, _) = create_dist(&srv, xml).await;

    let (st, body) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/cloudfront/{id}/bundle.css"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body.as_ref(), b"body{margin:0}");
}

#[tokio::test]
async fn e2e_708_cf_dataplane_default_root_object_rewrite() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cfdp-root");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("index.html")
        .content_type("text/html")
        .body(ByteStream::from_static(b"<h1>Home</h1>"))
        .send()
        .await
        .unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("about.txt")
        .body(ByteStream::from_static(b"about"))
        .send()
        .await
        .unwrap();

    let (id, _, _, _) = create_dist(
        &srv,
        s3_dist_config_xml(
            &uid("dro"),
            &bucket,
            true,
            "<DefaultRootObject>index.html</DefaultRootObject>",
            0,
        ),
    )
    .await;

    let (st_root, b_root) = srv
        .raw_http(Method::GET, &format!("/_aws/cloudfront/{id}/"), &[], None)
        .await
        .unwrap();
    assert_eq!(st_root, StatusCode::OK);
    assert_eq!(b_root.as_ref(), b"<h1>Home</h1>");

    let (st_other, b_other) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/cloudfront/{id}/about.txt"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_other, StatusCode::OK);
    assert_eq!(b_other.as_ref(), b"about");
}

#[tokio::test]
async fn e2e_709_cf_dataplane_custom_error_response_mapping() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cfdp-err");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let cer = "<CustomErrorResponses><Quantity>1</\
               Quantity><Items><CustomErrorResponse><ErrorCode>404</ErrorCode><ResponsePagePath>/\
               index.html</ResponsePagePath><ResponseCode>200</\
               ResponseCode><ErrorCachingMinTTL>60</ErrorCachingMinTTL></CustomErrorResponse></\
               Items></CustomErrorResponses>";

    let (id, _, _, _) =
        create_dist(&srv, s3_dist_config_xml(&uid("cer"), &bucket, true, cer, 0)).await;

    let (st, hdrs, _) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/_aws/cloudfront/{id}/missing/spa/route"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        hdrs.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("max-age=60")
    );
}

#[tokio::test]
async fn e2e_710_cf_dataplane_cache_miss_then_hit_on_origin_mutation() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cfdp-cache");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("data.txt")
        .body(ByteStream::from_static(b"v1-cached"))
        .send()
        .await
        .unwrap();

    let (id, _, _, _) =
        create_dist(&srv, s3_dist_config_xml(&uid("cc"), &bucket, true, "", 300)).await;

    // First fetch -> Miss
    let (st1, h1, b1) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/_aws/cloudfront/{id}/data.txt"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(b1.as_ref(), b"v1-cached");
    assert!(
        h1.get("x-cache")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .contains("Miss")
    );

    // Mutate S3 origin while response is cached
    s3.put_object()
        .bucket(&bucket)
        .key("data.txt")
        .body(ByteStream::from_static(b"v2-origin"))
        .send()
        .await
        .unwrap();

    // Second fetch -> Hit serves cached v1
    let (st2, h2, b2) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/_aws/cloudfront/{id}/data.txt"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(b2.as_ref(), b"v1-cached");
    assert!(
        h2.get("x-cache")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .contains("Hit")
    );
}

#[tokio::test]
async fn e2e_711_cf_dataplane_disabled_distribution_rejected() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cfdp-dis");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("ok.txt")
        .body(ByteStream::from_static(b"hi"))
        .send()
        .await
        .unwrap();

    let (id, _, _, _) =
        create_dist(&srv, s3_dist_config_xml(&uid("dis"), &bucket, false, "", 0)).await;

    let (st, body) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/cloudfront/{id}/ok.txt"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert!(String::from_utf8_lossy(&body).contains("DistributionDisabled"));
}

#[tokio::test]
async fn e2e_712_cf_dataplane_method_not_allowed_and_missing_dist_404() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cfdp-mna");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let (id, _, _, _) =
        create_dist(&srv, s3_dist_config_xml(&uid("mna"), &bucket, true, "", 0)).await;

    // Default behavior allows only GET/HEAD -> POST rejected with 405
    let (st_405, b_405) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/cloudfront/{id}/submit"),
            &[],
            Some(Bytes::from_static(b"data")),
        )
        .await
        .unwrap();
    assert_eq!(st_405, StatusCode::METHOD_NOT_ALLOWED);
    assert!(String::from_utf8_lossy(&b_405).contains("MethodNotAllowed"));

    // Unknown distribution ID -> 404
    let (st_404, b_404) = srv
        .raw_http(
            Method::GET,
            "/_aws/cloudfront/EDOESNOTEXIST/index.html",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_404, StatusCode::NOT_FOUND);
    assert!(String::from_utf8_lossy(&b_404).contains("NoSuchDistribution"));
}

#[tokio::test]
async fn e2e_713_cf_dataplane_multi_behavior_path_pattern_routing() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let b_web = uid("cfdp-web");
    let b_assets = uid("cfdp-ast");
    s3.create_bucket().bucket(&b_web).send().await.unwrap();
    s3.create_bucket().bucket(&b_assets).send().await.unwrap();

    s3.put_object()
        .bucket(&b_web)
        .key("index.txt")
        .body(ByteStream::from_static(b"from-web-bucket"))
        .send()
        .await
        .unwrap();
    s3.put_object()
        .bucket(&b_assets)
        .key("assets/logo.txt")
        .body(ByteStream::from_static(b"from-assets-bucket"))
        .send()
        .await
        .unwrap();

    let xml = format!(
        "<DistributionConfig xmlns=\"http://cloudfront.amazonaws.com/doc/2020-05-31/\">\
            <CallerReference>{}</CallerReference>\
            <Comment>multi-behavior</Comment>\
            <Enabled>true</Enabled>\
            <Origins><Quantity>2</Quantity><Items>\
                <Origin><Id>web</Id><DomainName>{b_web}.s3.amazonaws.com</DomainName></Origin>\
                <Origin><Id>ast</Id><DomainName>{b_assets}.s3.amazonaws.com</DomainName></Origin>\
            </Items></Origins>\
            <DefaultCacheBehavior>\
                <TargetOriginId>web</TargetOriginId>\
                <ViewerProtocolPolicy>allow-all</ViewerProtocolPolicy>\
            </DefaultCacheBehavior>\
            <CacheBehaviors><Quantity>1</Quantity><Items>\
                <CacheBehavior>\
                    <PathPattern>/assets/*</PathPattern>\
                    <TargetOriginId>ast</TargetOriginId>\
                    <ViewerProtocolPolicy>allow-all</ViewerProtocolPolicy>\
                </CacheBehavior>\
            </Items></CacheBehaviors>\
        </DistributionConfig>",
        uid("mb")
    );
    let (id, _, _, _) = create_dist(&srv, xml).await;

    let (st1, b1) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/cloudfront/{id}/index.txt"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(b1.as_ref(), b"from-web-bucket");

    let (st2, b2) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/cloudfront/{id}/assets/logo.txt"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(b2.as_ref(), b"from-assets-bucket");
}

#[tokio::test]
async fn e2e_714_cf_dataplane_range_and_invalidation_cache_bust() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cfdp-ri");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("file.txt")
        .body(ByteStream::from_static(b"0123456789ABCDEF"))
        .send()
        .await
        .unwrap();

    // Distribution with 300s cache TTL
    let (id, _, _, _) =
        create_dist(&srv, s3_dist_config_xml(&uid("ri"), &bucket, true, "", 300)).await;

    // 1) Range request returns 206 Partial Content with sliced bytes and Content-Range
    let (st_r, h_r, b_r) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/_aws/cloudfront/{id}/file.txt"),
            &[("range", "bytes=0-4")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(b_r.as_ref(), b"01234");
    assert_eq!(
        st_r,
        StatusCode::PARTIAL_CONTENT,
        "CloudFront Range request should return 206 Partial Content"
    );
    assert!(
        h_r.contains_key("content-range"),
        "CloudFront Range response should include Content-Range header"
    );

    // 2) Populate cache with full GET, mutate S3, invalidate path, and verify fresh origin body
    let (st_f1, _, b_f1) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/_aws/cloudfront/{id}/file.txt"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_f1, StatusCode::OK);
    assert_eq!(b_f1.as_ref(), b"0123456789ABCDEF");

    s3.put_object()
        .bucket(&bucket)
        .key("file.txt")
        .body(ByteStream::from_static(b"UPDATED-CONTENT!"))
        .send()
        .await
        .unwrap();

    let inv_xml = format!(
        "<InvalidationBatch><Paths><Quantity>1</Quantity><Items><Path>/file.txt</Path></Items></\
         Paths><CallerReference>{}</CallerReference></InvalidationBatch>",
        uid("bust")
    );
    let (st_inv, _) = srv
        .raw_http(
            Method::POST,
            &format!("/2020-05-31/distribution/{id}/invalidation"),
            &[("content-type", "application/xml")],
            Some(Bytes::from(inv_xml)),
        )
        .await
        .unwrap();
    assert_eq!(st_inv, StatusCode::CREATED);

    let (st_f2, h_f2, b_f2) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/_aws/cloudfront/{id}/file.txt"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_f2, StatusCode::OK);
    assert_eq!(
        b_f2.as_ref(),
        b"UPDATED-CONTENT!",
        "Invalidation should purge cached response so fresh S3 object is served"
    );
    assert!(
        h_f2.get("x-cache")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .contains("Miss"),
        "Expected cache Miss after invalidation"
    );
}
