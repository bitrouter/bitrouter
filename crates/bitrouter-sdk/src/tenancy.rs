//! Tenant-owned Eval access on the protected listener.
//!
//! Use [`crate::control::ControlClient`] for tenant management.

mod eval;
pub(crate) mod transport;

use std::time::Duration;

use crate::{error::Result, gateway::HttpVersion};

/// Bounded management transport, independent of inference deadlines.
#[derive(Clone, Debug)]
pub struct TenancyOptions {
    /// HTTP/1.1, negotiated HTTP/2, or explicit h2c prior knowledge.
    pub http_version: HttpVersion,
    /// Explicit opt-in to environment/system proxy discovery.
    pub system_proxy: bool,
    /// Positive connection deadline, at most five minutes; default three seconds.
    pub connect_timeout: Duration,
    /// Positive whole-request deadline, at most five minutes; default five seconds.
    pub request_timeout: Duration,
    /// Maximum decoded response bytes, at most 16 MiB; default 2 MiB.
    pub max_response_bytes: usize,
}
impl Default for TenancyOptions {
    fn default() -> Self {
        Self {
            http_version: HttpVersion::default(),
            system_proxy: false,
            connect_timeout: Duration::from_secs(3),
            request_timeout: Duration::from_secs(5),
            max_response_bytes: 2 * 1024 * 1024,
        }
    }
}

/// One protected control endpoint with one explicit ingress credential.
#[derive(Clone)]
pub struct TenancyClient {
    endpoint: url::Url,
    http: reqwest::Client,
    options: TenancyOptions,
}
impl std::fmt::Debug for TenancyClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenancyClient")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl TenancyClient {
    /// Construct an explicit client with bounded defaults.
    ///
    /// # Errors
    /// Rejects unsafe endpoints, invalid credentials or HTTP client setup failure.
    pub fn new(endpoint: &str, credential: &str) -> Result<Self> {
        Self::with_options(endpoint, credential, TenancyOptions::default())
    }

    /// Construct an explicit client; credentials are never forwarded by redirects.
    ///
    /// # Errors
    /// Rejects invalid endpoint/credential/bounds or transport setup failure.
    pub fn with_options(endpoint: &str, credential: &str, options: TenancyOptions) -> Result<Self> {
        transport::build(endpoint, credential, options)
    }
}
