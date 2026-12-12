//! File-backed account assembly. AI owns hosted bearer resolution and refresh.

#[cfg(any(feature = "otel-http", test))]
use super::credentials::CredentialsStore;
#[cfg(any(feature = "otel-http", test))]
use super::transaction::AccountTransaction;
use super::transaction::FileHostedStore;
use crate::gateway::providers::auth::store::{CredentialKey, DEFAULT_ACCOUNT, StoreError};
#[cfg(any(feature = "otel-http", test))]
use crate::gateway::providers::hosted::credentials::StoredCredential;
use crate::gateway::providers::hosted::session::{CredentialError, HostedSession};
#[cfg(any(feature = "otel-http", test))]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

/// Application account persistence and assembly of a single AI hosted session.
#[derive(Clone)]
pub struct CredentialManager {
    #[cfg(any(feature = "otel-http", test))]
    path: PathBuf,
    session: HostedSession,
}

impl CredentialManager {
    /// Construct the application's bounded HTTP client without reading the file.
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, CredentialError> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|_| CredentialError::Storage(StoreError::Unavailable))?;
        Ok(Self::with_client(path, client))
    }

    /// Assemble explicit file storage and HTTP inputs for the AI session.
    pub fn with_client(path: impl Into<PathBuf>, client: reqwest::Client) -> Self {
        let path = path.into();
        let key = CredentialKey {
            provider: crate::gateway::providers::hosted::PROVIDER_ID.into(),
            account: DEFAULT_ACCOUNT.into(),
        };
        let session = HostedSession::new(key, Arc::new(FileHostedStore::new(path.clone())), client);
        Self {
            #[cfg(any(feature = "otel-http", test))]
            path,
            session,
        }
    }

    /// Return the file path selected by the application.
    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Borrow the shared hosted resolver used by model and telemetry consumers.
    pub fn session(&self) -> &HostedSession {
        &self.session
    }

    /// Read persisted state without refreshing or substituting a pending envelope.
    #[cfg(any(feature = "otel-http", test))]
    pub async fn current(&self) -> Result<Option<StoredCredential>, CredentialError> {
        let _lease = AccountTransaction::begin(&self.path)
            .await
            .map_err(CredentialError::Storage)?;
        Ok(Self::load_store(&self.path)?.current().cloned())
    }

    /// Seed a saved account fixture using the same durable store as refresh.
    #[cfg(test)]
    pub async fn save(&self, credential: StoredCredential) -> Result<(), CredentialError> {
        Self::load_store(&self.path)?
            .save(credential)
            .map_err(store_error)
    }

    #[cfg(any(feature = "otel-http", test))]
    fn load_store(path: &Path) -> Result<CredentialsStore, CredentialError> {
        CredentialsStore::load(path).map_err(store_error)
    }
}

#[cfg(any(feature = "otel-http", test))]
fn store_error(_error: anyhow::Error) -> CredentialError {
    CredentialError::Storage(StoreError::Unavailable)
}

#[cfg(test)]
mod transaction_tests;

#[cfg(test)]
mod tests {
    use super::CredentialManager;
    use crate::gateway::providers::hosted::credentials::{Credentials, StoredCredential};
    use crate::gateway::providers::hosted::session::{CredentialError, CredentialSource};

    #[tokio::test]
    async fn saved_api_key_replaces_oauth_without_discovery() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let manager = CredentialManager::with_client(
            directory.path().join("account-credentials.json"),
            reqwest::Client::new(),
        );
        manager
            .save(StoredCredential::from(Credentials {
                access_token: "oauth-access".to_owned(),
                refresh_token: Some("oauth-refresh".to_owned()),
                expires_at: chrono::Utc::now() + chrono::Duration::minutes(10),
                refresh_token_expires_at: None,
                token_type: "Bearer".to_owned(),
                scope: "inference:invoke".to_owned(),
                client_id: "bitrouter-cli".to_owned(),
                authorization_server: "https://api.bitrouter.ai".to_owned(),
                namespace_id: Some("ns-test".to_owned()),
                subject: None,
            }))
            .await?;
        manager
            .save(StoredCredential::api_key(
                "brk_replacement.secret".to_owned(),
                "https://api.bitrouter.ai".to_owned(),
            ))
            .await?;
        let current = manager
            .current()
            .await?
            .ok_or_else(|| anyhow::anyhow!("credential disappeared"))?;
        assert!(current.oauth().is_none());
        let resolved = manager
            .session()
            .resolve_bearer(None, Some("https://api.bitrouter.ai/v1"))
            .await?;
        assert_eq!(resolved.secret(), "brk_replacement.secret");
        Ok(())
    }

    #[tokio::test]
    async fn explicit_api_key_bypasses_malformed_store() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("account-credentials.json");
        std::fs::write(&path, b"not json")?;
        let manager = CredentialManager::with_client(path, reqwest::Client::new());
        let resolved = manager
            .session()
            .resolve_bearer(
                Some("brk_explicit.secret"),
                Some("https://api.bitrouter.ai/v1"),
            )
            .await?;
        assert_eq!(resolved.secret(), "brk_explicit.secret");
        assert_eq!(resolved.source(), CredentialSource::ExplicitApiKey);
        Ok(())
    }

    #[tokio::test]
    async fn oauth_credential_is_origin_confined() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let manager = CredentialManager::with_client(
            directory.path().join("account-credentials.json"),
            reqwest::Client::new(),
        );
        manager
            .save(StoredCredential::from(Credentials {
                access_token: "access-token".to_owned(),
                refresh_token: Some("refresh-token".to_owned()),
                expires_at: chrono::Utc::now() + chrono::Duration::minutes(10),
                refresh_token_expires_at: None,
                token_type: "Bearer".to_owned(),
                scope: "inference:invoke".to_owned(),
                client_id: "bitrouter-cli".to_owned(),
                authorization_server: "https://other.example".to_owned(),
                namespace_id: Some("ns-test".to_owned()),
                subject: None,
            }))
            .await?;

        let error = match manager
            .session()
            .resolve_bearer(None, Some("https://api.bitrouter.ai/v1"))
            .await
        {
            Ok(_) => anyhow::bail!("OAuth credential unexpectedly crossed origins"),
            Err(error) => error,
        };

        assert!(matches!(
            error,
            CredentialError::OriginMismatch { expected, actual }
                if expected == "https://api.bitrouter.ai/v1" && actual == "https://other.example"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn stored_credential_is_origin_confined() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let manager = CredentialManager::with_client(
            directory.path().join("account-credentials.json"),
            reqwest::Client::new(),
        );
        manager
            .save(StoredCredential::api_key(
                "brk_stored.secret".to_owned(),
                "https://api.bitrouter.ai".to_owned(),
            ))
            .await?;
        let error = match manager
            .session()
            .resolve_bearer(None, Some("https://example.com/v1"))
            .await
        {
            Ok(_) => anyhow::bail!("credential unexpectedly crossed origins"),
            Err(error) => error,
        };
        assert!(matches!(error, CredentialError::OriginMismatch { .. }));
        Ok(())
    }
}
