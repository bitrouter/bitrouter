//! `/v1/byok/connections*` — named bring-your-own-key credentials, several
//! per provider, one of which is the provider's default.
//!
//! User-level: the server keys these on the subject user and ignores the
//! namespace. Scopes: `byok:read` to list, `byok:write` for every change.
//! Secrets are sealed client-side with
//! [`super::byok::EncryptionPubkey::seal`]; the plaintext never leaves the
//! machine. Writes carry the connection's `revision` so a stale client cannot
//! overwrite a newer change.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::byok::{DeleteByokKeyResponse, SealedSecret, UpsertByokKeyResponse};
use super::{ManagementClient, Result};

/// Result of one upstream credential check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    /// Server-assigned identifier of the check.
    pub check_id: String,
    /// Credential revision the check ran against.
    pub credential_revision: String,
    /// Configuration revision the check ran against.
    pub config_revision: String,
    /// When the check ran.
    pub checked_at: DateTime<Utc>,
    /// Outcome, e.g. `valid` or `authentication_failed` (an open vocabulary).
    pub outcome: String,
    /// HTTP status the upstream returned, when one was observed.
    #[serde(default)]
    pub upstream_status: Option<u16>,
}

/// Whether, and how recently, a connection's credential was checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationState {
    /// The provider supports credential checks.
    pub supported: bool,
    /// A check can run now.
    pub available: bool,
    /// Current credential revision.
    pub credential_revision: String,
    /// Current configuration revision.
    pub config_revision: String,
    /// The latest check, if any.
    #[serde(default)]
    pub last_check: Option<CheckResult>,
}

/// One named BYOK connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnectionEnvelope {
    /// Client-chosen identifier (a UUID), unique per provider.
    pub id: String,
    /// Upstream provider identifier (e.g. `azure`).
    pub provider_name: String,
    /// Operator-visible name.
    pub label: String,
    /// Opaque revision; pass it back to change or delete the connection.
    pub revision: String,
    /// Operator-visible prefix of the underlying secret.
    pub key_prefix: String,
    /// Override API base for the provider.
    #[serde(default)]
    pub api_base: Option<String>,
    /// Provider-specific settings (e.g. an Azure deployment).
    #[serde(default)]
    pub config: Option<Map<String, Value>>,
    /// This connection is the provider's default.
    pub is_default: bool,
    /// When the connection was created.
    pub created_at: DateTime<Utc>,
    /// When the connection was last changed.
    pub updated_at: DateTime<Utc>,
    /// Credential check state, when the provider supports checks.
    #[serde(default)]
    pub verification: Option<VerificationState>,
}

/// Wire shape returned by `GET /v1/byok/connections`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnectionListResponse {
    /// Every connection on the account.
    pub data: Vec<ConnectionEnvelope>,
}

/// Body for `POST /v1/byok/connections/{provider}/{id}`: create a connection,
/// or replace it when `expected_revision` names its current revision.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SaveConnectionRequest {
    /// Current revision when replacing; `None` creates the connection.
    pub expected_revision: Option<String>,
    /// Operator-visible name.
    pub label: String,
    /// The sealed secret (`ciphertext_b64`, `kek_id`, `key_prefix`).
    #[serde(flatten)]
    pub secret: SealedSecret,
    /// Override API base for the provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_base: Option<String>,
    /// Provider-specific settings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<Map<String, Value>>,
    /// Make this connection the provider's default.
    pub make_default: bool,
}

/// Body naming the revision a change applies to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RevisionRequest {
    /// The connection's current revision.
    pub revision: String,
}

/// Body for `POST /v1/byok/connections/{provider}/{id}/verify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerifyConnectionRequest {
    /// Credential revision to check.
    pub credential_revision: String,
    /// Configuration revision to check.
    pub config_revision: String,
}

impl ManagementClient {
    /// `GET /v1/byok/connections` — list every connection on the account.
    pub async fn list_byok_connections(&self) -> Result<ConnectionListResponse> {
        self.get_json("/v1/byok/connections").await
    }

    /// `POST /v1/byok/connections/{provider}/{id}` — create or replace a
    /// connection.
    pub async fn save_byok_connection(
        &self,
        provider: &str,
        id: &str,
        body: &SaveConnectionRequest,
    ) -> Result<UpsertByokKeyResponse> {
        self.post_json(&format!("/v1/byok/connections/{provider}/{id}"), body)
            .await
    }

    /// `POST /v1/byok/connections/{provider}/{id}/activate` — make a
    /// connection the provider's default.
    pub async fn activate_byok_connection(
        &self,
        provider: &str,
        id: &str,
        body: &RevisionRequest,
    ) -> Result<UpsertByokKeyResponse> {
        self.post_json(
            &format!("/v1/byok/connections/{provider}/{id}/activate"),
            body,
        )
        .await
    }

    /// `POST /v1/byok/connections/{provider}/{id}/verify` — check the
    /// connection's credential against the upstream.
    pub async fn verify_byok_connection(
        &self,
        provider: &str,
        id: &str,
        body: &VerifyConnectionRequest,
    ) -> Result<CheckResult> {
        self.post_json(
            &format!("/v1/byok/connections/{provider}/{id}/verify"),
            body,
        )
        .await
    }

    /// `DELETE /v1/byok/connections/{provider}/{id}` — delete a connection.
    pub async fn delete_byok_connection(
        &self,
        provider: &str,
        id: &str,
        body: &RevisionRequest,
    ) -> Result<DeleteByokKeyResponse> {
        self.delete_json_body(&format!("/v1/byok/connections/{provider}/{id}"), body)
            .await
    }
}
