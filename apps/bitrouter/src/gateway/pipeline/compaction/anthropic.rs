//! Host-owned Anthropic compaction controls. Native blocks are carried inside
//! authenticated BitRouter capsules; they never arrive as caller-authored IR.
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Dispatch, Evidence};
use crate::gateway::error::{BitrouterError, Result};

pub(crate) const ITEM: &str = "bitrouter_native_compaction";
pub(crate) const BETA: &str = "compact-2026-01-12,compact-2026-09-04";

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum Kind {
    OnDemand,
    Threshold,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Memory {
    pub kind: Kind,
    pub block: Value,
    pub trigger: Option<u64>,
}

impl Memory {
    pub fn item(&self) -> Value {
        json!({"type":ITEM,"role":"assistant","native":self})
    }
    pub fn from_history(history: &[Value]) -> Result<Option<Self>> {
        let mut memory = None;
        for item in history.iter().filter(|item| item["type"] == ITEM) {
            if memory.is_some() {
                return Err(bad("duplicate native compaction memory"));
            }
            let value: Self = serde_json::from_value(item["native"].clone())
                .map_err(|_| bad("invalid native compaction memory"))?;
            value.validate()?;
            memory = Some(value);
        }
        Ok(memory)
    }
    fn validate(&self) -> Result<()> {
        if self.block["type"] != "compaction"
            || self
                .block
                .get("encrypted_content")
                .is_some_and(|value| !value.is_null() && !value.is_string())
            || !self.block["content"]
                .as_str()
                .is_some_and(|text| !text.trim().is_empty())
            || self.kind == Kind::OnDemand
                && !self.block["signature"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
            || self.kind == Kind::Threshold
                && (self
                    .block
                    .get("signature")
                    .is_some_and(|value| !value.is_null())
                    || !self.trigger.is_some_and(|n| n >= 50_000))
        {
            return Err(bad("invalid native compaction memory"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Action {
    #[default]
    Task,
    OnDemand,
    Threshold(u64),
}

#[derive(Clone, Default)]
pub(crate) struct Call {
    pub action: Action,
    pub memory: Option<Memory>,
    mid_instructions: bool,
}

impl Call {
    pub fn take(action: Action, request: &mut Value) -> Result<Self> {
        let mid_instructions = request["input"].as_array().is_some_and(|input| {
            input
                .iter()
                .any(|item| matches!(item["role"].as_str(), Some("system" | "developer")))
        });
        let memory = match request["input"].as_array_mut() {
            Some(input) => {
                let memory = Memory::from_history(input)?;
                input.retain(|item| item["type"] != ITEM);
                memory
            }
            None => None,
        };
        Ok(Self {
            action,
            memory,
            mid_instructions,
        })
    }

    pub fn render(&self, body: &mut Value) -> Result<()> {
        if self.mid_instructions
            || body.get("context_management").is_some()
            || body.get("compaction").is_some()
            || unsupported(body)
        {
            return Err(bad("compaction native Messages profile is not qualified"));
        }
        let effort = body["output_config"].get("effort").cloned();
        if effort.as_ref().is_some_and(|value| value != "none")
            || body
                .get("thinking")
                .is_some_and(|value| value["type"] != "disabled")
        {
            return Err(bad("compaction_unsupported_reasoning"));
        }
        if let Some(config) = body.get_mut("output_config").and_then(Value::as_object_mut) {
            config.remove("effort");
            if self.action == Action::OnDemand {
                config.remove("format");
            }
            if config.is_empty() {
                body.as_object_mut().map(|o| o.remove("output_config"));
            }
        }
        body["thinking"] = json!({"type":"disabled"});
        if let Some(memory) = &self.memory {
            let block =
                if memory.kind == Kind::Threshold && !matches!(self.action, Action::Threshold(_)) {
                    // A new on-demand summary can consume the readable old summary
                    // as historical data. It is not relabeled as a signed block.
                    json!({"type":"text","text":memory.block["content"]})
                } else {
                    memory.block.clone()
                };
            body["messages"]
                .as_array_mut()
                .ok_or_else(|| bad("invalid native messages"))?
                .insert(0, json!({"role":"assistant","content":[block]}));
        }
        match self.action {
            Action::OnDemand => {
                body["compaction"] = json!({"type":"summarize"});
                if let Some(o) = body.as_object_mut() {
                    o.remove("stop_sequences");
                    o.remove("tool_choice");
                }
            }
            Action::Threshold(trigger) => self.threshold(body, trigger)?,
            Action::Task => {}
        }
        Ok(())
    }

    fn threshold(&self, body: &mut Value, trigger: u64) -> Result<()> {
        if trigger < 50_000
            || self
                .memory
                .as_ref()
                .is_some_and(|m| m.kind == Kind::OnDemand)
        {
            return Err(bad("compaction_native_threshold_incompatible"));
        }
        // Pause so the orchestrator can atomically install the memory and
        // reinsert protected/recent turns before starting the task sampling.
        body["context_management"] = json!({"edits":[{"type":"compact_20260112",
            "trigger":{"type":"input_tokens","value":trigger},"pause_after_compaction":true}]});
        Ok(())
    }
}

fn unsupported(value: &Value) -> bool {
    match value {
        Value::Array(values) => values.iter().any(unsupported),
        Value::Object(fields) => {
            fields.contains_key("cache_control")
                || fields.contains_key("container")
                || fields.contains_key("mcp_servers")
                || fields.contains_key("thread")
                || fields.contains_key("task_budget")
                || fields
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| {
                        matches!(
                            kind,
                            "image"
                                | "document"
                                | "thinking"
                                | "redacted_thinking"
                                | "tool_addition"
                                | "container_upload"
                        )
                    })
                || fields
                    .get("tools")
                    .and_then(Value::as_array)
                    .is_some_and(|tools| tools.iter().any(|tool| tool.get("type").is_some()))
                || fields.iter().any(|(key, value)| {
                    // Function schemas and argument objects are application
                    // data, not provider request options or content blocks.
                    !matches!(key.as_str(), "input_schema" | "schema" | "input")
                        && unsupported(value)
                })
        }
        _ => false,
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Reply {
    pub blocks: Vec<Value>,
    pub stop_reason: String,
    pub unsupported_content: bool,
}

impl Reply {
    pub fn memory(&self, kind: Kind, trigger: Option<u64>) -> Result<Memory> {
        if self.stop_reason != "compaction" || self.blocks.len() != 1 || self.unsupported_content {
            return Err(bad("compaction_summary_incomplete"));
        }
        let memory = Memory {
            kind,
            block: self.blocks[0].clone(),
            trigger,
        };
        memory.validate()?;
        Ok(memory)
    }
}

pub(crate) fn observe(control: &Dispatch, status: u16, body: &Value) -> Result<()> {
    control.record(|evidence| observe_evidence(evidence, status, body))
}

fn observe_evidence(evidence: &mut Evidence, status: u16, body: &Value) {
    evidence.status = Some(status);
    let content = body["content"].as_array();
    let reason = body["stop_reason"].as_str();
    evidence.terminal |= status == 200
        && body["type"] == "message"
        && body["role"] == "assistant"
        && body["id"].as_str().is_some_and(|s| !s.is_empty())
        && content.is_some()
        && matches!(
            reason,
            Some(
                "compaction"
                    | "end_turn"
                    | "tool_use"
                    | "stop_sequence"
                    | "max_tokens"
                    | "refusal"
                    | "pause_turn"
            )
        );
    evidence.usage = normalized_usage(body);
    evidence.native_usage = body.get("usage").cloned();
    if let (Some(content), Some(reason)) = (content, reason) {
        evidence.native = Some(Reply {
            blocks: content
                .iter()
                .filter(|item| item["type"] == "compaction")
                .cloned()
                .collect(),
            stop_reason: reason.into(),
            unsupported_content: reason == "compaction" && content.len() != 1
                || content.iter().any(|item| {
                    !matches!(
                        item["type"].as_str(),
                        Some("text" | "tool_use" | "compaction")
                    )
                }),
        });
    }
}

fn normalized_usage(body: &Value) -> Option<Value> {
    use bitrouter_ai::conversion::protocol::{OutboundAdapter, messages::MessagesAdapter};
    let raw = &body["usage"];
    let task_only = body["stop_reason"] != "compaction"
        && !body["content"]
            .as_array()?
            .iter()
            .any(|block| block["type"] == "compaction");
    let snapshots = match raw.get("iterations") {
        Some(Value::Array(iterations)) if !iterations.is_empty() => {
            iterations.iter().collect::<Vec<_>>()
        }
        None if task_only => vec![raw],
        _ => return None,
    };
    if snapshots.iter().any(|iteration| {
        [
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
        ]
        .iter()
        .any(|field| !iteration[*field].is_u64())
    }) {
        return None;
    }
    let usage = MessagesAdapter.parse_response(body.clone()).ok()?.usage?;
    let total = usage.prompt_tokens.checked_add(usage.completion_tokens)?;
    Some(
        json!({"input_tokens":usage.prompt_tokens,"output_tokens":usage.completion_tokens,"total_tokens":total,
        "input_tokens_details":{"cached_tokens":usage.cache_read_tokens,"cache_write_tokens":usage.cache_write_tokens},
        // This host profile disables thinking on the actual bound request.
        "output_tokens_details":{"reasoning_tokens":0}}),
    )
}

#[derive(Default)]
pub(crate) struct Stream {
    message: Option<Value>,
    blocks: BTreeMap<u64, Value>,
    open: BTreeSet<u64>,
    invalid: bool,
    ended: bool,
    terminal_delta: bool,
}

impl Dispatch {
    pub(crate) fn observe_messages_event(&self, event: &Value) -> Result<()> {
        self.record(|evidence| {
            let stream = &mut evidence.native_stream;
            if event["type"] == "ping" {
                return;
            }
            if stream.invalid || stream.ended {
                stream.invalid = true;
                evidence.terminal = false;
                return;
            }
            match event["type"].as_str() {
                Some("message_start") if stream.message.is_none() => {
                    stream.message = Some(event["message"].clone())
                }
                Some("content_block_start")
                    if stream.message.is_some() && !stream.terminal_delta =>
                {
                    if let Some(index) = event["index"].as_u64()
                        && index == stream.blocks.len() as u64
                        && stream.open.is_empty()
                        && event["content_block"].is_object()
                    {
                        stream.open.insert(index);
                        stream.blocks.insert(index, event["content_block"].clone());
                    } else {
                        stream.invalid = true;
                    }
                }
                Some("content_block_delta") if !stream.terminal_delta => {
                    if let Some(index) = event["index"].as_u64()
                        && stream.open.contains(&index)
                        && let Some(block) = stream.blocks.get_mut(&index)
                    {
                        match (block["type"].as_str(), event["delta"]["type"].as_str()) {
                            (Some("compaction"), Some("compaction_delta")) => {
                                // Unlike text_delta, this is the final summary
                                // snapshot. Preserve opaque metadata only when
                                // sent; explicit null clears it, omission does not.
                                if let Some(content) = event["delta"]
                                    .get("content")
                                    .filter(|value| value.is_null() || value.is_string())
                                {
                                    block["content"] = content.clone();
                                    if let Some(metadata) = event["delta"].get("encrypted_content")
                                    {
                                        if metadata.is_null() || metadata.is_string() {
                                            block["encrypted_content"] = metadata.clone();
                                        } else {
                                            stream.invalid = true;
                                        }
                                    }
                                } else {
                                    stream.invalid = true;
                                }
                            }
                            (Some("text"), Some("text_delta"))
                                if event["delta"]["text"].is_string() => {}
                            (Some("tool_use"), Some("input_json_delta"))
                                if event["delta"]["partial_json"].is_string() => {}
                            _ => stream.invalid = true,
                        }
                    } else {
                        stream.invalid = true;
                    }
                }
                Some("content_block_stop") => {
                    if !event["index"]
                        .as_u64()
                        .is_some_and(|index| stream.open.remove(&index))
                    {
                        stream.invalid = true;
                    }
                }
                Some("message_delta") if stream.open.is_empty() && !stream.terminal_delta => {
                    if let Some(message) = &mut stream.message {
                        if let Some(reason) = event["delta"]
                            .get("stop_reason")
                            .filter(|reason| reason.is_string())
                        {
                            message["stop_reason"] = reason.clone();
                            stream.terminal_delta = true;
                        } else {
                            stream.invalid = true;
                        }
                        if let Some(fields) = event["usage"].as_object() {
                            if !message["usage"].is_object() {
                                message["usage"] = json!({});
                            }
                            if let Some(usage) = message["usage"].as_object_mut() {
                                usage.extend(fields.clone());
                            }
                        }
                    } else {
                        stream.invalid = true;
                    }
                }
                Some("message_stop") if stream.open.is_empty() && stream.terminal_delta => {
                    stream.ended = true;
                    if let Some(mut message) = stream.message.take() {
                        message["content"] = json!(stream.blocks.values().collect::<Vec<_>>());
                        observe_evidence(evidence, 200, &message);
                    }
                }
                _ => stream.invalid = true,
            }
        })
    }
}

fn bad(message: &str) -> BitrouterError {
    BitrouterError::bad_request(message)
}

#[cfg(test)]
mod tests;
