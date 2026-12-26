use http::{Method, StatusCode};
use serde_json::Value;

use crate::harness::TestServer;

#[tokio::test]
async fn v7_012_chaos_studio_v7_ui_serves_chaos4_and_firehose_pipes_appconfig_telemetry() {
    let srv = TestServer::spawn().await;

    let (st, body) = srv
        .raw_http(Method::GET, "/_rustack/ui", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let html = String::from_utf8(body.to_vec()).unwrap();

    for marker in [
        "Chaos Studio 4.0",
        "metastableOverload",
        "staleConnectionReset",
        "regionReadOnly",
        "regionBlackout",
        "bandwidthThrottle",
        "/_rustack/admin/stats",
        "Firehose, EventBridge Pipes",
        "width: 100%",
    ] {
        assert!(
            html.contains(marker),
            "Chaos Studio 4.0 Inspector UI must contain '{marker}'"
        );
    }

    let (st, stats_raw) = srv
        .raw_http(Method::GET, "/_rustack/admin/stats", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let stats: Value = serde_json::from_slice(&stats_raw).unwrap();
    assert!(
        stats.get("firehose").is_some(),
        "missing firehose stats: {stats}"
    );
    assert!(stats.get("pipes").is_some(), "missing pipes stats: {stats}");
    assert!(
        stats.get("appconfig").is_some(),
        "missing appconfig stats: {stats}"
    );
}
