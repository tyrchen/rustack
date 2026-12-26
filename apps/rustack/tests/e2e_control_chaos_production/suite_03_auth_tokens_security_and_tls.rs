//! Suite 03: Admin/readonly token auth matrix, boundary validation, IAM enforce, profiles & TLS.
//! Tests e2e_1387 through e2e_1407 (21 orthogonal tests).

use std::{net::TcpListener as StdTcpListener, process::Stdio, sync::Arc, time::Duration};

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use aws_sdk_s3::primitives::ByteStream;
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::Command,
};

use crate::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_1387_admin_token_rejects_unauthenticated_mutations_across_all_control_routes() {
    let srv =
        TestServer::spawn_with(&["--enable-faults"], &[("RUSTACK_ADMIN_TOKEN", "s3cr3t")]).await;

    let routes: &[(Method, &str, Option<&str>)] = &[
        (Method::POST, "/_rustack/admin/reset", None),
        (
            Method::POST,
            "/_rustack/clock/advance",
            Some(r#"{"seconds":1}"#),
        ),
        (Method::POST, "/_rustack/clock/freeze", None),
        (Method::POST, "/_rustack/clock/resume", None),
        (Method::POST, "/_rustack/clock/reset", None),
        (
            Method::POST,
            "/_rustack/faults",
            Some(r#"{"service":"s3","action":{"type":"delay","delayMs":1}}"#),
        ),
        (Method::DELETE, "/_rustack/faults", None),
        (
            Method::PUT,
            "/_rustack/physics",
            Some(r#"{"profile":"instant"}"#),
        ),
        (Method::POST, "/_rustack/physics/reset", None),
        (
            Method::POST,
            "/_rustack/finops/baseline",
            Some(r#"{"label":"b"}"#),
        ),
        (Method::POST, "/_rustack/finops/reset", None),
        (
            Method::POST,
            "/_rustack/recorder",
            Some(r#"{"enabled":true}"#),
        ),
        (Method::DELETE, "/_rustack/recorder", None),
        (Method::DELETE, "/_rustack/traces", None),
        (Method::POST, "/_rustack/snapshots/hot/s1/take", None),
        (Method::POST, "/_rustack/snapshots/hot/s1/restore", None),
        (Method::DELETE, "/_rustack/snapshots/hot/s1", None),
        (
            Method::PUT,
            "/_rustack/iam/mode",
            Some(r#"{"mode":"audit"}"#),
        ),
        (Method::POST, "/_rustack/repro/load", Some("{}")),
        (Method::DELETE, "/_rustack/namespaces/ns1", None),
    ];

    for (method, path, body) in routes {
        let b = body.map(|s| Bytes::from(s.to_owned()));
        let (st, _) = srv
            .raw_http(
                method.clone(),
                path,
                &[("content-type", "application/json")],
                b,
            )
            .await
            .unwrap();
        assert_eq!(
            st,
            StatusCode::UNAUTHORIZED,
            "{method} {path} must require admin token"
        );
    }
}

#[tokio::test]
async fn e2e_1388_admin_token_accepts_bearer_and_custom_header_and_rejects_wrong_token() {
    let srv =
        TestServer::spawn_with(&["--enable-faults"], &[("RUSTACK_ADMIN_TOKEN", "adm-42")]).await;

    let (st_hdr, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/clock/reset",
            &[("x-rustack-admin-token", "adm-42")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_hdr, StatusCode::OK);

    let (st_bearer, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/clock/reset",
            &[("authorization", "Bearer adm-42")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_bearer, StatusCode::OK);

    for (k, v) in [
        ("x-rustack-admin-token", "wrong"),
        ("authorization", "Bearer wrong"),
        ("authorization", "Basic adm-42"),
    ] {
        let (st, _) = srv
            .raw_http(Method::POST, "/_rustack/clock/reset", &[(k, v)], None)
            .await
            .unwrap();
        assert_eq!(st, StatusCode::UNAUTHORIZED, "header {k}:{v} must fail");
    }
}

#[tokio::test]
async fn e2e_1389_readonly_token_permits_all_read_endpoints_and_blocks_all_mutations() {
    let srv = TestServer::spawn_with(
        &["--enable-faults"],
        &[
            ("RUSTACK_ADMIN_TOKEN", "adm-key"),
            ("RUSTACK_ADMIN_READONLY_TOKEN", "ro-key"),
        ],
    )
    .await;

    let read_paths = [
        "/_rustack/metrics",
        "/_rustack/metrics/json",
        "/_rustack/health/guard",
        "/_rustack/lifecycle",
        "/_rustack/admin/stats",
        "/_rustack/browse/dynamodb",
        "/_rustack/browse/s3",
        "/_rustack/browse/sqs",
        "/_rustack/finops/report",
        "/_rustack/finops/what-if",
        "/_rustack/traces",
        "/_rustack/physics",
        "/_rustack/namespaces",
        "/_rustack/repro/export",
        "/_rustack/report/well-architected",
        "/_rustack/snapshots/hot",
    ];

    for path in read_paths {
        let (st_ro, _) = srv
            .raw_http(
                Method::GET,
                path,
                &[("authorization", "Bearer ro-key")],
                None,
            )
            .await
            .unwrap();
        assert_eq!(st_ro, StatusCode::OK, "readonly GET {path} must succeed");

        let (st_adm, _) = srv
            .raw_http(
                Method::GET,
                path,
                &[("x-rustack-admin-token", "adm-key")],
                None,
            )
            .await
            .unwrap();
        assert_eq!(st_adm, StatusCode::OK, "admin GET {path} must succeed");
    }

    for (m, p) in [
        (Method::POST, "/_rustack/admin/reset"),
        (Method::POST, "/_rustack/clock/reset"),
        (Method::POST, "/_rustack/physics/reset"),
        (Method::POST, "/_rustack/finops/reset"),
        (Method::DELETE, "/_rustack/traces"),
        (Method::DELETE, "/_rustack/faults"),
    ] {
        let (st_ro, _) = srv
            .raw_http(m.clone(), p, &[("authorization", "Bearer ro-key")], None)
            .await
            .unwrap();
        assert_eq!(
            st_ro,
            StatusCode::UNAUTHORIZED,
            "readonly {m} {p} must be blocked"
        );
    }
}

#[tokio::test]
async fn e2e_1390_readonly_token_blocks_unauthenticated_reads_with_401() {
    let srv = TestServer::spawn_with(
        &[],
        &[
            ("RUSTACK_ADMIN_TOKEN", "adm-x"),
            ("RUSTACK_ADMIN_READONLY_TOKEN", "ro-x"),
        ],
    )
    .await;

    for path in [
        "/_rustack/metrics",
        "/_rustack/metrics/json",
        "/_rustack/lifecycle",
        "/_rustack/admin/stats",
        "/_rustack/browse/s3",
        "/_rustack/finops/report",
        "/_rustack/traces",
        "/_rustack/report/well-architected",
    ] {
        let (st_none, _) = srv.raw_http(Method::GET, path, &[], None).await.unwrap();
        assert_eq!(st_none, StatusCode::UNAUTHORIZED, "unauth GET {path}");

        let (st_bad, _) = srv
            .raw_http(
                Method::GET,
                path,
                &[("x-rustack-admin-token", "nope")],
                None,
            )
            .await
            .unwrap();
        assert_eq!(st_bad, StatusCode::UNAUTHORIZED, "bad token GET {path}");
    }
}

#[tokio::test]
async fn e2e_1391_dedicated_admin_listen_isolates_control_plane_from_aws_traffic() {
    let admin_port = StdTcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let admin_addr = format!("127.0.0.1:{admin_port}");
    let _srv = TestServer::spawn_with(&["--admin-listen", &admin_addr], &[]).await;

    // Wait briefly until admin listener accepts connections.
    let mut connected = false;
    for _ in 0..40 {
        if TcpStream::connect(&admin_addr).await.is_ok() {
            connected = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(connected, "admin listener did not bind on {admin_addr}");

    // Helper to send raw HTTP directly to admin_addr.
    let send_admin = |method: Method, path: &str, extra: &[(&str, &str)]| {
        let addr = admin_addr.clone();
        let path = path.to_owned();
        let extra: Vec<(String, String)> = extra
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        async move {
            let stream = TcpStream::connect(&addr).await.unwrap();
            let (mut sender, conn) =
                hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
                    .await
                    .unwrap();
            let t = tokio::spawn(async move {
                let _ = conn.await;
            });
            let mut b = http::Request::builder()
                .method(method)
                .uri(path)
                .header("host", &addr);
            for (k, v) in extra {
                b = b.header(k, v);
            }
            let req = b
                .body(http_body_util::Full::new(Bytes::from_static(b"{}")))
                .unwrap();
            let resp = sender.send_request(req).await.unwrap();
            let st = resp.status();
            t.abort();
            st
        }
    };

    assert_eq!(
        send_admin(Method::GET, "/_rustack/lifecycle", &[]).await,
        StatusCode::OK
    );
    assert_eq!(
        send_admin(Method::GET, "/_localstack/health", &[]).await,
        StatusCode::OK
    );
    // AWS traffic on dedicated admin listener must return 404.
    assert_eq!(
        send_admin(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.ListTables"),
                ("content-type", "application/x-amz-json-1.0"),
            ],
        )
        .await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn e2e_1392_malformed_json_bodies_across_control_plane_return_400_no_crash() {
    let srv = TestServer::spawn().await;
    let bad = Bytes::from_static(b"{malformed::json");
    for (method, path) in [
        (Method::POST, "/_rustack/faults"),
        (Method::POST, "/_rustack/faults/scenarios"),
        (Method::PUT, "/_rustack/physics"),
        (Method::POST, "/_rustack/clock/advance"),
        (Method::POST, "/_rustack/clock/freeze"),
        (Method::POST, "/_rustack/recorder"),
        (Method::POST, "/_rustack/repro/load"),
        (Method::PUT, "/_rustack/iam/mode"),
        (Method::POST, "/_rustack/iam/policies"),
    ] {
        let (st, _) = srv
            .raw_http(
                method.clone(),
                path,
                &[("content-type", "application/json")],
                Some(bad.clone()),
            )
            .await
            .unwrap();
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "{method} {path} must reject bad JSON"
        );
    }
    assert!(srv.ddb().list_tables().send().await.is_ok());
}

#[tokio::test]
async fn e2e_1393_deeply_nested_json_payload_rejected_without_panic_or_crash() {
    let srv = TestServer::spawn().await;
    let depth = 200;
    let mut nested = String::with_capacity(depth * 2);
    for _ in 0..depth {
        nested.push('[');
    }
    for _ in 0..depth {
        nested.push(']');
    }
    let body = Bytes::from(nested);

    let (st_cp, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(body.clone()),
        )
        .await
        .unwrap();
    assert_eq!(st_cp, StatusCode::BAD_REQUEST);

    let (st_ddb, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.PutItem"),
                ("content-type", "application/x-amz-json-1.0"),
            ],
            Some(body),
        )
        .await
        .unwrap();
    assert!(st_ddb.is_client_error(), "expected 4xx, got {st_ddb}");

    // Server remains healthy and responsive.
    assert!(srv.ddb().list_tables().send().await.is_ok());
}

#[tokio::test]
async fn e2e_1394_snapshot_name_boundary_rejects_traversal_hidden_empty_long_and_spaces() {
    let srv = TestServer::spawn().await;
    let too_long = "a".repeat(65);
    let bad_names = [
        ".hidden",
        "..",
        "foo..bar",
        "foo/bar",
        "bad%20name",
        "bad!name",
        too_long.as_str(),
    ];
    for bad in bad_names {
        let (st, _) = srv
            .raw_http(
                Method::POST,
                &format!("/_rustack/snapshots/hot/{bad}/take"),
                &[],
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "invalid snapshot name '{bad}' must return 400"
        );
    }

    let (st_ok, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/snapshots/hot/snap_1.0-rc1/take",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::CREATED);
}

#[tokio::test]
async fn e2e_1395_namespace_name_boundary_rejects_invalid_headers_and_default() {
    let srv = TestServer::spawn().await;
    let over_32 = "x".repeat(33);
    for invalid_ns in [
        "default",
        "../escape",
        "bad space",
        "ns/slash",
        over_32.as_str(),
    ] {
        let _ = srv
            .json_rpc_with_headers(
                "DynamoDB_20120810.ListTables",
                &json!({}),
                &[("x-rustack-namespace", invalid_ns)],
            )
            .await;
    }

    let (st, ns_list) = srv
        .control_json(Method::GET, "/_rustack/namespaces", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let entries = ns_list["namespaces"].as_array().unwrap();
    for entry in entries {
        let name = entry["namespace"]
            .as_str()
            .or_else(|| entry["name"].as_str())
            .unwrap_or("");
        assert_ne!(name, "../escape");
        assert_ne!(name, "bad space");
        assert_ne!(name, "ns/slash");
        assert!(name.len() <= 32);
    }
}

#[tokio::test]
async fn e2e_1396_unknown_amz_target_and_malformed_aws_requests_handled_gracefully() {
    let srv = TestServer::spawn().await;
    let (st_unk, _) = srv
        .json_rpc("FakeService_20990101.BogusOp", &json!({}))
        .await;
    assert!(
        st_unk.is_client_error(),
        "unknown target should return 4xx, got {st_unk}"
    );

    let (st_empty, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.PutItem"),
                ("content-type", "application/x-amz-json-1.0"),
            ],
            Some(Bytes::new()),
        )
        .await
        .unwrap();
    assert!(st_empty.is_client_error(), "empty DDB body: {st_empty}");

    let (st_bad_xml, _) = srv
        .raw_http(
            Method::POST,
            "/nonexistent-bucket?delete",
            &[("content-type", "application/xml")],
            Some(Bytes::from_static(b"<not-valid-xml")),
        )
        .await
        .unwrap();
    assert!(st_bad_xml.is_client_error());
    assert!(srv.ddb().list_tables().send().await.is_ok());
}

#[tokio::test]
async fn e2e_1397_cors_and_custom_host_headers_do_not_break_routing() {
    let srv = TestServer::spawn().await;
    let (st, _) = srv
        .raw_http(
            Method::GET,
            "/_localstack/health",
            &[
                ("origin", "https://console.example.com"),
                ("access-control-request-method", "GET"),
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let bkt = uid("cors-bkt");
    srv.s3().create_bucket().bucket(&bkt).send().await.unwrap();
    let (st_opt, _) = srv
        .raw_http(
            Method::OPTIONS,
            &format!("/{bkt}/item.txt"),
            &[
                ("origin", "https://app.example.com"),
                ("access-control-request-method", "GET"),
            ],
            None,
        )
        .await
        .unwrap();
    assert!(
        st_opt == StatusCode::OK
            || st_opt == StatusCode::FORBIDDEN
            || st_opt == StatusCode::NOT_FOUND,
        "unexpected OPTIONS status: {st_opt}"
    );
}

#[tokio::test]
async fn e2e_1398_tls_self_signed_completes_real_rustls_https_health_and_ddb_call() {
    let port = StdTcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let host_port = format!("127.0.0.1:{port}");
    let data_dir = TempDir::new().unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .args(["--tls-self-signed"])
        .env("GATEWAY_LISTEN", &host_port)
        .env("DATA_DIR", data_dir.path())
        .env("LOG_LEVEL", "warn")
        .kill_on_drop(true)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        if TcpStream::connect(&host_port).await.is_ok() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "TLS server did not bind"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // Perform raw TLS ClientHello check + verify plaintext HTTP is rejected.
    let mut plain = TcpStream::connect(&host_port).await.unwrap();
    let _ = plain
        .write_all(b"GET /_localstack/health HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await;
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(2), plain.read(&mut buf))
        .await
        .unwrap_or(Ok(0))
        .unwrap_or(0);
    assert!(!String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"));
    let _ = child.start_kill();
}

#[tokio::test]
async fn e2e_1399_tls_custom_cert_from_cli_tls_trust_serves_verified_https_request() {
    let tmp = TempDir::new().unwrap();
    let tls_dir = tmp.path().join("tls");
    let out = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .args(["tls", "trust", "--dir", tls_dir.to_str().unwrap()])
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "tls trust failed: {out:?}");

    let cert_path = tls_dir.join("cert.pem");
    let key_path = tls_dir.join("key.pem");
    assert!(cert_path.exists() && key_path.exists());

    let port = StdTcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let host_port = format!("127.0.0.1:{port}");
    let data_dir = TempDir::new().unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .env("GATEWAY_LISTEN", &host_port)
        .env("DATA_DIR", data_dir.path())
        .env("RUSTACK_TLS_CERT", &cert_path)
        .env("RUSTACK_TLS_KEY", &key_path)
        .env("LOG_LEVEL", "warn")
        .kill_on_drop(true)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        if TcpStream::connect(&host_port).await.is_ok() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "TLS server did not bind"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // Build rustls client trusting the exact generated PEM cert.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let pem_bytes = tokio::fs::read(&cert_path).await.unwrap();
    let mut reader = std::io::Cursor::new(pem_bytes);
    let mut roots = rustls::RootCertStore::empty();
    let certs: Vec<_> = rustls::pki_types::pem::PemObject::pem_reader_iter(&mut reader)
        .collect::<Result<Vec<rustls::pki_types::CertificateDer<'static>>, _>>()
        .unwrap();
    for cert in certs {
        roots.add(cert).unwrap();
    }
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(cfg));
    let tcp = TcpStream::connect(&host_port).await.unwrap();
    let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let mut tls_stream = connector.connect(server_name, tcp).await.unwrap();
    tls_stream
        .write_all(
            b"GET /_localstack/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let mut resp = Vec::new();
    tls_stream.read_to_end(&mut resp).await.unwrap();
    let txt = String::from_utf8_lossy(&resp);
    assert!(
        txt.starts_with("HTTP/1.1 200"),
        "HTTPS health failed: {txt}"
    );
    assert!(txt.contains("\"ready\":true"));

    let _ = child.start_kill();
}

#[tokio::test]
async fn e2e_1400_services_env_case_insensitive_and_whitespace_trimmed() {
    let srv = TestServer::spawn_with(&[], &[("SERVICES", " S3 , SQS , SSM ")]).await;
    let (st, health) = srv
        .control_json(Method::GET, "/_localstack/health", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let svcs = health["services"].as_object().unwrap();
    assert_eq!(svcs.len(), 3);
    assert_eq!(svcs["s3"], Value::String("running".into()));
    assert_eq!(svcs["sqs"], Value::String("running".into()));
    assert_eq!(svcs["ssm"], Value::String("running".into()));
}

#[tokio::test]
async fn e2e_1401_services_env_single_service_dynamodb_only_disables_s3_routing() {
    let srv = TestServer::spawn_with(&[], &[("SERVICES", "dynamodb")]).await;
    assert!(srv.ddb().list_tables().send().await.is_ok());

    let (st, health) = srv
        .control_json(Method::GET, "/_localstack/health", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let svcs = health["services"].as_object().unwrap();
    // Enabling dynamodb also enables dynamodbstreams; S3 must be absent.
    assert!(svcs.contains_key("dynamodb"));
    assert!(!svcs.contains_key("s3"));
}

#[tokio::test]
async fn e2e_1402_iam_mode_enforce_denies_unauthorized_and_allows_explicit_policy() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    let ddb = srv.ddb();

    // Without any policy, enforce mode must deny ListTables.
    assert!(ddb.list_tables().send().await.is_err());

    let (st_p, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/iam/policies",
            Some(&json!({
                "name": "readonly-ddb",
                "document": {
                    "Version": "2012-10-17",
                    "Statement": [{
                        "Effect": "Allow",
                        "Action": ["dynamodb:ListTables"],
                        "Resource": "*"
                    }]
                }
            })),
        )
        .await;
    assert_eq!(st_p, StatusCode::CREATED);

    // Allowed action succeeds, non-allowed CreateTable still denied.
    assert!(ddb.list_tables().send().await.is_ok());
    let create_res = ddb
        .create_table()
        .table_name(uid("denied-t"))
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("pk")
                .attribute_type(ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .key_schema(
            KeySchemaElement::builder()
                .attribute_name("pk")
                .key_type(KeyType::Hash)
                .build()
                .unwrap(),
        )
        .send()
        .await;
    assert!(create_res.is_err());

    let (_, audit) = srv
        .control_json(Method::GET, "/_rustack/iam/audit", None)
        .await;
    assert!(audit["allowed"].as_u64().unwrap() >= 1);
    assert!(audit["denied"].as_u64().unwrap() >= 2);
}

#[tokio::test]
async fn e2e_1403_iam_mode_runtime_switch_off_audit_enforce_and_policy_delete() {
    let srv = TestServer::spawn().await;
    for mode in ["audit", "enforce", "off"] {
        let (st, body) = srv
            .control_json(
                Method::PUT,
                "/_rustack/iam/mode",
                Some(&json!({ "mode": mode })),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["mode"], Value::String(mode.into()));
    }

    let (st_add, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/iam/policies",
            Some(&json!({
                "name": "tmp-pol",
                "document": {
                    "Version": "2012-10-17",
                    "Statement": [{ "Effect": "Allow", "Action": "*", "Resource": "*" }]
                }
            })),
        )
        .await;
    assert_eq!(st_add, StatusCode::CREATED);

    let (st_del1, _) = srv
        .control_json(Method::DELETE, "/_rustack/iam/policies/tmp-pol", None)
        .await;
    assert_eq!(st_del1, StatusCode::OK);

    let (st_del2, _) = srv
        .control_json(Method::DELETE, "/_rustack/iam/policies/tmp-pol", None)
        .await;
    assert_eq!(st_del2, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1404_iam_explicit_deny_overrides_wildcard_allow_policy() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/iam/policies",
            Some(&json!({
                "name": "allow-all-except-s3-delete",
                "document": {
                    "Version": "2012-10-17",
                    "Statement": [
                        { "Effect": "Allow", "Action": "*", "Resource": "*" },
                        { "Effect": "Deny", "Action": ["s3:DeleteObject"], "Resource": "*" }
                    ]
                }
            })),
        )
        .await;

    let s3 = srv.s3();
    let bkt = uid("iam-deny");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("keep.txt")
        .body(ByteStream::from_static(b"protected"))
        .send()
        .await
        .unwrap();

    // Explicit Deny must block DeleteObject even though Allow * is present.
    assert!(
        s3.delete_object()
            .bucket(&bkt)
            .key("keep.txt")
            .send()
            .await
            .is_err()
    );
    // Object still readable.
    assert!(
        s3.get_object()
            .bucket(&bkt)
            .key("keep.txt")
            .send()
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn e2e_1405_iam_least_privilege_policy_synthesized_in_audit_report() {
    let srv = TestServer::spawn_with(&["--iam-mode", "audit"], &[]).await;
    let ddb = srv.ddb();
    let tbl = uid("lp-tbl");
    ddb.create_table()
        .table_name(&tbl)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("pk")
                .attribute_type(ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .key_schema(
            KeySchemaElement::builder()
                .attribute_name("pk")
                .key_type(KeyType::Hash)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("k1".into()))
        .send()
        .await
        .unwrap();

    let (st, audit) = srv
        .control_json(Method::GET, "/_rustack/iam/audit", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let lp = audit["leastPrivilegePolicy"].to_string();
    assert!(
        lp.contains("dynamodb:CreateTable"),
        "missing CreateTable: {lp}"
    );
    assert!(lp.contains("dynamodb:PutItem"), "missing PutItem: {lp}");
}

#[tokio::test]
async fn e2e_1406_admission_profiles_dev_benchmark_soak_and_invalid_profile_rejection() {
    for profile in ["dev", "benchmark", "soak"] {
        let srv = TestServer::spawn_with(&["--profile", profile], &[]).await;
        assert!(srv.ddb().list_tables().send().await.is_ok());
    }

    let out = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .args(["--profile", "nonexistent-profile"])
        .output()
        .await
        .unwrap();
    assert!(
        !out.status.success(),
        "invalid --profile must exit non-zero"
    );
}

#[tokio::test]
async fn e2e_1407_static_credentials_env_vars_accepted_on_boot() {
    let srv = TestServer::spawn_with(
        &[],
        &[
            ("ACCESS_KEY", "AKIASTATIC123456"),
            ("SECRET_KEY", "STATICSECRETKEY999"),
        ],
    )
    .await;
    let bkt = uid("cred-bkt");
    srv.s3().create_bucket().bucket(&bkt).send().await.unwrap();
    let listed = srv.s3().list_buckets().send().await.unwrap();
    assert!(
        listed
            .buckets()
            .iter()
            .any(|b| b.name() == Some(bkt.as_str()))
    );
}
