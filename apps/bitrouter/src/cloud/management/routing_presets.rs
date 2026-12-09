//! `/v1/namespaces/{nsid}/routing-presets` — named model and provider-routing
//! defaults in the client's namespace, addressed as `@name` in a model field.
//!
//! Scopes: `routing_preset:read` for list and get, `routing_preset:write` for
//! create, update, delete, disable and enable. The `{nsid}` segment is
//! resolved from the client's namespace.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{ManagementClient, Result};

/// Provider-routing constraints of a routing preset. Every field is optional;
/// an empty value is a valid no-op.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingConfig {
    /// Provider deny-list (`provider_name`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
    /// Provider allow-list (`provider_name`). Empty means no restriction.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub only: Vec<String>,
    /// Optimization axis, in the service's routing-profile vocabulary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
}

/// One routing preset as the service returns it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingPresetEnvelope {
    /// Server-assigned identifier.
    pub id: String,
    /// Name the preset is addressed by (`@name`).
    pub name: String,
    /// Base model substitution. When absent, the request must name a model.
    #[serde(default)]
    pub model: Option<String>,
    /// Generation-parameter defaults, shallow-merged under the request's own.
    #[serde(default)]
    pub params: Map<String, Value>,
    /// Provider-routing constraints.
    #[serde(default)]
    pub routing: RoutingConfig,
    /// System prompt prepended to the request.
    #[serde(default)]
    pub system_prompt: Option<String>,
    /// When the preset was disabled; `None` while it is enabled.
    #[serde(default)]
    pub disabled_at: Option<DateTime<Utc>>,
}

/// Wire shape returned by `GET …/routing-presets`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingPresetListResponse {
    /// Every routing preset in the namespace.
    pub data: Vec<RoutingPresetEnvelope>,
}

/// Body for `POST …/routing-presets`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct CreateRoutingPresetRequest {
    /// Name the preset is addressed by (`@name`).
    pub name: String,
    /// Base model substitution.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Generation-parameter defaults.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub params: Map<String, Value>,
    /// Provider-routing constraints.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routing: Option<RoutingConfig>,
    /// System prompt prepended to the request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
}

/// Body for `PUT …/routing-presets/{id}`. The service replaces the preset's
/// model, params, routing and system prompt with these values, so a field
/// left empty is cleared, not kept: read the preset first to change one
/// field. Only an omitted `name` keeps the current name.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct UpdateRoutingPresetRequest {
    /// New name; `None` keeps the current one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Base model substitution; `None` clears it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Generation-parameter defaults; empty clears them.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub params: Map<String, Value>,
    /// Provider-routing constraints; the default clears them.
    pub routing: RoutingConfig,
    /// System prompt; `None` clears it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
}

/// Response from `DELETE …/routing-presets/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteRoutingPresetResponse {
    /// Always `true` on success.
    pub deleted: bool,
}

impl ManagementClient {
    /// `GET /v1/namespaces/{nsid}/routing-presets` — list routing presets.
    pub async fn list_routing_presets(&self) -> Result<RoutingPresetListResponse> {
        let path = self.namespaced("/routing-presets")?;
        self.get_json(&path).await
    }

    /// `POST /v1/namespaces/{nsid}/routing-presets` — create a routing preset.
    pub async fn create_routing_preset(
        &self,
        body: &CreateRoutingPresetRequest,
    ) -> Result<RoutingPresetEnvelope> {
        let path = self.namespaced("/routing-presets")?;
        self.post_json(&path, body).await
    }

    /// `GET /v1/namespaces/{nsid}/routing-presets/{id}` — fetch one preset.
    pub async fn get_routing_preset(&self, id: &str) -> Result<RoutingPresetEnvelope> {
        let path = self.namespaced(&format!("/routing-presets/{id}"))?;
        self.get_json(&path).await
    }

    /// `PUT /v1/namespaces/{nsid}/routing-presets/{id}` — update a preset.
    pub async fn update_routing_preset(
        &self,
        id: &str,
        body: &UpdateRoutingPresetRequest,
    ) -> Result<RoutingPresetEnvelope> {
        let path = self.namespaced(&format!("/routing-presets/{id}"))?;
        self.put_json(&path, body).await
    }

    /// `DELETE /v1/namespaces/{nsid}/routing-presets/{id}` — delete a preset.
    pub async fn delete_routing_preset(&self, id: &str) -> Result<DeleteRoutingPresetResponse> {
        let path = self.namespaced(&format!("/routing-presets/{id}"))?;
        self.delete_json(&path).await
    }

    /// `POST /v1/namespaces/{nsid}/routing-presets/{id}/disable`.
    pub async fn disable_routing_preset(&self, id: &str) -> Result<RoutingPresetEnvelope> {
        let path = self.namespaced(&format!("/routing-presets/{id}/disable"))?;
        self.post_empty(&path).await
    }

    /// `POST /v1/namespaces/{nsid}/routing-presets/{id}/enable`.
    pub async fn enable_routing_preset(&self, id: &str) -> Result<RoutingPresetEnvelope> {
        let path = self.namespaced(&format!("/routing-presets/{id}/enable"))?;
        self.post_empty(&path).await
    }
}
