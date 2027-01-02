//! Anthropic message threads at a provider that keeps them.
//!
//! A thread belongs to one provider account and continues from the id of its
//! latest upstream message. The gateway stores nothing: the message id it
//! returns is the upstream id and the target that issued it, sealed for the
//! caller and the model selector. A request that cannot be continued there gets
//! `thread_not_found`, and the client sends its full conversation again.
//! See `specs/behavior/gateway/message-threads.md`.

use std::collections::BTreeSet;

use crate::continuation::{ContinuationKey, ContinuationKeySource};
use crate::gateway::error::{BitrouterError, Result};
use crate::gateway::pipeline::context::PipelineContext;
use crate::gateway::pipeline::routing::RoutingTable;
use crate::gateway::pipeline::types::RoutingTarget;
use bitrouter_ai::types::{ApiProtocol, Prompt};
use sha2::{Digest, Sha256};

const THREAD: &str = "thread";
const PREVIOUS_MESSAGE_ID: &str = "previous_message_id";
const PUBLIC_ID_PREFIX: &str = "msg_";
const SCOPE_DOMAIN: &str = "bitrouter.message-thread.v1";
const TARGET_BYTES: usize = 16;

type Fingerprint = [u8; TARGET_BYTES];

/// The `thread` member of a Messages request.
pub(crate) enum Thread {
    Create,
    /// Continues from this public message id.
    Continue(String),
}

fn member(prompt: &Prompt) -> Option<&serde_json::Value> {
    (prompt.params.extra_protocol == Some(ApiProtocol::Messages))
        .then(|| prompt.params.extra.get(THREAD))
        .flatten()
        .filter(|thread| !thread.is_null())
}

/// Whether the request uses a thread.
pub(crate) fn requested(prompt: &Prompt) -> bool {
    member(prompt).is_some()
}

/// Whether the request holds only the messages since the previous response.
pub(crate) fn continues(prompt: &Prompt) -> bool {
    member(prompt).is_some_and(continuing)
}

/// Whether a `thread` member continues an earlier response.
fn continuing(thread: &serde_json::Value) -> bool {
    thread["type"] == "continue"
}

/// Whether a rendered Messages body continues an earlier response. Such a body
/// carries neither `system` nor `tools`.
pub(crate) fn body_continues(body: &serde_json::Value) -> bool {
    continuing(&body[THREAD])
}

/// Anthropic's refusal of `thread`. Its SDKs send the same turn and every later
/// one without a thread when they read this code.
/// <https://platform.claude.com/docs/en/build-with-claude/message-threads>
pub(crate) fn unsupported() -> BitrouterError {
    BitrouterError::UpstreamBadRequest {
        error: serde_json::json!({
            "type": "invalid_request_error",
            "message": "Message threads are not supported for this model. \
                        Send the full conversation without `thread`.",
            "details": {"error_code": "thread_unsupported_request"},
        }),
    }
}

/// Whether an upstream error body reports an unknown or expired thread.
pub(crate) fn upstream_lost(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .is_ok_and(|body| body["error"]["details"]["error_code"] == "thread_not_found")
}

impl Thread {
    pub(crate) fn of(prompt: &Prompt) -> Result<Option<Self>> {
        let Some(thread) = member(prompt) else {
            return Ok(None);
        };
        match (
            thread["type"].as_str(),
            thread[PREVIOUS_MESSAGE_ID].as_str(),
        ) {
            (Some("create"), _) => Ok(Some(Self::Create)),
            (Some("continue"), Some(id)) => Ok(Some(Self::Continue(id.to_owned()))),
            _ => Err(BitrouterError::bad_request(
                "`thread` must be {\"type\": \"create\"} or \
                 {\"type\": \"continue\", \"previous_message_id\": \"<id>\"}",
            )),
        }
    }

    /// Admit the thread to the chain. A new thread keeps every candidate, since
    /// it carries the full conversation. A continued one keeps only the target
    /// that issued its message id.
    pub(crate) fn route(
        self,
        chain: &mut Vec<RoutingTarget>,
        ctx: &PipelineContext,
        table: &dyn RoutingTable,
        keys: Option<&ContinuationKeySource>,
    ) -> Result<ThreadTurn> {
        let keeps = |target: &RoutingTarget| {
            target.api_protocol == ApiProtocol::Messages
                && target.executions.is_none()
                && table.message_threads(&target.provider_name)
        };
        let kept: BTreeSet<_> = chain.iter().filter(|t| keeps(t)).map(fingerprint).collect();
        let admitted = match &self {
            Self::Create => chain.first().is_some_and(keeps),
            Self::Continue(_) => !kept.is_empty(),
        };
        let Some(keys) = keys.filter(|_| admitted) else {
            return Err(unsupported());
        };
        let key = keys.load().map_err(|error| {
            BitrouterError::internal(format!("loading the message thread key: {error}"))
        })?;
        let scope = scope(ctx);
        let continued = match self {
            Self::Create => None,
            Self::Continue(public) => {
                let (issuer, native) = public
                    .strip_prefix(PUBLIC_ID_PREFIX)
                    .and_then(|token| key.open(token, &scope))
                    .and_then(|plaintext| {
                        let (issuer, native) = plaintext.split_first_chunk::<TARGET_BYTES>()?;
                        Some((*issuer, String::from_utf8(native.to_vec()).ok()?))
                    })
                    .ok_or(BitrouterError::ThreadNotFound)?;
                let target = chain
                    .iter()
                    .find(|target| keeps(target) && fingerprint(target) == issuer)
                    .cloned()
                    .ok_or(BitrouterError::ThreadNotFound)?;
                let alternatives = chain.len() > 1;
                *chain = vec![target];
                Some(Continued {
                    native,
                    public,
                    alternatives,
                })
            }
        };
        Ok(ThreadTurn {
            key,
            scope,
            kept,
            continued,
        })
    }
}

/// Request extension: one admitted turn of a thread.
pub(crate) struct ThreadTurn {
    key: ContinuationKey,
    scope: Vec<u8>,
    /// The candidates that keep threads.
    kept: BTreeSet<Fingerprint>,
    continued: Option<Continued>,
}

struct Continued {
    native: String,
    public: String,
    /// Whether the full conversation could be served by another candidate.
    alternatives: bool,
}

impl ThreadTurn {
    fn kept_by(&self, target: &RoutingTarget) -> bool {
        target.api_protocol == ApiProtocol::Messages && self.kept.contains(&fingerprint(target))
    }

    /// Put the upstream message id in the body, or drop `thread` for a fallback
    /// candidate that does not keep threads. Returns the native id and the
    /// public id that stands for it in diagnostics.
    pub(crate) fn prepare_body(
        &self,
        body: &mut serde_json::Value,
        target: &RoutingTarget,
    ) -> Option<(String, String)> {
        if !self.kept_by(target) {
            if let Some(body) = body.as_object_mut() {
                body.shift_remove(THREAD);
            }
            return None;
        }
        let continued = self.continued.as_ref()?;
        body[THREAD][PREVIOUS_MESSAGE_ID] = continued.native.clone().into();
        Some((continued.native.clone(), continued.public.clone()))
    }

    /// Whether a failed turn is worth sending again as a full conversation.
    pub(crate) fn has_alternatives(&self) -> bool {
        self.continued
            .as_ref()
            .is_some_and(|continued| continued.alternatives)
    }

    /// Names for the message `target` returns, if it can be continued there.
    pub(crate) fn message_ids(&self, target: &RoutingTarget) -> Option<MessageIds> {
        self.kept_by(target).then(|| MessageIds {
            key: self.key.clone(),
            scope: self.scope.clone(),
            target: fingerprint(target),
        })
    }
}

/// Seals the upstream message id that the next turn continues from.
pub(crate) struct MessageIds {
    key: ContinuationKey,
    scope: Vec<u8>,
    target: Fingerprint,
}

impl MessageIds {
    pub(crate) fn public(&self, native: &str) -> Result<String> {
        self.key
            .seal(&[&self.target, native.as_bytes()].concat(), &self.scope)
            .map(|token| format!("{PUBLIC_ID_PREFIX}{token}"))
            .map_err(|error| {
                BitrouterError::internal(format!("sealing a message thread id: {error}"))
            })
    }
}

/// The caller and model selector a message id is issued to. The selector names
/// the router whose checks and defaults the whole conversation went through.
fn scope(ctx: &PipelineContext) -> Vec<u8> {
    joined(&[SCOPE_DOMAIN, ctx.caller().user_id(), ctx.original_model()])
}

/// The target a thread lives at. The provider itself checks the credential.
fn fingerprint(target: &RoutingTarget) -> Fingerprint {
    let digest = Sha256::digest(joined(&[
        &target.provider_name,
        &target.service_id,
        target.account_label.as_deref().unwrap_or_default(),
        target.effective_api_base(),
    ]));
    let mut fingerprint = [0; TARGET_BYTES];
    fingerprint.copy_from_slice(&digest[..TARGET_BYTES]);
    fingerprint
}

fn joined(fields: &[&str]) -> Vec<u8> {
    let mut joined = Vec::new();
    for field in fields {
        joined.extend_from_slice(&(field.len() as u64).to_be_bytes());
        joined.extend_from_slice(field.as_bytes());
    }
    joined
}
