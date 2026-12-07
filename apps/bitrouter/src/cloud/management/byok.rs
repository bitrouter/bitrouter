//! `/v1/byok/keys*` — list, upsert, and delete the caller's per-
//! provider bring-your-own-key entries.
//!
//! The cloud only stores already-sealed ciphertext: fetch its current
//! X25519 public key with [`ManagementClient::byok_encryption_pubkey`],
//! seal the provider secret with [`EncryptionPubkey::seal`] and send the
//! result. The plaintext never leaves the machine.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::error::Error;
use super::{ManagementClient, Result};

/// One BYOK key row on the wire.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ByokKeyEnvelope {
    /// Upstream provider identifier (e.g. `anthropic`).
    pub provider_name: String,
    /// Id of the cloud KEK that sealed the stored ciphertext.
    pub kek_id: String,
    /// Operator-visible prefix of the underlying plaintext (e.g. for
    /// matching a leaked key to a row without leaking the secret).
    pub key_prefix: String,
    /// Override API base for the provider. `None` ⇒ provider default.
    #[serde(default)]
    pub api_base: Option<String>,
    /// When the row was created.
    pub created_at: DateTime<Utc>,
    /// When the row was last updated.
    pub updated_at: DateTime<Utc>,
    /// Last time the gateway successfully decrypted + used this key.
    #[serde(default)]
    pub last_used_at: Option<DateTime<Utc>>,
    /// Last time the gateway saw a failure attributed to this key.
    #[serde(default)]
    pub last_failure_at: Option<DateTime<Utc>>,
    /// Tag for the most recent failure (e.g. `"unauthorized"`).
    #[serde(default)]
    pub last_failure_kind: Option<String>,
}

/// Wire shape returned by `GET /v1/byok/keys`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ByokKeyListResponse {
    /// One envelope per BYOK row on the account.
    pub data: Vec<ByokKeyEnvelope>,
}

/// Body for `POST /v1/byok/keys`. Idempotent — re-upserting the same
/// `provider_name` replaces the prior row.
#[derive(Debug, Clone, Serialize)]
pub struct UpsertByokKeyRequest {
    /// Upstream provider identifier.
    pub provider_name: String,
    /// Base64-encoded sealed-box ciphertext, sealed against the
    /// cloud's current X25519 public key.
    pub ciphertext_b64: String,
    /// Id of the KEK used to seal `ciphertext_b64`. Must match the
    /// cloud's current `primary_kek_id` — older KEKs are rejected at
    /// upsert time.
    pub kek_id: String,
    /// Operator-visible prefix the console renders alongside the row.
    pub key_prefix: String,
    /// Override API base for the provider. `None` ⇒ provider default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_base: Option<String>,
}

/// Response from `POST /v1/byok/keys`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpsertByokKeyResponse {
    /// Echo of the upserted provider id.
    pub provider_name: String,
    /// Echo of the KEK id used.
    pub kek_id: String,
    /// Echo of the key prefix.
    pub key_prefix: String,
}

/// Response from `DELETE /v1/byok/keys/{provider}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteByokKeyResponse {
    /// Always `true` on success.
    pub deleted: bool,
}

/// Response from `GET /v1/byok/encryption-pubkey`: the service's current
/// X25519 sealed-box public key and its fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptionPubkey {
    /// Fingerprint of the key. Send it as `kek_id` with every ciphertext
    /// sealed against this key.
    pub kek_id: String,
    /// Standard-alphabet base64 of the 32-byte X25519 public key.
    pub public_key: String,
}

/// A provider secret sealed for BYOK storage. Its fields serialize under the
/// names every BYOK write body uses.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct SealedSecret {
    /// Standard-alphabet base64 of the sealed box.
    pub ciphertext_b64: String,
    /// Fingerprint of the key the secret was sealed against.
    pub kek_id: String,
    /// Operator-visible prefix of the secret.
    pub key_prefix: String,
}

impl std::fmt::Debug for SealedSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SealedSecret")
            .field("ciphertext_bytes", &self.ciphertext_b64.len())
            .field("kek_id", &self.kek_id)
            .field("key_prefix", &self.key_prefix)
            .finish()
    }
}

impl EncryptionPubkey {
    /// Seal `secret` against this key with an anonymous sealed box
    /// (libsodium `crypto_box_seal`: an ephemeral X25519 public key followed
    /// by the XSalsa20-Poly1305 box), the format the service opens with its
    /// matching secret key. Surrounding whitespace is removed first, and the
    /// key prefix keeps the first and last four characters (bullets for a
    /// secret of eight characters or fewer), as the Console does.
    pub fn seal(&self, secret: &str) -> Result<SealedSecret> {
        let secret = secret.trim();
        if secret.is_empty() {
            return Err(sealing("the secret is empty"));
        }
        let key: [u8; crypto_box::KEY_SIZE] = BASE64
            .decode(&self.public_key)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| sealing("the BYOK public key is not 32 base64-encoded bytes"))?;
        let ciphertext = crypto_box::PublicKey::from(key)
            .seal(&mut crypto_box::aead::OsRng, secret.as_bytes())
            .map_err(|_| sealing("the secret could not be sealed"))?;
        Ok(SealedSecret {
            ciphertext_b64: BASE64.encode(ciphertext),
            kek_id: self.kek_id.clone(),
            key_prefix: key_prefix(secret),
        })
    }
}

fn sealing(message: &str) -> Error {
    Error::Sealing {
        message: message.to_owned(),
    }
}

fn key_prefix(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 8 {
        return "•".repeat(chars.len().max(4));
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

impl ManagementClient {
    /// `GET /v1/byok/encryption-pubkey` — the key to seal BYOK secrets
    /// against.
    pub async fn byok_encryption_pubkey(&self) -> Result<EncryptionPubkey> {
        self.get_json("/v1/byok/encryption-pubkey").await
    }

    /// `GET /v1/byok/keys` — list every BYOK row on the account.
    pub async fn list_byok_keys(&self) -> Result<ByokKeyListResponse> {
        self.get_json("/v1/byok/keys").await
    }

    /// `POST /v1/byok/keys` — upsert a BYOK row.
    pub async fn upsert_byok_key(
        &self,
        body: &UpsertByokKeyRequest,
    ) -> Result<UpsertByokKeyResponse> {
        self.post_json("/v1/byok/keys", body).await
    }

    /// `DELETE /v1/byok/keys/{provider}` — remove a BYOK row by
    /// provider id.
    pub async fn delete_byok_key(&self, provider: &str) -> Result<DeleteByokKeyResponse> {
        let path = format!("/v1/byok/keys/{provider}");
        self.delete_json(&path).await
    }
}
