//! Responses that the gateway continues with `previous_response_id`.
//!
//! A provider can continue only what it generated itself, and a response with
//! MCP has calls that the gateway made. So the gateway keeps such a
//! conversation and sends all of it upstream, where any account, model and
//! protocol can answer it. Every other response stays with its provider.
//! See `specs/behavior/gateway/request-mcp.md`.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use bitrouter_ai::conversion::admission::encrypted_content;
use bitrouter_ai::conversion::protocol::responses::has_inline_reasoning;
use bitrouter_ai::types::ApiProtocol;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::conversations::{self, Place, Store};
use super::{AppState, handle_input, parse_input};
use crate::gateway::error::Result;
use crate::gateway::pipeline::executor::reasoning::{Origin, Origins};

const PREVIOUS: &str = "previous_response_id";

pub(crate) struct Service(pub(crate) Store);

/// What one request and its response add to a conversation.
#[derive(Serialize, Deserialize)]
struct Turn {
    /// The provider's response that the conversation goes on from. Only the
    /// first turn can have one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after: Option<String>,
    items: Vec<Value>,
    /// Who can read the encrypted reasoning at a position in `items`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    reasoning: BTreeMap<usize, Origin>,
}

pub(super) struct Recorder {
    /// `None` for a request that must not be stored.
    place: Option<Place>,
    after: Option<String>,
    input: Vec<Value>,
    pub(super) origins: Arc<Origins>,
}

impl Service {
    pub(super) async fn respond(
        &self,
        state: AppState,
        headers: HeaderMap,
        mut body: Value,
    ) -> Response {
        let mut recorder = None;
        if let Some(body) = body.as_object_mut() {
            let origins = Arc::default();
            let kept = match self.resume(&headers, body, &origins).await {
                Ok(None) => self.start(&headers, body, &origins).await,
                resumed => resumed,
            };
            recorder = match kept {
                Ok(recorder) => recorder,
                Err(error) => return error.into_response(),
            };
        }
        let input = parse_input(&ApiProtocol::Responses, body);
        handle_input(
            state,
            headers,
            ApiProtocol::Responses,
            input,
            recorder.map(|recorder| Arc::new(conversations::Recorder::Response(recorder))),
        )
        .await
    }

    /// Put a stored conversation in the place of the id that names it.
    pub(super) async fn resume(
        &self,
        headers: &HeaderMap,
        body: &mut Map<String, Value>,
        origins: &Arc<Origins>,
    ) -> Result<Option<Recorder>> {
        let (Some(id), Some(input), false) = (
            body.get(PREVIOUS).and_then(Value::as_str),
            input_of(body),
            in_conversation(body),
        ) else {
            return Ok(None);
        };
        // The pipeline refuses a credential that is not valid.
        let Some(owner) = self.0.owner(headers).await? else {
            return Ok(None);
        };
        let Some((turns, place)) = self.0.open::<Turn>(&owner, id).await else {
            return Ok(None);
        };
        body.remove(PREVIOUS);
        let mut items = Vec::new();
        for turn in turns {
            if let Some(after) = turn.after {
                body.insert(PREVIOUS.into(), after.into());
            }
            for (index, origin) in turn.reasoning {
                if let Some(encrypted) = turn.items.get(index).and_then(encrypted_content) {
                    origins.insert(encrypted, origin);
                }
            }
            items.extend(turn.items);
        }
        items.extend(input.iter().cloned());
        body.insert("input".into(), items.into());
        Ok(Some(Recorder {
            place: is_stored(body).then_some(place),
            after: None,
            input,
            origins: Arc::clone(origins),
        }))
    }

    /// Keep the conversation that a request with MCP starts.
    pub(super) async fn start(
        &self,
        headers: &HeaderMap,
        body: &Map<String, Value>,
        origins: &Arc<Origins>,
    ) -> Result<Option<Recorder>> {
        if !is_stored(body) || in_conversation(body) || !has_mcp(body) {
            return Ok(None);
        }
        let Some(input) = input_of(body) else {
            return Ok(None);
        };
        let Some(owner) = self.0.owner(headers).await? else {
            return Ok(None);
        };
        Ok(Some(Recorder {
            place: Some(self.0.start(owner)),
            after: body
                .get(PREVIOUS)
                .and_then(Value::as_str)
                .map(str::to_owned),
            input,
            origins: Arc::clone(origins),
        }))
    }
}

/// A provider's own conversation object has its context already.
fn in_conversation(body: &Map<String, Value>) -> bool {
    body.get("conversation")
        .is_some_and(|value| !value.is_null())
}

pub(super) fn is_stored(body: &Map<String, Value>) -> bool {
    body.get("store") != Some(&Value::Bool(false))
}

fn has_mcp(body: &Map<String, Value>) -> bool {
    ["tools", "input"].iter().any(|field| {
        body.get(*field)
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items.iter().any(|item| {
                    item["type"]
                        .as_str()
                        .is_some_and(|kind| kind == "mcp" || kind.starts_with("mcp_"))
                })
            })
    })
}

/// The input as a list. The protocol parser reports a malformed one.
fn input_of(body: &Map<String, Value>) -> Option<Vec<Value>> {
    match body.get("input") {
        Some(Value::Array(items)) => Some(items.clone()),
        Some(Value::String(text)) => Some(vec![
            json!({"type": "message", "role": "user", "content": text}),
        ]),
        None | Some(Value::Null) => Some(Vec::new()),
        Some(_) => None,
    }
}

/// The response in a stream event, if the event is the end of a response that
/// can be continued.
pub(super) fn completed(event: Option<&str>, data: &str) -> serde_json::Result<Option<Value>> {
    if !matches!(event, Some("response.completed" | "response.incomplete")) {
        return Ok(None);
    }
    let mut event: Value = serde_json::from_str(data)?;
    Ok(Some(event["response"].take()))
}

impl Recorder {
    pub(super) async fn save(&self, reply: &Value) {
        if let (Some(id), Some("completed" | "incomplete"), Some(output)) = (
            reply["id"].as_str(),
            reply["status"].as_str(),
            reply["output"].as_array(),
        ) {
            self.save_turn(id, output).await;
        }
    }

    pub(super) async fn save_turn(&self, id: &str, output: &[Value]) {
        let Some(place) = &self.place else {
            return;
        };
        let mut turn = Turn {
            after: self.after.clone(),
            items: Vec::new(),
            reasoning: BTreeMap::new(),
        };
        for item in self.input.iter().chain(output) {
            if item["type"] == "reasoning" {
                let origin = encrypted_content(item).and_then(|text| self.origins.get(text));
                match origin {
                    Some(origin) => {
                        turn.reasoning.insert(turn.items.len(), origin);
                    }
                    None if has_inline_reasoning(item) => {}
                    // No provider would accept it again.
                    None => continue,
                }
            }
            turn.items.push(item.clone());
        }
        place.save(id, &turn).await;
    }
}
