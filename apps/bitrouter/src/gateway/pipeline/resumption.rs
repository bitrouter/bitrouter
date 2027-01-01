//! Route affinity for Anthropic Messages resumption tokens.
//!
//! A token continues one paused turn, for the model and the provider account
//! that paused it, and only on the Messages wire. A request that carries one is
//! therefore dispatched to exactly one target
//! ([`SingleDispatch`](super::file_reference::SingleDispatch)). A request that
//! only enables resumption routes as usual.
//! See `specs/behavior/gateway/resumable-messages.md`.

use crate::gateway::error::{BitrouterError, Result};
use crate::gateway::pipeline::types::RoutingTarget;
use bitrouter_ai::types::{ApiProtocol, Prompt};

const RESUMPTION: &str = "resumption";
const TOKEN: &str = "token";

/// Whether a Messages request resumes a paused turn.
pub(crate) fn carries_token(prompt: &Prompt) -> bool {
    prompt.params.extra_protocol == Some(ApiProtocol::Messages)
        && prompt
            .params
            .extra
            .get(RESUMPTION)
            .and_then(|resumption| resumption.get(TOKEN))
            .is_some_and(|token| !token.is_null())
}

/// Remove a token the upstream already used, keeping resumption enabled. A
/// router tool loop extends the conversation the token was issued for.
#[cfg(feature = "server-tools")]
pub(crate) fn drop_used_token(prompt: &mut Prompt) {
    if carries_token(prompt)
        && let Some(resumption) = prompt
            .params
            .extra
            .get_mut(RESUMPTION)
            .and_then(serde_json::Value::as_object_mut)
    {
        resumption.shift_remove(TOKEN);
    }
}

/// The refusal of a token request whose route is not one provider and model.
pub(crate) fn unpinned() -> BitrouterError {
    BitrouterError::bad_request(
        "a resumption token works only with the model and provider that issued it; \
         route the request to them as provider:model",
    )
}

/// Keep the Messages targets of the chain, in order, when they are one model at
/// one provider, or refuse the request.
pub(crate) fn pin_route(chain: &mut Vec<RoutingTarget>) -> Result<()> {
    if let Some(first) = chain.first()
        && chain.iter().any(|target| {
            target.provider_name != first.provider_name || target.service_id != first.service_id
        })
    {
        return Err(unpinned());
    }
    chain.retain(|target| target.api_protocol == ApiProtocol::Messages);
    if chain.is_empty() {
        return Err(BitrouterError::bad_request(
            "a resumption token needs a route target that speaks Messages",
        ));
    }
    Ok(())
}
