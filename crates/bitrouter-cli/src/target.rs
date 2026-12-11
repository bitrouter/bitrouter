//! Explicit connection selection, with host-supplied defaults, never discovery.

use bitrouter_sdk::gateway::GatewayClient;
use clap::Args;

use crate::error::Error;

#[derive(Args, Default)]
pub struct TargetArgs {
    /// Gateway origin or reverse-proxy prefix. Overrides the host's default.
    #[arg(long, global = true)]
    pub endpoint: Option<String>,
    /// Gateway bearer. Overrides the host's default; prefer a host environment secret.
    #[arg(long, global = true, conflicts_with = "anonymous")]
    pub api_key: Option<String>,
    /// Send no credential, even when the host supplies a default bearer.
    #[arg(long, global = true)]
    pub anonymous: bool,
}

impl TargetArgs {
    /// CLI values override injected defaults. No credential files or environment
    /// variables are read here. Anonymous servers still enforce their own policy.
    pub fn client(
        &self,
        default_endpoint: Option<&str>,
        default_credential: Option<&str>,
    ) -> Result<GatewayClient, Error> {
        if self.anonymous && self.api_key.is_some() {
            return Err(Error::Input("--api-key conflicts with --anonymous"));
        }
        let endpoint = self
            .endpoint
            .as_deref()
            .or(default_endpoint)
            .ok_or(Error::Input("a gateway endpoint is required"))?;
        let credential = if self.anonymous {
            None
        } else {
            self.api_key.as_deref().or(default_credential)
        };
        Ok(GatewayClient::new(endpoint, credential)?)
    }
}
