//! Anthropic message threads, kept by the gateway.
//!
//! A continued request names the previous reply and carries only new messages.
//! The gateway sends the whole conversation upstream without `thread`, so any
//! account, model and protocol can answer it.
//! <https://platform.claude.com/docs/en/build-with-claude/message-threads>

use std::sync::Arc;

use axum::Json;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use bitrouter_ai::types::ApiProtocol;
use chrono::TimeDelta;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::conversations::{self, Place, Store};
use super::{AppState, handle_input, parse_input};
use crate::continuation::ContinuationKeySource;
use crate::gateway::betas;
use crate::gateway::error::BitrouterError;

const BETA: &str = "message-threads-2026-08-12";
const RETENTION: TimeDelta = TimeDelta::hours(1);

pub(crate) struct Service(Arc<Store>);

/// What one request and its reply add to a conversation.
#[derive(Default, Serialize, Deserialize)]
struct Turn {
    /// Only the first turn has these two. Later turns cannot change them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    system: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tools: Option<Value>,
    messages: Vec<Value>,
}

pub(super) struct Recorder {
    place: Place,
    system: Option<Value>,
    tools: Option<Value>,
    messages: Vec<Value>,
}

enum Refusal {
    Request(BitrouterError),
    NotFound,
}

impl From<BitrouterError> for Refusal {
    fn from(error: BitrouterError) -> Self {
        Self::Request(error)
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        match self {
            Self::Request(error) => error.into_response(),
            // The official SDKs recognize the code and replay the conversation.
            Self::NotFound => (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {
                    "type": "not_found_error",
                    "message": "The thread was not found or has expired. Send the full conversation with `thread: {\"type\": \"create\"}`.",
                    "details": {"error_code": "thread_not_found"},
                }})),
            )
                .into_response(),
        }
    }
}

/// Whether the request asks for a thread. A null `thread` does not.
pub(super) fn requested(body: &Value) -> bool {
    body.get("thread").is_some_and(|thread| !thread.is_null())
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Thread {
    Create {},
    Continue { previous_message_id: String },
}

impl Service {
    pub(crate) fn new(
        db: sea_orm::DatabaseConnection,
        keys: ContinuationKeySource,
        local: bool,
    ) -> Arc<Self> {
        let store = Arc::new(Store::new(db, keys, local, RETENTION));
        store.prune();
        Arc::new(Self(store))
    }

    pub(super) async fn respond(
        &self,
        state: AppState,
        mut headers: HeaderMap,
        body: Value,
    ) -> Response {
        let (body, recorder) = match self.prepare(&headers, body).await {
            Ok(prepared) => prepared,
            Err(refusal) => return refusal.into_response(),
        };
        // The thread ends at the gateway.
        betas::take(&mut headers, |beta| beta == BETA);
        let input = parse_input(&ApiProtocol::Messages, body);
        handle_input(
            state,
            headers,
            ApiProtocol::Messages,
            input,
            Some(Arc::new(conversations::Recorder::Thread(recorder))),
        )
        .await
    }

    /// Turn a threaded request into the equivalent request without `thread`.
    async fn prepare(
        &self,
        headers: &HeaderMap,
        body: Value,
    ) -> Result<(Value, Recorder), Refusal> {
        let owner = self
            .0
            .owner(headers)
            .await?
            .ok_or_else(|| BitrouterError::Unauthorized("invalid API key".into()))?;
        let Value::Object(mut body) = body else {
            return Err(invalid("the request body must be an object"));
        };
        let thread = body.remove("thread").unwrap_or_default();
        let thread = serde_json::from_value(thread).map_err(|_| {
            invalid("`thread` must be {\"type\": \"create\"} or {\"type\": \"continue\", \"previous_message_id\": \"…\"}")
        })?;
        if body.get("resumption").is_some_and(|value| !value.is_null()) {
            return Err(BitrouterError::UpstreamBadRequest {
                error: json!({
                    "type": "invalid_request_error",
                    "message": "A thread cannot use `resumption`.",
                    "details": {
                        "error_code": "thread_unsupported_request",
                        "unsupported": ["resumption"],
                    },
                }),
            }
            .into());
        }
        let Some(Value::Array(messages)) = body.remove("messages") else {
            return Err(invalid("`messages` must be an array"));
        };

        let mut recorder = Recorder {
            place: self.0.start(owner.clone()),
            system: None,
            tools: None,
            messages: messages.clone(),
        };
        recorder.messages.iter_mut().for_each(remove_cache_control);
        let messages = match thread {
            Thread::Create {} => {
                recorder.system = body.get("system").cloned();
                recorder.tools = body.get("tools").cloned();
                messages
            }
            Thread::Continue {
                previous_message_id,
            } => {
                for field in ["system", "tools"] {
                    if body.contains_key(field) {
                        return Err(invalid(&format!(
                            "`{field}` is kept by the thread and cannot be sent again"
                        )));
                    }
                }
                if messages
                    .first()
                    .is_some_and(|message| message["role"] == "assistant")
                {
                    return Err(invalid(
                        "the thread already has its replies; `messages` must start with a new message",
                    ));
                }
                let (turns, place) = self
                    .0
                    .open::<Turn>(&owner, &previous_message_id)
                    .await
                    .ok_or(Refusal::NotFound)?;
                recorder.place = place;
                let mut whole = Vec::new();
                for turn in turns {
                    for (field, value) in [("system", turn.system), ("tools", turn.tools)] {
                        if let Some(value) = value {
                            body.insert(field.into(), value);
                        }
                    }
                    whole.extend(turn.messages);
                }
                whole.extend(messages);
                whole
            }
        };
        body.insert("messages".into(), messages.into());
        Ok((body.into(), recorder))
    }
}

fn invalid(message: &str) -> Refusal {
    BitrouterError::bad_request(message).into()
}

/// Cache markers belong to the request that sent them. Kept, they would exceed
/// the number that one request can have. The cached prefix does not depend on
/// them: <https://platform.claude.com/docs/en/build-with-claude/prompt-caching>
fn remove_cache_control(message: &mut Value) {
    let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    for block in blocks {
        if let Some(block) = block.as_object_mut() {
            block.remove("cache_control");
        }
        // Tool results contain blocks of their own.
        remove_cache_control(block);
    }
}

impl Recorder {
    /// Store the conversation including a complete reply.
    pub(super) async fn save(&self, reply: &Value) {
        let (Some(id), Some(content)) = (reply["id"].as_str(), reply["content"].as_array()) else {
            return;
        };
        let last = content.last().and_then(|block| block["type"].as_str());
        match reply["stop_reason"].as_str() {
            Some("refusal") => return,
            // The tool call was cut off, so no result can follow it.
            Some("max_tokens") if last.is_some_and(|kind| kind.ends_with("tool_use")) => return,
            _ => {}
        }
        let mut turn = Turn {
            system: self.system.clone(),
            tools: self.tools.clone(),
            messages: self.messages.clone(),
        };
        if !content.is_empty() {
            turn.messages
                .push(json!({"role": "assistant", "content": content}));
        }
        self.place.save(id, &turn).await;
    }
}

/// The message that a client assembles from a stream.
/// <https://platform.claude.com/docs/en/build-with-claude/streaming>
#[derive(Default)]
pub(super) struct StreamedReply {
    pub(super) message: Value,
    tool_input: String,
}

impl StreamedReply {
    /// Apply one event. `Some(true)` is the end of the message, and `None` an
    /// event that this version cannot apply.
    pub(super) fn apply(&mut self, data: &str) -> Option<bool> {
        let mut event: Value = serde_json::from_str(data).ok()?;
        match event["type"].as_str()? {
            "message_start" => self.message = event["message"].take(),
            "content_block_start" => {
                let blocks = self.message["content"].as_array_mut()?;
                blocks.push(event["content_block"].take());
                self.tool_input.clear();
            }
            "content_block_delta" => {
                let index = usize::try_from(event["index"].as_u64()?).ok()?;
                let block = self.message["content"].get_mut(index)?.as_object_mut()?;
                let mut delta = event["delta"].take();
                let kind = delta["type"].as_str()?.to_owned();
                match kind.as_str() {
                    "text_delta" => append(
                        block.entry("text").or_insert_with(|| "".into()),
                        &delta["text"],
                    )?,
                    "thinking_delta" => {
                        append(
                            block.entry("thinking").or_insert_with(|| "".into()),
                            &delta["thinking"],
                        )?;
                    }
                    "signature_delta" => {
                        block.insert("signature".into(), delta["signature"].take());
                    }
                    "citations_delta" => {
                        let citation = delta["citation"].take();
                        match block.entry("citations").or_insert(Value::Null) {
                            Value::Array(citations) => citations.push(citation),
                            citations => *citations = vec![citation].into(),
                        }
                    }
                    "input_json_delta" => self.tool_input.push_str(delta["partial_json"].as_str()?),
                    "compaction_delta" => {
                        for field in ["content", "encrypted_content"] {
                            if let Some(value) = delta.get_mut(field) {
                                block.insert(field.into(), value.take());
                            }
                        }
                    }
                    _ => return None,
                }
            }
            "content_block_stop" if !self.tool_input.is_empty() => {
                let index = usize::try_from(event["index"].as_u64()?).ok()?;
                let block = self.message["content"].get_mut(index)?.as_object_mut()?;
                let input = serde_json::from_str(&self.tool_input).ok()?;
                block.insert("input".into(), input);
                self.tool_input.clear();
            }
            "message_delta" => {
                self.message["stop_reason"] = event["delta"]["stop_reason"].take();
            }
            "message_stop" => return Some(true),
            _ => {}
        }
        Some(false)
    }
}

fn append(text: &mut Value, more: &Value) -> Option<()> {
    let Value::String(text) = text else {
        return None;
    };
    text.push_str(more.as_str()?);
    Some(())
}

#[cfg(test)]
mod tests;
