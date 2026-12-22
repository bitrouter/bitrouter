//! Host-only admission and single-attempt evidence for context-managed steps.
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::gateway::error::{BitrouterError, Result};

pub(crate) mod anthropic;

pub(crate) fn control(ctx: &super::context::PipelineContext) -> Option<std::sync::Arc<Dispatch>> {
    ctx.extension::<crate::orchestrator::ModelStep>()
        .and_then(|step| step.0.clone())
}

pub(crate) fn inspection(ctx: &super::context::PipelineContext) -> bool {
    control(ctx).is_some_and(|control| control.expected.is_none())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Admission {
    pub target: String,
    pub body: String,
    pub input_tokens: u64,
    pub safe_input: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub backend: Option<crate::config::model::CompactionBackend>,
    #[serde(default)]
    pub estimated: bool,
}

impl Admission {
    pub fn permits(&self, next: &Self) -> bool {
        self.target == next.target
            && self.body == next.body
            && self.safe_input == next.safe_input
            && self.output_tokens == next.output_tokens
            && self.backend == next.backend
            && self.estimated == next.estimated
            && (self.estimated || self.input_tokens == next.input_tokens)
            && next.input_tokens <= next.safe_input
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum Certainty {
    NotDispatched,
    Observed,
    Unconfirmed,
}

#[derive(Default)]
pub(crate) struct Evidence {
    pub admission: Option<Admission>,
    pub sent: bool,
    pub terminal: bool,
    pub status: Option<u16>,
    pub usage: Option<Value>,
    pub gateway: Option<Value>,
    pub native: Option<anthropic::Reply>,
    pub native_usage: Option<Value>,
    pub native_stream: anthropic::Stream,
}

pub(crate) struct Dispatch {
    pub expected: Option<Admission>,
    pub evidence: Mutex<Evidence>,
    pub native: anthropic::Call,
}

impl Dispatch {
    pub fn new(expected: Option<Admission>) -> Self {
        Self {
            expected,
            evidence: Mutex::new(Evidence::default()),
            native: Default::default(),
        }
    }

    pub fn with_native(expected: Option<Admission>, native: anthropic::Call) -> Self {
        Self {
            native,
            ..Self::new(expected)
        }
    }

    pub fn record(&self, f: impl FnOnce(&mut Evidence)) -> Result<()> {
        let mut evidence = self
            .evidence
            .lock()
            .map_err(|_| BitrouterError::internal("dispatch evidence unavailable"))?;
        f(&mut evidence);
        Ok(())
    }

    pub fn certainty(&self) -> Certainty {
        match self.evidence.lock() {
            Ok(evidence) if evidence.terminal => Certainty::Observed,
            Ok(evidence) if !evidence.sent => Certainty::NotDispatched,
            _ => Certainty::Unconfirmed,
        }
    }

    pub fn observe_native(&self, status: u16, json: &Value) -> Result<()> {
        let native = self
            .expected
            .as_ref()
            .is_some_and(|admission| admission.backend.is_some());
        if native && status == 200 {
            // A Messages send cannot borrow Responses-shaped terminal proof.
            // Malformed or wrong-wire successes remain unconfirmed.
            return anthropic::observe(self, status, json);
        }
        let terminal = (400..500).contains(&status) && status != 408
            || !native
                && status == 200
                && matches!(
                    json["status"].as_str(),
                    Some("completed" | "incomplete" | "failed")
                )
                && json["id"].is_string()
                && json["output"].is_array();
        self.record(|evidence| {
            evidence.status = Some(status);
            evidence.terminal |= terminal;
            evidence.usage = json.get("usage").cloned();
        })
    }
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Excludes delivery-only request/trace IDs; includes authority, wire body and
/// all provider account/profile headers. The digest never exposes credentials.
pub(crate) fn binding(request: &reqwest::Request) -> Result<String> {
    request_binding(request, true)
}

pub(crate) fn authority_binding(request: &reqwest::Request) -> Result<String> {
    request_binding(request, false)
}

fn request_binding(request: &reqwest::Request, include_body: bool) -> Result<String> {
    let mut bytes = request.url().as_str().as_bytes().to_vec();
    let mut headers = request
        .headers()
        .iter()
        .filter(|(name, _)| {
            !matches!(
                name.as_str(),
                "x-bitrouter-request-id" | "traceparent" | "tracestate" | "baggage"
            )
        })
        .collect::<Vec<_>>();
    headers.sort_by(|a, b| {
        a.0.as_str()
            .cmp(b.0.as_str())
            .then(a.1.as_bytes().cmp(b.1.as_bytes()))
    });
    for (name, value) in headers {
        bytes.extend_from_slice(name.as_str().as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(value.as_bytes());
        bytes.push(0);
    }
    if include_body {
        bytes.extend_from_slice(
            request
                .body()
                .and_then(reqwest::Body::as_bytes)
                .ok_or_else(|| {
                    BitrouterError::bad_request("compaction requires a bounded JSON request")
                })?,
        );
    }
    Ok(digest(&bytes))
}
