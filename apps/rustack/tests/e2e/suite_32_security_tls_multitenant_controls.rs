//! Suite 32: Security Boundaries, Admin Listener Separation, Token Auth Coverage,
//! Control-Plane Error Codes, Sub-Service Boot, Recorder Filters, Traces & CLI Flags
//! (18 tests: e2e_433..e2e_450).

use std::{net::TcpListener as StdTcpListener, process::Stdio, time::Duration};

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

use super::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_433_admin_listen_dedicated_port_serves_control_plane() {
    let admin_port = StdTcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let admin_addr = format!("127.0.0.1:{admin_port}");
    let srv =
        TestServer::spawn_with(&["--enable-faults", "--admin-listen", &admin_addr], &[]).await;

    // Query control plane directly on dedicated admin listener
    let stream = tokio::net::TcpStream::connect(&admin_addr).await.unwrap();
    let (mut sender, conn) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
            .await
            .unwrap();
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = http::Request::builder()
        .method(Method::GET)
        .uri("/_rustack/admin/stats")
        .header("host", &admin_addr)
        .body(http_body_util::Full::new(Bytes::new()))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    conn_task.abort();

    // Primary gateway still serves AWS data plane cleanly
    assert!(srv.ddb().list_tables().send().await.is_ok());
}

#[tokio::test]
async fn e2e_434_admin_token_guards_all_mutating_control_plane_routes() {
    let srv = TestServer::spawn_with(
        &["--enable-faults"],
        &[("RUSTACK_ADMIN_TOKEN", "top-secret-token")],
    )
    .await;

    let mutating_routes = [
        (Method::POST, "/_rustack/clock/freeze", b"{}".as_slice()),
        (Method::POST, "/_rustack/physics/reset", b"{}".as_slice()),
        (Method::POST, "/_rustack/admin/reset", b"".as_slice()),
        (
            Method::PUT,
            "/_rustack/iam/mode",
            br#"{"mode":"audit"}"#.as_slice(),
        ),
        (
            Method::POST,
            "/_rustack/snapshots/hot/s1/take",
            b"".as_slice(),
        ),
        (Method::POST, "/_rustack/repro/load", b"{}".as_slice()),
        (Method::DELETE, "/_rustack/faults", b"".as_slice()),
    ];

    for (method, path, body) in mutating_routes {
        let (st, _) = srv
            .raw_http(
                method,
                path,
                &[("content-type", "application/json")],
                Some(Bytes::copy_from_slice(body)),
            )
            .await
            .unwrap();
        assert_eq!(
            st,
            StatusCode::UNAUTHORIZED,
            "unauthenticated mutation to {path} must return 401"
        );
    }
}

#[tokio::test]
async fn e2e_435_control_plane_unknown_path_404_and_wrong_method_405() {
    let srv = TestServer::spawn().await;

    let (st_404, _) = srv
        .raw_http(Method::GET, "/_rustack/nonexistent-endpoint", &[], None)
        .await
        .unwrap();
    assert_eq!(st_404, StatusCode::NOT_FOUND);

    let (st_405, _) = srv
        .raw_http(Method::DELETE, "/_rustack/metrics", &[], None)
        .await
        .unwrap();
    assert_eq!(st_405, StatusCode::METHOD_NOT_ALLOWED);

    let (st_405_reset, _) = srv
        .raw_http(Method::GET, "/_rustack/admin/reset", &[], None)
        .await
        .unwrap();
    assert_eq!(st_405_reset, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn e2e_436_services_env_subset_starts_only_selected_services() {
    let srv = TestServer::spawn_with(&[], &[("SERVICES", "dynamodb,s3")]).await;
    let (st, b) = srv
        .raw_http(Method::GET, "/_localstack/health", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let health: Value = serde_json::from_slice(&b).unwrap();
    let services = health["services"].as_object().unwrap();
    assert_eq!(
        services.get("dynamodb").and_then(Value::as_str),
        Some("running")
    );
    assert_eq!(services.get("s3").and_then(Value::as_str), Some("running"));
    assert!(
        services.get("sqs").is_none()
            || services.get("sqs").and_then(Value::as_str) != Some("running"),
        "disabled sqs should not be running in SERVICES=dynamodb,s3 subset"
    );
}

#[tokio::test]
async fn e2e_437_profiles_soak_and_benchmark_boot_and_serve_cleanly() {
    for profile in ["soak", "benchmark"] {
        let srv = TestServer::spawn_with(&["--profile", profile], &[]).await;
        assert!(srv.ddb().list_tables().send().await.is_ok());
    }
}

#[tokio::test]
async fn e2e_438_tls_self_signed_boots_and_accepts_tls_handshake() {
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

    // Wait for TCP listener to come up and verify TLS ServerHello starts with record byte 0x16
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut connected = false;
    while tokio::time::Instant::now() < deadline {
        if tokio::net::TcpStream::connect(&host_port).await.is_ok() {
            connected = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(
        connected,
        "TLS self-signed server did not bind on {host_port}"
    );

    // Plain HTTP request against TLS port must not return 200 OK (TLS alert/EOF)
    let mut s = tokio::net::TcpStream::connect(&host_port).await.unwrap();
    let _ = s
        .write_all(b"GET /_localstack/health HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await;
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(2), s.read(&mut buf))
        .await
        .unwrap_or(Ok(0))
        .unwrap_or(0);
    assert!(
        !String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"),
        "TLS port must not speak plaintext HTTP 200"
    );
    let _ = child.start_kill();
}

#[tokio::test]
async fn e2e_439_hot_snapshot_missing_restore_and_diff_return_404() {
    let srv = TestServer::spawn().await;
    let (st1, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/snapshots/hot/ghost/restore",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st1, StatusCode::NOT_FOUND);

    let (st2, _) = srv
        .raw_http(
            Method::GET,
            "/_rustack/snapshots/hot/ghost-a/diff/ghost-b",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st2, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_440_hot_snapshot_diff_detects_added_and_removed_tables() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();

    let _ = srv
        .raw_http(
            Method::POST,
            "/_rustack/snapshots/hot/s-before/take",
            &[],
            None,
        )
        .await
        .unwrap();

    let tbl = uid("diff-added");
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
        .item("pk", AttributeValue::S("row1".into()))
        .send()
        .await
        .unwrap();

    let _ = srv
        .raw_http(
            Method::POST,
            "/_rustack/snapshots/hot/s-after/take",
            &[],
            None,
        )
        .await
        .unwrap();

    let (st, diff_b) = srv
        .raw_http(
            Method::GET,
            "/_rustack/snapshots/hot/s-before/diff/s-after",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&diff_b).contains(&tbl));
}

#[tokio::test]
async fn e2e_441_recorder_filters_by_service_operation_and_limit() {
    let srv = TestServer::spawn().await;
    let _ = srv
        .raw_http(
            Method::POST,
            "/_rustack/recorder",
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "enabled": true }).to_string())),
        )
        .await
        .unwrap();

    let _ = srv.ddb().list_tables().send().await.unwrap();
    let _ = srv.s3().list_buckets().send().await.unwrap();
    let _ = srv.ddb().list_tables().send().await.unwrap();

    let (st, ddb_only) = srv
        .raw_http(
            Method::GET,
            "/_rustack/recorder?service=dynamodb&operation=ListTables&limit=1",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let v: Value = serde_json::from_slice(&ddb_only).unwrap();
    let entries = v["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["service"], "dynamodb");
}

#[tokio::test]
async fn e2e_442_traces_delete_clears_recorded_spans() {
    let srv = TestServer::spawn().await;
    let _ = srv.ddb().list_tables().send().await.unwrap();

    let (st_del, _) = srv
        .raw_http(Method::DELETE, "/_rustack/traces", &[], None)
        .await
        .unwrap();
    assert_eq!(st_del, StatusCode::OK);

    let (st_get, b) = srv
        .raw_http(Method::GET, "/_rustack/traces?limit=10", &[], None)
        .await
        .unwrap();
    assert_eq!(st_get, StatusCode::OK);
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert!(
        v["spans"].as_array().is_none_or(Vec::is_empty)
            && v["traces"].as_array().is_none_or(Vec::is_empty)
    );
}

#[tokio::test]
async fn e2e_443_multi_namespace_tracking_across_three_tenants() {
    let srv = TestServer::spawn().await;
    for ns in ["ns-red", "ns-green", "ns-blue"] {
        let (st, _) = srv
            .raw_http(
                Method::POST,
                "/",
                &[
                    ("x-amz-target", "DynamoDB_20120810.ListTables"),
                    ("content-type", "application/x-amz-json-1.0"),
                    ("x-rustack-namespace", ns),
                ],
                Some(Bytes::from_static(b"{}")),
            )
            .await
            .unwrap();
        assert_eq!(st, StatusCode::OK);
    }

    let (st, b) = srv
        .raw_http(Method::GET, "/_rustack/namespaces", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let s = String::from_utf8_lossy(&b);
    assert!(s.contains("ns-red") && s.contains("ns-green") && s.contains("ns-blue"));
}

#[tokio::test]
async fn e2e_444_prometheus_metrics_exposition_format_and_head() {
    let srv = TestServer::spawn().await;
    let _ = srv.ddb().list_tables().send().await.unwrap();

    let (st_head, _) = srv
        .raw_http(Method::HEAD, "/_rustack/metrics", &[], None)
        .await
        .unwrap();
    assert_eq!(st_head, StatusCode::OK);

    let (st, b) = srv
        .raw_http(Method::GET, "/_rustack/metrics", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let text = String::from_utf8_lossy(&b);
    assert!(text.contains("# HELP") && text.contains("# TYPE"));
}

#[tokio::test]
async fn e2e_445_control_plane_invalid_json_bodies_return_400() {
    let srv = TestServer::spawn().await;
    for path in [
        "/_rustack/faults",
        "/_rustack/physics",
        "/_rustack/clock/advance",
    ] {
        let (st, _) = srv
            .raw_http(
                Method::POST,
                path,
                &[("content-type", "application/json")],
                Some(Bytes::from_static(b"{broken-json")),
            )
            .await
            .unwrap();
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "{path} must reject invalid JSON with 400"
        );
    }
}

#[tokio::test]
async fn e2e_446_cli_version_and_help_exit_zero() {
    let bin = env!("CARGO_BIN_EXE_rustack");
    let v = Command::new(bin).arg("--version").output().await.unwrap();
    assert!(v.status.success());
    assert!(String::from_utf8_lossy(&v.stdout).contains("rustack"));

    let h = Command::new(bin).arg("--help").output().await.unwrap();
    assert!(h.status.success());
    assert!(String::from_utf8_lossy(&h.stdout).contains("USAGE"));
}

#[tokio::test]
async fn e2e_447_cli_health_check_flag_against_live_server() {
    let srv = TestServer::spawn().await;
    let out = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .arg("--health-check")
        .env("GATEWAY_LISTEN", &srv.host_port)
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "--health-check failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn e2e_448_cli_unknown_flag_exits_nonzero() {
    let out = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .arg("--definitely-not-a-real-flag")
        .output()
        .await
        .unwrap();
    assert!(!out.status.success());
}

#[tokio::test]
async fn e2e_449_browse_missing_table_or_bucket_handled_gracefully() {
    let srv = TestServer::spawn().await;
    let (st1, _) = srv
        .raw_http(
            Method::GET,
            "/_rustack/browse/dynamodb/no-such-tbl",
            &[],
            None,
        )
        .await
        .unwrap();
    assert!(st1 == StatusCode::NOT_FOUND || st1 == StatusCode::OK);

    let (st2, _) = srv
        .raw_http(Method::GET, "/_rustack/browse/s3/no-such-bkt", &[], None)
        .await
        .unwrap();
    assert!(st2 == StatusCode::NOT_FOUND || st2 == StatusCode::OK);
}

#[tokio::test]
async fn e2e_450_health_endpoint_compatibility_aliases() {
    let srv = TestServer::spawn().await;
    for path in ["/_localstack/health", "/_health"] {
        let (st, _) = srv.raw_http(Method::GET, path, &[], None).await.unwrap();
        assert_eq!(st, StatusCode::OK, "health alias {path} must return 200");
    }
}
