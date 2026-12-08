//! `/v1/custom-providers*` — OpenAI-, Responses- or Anthropic-compatible
//! upstreams the account adds by URL, each addressed by a slug.
//!
//! User-level: the server keys these on the subject user. Scopes: `byok:read`
//! to list, `byok:write` to discover, save and delete. The upstream's key is
//! sealed client-side with [`super::byok::EncryptionPubkey::seal`]. Slugs are
//! `[a-z0-9-]{1,40}` and never `discover`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::byok::SealedSecret;
use super::{ManagementClient, Result};

/// Wire protocol a custom provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomProviderProtocol {
    /// OpenAI Chat Completions.
    ChatCompletions,
    /// OpenAI Responses.
    Responses,
    /// Anthropic Messages.
    Messages,
}

/// How the upstream key is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CustomProviderAuth {
    /// `Authorization: Bearer <key>`.
    Bearer,
    /// `x-api-key: <key>`; only with [`CustomProviderProtocol::Messages`].
    XApiKey,
}

/// One model a custom provider serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomProviderModel {
    /// The upstream model id.
    pub id: String,
}

/// One custom provider as the service returns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomProviderEnvelope {
    /// Identifier the provider is addressed by.
    pub slug: String,
    /// Operator-visible name.
    pub display_name: String,
    /// Wire protocol.
    pub protocol: CustomProviderProtocol,
    /// Upstream API base.
    pub api_base: String,
    /// How the upstream key is sent.
    pub auth: CustomProviderAuth,
    /// Operator-visible prefix of the upstream key.
    pub key_prefix: String,
    /// Models offered through this provider.
    pub models: Vec<CustomProviderModel>,
    /// Opaque revision; pass it back to replace or delete the provider.
    pub revision: String,
    /// When the provider was created.
    pub created_at: DateTime<Utc>,
    /// When the provider was last changed.
    pub updated_at: DateTime<Utc>,
}

/// Wire shape returned by `GET /v1/custom-providers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomProviderListResponse {
    /// Every custom provider on the account.
    pub data: Vec<CustomProviderEnvelope>,
}

/// Body for `POST /v1/custom-providers/discover`: list the models an
/// upstream offers before saving it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DiscoverCustomProviderRequest {
    /// Upstream API base.
    pub api_base: String,
    /// Wire protocol.
    pub protocol: CustomProviderProtocol,
    /// How the upstream key is sent.
    pub auth: CustomProviderAuth,
    /// Base64 sealed upstream key.
    pub ciphertext_b64: String,
    /// Id of the key the ciphertext was sealed against.
    pub kek_id: String,
}

/// Response from `POST /v1/custom-providers/discover`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverCustomProviderResponse {
    /// Upstream model ids.
    pub models: Vec<String>,
}

/// Body for `POST /v1/custom-providers/{slug}`: create a custom provider, or
/// replace it when `expected_revision` names its current revision.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SaveCustomProviderRequest {
    /// Current revision when replacing; `None` creates the provider.
    pub expected_revision: Option<String>,
    /// Operator-visible name.
    pub display_name: String,
    /// Wire protocol.
    pub protocol: CustomProviderProtocol,
    /// Upstream API base.
    pub api_base: String,
    /// How the upstream key is sent.
    pub auth: CustomProviderAuth,
    /// The sealed upstream key (`ciphertext_b64`, `kek_id`, `key_prefix`).
    #[serde(flatten)]
    pub secret: SealedSecret,
    /// Models to offer through this provider.
    pub models: Vec<CustomProviderModel>,
}

/// Response from `POST /v1/custom-providers/{slug}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedCustomProvider {
    /// The saved provider's slug.
    pub slug: String,
    /// Operator-visible prefix of the upstream key.
    pub key_prefix: String,
}

/// Body for `DELETE /v1/custom-providers/{slug}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeleteCustomProviderRequest {
    /// The provider's current revision.
    pub revision: String,
}

impl ManagementClient {
    /// `GET /v1/custom-providers` — list every custom provider on the account.
    pub async fn list_custom_providers(&self) -> Result<CustomProviderListResponse> {
        self.get_json("/v1/custom-providers").await
    }

    /// `POST /v1/custom-providers/discover` — list an upstream's models.
    pub async fn discover_custom_provider(
        &self,
        body: &DiscoverCustomProviderRequest,
    ) -> Result<DiscoverCustomProviderResponse> {
        self.post_json("/v1/custom-providers/discover", body).await
    }

    /// `POST /v1/custom-providers/{slug}` — create or replace a custom
    /// provider.
    pub async fn save_custom_provider(
        &self,
        slug: &str,
        body: &SaveCustomProviderRequest,
    ) -> Result<SavedCustomProvider> {
        self.post_json(&format!("/v1/custom-providers/{slug}"), body)
            .await
    }

    /// `DELETE /v1/custom-providers/{slug}` — delete a custom provider. The
    /// service answers `204 No Content`.
    pub async fn delete_custom_provider(
        &self,
        slug: &str,
        body: &DeleteCustomProviderRequest,
    ) -> Result<()> {
        self.delete_no_content(&format!("/v1/custom-providers/{slug}"), body)
            .await
    }
}
