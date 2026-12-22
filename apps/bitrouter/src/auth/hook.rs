//! `AuthHook` — the `language_model::PreRequestHook` that authenticates a
//! request against a `brvk_` virtual key.
//!
//! v1 has **no JWT path**: the only credential form is a virtual key,
//! looked up by SHA-256 hash in the `api_keys` table.
//!
//! Relationship to `server.skip_auth`: `skip_auth` is an SDK-level flag
//! handled at the server entry — when it is on, the server synthesises
//! a *local* `CallerContext` for every inbound request, **regardless of
//! any credential header**. The intent is "local-first, fully open" —
//! the same posture the zero-config startup uses to make tools like
//! codex / Claude Code / litellm just work without requiring the user
//! to mint a virtual key first. The four-way truth table:
//!
//! | skip_auth | credential | result                                |
//! |-----------|------------|---------------------------------------|
//! | false     | present    | validated (Allow / Deny)              |
//! | false     | absent     | Deny 401                              |
//! | true      | present    | Allow — any header accepted as local  |
//! | true      | absent     | Allow — local caller passes through   |
//!
//! Previously the `true × present` row also validated — which silently
//! broke Claude Code and litellm because both auto-inject an
//! `Authorization: Bearer …` header that bitrouter saw as a malformed
//! virtual key. Multi-tenant operators set `skip_auth: false` (the SDK
//! default) to get real validation.

use async_trait::async_trait;
use chrono::Utc;
use sea_orm::DatabaseConnection;

use crate::gateway::caller::CallerContext;
use crate::gateway::error::Result;
use crate::gateway::extensions::plugin::PluginId;
use crate::gateway::mcp::McpContext;
use crate::gateway::mcp::PreRequestHook as McpPreRequestHook;
use crate::gateway::pipeline::context::PipelineContext;
use crate::gateway::pipeline::hooks::DenyReason;
use crate::gateway::pipeline::hooks::HookDecision;
use crate::gateway::pipeline::hooks::PreRequestHook;
use http::HeaderMap;

use crate::auth::db::{self, ApiKeyRecord};
use crate::auth::events::{ApiPrincipalEstablished, Authenticated};
use crate::auth::keys;

/// The auth module id, used as the `PipelineContext` metadata key. The
/// string is preserved as `bitrouter-auth` so policy code that reads
/// metadata under that key continues to work after the move from a
/// shared plugin into a binary module.
pub fn plugin_id() -> PluginId {
    PluginId::new("bitrouter-auth")
}

/// Authenticates a request against the `api_keys` table (a `brvk_`
/// virtual key). Owns no routing or settlement behaviour — it only
/// establishes identity.
pub struct AuthHook {
    db: DatabaseConnection,
    tenancy: bool,
}

enum Authentication {
    Local,
    Authenticated {
        caller: CallerContext,
        record: ApiKeyRecord,
        route_scope_id: String,
    },
    Denied(String),
}

impl AuthHook {
    /// Local ACP inference cannot enforce gateway policy, spend or request-rate limits.
    /// A credential with any such restriction is therefore ineligible for this adapter.
    pub(crate) async fn authorize_unmetered(
        &self,
        headers: &HeaderMap,
        skip_auth: bool,
    ) -> Result<()> {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        let initial = if skip_auth {
            CallerContext::local()
        } else {
            CallerContext::anonymous()
        };
        let record = match self.authenticate(headers, &initial).await? {
            Authentication::Authenticated { record, .. } => record,
            Authentication::Local => return Ok(()),
            Authentication::Denied(message) => {
                return Err(crate::gateway::error::BitrouterError::Unauthorized(message));
            }
        };
        let row = crate::auth::entities::api_keys::Entity::find()
            .filter(crate::auth::entities::api_keys::Column::Id.eq(&record.id))
            .one(&self.db)
            .await
            .map_err(|error| {
                crate::gateway::error::BitrouterError::internal(format!(
                    "ACP authorization lookup: {error}"
                ))
            })?
            .ok_or_else(|| {
                crate::gateway::error::BitrouterError::Unauthorized("API key is unavailable".into())
            })?;
        let expiry = db::key_limits(
            row.active,
            row.expires_at.as_deref(),
            row.spend_limit_micro_usd,
            row.rpm_limit,
        )?;
        if row.active != 1
            || expiry.is_some_and(|expires| expires <= Utc::now())
            || row.user_id != record.user_id
        {
            return Err(crate::gateway::error::BitrouterError::Unauthorized(
                "API key authorization changed".into(),
            ));
        }
        if row.policy_id.is_some() || row.spend_limit_micro_usd.is_some() || row.rpm_limit.is_some()
        {
            return Err(crate::gateway::error::BitrouterError::bad_request(
                "unsupported_harness_capability: ACP cannot enforce credential policy or metering restrictions",
            ));
        }
        Ok(())
    }
    /// Authenticate stateful response reads with the same credential rules as inference.
    pub(crate) async fn response_caller(
        &self,
        headers: &HeaderMap,
        skip_auth: bool,
    ) -> Result<CallerContext> {
        let initial = if skip_auth {
            CallerContext::local()
        } else {
            CallerContext::anonymous()
        };
        match self.authenticate(headers, &initial).await? {
            Authentication::Local => Ok(initial),
            Authentication::Authenticated { caller, .. } => Ok(caller),
            Authentication::Denied(message) => {
                Err(crate::gateway::error::BitrouterError::Unauthorized(message))
            }
        }
    }

    /// Build an `AuthHook` over a database connection. The database must
    /// already carry this module's tables (`crate::db::run_migrations`).
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db, tenancy: false }
    }

    pub(crate) fn with_tenancy(mut self, enabled: bool) -> Self {
        self.tenancy = enabled;
        self
    }

    /// Turn a validated key record into a `CallerContext`.
    fn caller_from_record(record: &ApiKeyRecord) -> CallerContext {
        CallerContext::new(&record.id, &record.user_id)
    }

    /// Authenticate headers for any protocol pipeline. The language-model and
    /// MCP hooks deliberately share this path so `server.skip_auth` and virtual
    /// key expiry/activation cannot drift between public surfaces.
    async fn authenticate(
        &self,
        headers: &HeaderMap,
        caller: &CallerContext,
    ) -> Result<Authentication> {
        if self.tenancy {
            return Ok(Authentication::Denied(
                "tenant dispatch is not yet available".into(),
            ));
        }
        if caller.is_local() {
            return Ok(Authentication::Local);
        }

        let Some(credential) = credential_from_headers(headers) else {
            return Ok(Authentication::Denied("missing API key".to_string()));
        };
        if !keys::looks_like_virtual_key(&credential) {
            return Ok(Authentication::Denied(
                "credential is not a brvk_ virtual key".to_string(),
            ));
        }

        let route_scope_id = keys::hash_key(&credential);
        let record = db::find_key_by_hash(&self.db, &route_scope_id).await?;
        let Some(record) = record else {
            return Ok(Authentication::Denied("unknown API key".to_string()));
        };
        if !record.active {
            return Ok(Authentication::Denied("API key is inactive".to_string()));
        }
        if let Some(expires_at) = record.expires_at
            && expires_at <= Utc::now()
        {
            return Ok(Authentication::Denied("API key has expired".to_string()));
        }

        Ok(Authentication::Authenticated {
            caller: Self::caller_from_record(&record),
            record,
            route_scope_id,
        })
    }
}

/// Shared credential extraction for native inference and app-owned control
/// plane endpoints.
pub(crate) fn credential_from_headers(headers: &HeaderMap) -> Option<String> {
    if let Some(auth) = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
    {
        let token = auth.strip_prefix("Bearer ").unwrap_or(auth).trim();
        if !token.is_empty() {
            return Some(token.to_string());
        }
    }
    headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn embedding_caller(ctx: &PipelineContext) -> bool {
    !ctx.caller().is_anonymous()
        && !ctx.caller().is_local()
        && ctx.headers().keys().all(|name| {
            matches!(
                name.as_str(),
                "x-bitrouter-parent-session-id"
                    | "x-bitrouter-agent-session-id"
                    | "x-bitrouter-workflow-session"
            )
        })
}

#[async_trait]
impl PreRequestHook for AuthHook {
    async fn revalidate_context(&self, ctx: &PipelineContext) -> Result<HookDecision> {
        if self.tenancy {
            return Ok(HookDecision::Deny(DenyReason::Forbidden(
                "tenant dispatch is not yet available".into(),
            )));
        }
        if embedding_caller(ctx) {
            // Managed callers remain under their embedding controller's live
            // authorization gate; content removal cannot establish a new caller.
            return Ok(HookDecision::Allow);
        }
        match self.authenticate(ctx.headers(), ctx.caller()).await? {
            Authentication::Local => Ok(HookDecision::Allow),
            Authentication::Denied(message) => {
                Ok(HookDecision::Deny(DenyReason::Unauthorized(message)))
            }
            Authentication::Authenticated {
                caller,
                record,
                route_scope_id,
            } => {
                let unchanged = caller.api_key_id() == ctx.caller().api_key_id()
                    && caller.user_id() == ctx.caller().user_id()
                    && ctx.get_event::<Authenticated>().is_some_and(|frozen| {
                        frozen.api_key_id == record.id
                            && frozen.user_id == record.user_id
                            && frozen.policy_id == record.policy_id
                    })
                    && ctx
                        .get_event::<ApiPrincipalEstablished>()
                        .is_some_and(|frozen| frozen.route_scope_id == route_scope_id);
                if unchanged {
                    Ok(HookDecision::Allow)
                } else {
                    Ok(HookDecision::Deny(DenyReason::Unauthorized(
                        "authentication or policy binding changed after admission".into(),
                    )))
                }
            }
        }
    }

    async fn check(&self, ctx: &mut PipelineContext) -> Result<HookDecision> {
        if self.tenancy {
            return Ok(HookDecision::Deny(DenyReason::Forbidden(
                "tenant dispatch is not yet available".into(),
            )));
        }
        // The native App entry has only optional trace headers and receives a caller only
        // after the embedding task adapter established its own authority.
        // HTTP ingress instead starts anonymous or local, and ordinary MCP
        // requests still pass through `authenticate` below.
        if embedding_caller(ctx) {
            let caller = ctx.caller().clone();
            ctx.set_metadata(
                &plugin_id(),
                serde_json::json!({"api_key_id": caller.api_key_id(), "user_id": caller.user_id(), "policy_id": null}),
            );
            ctx.emit(Authenticated {
                api_key_id: caller.api_key_id().to_string(),
                user_id: caller.user_id().to_string(),
                policy_id: None,
            });
            ctx.emit(ApiPrincipalEstablished {
                route_scope_id: format!("native:{}", caller.api_key_id()),
            });
            return Ok(HookDecision::Allow);
        }
        match self.authenticate(ctx.headers(), ctx.caller()).await? {
            Authentication::Local => Ok(HookDecision::Allow),
            Authentication::Denied(message) => {
                Ok(HookDecision::Deny(DenyReason::Unauthorized(message)))
            }
            Authentication::Authenticated {
                caller,
                record,
                route_scope_id,
            } => {
                ctx.set_caller(caller);
                ctx.set_metadata(
                    &plugin_id(),
                    serde_json::json!({
                        "api_key_id": record.id,
                        "user_id": record.user_id,
                        "policy_id": record.policy_id,
                    }),
                );
                ctx.emit(Authenticated {
                    api_key_id: record.id,
                    user_id: record.user_id,
                    policy_id: record.policy_id,
                });
                ctx.emit(ApiPrincipalEstablished { route_scope_id });
                Ok(HookDecision::Allow)
            }
        }
    }
}

#[async_trait]
impl McpPreRequestHook for AuthHook {
    async fn check(&self, ctx: &mut McpContext) -> Result<HookDecision> {
        match self.authenticate(ctx.headers(), ctx.caller()).await? {
            Authentication::Local => Ok(HookDecision::Allow),
            Authentication::Denied(message) => {
                Ok(HookDecision::Deny(DenyReason::Unauthorized(message)))
            }
            Authentication::Authenticated {
                caller,
                record,
                route_scope_id,
            } => {
                ctx.set_caller(caller);
                ctx.emit(Authenticated {
                    api_key_id: record.id,
                    user_id: record.user_id,
                    policy_id: record.policy_id,
                });
                ctx.emit(ApiPrincipalEstablished { route_scope_id });
                Ok(HookDecision::Allow)
            }
        }
    }
}

#[cfg(test)]
mod unmetered_tests {
    use super::*;

    #[tokio::test]
    async fn adapter_authorization_rejects_policy_and_quota_keys() -> anyhow::Result<()> {
        let db = crate::db::connect("sqlite::memory:").await?;
        crate::db::run_migrations(&db).await?;
        crate::auth::db::upsert_user(&db, "adapter-user").await?;
        for (index, policy, spend, rpm) in [
            (0, None, None, None),
            (1, Some("policy"), None, None),
            (2, None, Some(1), None),
            (3, None, None, Some(1)),
        ] {
            let key = crate::auth::keys::generate();
            crate::auth::db::insert_api_key(
                &db,
                &crate::auth::db::NewApiKey {
                    id: format!("key-{index}"),
                    key_hash: key.hash,
                    user_id: "adapter-user".into(),
                    policy_id: policy.map(str::to_owned),
                    spend_limit_micro_usd: spend,
                    rpm_limit: rpm,
                },
            )
            .await?;
            let mut headers = HeaderMap::new();
            headers.insert("authorization", format!("Bearer {}", key.secret).parse()?);
            let accepted = AuthHook::new(db.clone())
                .authorize_unmetered(&headers, false)
                .await
                .is_ok();
            anyhow::ensure!(
                accepted == (index == 0),
                "wrong adapter authorization for key {index}"
            );
        }
        anyhow::ensure!(
            AuthHook::new(db.clone())
                .authorize_unmetered(&HeaderMap::new(), false)
                .await
                .is_err()
        );
        AuthHook::new(db)
            .authorize_unmetered(&HeaderMap::new(), true)
            .await?;
        Ok(())
    }
}
