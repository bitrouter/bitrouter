//! A whole conversation as one value, for a host that stores conversations
//! itself and to keep a journal short.

use std::sync::Arc;

use bitrouter_ai::types::{Message, Prompt, Tool, Usage};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};

use super::error::RuntimeError;
use super::record::{SPEC_VERSION, TurnId};
use super::state::LastTurn;

/// The largest checkpoint that is written or read.
const MAX_BYTES: usize = 32 * 1024 * 1024;

/// A conversation without an open turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkpoint {
    pub(super) spec_version: String,
    pub(super) runtime_version: String,
    pub(super) tool_schema_hash: String,
    pub(super) model: String,
    /// Shared with the engine, so that a long history is not copied just to be
    /// written.
    #[serde(serialize_with = "write_shared", deserialize_with = "read_shared")]
    pub(super) messages: Arc<Vec<Message>>,
    /// Accepted follow-ups that have not started, in order.
    pub(super) follow_ups: Vec<FollowUp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) last_turn: Option<Box<LastTurn>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) last_usage: Option<Box<Usage>>,
    pub(super) turn: u64,
    pub(super) seq: u64,
}

/// An accepted follow-up.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FollowUp {
    pub(super) turn_id: String,
    pub(super) messages: Vec<Message>,
}

impl Checkpoint {
    /// Write the checkpoint. Fails if [`from_bytes`](Self::from_bytes) would
    /// not read it: it takes the place of records that can be read.
    pub fn to_bytes(&self) -> Result<Vec<u8>, RuntimeError> {
        let data = serde_json::to_vec(self).map_err(|error| invalid(&error.to_string()))?;
        Self::from_bytes(&data)?;
        Ok(data)
    }

    /// Read a checkpoint. Fails if it is larger than 32 MiB or has another
    /// version of the format.
    pub fn from_bytes(data: &[u8]) -> Result<Self, RuntimeError> {
        if data.len() > MAX_BYTES {
            return Err(invalid("it is larger than 32 MiB"));
        }
        let checkpoint: Self =
            serde_json::from_slice(data).map_err(|error| invalid(&error.to_string()))?;
        if checkpoint.spec_version != SPEC_VERSION {
            return Err(invalid(&format!(
                "unsupported version {:?}",
                checkpoint.spec_version
            )));
        }
        for follow_up in &checkpoint.follow_ups {
            TurnId::new(follow_up.turn_id.as_str()).map_err(|error| invalid(&error.to_string()))?;
        }
        Ok(checkpoint)
    }

    /// How the engine that wrote the checkpoint differed from `current`.
    pub(super) fn differences(&self, current: &Metadata) -> Vec<MetadataDifference> {
        [
            (
                MetadataMember::RuntimeVersion,
                &self.runtime_version,
                &current.runtime_version,
            ),
            (
                MetadataMember::ToolSchemaHash,
                &self.tool_schema_hash,
                &current.tool_schema_hash,
            ),
            (MetadataMember::Model, &self.model, &current.model),
        ]
        .into_iter()
        .filter(|(_, stored, current)| stored != current)
        .map(|(member, stored, current)| MetadataDifference {
            member,
            stored: stored.clone(),
            current: current.clone(),
        })
        .collect()
    }
}

fn invalid(reason: &str) -> RuntimeError {
    RuntimeError::InvalidJournal(format!("checkpoint: {reason}"))
}

fn write_shared<S: Serializer>(
    messages: &Arc<Vec<Message>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    messages.as_ref().serialize(serializer)
}

fn read_shared<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Arc<Vec<Message>>, D::Error> {
    Vec::deserialize(deserializer).map(Arc::new)
}

/// What a checkpoint says about the engine that wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Metadata {
    pub(super) runtime_version: String,
    pub(super) tool_schema_hash: String,
    pub(super) model: String,
}

impl Metadata {
    /// Describe an engine with these settings.
    pub(super) fn of(settings: &Prompt) -> Result<Self, RuntimeError> {
        Ok(Self {
            runtime_version: env!("CARGO_PKG_VERSION").to_owned(),
            tool_schema_hash: tool_schema_hash(&settings.tools)?,
            model: settings.model.clone(),
        })
    }
}

/// Hash the declarations in the order of their names: the order in which a
/// host lists its tools does not change what they can do.
fn tool_schema_hash(tools: &[Tool]) -> Result<String, RuntimeError> {
    let mut sorted: Vec<&Tool> = tools.iter().collect();
    sorted.sort_by(|left, right| left.name().cmp(right.name()));
    let json = serde_json::to_vec(&sorted)
        .map_err(|error| RuntimeError::InvalidInput(format!("tool declarations: {error}")))?;
    Ok(hex::encode(Sha256::digest(json)))
}

/// A difference between the engine that wrote a checkpoint and the one that
/// reads it. The conversation is loaded all the same. Whether it may continue
/// is the host's decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataDifference {
    /// What differs.
    pub member: MetadataMember,
    /// The value in the checkpoint.
    pub stored: String,
    /// The value of this engine.
    pub current: String,
}

/// What a checkpoint records about the engine that wrote it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataMember {
    /// The version of the runtime.
    RuntimeVersion,
    /// The hash of the tool declarations.
    ToolSchemaHash,
    /// The requested model.
    Model,
}
