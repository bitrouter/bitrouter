//! Cross-check a live stream against its execution and its committed receipt.

use std::collections::BTreeMap;

use base64::{Engine, engine::general_purpose::STANDARD};
use bitrouter_ai::executions::{
    Outcome, Protocol, Receipt, Routing, Submission,
    conversion::{
        Diagnostic, ExecutionError, PresentationState, ProtocolPolicy, SourceChunk, Stage,
    },
};
use sha2::{Digest, Sha256};

use crate::error::Error;

const CHUNK_BYTES: usize = 64 * 1024;

#[derive(Default)]
struct Capture {
    next: u64,
    bytes: u64,
    hash: Sha256,
}

pub(super) struct Transcript {
    id: String,
    protocol: Protocol,
    opted_in: bool,
    targets: Option<Vec<String>>,
    policy: ProtocolPolicy,
    captures: BTreeMap<String, Capture>,
    error: Option<Diagnostic>,
}

impl Transcript {
    pub(super) fn new(id: &str, protocol: Protocol, submission: Option<&Submission>) -> Self {
        Self {
            id: id.to_owned(),
            protocol,
            opted_in: submission.is_some_and(|s| s.source_evidence),
            targets: submission.and_then(|s| match &s.routing {
                Some(Routing::Targets { targets }) => Some(targets.clone()),
                _ => None,
            }),
            policy: submission.map(|s| s.protocol_policy).unwrap_or_default(),
            captures: BTreeMap::new(),
            error: None,
        }
    }

    pub(super) fn opted_in(&self) -> bool {
        self.opted_in
    }

    pub(super) fn terminal_error(&mut self, error: &ExecutionError) -> Result<(), Error> {
        if error.execution_id != self.id
            || error.attempt_id != error.error.attempt_id
            || !error.error.valid()
            || error.error.stage == Stage::Admission
        {
            return Err(Error::Response("inconsistent execution terminal error"));
        }
        self.error = Some(error.error.clone());
        Ok(())
    }

    pub(super) fn chunk(&mut self, chunk: &SourceChunk) -> Result<(), Error> {
        if chunk.execution_id != self.id
            || chunk.attempt_id.is_empty()
            || chunk.data_b64.len() > CHUNK_BYTES.div_ceil(3) * 4
        {
            return Err(Error::Response("invalid source evidence identity or size"));
        }
        let bytes = STANDARD
            .decode(&chunk.data_b64)
            .map_err(|_| Error::Response("invalid source evidence encoding"))?;
        if bytes.is_empty() || bytes.len() > CHUNK_BYTES {
            return Err(Error::Response("invalid source evidence length"));
        }
        if self.captures.len() >= bitrouter_ai::tenancy::ordered::MAX_ATTEMPTS
            && !self.captures.contains_key(&chunk.attempt_id)
        {
            return Err(Error::Limit);
        }
        let capture = self.captures.entry(chunk.attempt_id.clone()).or_default();
        if chunk.seq != capture.next {
            return Err(Error::Response("out-of-order source evidence"));
        }
        capture.next = capture.next.checked_add(1).ok_or(Error::Limit)?;
        capture.bytes = capture
            .bytes
            .checked_add(bytes.len() as u64)
            .ok_or(Error::Limit)?;
        capture.hash.update(bytes);
        Ok(())
    }

    pub(super) fn matches(&mut self, facts: &Receipt) -> bool {
        let Some(presentation) = &facts.presentation else {
            return false;
        };
        if !facts.matches(&self.id)
            || facts.input_protocol != Some(self.protocol)
            || presentation.protocol != self.protocol
            || self
                .error
                .as_ref()
                .and_then(|e| e.attempt_id.as_deref())
                .is_some_and(|id| {
                    !facts
                        .attempts
                        .iter()
                        .any(|attempt| attempt.attempt_id == id)
                })
        {
            return false;
        }
        match &self.error {
            None if presentation.state != PresentationState::Completed => return false,
            Some(_)
                if presentation.state == PresentationState::Completed
                    || facts.state == Outcome::Succeeded =>
            {
                return false;
            }
            Some(error) if error.stage == Stage::Upstream => {
                if !facts
                    .attempts
                    .iter()
                    .any(|a| same_failure(a.upstream_error.as_ref(), error))
                {
                    return false;
                }
            }
            Some(error)
                if matches!(
                    error.stage,
                    Stage::RequestConversion | Stage::ResponseConversion
                ) && !same_failure(presentation.error.as_ref(), error) =>
            {
                return false;
            }
            _ => {}
        }
        for attempt in &facts.attempts {
            if self
                .targets
                .as_ref()
                .is_some_and(|targets| !targets.contains(&attempt.deployment))
                || !attempt
                    .target_protocol
                    .is_some_and(|p| self.policy.permits(self.protocol, p))
            {
                return false;
            }
            let capture = self.captures.remove(&attempt.attempt_id);
            match &attempt.source_evidence {
                Some(bound) if self.opted_in => {
                    let capture = capture.unwrap_or_default();
                    if capture.bytes != bound.byte_count
                        || hex::encode(capture.hash.finalize()) != bound.sha256
                    {
                        return false;
                    }
                }
                Some(_) => return false,
                None if self.opted_in || capture.is_some() => return false,
                None => {}
            }
        }
        self.captures.is_empty()
    }
}

fn same_failure(stored: Option<&Diagnostic>, terminal: &Diagnostic) -> bool {
    stored.is_some_and(|stored| {
        stored.stage == terminal.stage
            && stored.code == terminal.code
            && stored.attempt_id == terminal.attempt_id
            && stored.upstream_status == terminal.upstream_status
    })
}
