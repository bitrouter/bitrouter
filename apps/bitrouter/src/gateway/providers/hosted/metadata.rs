//! Authorization Server metadata — RFC 8414.
//!
//! Spec: <https://www.rfc-editor.org/rfc/rfc8414>.
//!
//! Given an AS base URL `<issuer>`, the metadata document is fetched
//! from `<issuer>/.well-known/oauth-authorization-server` and JSON-decoded
//! into [`crate::gateway::providers::hosted::metadata::AsMetadata`]. Only the fields the device-flow client actually
//! needs (`device_authorization_endpoint`, `token_endpoint`,
//! `revocation_endpoint`) are extracted; everything else is silently
//! ignored so an AS adding new fields doesn't break this client.

use crate::gateway::model::error::{ModelError, Result};
use crate::gateway::providers::auth::oauth::require_secure_endpoint;
use serde::Deserialize;

/// The slice of RFC 8414 metadata bitrouter consumes.
///
/// `device_authorization_endpoint` (RFC 8628 §4) is the only endpoint
/// the device flow strictly requires alongside `token_endpoint` (RFC
/// 6749 §3.2). `revocation_endpoint` (RFC 7009 §3) is best-effort — when
/// the AS doesn't advertise one, `bitrouter cloud logout` skips the
/// network call and just deletes the local file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AsMetadata {
    /// REQUIRED by RFC 8414 §2 — the authorization server's issuer
    /// identifier. We don't verify it matches the user-supplied AS URL
    /// (some deployments serve the same metadata at multiple aliases),
    /// but we capture it for diagnostics.
    #[serde(default)]
    pub issuer: Option<String>,
    /// RFC 8628 §4 — endpoint the device flow POSTs to for the
    /// device_code + user_code pair.
    pub device_authorization_endpoint: String,
    /// RFC 6749 §3.2 — endpoint the device flow polls for the access
    /// token (and the refresh flow exchanges refresh tokens at).
    pub token_endpoint: String,
    /// RFC 7009 §3 — endpoint `logout` POSTs the token to for
    /// revocation. Optional; `None` when absent.
    #[serde(default)]
    pub revocation_endpoint: Option<String>,
    /// Where account holders manage billing and keys. Kept only when it is
    /// an `https://` (or loopback) URL.
    #[serde(default)]
    pub portal_url: Option<String>,
}

/// Compose the well-known metadata URL for a given AS base URL.
/// Per RFC 8414 §3.1, any path component on the issuer gets inserted
/// after the `.well-known/oauth-authorization-server` suffix; for the
/// common path-less case the URL becomes
/// `<scheme>://<host>/.well-known/oauth-authorization-server`.
pub fn metadata_url(authorization_server: &str) -> Result<String> {
    let trimmed = authorization_server.trim_end_matches('/');
    require_secure_endpoint(trimmed).map_err(|_| {
        ModelError::configuration("invalid or insecure hosted authorization server")
    })?;
    let mut parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| ModelError::configuration("invalid hosted authorization server"))?;
    if parsed.host_str().is_none() {
        return Err(ModelError::configuration(
            "hosted authorization server has no host",
        ));
    }
    let path = parsed.path().trim_end_matches('/');
    let metadata_path = if path.is_empty() {
        "/.well-known/oauth-authorization-server".to_owned()
    } else {
        // RFC 8414 §3.1: `https://example.com/issuer1` → `https://example.com/.well-known/oauth-authorization-server/issuer1`.
        format!("/.well-known/oauth-authorization-server{path}")
    };
    parsed.set_path(&metadata_path);
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(parsed.to_string())
}

/// Fetch + parse the AS metadata document. The returned metadata is
/// cached by the caller for the process lifetime (the AS metadata
/// changes rarely enough that a per-process cache is sufficient).
pub async fn fetch(client: &reqwest::Client, authorization_server: &str) -> Result<AsMetadata> {
    let url = metadata_url(authorization_server)?;
    let resp = client
        .get(&url)
        .header(reqwest::header::ACCEPT, "application/json")
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
        .map_err(
            |_| crate::gateway::model::error::ModelError::InvalidResponse {
                message: "hosted metadata discovery failed".into(),
                usage: None,
            },
        )?;
    if !resp.status().is_success() {
        return Err(crate::gateway::model::error::ModelError::InvalidResponse {
            message: "hosted metadata discovery was rejected".into(),
            usage: None,
        });
    }
    let body = resp.bytes().await.map_err(|_| {
        crate::gateway::model::error::ModelError::InvalidResponse {
            message: "hosted metadata response could not be read".into(),
            usage: None,
        }
    })?;
    let mut parsed: AsMetadata = serde_json::from_slice(&body).map_err(|_| {
        crate::gateway::model::error::ModelError::InvalidResponse {
            message: "hosted metadata response is malformed".into(),
            usage: None,
        }
    })?;
    for endpoint in [
        Some(parsed.device_authorization_endpoint.as_str()),
        Some(parsed.token_endpoint.as_str()),
        parsed.revocation_endpoint.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        require_secure_endpoint(endpoint).map_err(|_| {
            ModelError::configuration("hosted metadata advertises an insecure endpoint")
        })?;
    }
    parsed.portal_url = parsed
        .portal_url
        .filter(|url| require_secure_endpoint(url).is_ok());
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_url_for_root_issuer() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let url = metadata_url("https://as.example.com")?;
        assert_eq!(
            url,
            "https://as.example.com/.well-known/oauth-authorization-server"
        );
        Ok(())
    }

    #[test]
    fn metadata_url_trims_trailing_slash() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let url = metadata_url("https://as.example.com/")?;
        assert_eq!(
            url,
            "https://as.example.com/.well-known/oauth-authorization-server"
        );
        Ok(())
    }

    #[test]
    fn metadata_url_preserves_path_component_per_rfc_8414()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        // RFC 8414 §3.1: the path follows the well-known segment.
        let url = metadata_url("https://as.example.com/issuer1")?;
        assert_eq!(
            url,
            "https://as.example.com/.well-known/oauth-authorization-server/issuer1"
        );
        Ok(())
    }

    #[test]
    fn metadata_url_keeps_explicit_port() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let url = metadata_url("http://127.0.0.1:8080")?;
        assert_eq!(
            url,
            "http://127.0.0.1:8080/.well-known/oauth-authorization-server"
        );
        Ok(())
    }

    #[test]
    fn metadata_url_keeps_ipv6_brackets() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let url = metadata_url("http://[::1]:8080")?;
        assert_eq!(
            url,
            "http://[::1]:8080/.well-known/oauth-authorization-server"
        );
        Ok(())
    }

    #[test]
    fn parses_minimal_metadata() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let json = r#"{
          "issuer": "https://as.example.com",
          "device_authorization_endpoint": "https://as.example.com/device",
          "token_endpoint": "https://as.example.com/token"
        }"#;
        let m: AsMetadata = serde_json::from_str(json)?;
        assert_eq!(m.issuer.as_deref(), Some("https://as.example.com"));
        assert_eq!(
            m.device_authorization_endpoint,
            "https://as.example.com/device"
        );
        assert_eq!(m.token_endpoint, "https://as.example.com/token");
        assert!(m.revocation_endpoint.is_none());
        Ok(())
    }

    #[test]
    fn parses_metadata_with_revocation() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let json = r#"{
          "issuer": "https://as.example.com",
          "device_authorization_endpoint": "https://as.example.com/device",
          "token_endpoint": "https://as.example.com/token",
          "revocation_endpoint": "https://as.example.com/revoke",
          "unknown_field_for_forward_compat": "ignored"
        }"#;
        let m: AsMetadata = serde_json::from_str(json)?;
        assert_eq!(
            m.revocation_endpoint.as_deref(),
            Some("https://as.example.com/revoke")
        );
        Ok(())
    }
}
