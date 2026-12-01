//! Socket-level protocol selection, including builds without the SDK http2 feature.

#[cfg(all(feature = "http2", feature = "legacy-conformance"))]
#[path = "transport_protocol/http2.rs"]
mod http2;
#[path = "transport_protocol/server.rs"]
mod server;

use std::{error::Error as StdError, time::Duration};

use axum::http::Version;
use bitrouter_sdk::{
    control::ControlClient,
    gateway::{GatewayClient, HttpVersion, TransportOptions},
};
use serde_json::json;

type TestResult<T = ()> = Result<T, Box<dyn StdError + Send + Sync>>;
const TOKEN: &str = "fixture-tenancy-token-0123456789abcdef";
const BUDGET: Duration = Duration::from_secs(5);

fn transport_options(http_version: HttpVersion) -> TransportOptions {
    TransportOptions {
        http_version,
        connect_timeout: BUDGET,
        read_timeout: Some(BUDGET),
        request_timeout: Some(BUDGET),
        ..Default::default()
    }
}

#[cfg(all(feature = "http2", feature = "legacy-conformance"))]
fn tenancy_options(http_version: HttpVersion) -> bitrouter_sdk::tenancy::TenancyOptions {
    bitrouter_sdk::tenancy::TenancyOptions {
        http_version,
        connect_timeout: BUDGET,
        request_timeout: BUDGET,
        ..Default::default()
    }
}

#[tokio::test]
async fn auto_and_http1_only_use_http1_on_cleartext_for_gateway_and_control() -> TestResult {
    // This runs under --no-default-features as well as with reqwest/http2 unified
    // externally, without naming the feature-gated prior-knowledge variant.
    for version in [HttpVersion::Auto, HttpVersion::Http1Only] {
        let server = server::serve(
            Version::HTTP_11,
            vec![
                Some(server::json(json!({"status":"ok"}))?),
                Some(server::json(
                    json!({"spec_version":"control/1.0.0-beta.1","action_descriptors":{},"server_version":"test","tenancy":{"installation_id":"installation-a","installation_admin":true,"upstream_credential_provisioning":false}}),
                )?),
            ],
        )
        .await?;
        let gateway = GatewayClient::with_options(
            &format!("{}/prefix/v1", server.endpoint),
            Some(TOKEN),
            transport_options(version),
        )?;
        assert_eq!(gateway.health().await?.status, "ok");
        let control = ControlClient::new(&server.endpoint, TOKEN)?;
        assert_eq!(
            control
                .capabilities()
                .await?
                .tenancy
                .ok_or("tenant discovery missing")?
                .installation_id
                .as_str(),
            "installation-a"
        );
        let records = server.records.lock().await;
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].path, "/prefix/health");
        assert_eq!(records[1].path, "/v1beta/control/capabilities");
        for record in records.iter() {
            assert_eq!(record.version, Version::HTTP_11);
            assert_eq!(record.method, "GET");
            assert_eq!(record.headers["authorization"], format!("Bearer {TOKEN}"));
            assert!(record.body.is_empty());
        }
        // Independently constructed clients own distinct pools.
        assert_ne!(records[0].connection, records[1].connection);
    }
    Ok(())
}
