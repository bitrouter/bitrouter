//! Per-attempt conversion and source observations. Provider evidence and caller
//! presentation have independent lifetimes and completion states.
use bitrouter_ai::conversion::{
    protocol::{StreamEncoder, inbound_adapter_for},
    stream::SseFrame,
};
use bitrouter_ai::{
    executions::{
        Protocol,
        conversion::{Diagnostic, Presentation, PresentationState, SourceDigest, Stage},
        deployment::{Deployment, InvalidDeployment},
    },
    types::{ApiProtocol, GenerateResult, Prompt, StreamPart},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::tenancy::executions::routing::protocols;

pub(in crate::tenancy) fn native(actual: &ApiProtocol) -> Option<Protocol> {
    match actual {
        ApiProtocol::ChatCompletions => Some(Protocol::ChatCompletions),
        ApiProtocol::Responses => Some(Protocol::Responses),
        ApiProtocol::Messages => Some(Protocol::Messages),
        _ => None,
    }
}

/// Bound, content-free facts stored atomically with the terminal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::tenancy) struct ConversionFacts {
    /// The common immutable route of discovered candidates. Each attempt stores
    /// only its own root and ordinal, keeping even 64 receipts bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_base: Option<Deployment>,
    pub presentation: Presentation,
    pub attempts: std::collections::BTreeMap<String, NativeAttempt>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::tenancy) struct NativeAttempt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovered_ordinal: Option<u16>,
    pub protocol: Protocol,
    pub failure: Option<Diagnostic>,
    pub source: Option<SourceDigest>,
}

impl NativeAttempt {
    pub(in crate::tenancy) fn original(
        &self,
        base: Option<&Deployment>,
    ) -> Result<Option<String>, InvalidDeployment> {
        let Some(ordinal) = self.discovered_ordinal else {
            return Ok(None);
        };
        let base = base.ok_or(InvalidDeployment)?;
        Deployment {
            ordinal,
            protocol: protocols(self.protocol).1,
            ..base.clone()
        }
        .encode()
        .map(Some)
    }
}

pub(in crate::tenancy) struct Conversion {
    pub(super) caller: Protocol,
    caller_model: String,
    pub(super) target: Option<Protocol>,
    pub(super) deployment_base: Option<Deployment>,
    discovered_ordinal: Option<u16>,
    encoder: Option<Box<dyn StreamEncoder>>,
    pub(super) attempt_id: Option<String>,
    pub(super) status: Option<u16>,
    pub(super) capture: Option<Capture>,
    pub(super) presentation: Presentation,
    pub(super) attempts: std::collections::BTreeMap<String, NativeAttempt>,
}
pub(super) struct Capture {
    pub(super) hash: Sha256,
    pub(super) count: u64,
    pub(super) seq: u64,
    pub(super) complete: bool,
    pub(super) truncated: bool,
}

impl Conversion {
    pub(in crate::tenancy) fn snapshot(
        &mut self,
        outcome: bitrouter_ai::tenancy::execution::Outcome,
    ) -> ConversionFacts {
        self.seal_capture();
        let mut presentation = self.presentation.clone();
        if presentation.state == PresentationState::Unknown {
            use bitrouter_ai::tenancy::execution::Outcome;
            presentation.state = match outcome {
                Outcome::Cancelled => PresentationState::Cancelled,
                Outcome::Failed => PresentationState::Failed,
                Outcome::Unknown | Outcome::Completed => PresentationState::Unknown,
            };
        }
        ConversionFacts {
            deployment_base: self.deployment_base.clone(),
            presentation,
            attempts: self.attempts.clone(),
        }
    }
    pub fn new(caller: Protocol, caller_model: String) -> Self {
        Self {
            caller,
            caller_model,
            target: None,
            deployment_base: None,
            discovered_ordinal: None,
            encoder: None,
            attempt_id: None,
            status: None,
            capture: None,
            presentation: Presentation {
                protocol: caller,
                state: PresentationState::Unknown,
                error: None,
            },
            attempts: Default::default(),
        }
    }

    pub fn select(&mut self, target: Protocol, id: &str, deployment: Option<Deployment>) -> bool {
        self.discovered_ordinal = deployment.as_ref().map(|d| d.ordinal);
        if let Some(deployment) = deployment {
            let same_scope = self.deployment_base.as_ref().is_none_or(|base| {
                base.installation == deployment.installation
                    && base.tenant == deployment.tenant
                    && base.configuration == deployment.configuration
                    && base.route == deployment.route
                    && base.admission == deployment.admission
            });
            if !same_scope || deployment.protocol != protocols(target).1 {
                return false;
            }
            self.deployment_base.get_or_insert(deployment);
        }
        self.seal_capture();
        self.capture = None;
        self.attempt_id = None;
        self.status = None;
        self.target = Some(target);
        self.encoder = if target == self.caller {
            None
        } else {
            let Some(codec) = inbound_adapter_for(&protocols(self.caller).0) else {
                return false;
            };
            Some(codec.stream_encoder(id, &self.caller_model))
        };
        true
    }

    pub fn begin(&mut self, attempt: String, protocol: Protocol, capture: bool) {
        if self.attempt_id.as_deref() == Some(&attempt) {
            return;
        }
        self.seal_capture();
        self.status = None;
        self.attempt_id = Some(attempt.clone());
        self.attempts.insert(
            attempt,
            NativeAttempt {
                discovered_ordinal: self.discovered_ordinal,
                protocol,
                failure: None,
                source: None,
            },
        );
        self.capture = capture.then(|| Capture {
            hash: Sha256::new(),
            count: 0,
            seq: 0,
            complete: false,
            truncated: false,
        });
    }

    pub fn seal_capture(&mut self) {
        if let (Some(capture), Some(facts)) = (
            self.capture.as_ref(),
            self.attempt_id
                .as_ref()
                .and_then(|id| self.attempts.get_mut(id)),
        ) {
            facts.source = Some(SourceDigest {
                byte_count: capture.count,
                sha256: hex::encode(capture.hash.clone().finalize()),
                complete: capture.complete,
            });
        }
    }
    pub fn complete_source(&mut self) {
        if let Some(capture) = &mut self.capture {
            capture.complete = !capture.truncated;
        }
    }

    pub fn diagnostic(&self, stage: Stage, code: &str, message: &str) -> Diagnostic {
        Diagnostic {
            stage,
            code: code.to_owned(),
            message: message.to_owned(),
            attempt_id: self.attempt_id.clone(),
            upstream_status: (stage == Stage::Upstream).then_some(self.status).flatten(),
        }
    }

    pub fn upstream_failure(&mut self, code: &'static str) -> Diagnostic {
        let error = self.diagnostic(Stage::Upstream, code, "The upstream attempt failed.");
        if let Some(attempt) = self
            .attempt_id
            .as_ref()
            .and_then(|id| self.attempts.get_mut(id))
        {
            attempt.failure.get_or_insert_with(|| error.clone());
        }
        error
    }

    pub fn presentation_failure(&mut self, code: &'static str) -> Diagnostic {
        let error = self.diagnostic(
            Stage::ResponseConversion,
            code,
            "The result could not be represented in the caller protocol.",
        );
        self.presentation.state = PresentationState::Failed;
        self.presentation.error = Some(error.clone());
        error
    }

    pub fn json(
        &self,
        body: &str,
        native: &serde_json::Value,
        result: &GenerateResult,
        prompt: &Prompt,
        id: &str,
    ) -> Result<String, &'static str> {
        if self.target == Some(self.caller) {
            return Ok(body.to_owned());
        }
        if self
            .target
            .is_none_or(|protocol| !super::representability::supported(protocol, native))
        {
            return Err("output_unrepresentable");
        }
        let caller =
            inbound_adapter_for(&protocols(self.caller).0).ok_or("conversion_internal_error")?;
        let mut prompt = prompt.clone();
        prompt.model.clone_from(&self.caller_model);
        let mut value = caller
            .render_response(result, &prompt, id)
            .map_err(classify)?;
        if self.caller == Protocol::Responses {
            complete_response_items(&mut value)?;
        }
        serde_json::to_string(&value).map_err(|_| "conversion_internal_error")
    }

    pub fn frames(
        &mut self,
        parts: &[StreamPart],
        native_terminal: bool,
        tail: &[StreamPart],
    ) -> Result<Vec<SseFrame>, &'static str> {
        let Some(encoder) = self.encoder.as_mut() else {
            return Ok(Vec::new());
        };
        let mut frames = Vec::new();
        for part in parts {
            frames.extend(encoder.encode(part).map_err(classify)?);
        }
        if native_terminal {
            if !parts.iter().any(StreamPart::is_terminal) {
                for part in tail {
                    frames.extend(encoder.encode(part).map_err(classify)?);
                }
            }
            frames.extend(encoder.finish().map_err(classify)?);
        }
        Ok(frames)
    }
}
fn classify(error: bitrouter_ai::conversion::error::ModelError) -> &'static str {
    match error {
        bitrouter_ai::conversion::error::ModelError::Incompatible { .. }
        | bitrouter_ai::conversion::error::ModelError::InvalidResponse { .. }
        | bitrouter_ai::conversion::error::ModelError::InvalidUsage { .. } => {
            "output_unrepresentable"
        }
        _ => "conversion_internal_error",
    }
}

/// Converted canonical content may have no Responses item identity. Assign it
/// once before publishing and retaining the caller's complete presentation.
fn complete_response_items(value: &mut serde_json::Value) -> Result<(), &'static str> {
    let status = match value.get("status").and_then(serde_json::Value::as_str) {
        Some(status @ ("completed" | "incomplete")) => serde_json::json!(status),
        _ => return Err("output_unrepresentable"),
    };
    let items = value
        .get_mut("output")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("conversion_internal_error")?;
    for item in items {
        let item = item.as_object_mut().ok_or("conversion_internal_error")?;
        if item.get("id").is_none_or(serde_json::Value::is_null) {
            let prefix = match item.get("type").and_then(serde_json::Value::as_str) {
                Some("message") => "msg",
                Some("reasoning") => "rs",
                Some("function_call") => "fc",
                _ => "item",
            };
            item.insert(
                "id".into(),
                format!("{prefix}_{}", uuid::Uuid::new_v4()).into(),
            );
        }
        if item.get("type").and_then(serde_json::Value::as_str) == Some("message") {
            item.entry("status").or_insert_with(|| status.clone());
            for part in item
                .get_mut("content")
                .and_then(serde_json::Value::as_array_mut)
                .ok_or("conversion_internal_error")?
            {
                let part = part.as_object_mut().ok_or("conversion_internal_error")?;
                if part.get("type").and_then(serde_json::Value::as_str) == Some("output_text") {
                    part.entry("annotations")
                        .or_insert_with(|| serde_json::json!([]));
                }
            }
        }
    }
    Ok(())
}
