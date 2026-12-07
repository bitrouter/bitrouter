//! Startup mode for the gateway authority.

use serde::{Deserialize, Serialize};

/// Gateway authority ownership mode.
#[derive(Clone, Debug, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum GatewayStateConfig {
    /// Existing single-process authority and lifecycle.
    Local {},
}

impl Default for GatewayStateConfig {
    fn default() -> Self {
        Self::Local {}
    }
}
