//! Encrypted reasoning that the gateway itself sends back to a provider.
//!
//! Only the account and model that produced it can read it. The gateway knows
//! that for what it received, and never believes it about a client's input.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use bitrouter_ai::conversion::admission::{ReasoningReplay, encrypted_content};
use bitrouter_ai::types::{ApiProtocol, Content, NativeReasoning, Prompt};
use serde::{Deserialize, Serialize};

use super::responses_ws::fingerprint;
use crate::gateway::pipeline::types::RoutingTarget;
use crate::tenancy::executions::provenance::{self, Digest};

/// The provider account and model that can decrypt a response's reasoning.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Origin(String);

impl Origin {
    pub(crate) fn of(target: &RoutingTarget) -> Option<Self> {
        (target.api_protocol == ApiProtocol::Responses).then(|| {
            let (base, key) = (
                target
                    .api_base_override
                    .as_ref()
                    .unwrap_or(&target.api_base),
                target.api_key_override.as_ref().unwrap_or(&target.api_key),
            );
            Self(hex::encode(fingerprint([
                target.provider_name.as_bytes(),
                target.service_id.as_bytes(),
                target.account_label.as_deref().unwrap_or("").as_bytes(),
                base.as_bytes(),
                key.as_bytes(),
            ])))
        })
    }
}

/// Which target produced each encrypted reasoning item of one conversation.
/// A pipeline request with this extension has such reasoning in its history,
/// or gets it from its own earlier turns.
#[derive(Default)]
pub(crate) struct Origins(Mutex<HashMap<Digest, Origin>>);

impl Origins {
    fn known(&self) -> MutexGuard<'_, HashMap<Digest, Origin>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn insert(&self, encrypted: &str, origin: Origin) {
        self.known().insert(provenance::digest(encrypted), origin);
    }

    pub(crate) fn get(&self, encrypted: &str) -> Option<Origin> {
        self.known().get(&provenance::digest(encrypted)).cloned()
    }

    /// Remember what `target` has just produced.
    pub(crate) fn record(&self, native: &NativeReasoning, target: &RoutingTarget) {
        if let NativeReasoning::Responses(item) = native
            && let Some(encrypted) = encrypted_content(item)
            && let Some(origin) = Origin::of(target)
        {
            self.insert(encrypted, origin);
        }
    }

    pub(crate) fn record_all(&self, content: &[Content], target: &RoutingTarget) {
        for content in content {
            if let Content::Reasoning {
                native: Some(native),
                ..
            } = content
            {
                self.record(native, target);
            }
        }
    }

    /// Replay encrypted reasoning only to the target that produced it, and
    /// drop what no other target could read.
    pub(super) fn replay(&self, target: &RoutingTarget, prompt: &mut Prompt) -> ReasoningReplay {
        let origin = Origin::of(target);
        let known = self.known();
        let proven = |content: &str| known.get(&provenance::digest(content)) == origin.as_ref();
        provenance::project_proven(prompt, origin.is_some().then_some(&proven)).0
    }
}
