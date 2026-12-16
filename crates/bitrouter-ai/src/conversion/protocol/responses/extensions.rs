//! Bounded native Responses extensions. These are ordered protocol data, not
//! instructions for a local clock, scheduler, tool executor or deadline manager.

use super::{invalid_responses_tool, tool_index};
use crate::conversion::error::Result;
use crate::types::{FinishReason, StreamPart};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};

pub(super) fn is_item(kind: &str) -> bool {
    matches!(
        kind,
        "reasoning_deadline"
            | "current_time_reminder"
            | "clock_call"
            | "clock_call_output"
            | "configuration_update"
    )
}

fn valid_identity(item: &Value) -> bool {
    item.get("id")
        .is_none_or(|id| id.is_null() || id.as_str().is_some_and(|id| !id.is_empty()))
}

/// Validate structural fields only. Provider-specific configuration values,
/// timestamp semantics and additional extension fields remain the upstream's job.
pub(super) fn validate(item: &Value, output: bool) -> Result<()> {
    let string = |key: &str| item.get(key).and_then(Value::as_str).is_some();
    let nonempty = |key: &str| {
        item.get(key)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
    };
    let valid = match item["type"].as_str() {
        Some("reasoning_deadline") => nonempty("deadline") && nonempty("reason"),
        Some("current_time_reminder") => nonempty("current_time"),
        Some("clock_call") => nonempty("call_id"),
        Some("clock_call_output") => nonempty("call_id") && string("output"),
        Some("configuration_update") => {
            !output
                && item["reasoning"].is_object()
                && item.as_object().is_some_and(|fields| {
                    fields
                        .keys()
                        .all(|key| matches!(key.as_str(), "type" | "reasoning"))
                })
        }
        _ => false,
    };
    if !valid || !valid_identity(item) {
        return Err(invalid_responses_tool(
            "invalid native Responses extension item",
        ));
    }
    Ok(())
}

pub(super) fn incomplete_details(body: &Value) -> Result<Option<Value>> {
    let Some(details) = body.get("incomplete_details") else {
        return Ok(None);
    };
    validate_incomplete_details(details)?;
    if !details.is_null() && body["status"] != "incomplete" {
        return Err(invalid_responses_tool(
            "Responses incomplete details contradict the source status",
        ));
    }
    Ok(Some(details.clone()))
}

pub(super) fn validate_incomplete_details(details: &Value) -> Result<()> {
    if !details.is_null()
        && (!details.is_object()
            || details
                .get("reason")
                .is_some_and(|reason| !reason.is_null() && !reason.is_string()))
    {
        return Err(invalid_responses_tool(
            "invalid Responses incomplete details",
        ));
    }
    Ok(())
}

/// Ordinary length/content-filter finishes have equivalent foreign-wire forms.
/// Additional fields and other reasons still require their native form.
pub(crate) fn foreign_details(details: &Value) -> bool {
    !details.is_null()
        && !(details.as_object().is_some_and(|fields| fields.len() == 1)
            && matches!(
                details["reason"].as_str(),
                Some("max_output_tokens" | "content_filter")
            ))
}

pub(super) fn details_match_finish(details: &Value, finish: Option<&FinishReason>) -> bool {
    details.is_null()
        || match finish {
            None => true,
            Some(FinishReason::Length) => details["reason"] != "content_filter",
            Some(FinishReason::ContentFilter) => details["reason"] == "content_filter",
            _ => false,
        }
}

pub(super) fn same_incomplete_finish(
    recorded: Option<&Value>,
    finish: Option<&FinishReason>,
) -> bool {
    matches!(
        (recorded.and_then(Value::as_str), finish),
        (Some("length"), Some(FinishReason::Length))
            | (Some("content_filter"), Some(FinishReason::ContentFilter))
    )
}

#[derive(Default)]
struct TextLane {
    digest: Sha256,
    started: bool,
    closed: bool,
}

impl TextLane {
    fn matches(&self, text: &str) -> bool {
        self.digest.clone().finalize() == Sha256::digest(text.as_bytes())
    }

    fn delta(&mut self, text: &str) -> bool {
        if self.closed {
            return false;
        }
        self.started = true;
        self.digest.update(text.as_bytes());
        true
    }

    fn open_part(&mut self, text: &str) -> bool {
        if self.started || self.closed || !text.is_empty() {
            return false;
        }
        self.started = true;
        true
    }

    fn close(&mut self, text: &str) -> bool {
        if !self.matches(text) {
            return false;
        }
        // Text-done and part-done can both close the same lane. Neither may
        // permit later deltas or restore text omitted from earlier events.
        self.started = true;
        self.closed = true;
        true
    }
}

#[derive(Default)]
struct VisibleText {
    text: TextLane,
    summary: TextLane,
}

fn empty_collection(value: Option<&Value>) -> bool {
    value.is_none_or(|value| value.is_null() || value.as_array().is_some_and(Vec::is_empty))
}

fn plain_part<'a>(part: &'a Value, kind: &str) -> Option<&'a str> {
    let fields = part.as_object()?;
    (part["type"] == kind
        && fields
            .keys()
            .all(|key| matches!(key.as_str(), "type" | "text" | "annotations" | "logprobs"))
        && empty_collection(part.get("annotations"))
        && empty_collection(part.get("logprobs")))
    .then(|| part["text"].as_str())
    .flatten()
}

fn lane_text<'a>(value: Option<&'a Value>, kind: &str) -> Option<&'a str> {
    match value {
        None | Some(Value::Null) => Some(""),
        Some(value) => match value.as_array()?.as_slice() {
            [] => Some(""),
            [part] => plain_part(part, kind),
            _ => None,
        },
    }
}

fn plain_message_metadata(item: &Value) -> bool {
    item.as_object().is_some_and(|fields| {
        fields.keys().all(|key| {
            matches!(
                key.as_str(),
                "type" | "id" | "role" | "content" | "status" | "phase"
            )
        })
    }) && item.get("phase").is_none_or(Value::is_null)
}

impl VisibleText {
    fn matches_snapshot(&self, item: &Value) -> bool {
        let lanes = match item["type"].as_str() {
            Some("message")
                if plain_message_metadata(item)
                    && item["role"] == "assistant"
                    && item
                        .get("status")
                        .is_none_or(|status| status.is_null() || status == "completed") =>
            {
                let Some([part]) = item["content"].as_array().map(Vec::as_slice) else {
                    return false;
                };
                plain_part(part, "output_text").map(|text| (text, ""))
            }
            Some("reasoning")
                if ["summary", "content", "encrypted_content"]
                    .iter()
                    .any(|field| item.get(field).is_some()) =>
            {
                lane_text(item.get("content"), "reasoning_text")
                    .zip(lane_text(item.get("summary"), "summary_text"))
            }
            _ => None,
        };
        lanes
            .is_some_and(|(text, summary)| self.text.matches(text) && self.summary.matches(summary))
    }
}

fn item_digest(item: &Value) -> Result<[u8; 32]> {
    let mut item = item.clone();
    item.sort_all_objects();
    serde_json::to_vec(&item)
        .map(|bytes| Sha256::digest(bytes).into())
        .map_err(|_| invalid_responses_tool("invalid Responses item snapshot"))
}

#[derive(Default)]
pub(super) struct StreamItems {
    items: BTreeMap<u64, Item>,
    // Record every source slot, including non-extension kinds. Checking only the
    // extensions allows a native item to overwrite a streamed message's slot.
    openings: Vec<OutputSlot>,
    ids: HashSet<String>,
    invalid_projection: bool,
}

struct OutputSlot {
    kind: String,
    id: Option<Value>,
    closed: bool,
    visible: Option<Box<VisibleText>>,
    completed: Option<[u8; 32]>,
}

struct Item {
    opening: Value,
    completed: Option<Value>,
}

impl StreamItems {
    /// Legacy non-extension streams keep their existing admission. Once an
    /// extension is present, every preceding/following item must have an ordered,
    /// uniquely owned slot with a supported canonical stream representation.
    pub(super) fn observe_opening(&mut self, event: &Value) -> Result<()> {
        let item = &event["item"];
        let kind = item["type"].as_str().unwrap_or_default();
        let index = event.get("output_index").and_then(Value::as_u64);
        self.invalid_projection |= index != Some(self.openings.len() as u64)
            || !valid_identity(item)
            || !(is_item(kind)
                || matches!(
                    kind,
                    "message"
                        | "reasoning"
                        | "function_call"
                        | "custom_tool_call"
                        | "tool_search_call"
                        | "tool_search_output"
                ));
        let client_call = |kind: &str| matches!(kind, "function_call" | "custom_tool_call");
        self.invalid_projection |= self
            .openings
            .iter()
            .any(|slot| !slot.closed && !(client_call(kind) && client_call(&slot.kind)));
        if kind == "message" {
            self.invalid_projection |= !plain_message_metadata(item)
                || item.get("role").is_some_and(|role| role != "assistant")
                || !empty_collection(item.get("content"));
        }
        if let Some(id) = item["id"].as_str() {
            self.invalid_projection |= !self.ids.insert(id.to_owned());
        }
        self.openings.push(OutputSlot {
            kind: kind.to_owned(),
            id: item.get("id").cloned(),
            closed: false,
            visible: matches!(kind, "message" | "reasoning")
                .then(|| Box::new(VisibleText::default())),
            completed: None,
        });
        if self.invalid_projection && (is_item(kind) || !self.items.is_empty()) {
            return Err(invalid_responses_tool(
                "native Responses source slots or content are unrepresentable",
            ));
        }
        Ok(())
    }

    pub(super) fn observe_completion(&mut self, event: &Value) -> Result<()> {
        let item = &event["item"];
        let digest = item_digest(item)?;
        let index = event["output_index"]
            .as_u64()
            .and_then(|index| usize::try_from(index).ok());
        let matches = index
            .and_then(|index| self.openings.get_mut(index))
            .is_some_and(|slot| {
                let matches = !slot.closed
                    && item["type"].as_str() == Some(slot.kind.as_str())
                    && item.get("id") == slot.id.as_ref()
                    && slot
                        .visible
                        .as_deref()
                        .is_none_or(|visible| visible.matches_snapshot(item));
                slot.closed = true;
                slot.completed = Some(digest);
                matches
            });
        self.invalid_projection |= !matches;
        if self.invalid_projection
            && (!self.items.is_empty() || item["type"].as_str().is_some_and(is_item))
        {
            return Err(invalid_responses_tool(
                "native output completion changed its slot identity",
            ));
        }
        Ok(())
    }

    pub(super) fn unrepresented(&mut self) -> Result<()> {
        self.invalid_projection = true;
        self.require_representable()
    }

    fn require_representable(&self) -> Result<()> {
        if self.invalid_projection && !self.items.is_empty() {
            return Err(invalid_responses_tool(
                "unrepresentable native Responses stream content",
            ));
        }
        Ok(())
    }

    fn owner(&mut self, event: &Value) -> Option<&mut OutputSlot> {
        let index = usize::try_from(event["output_index"].as_u64()?).ok()?;
        let slot = self.openings.get_mut(index)?;
        let identity = match slot.id.as_ref().and_then(Value::as_str) {
            Some(id) => event["item_id"].as_str() == Some(id),
            None => event.get("item_id").is_none_or(Value::is_null),
        };
        (identity
            && !slot.closed
            && ["content_index", "summary_index"]
                .iter()
                .all(|key| event.get(key).is_none_or(|value| value.as_u64() == Some(0))))
        .then_some(slot)
    }

    fn observe_text(&mut self, event: &Value, kind: &str, summary: bool, delta: bool) {
        let valid = self.owner(event).is_some_and(|slot| {
            if slot.kind != kind {
                return false;
            }
            let Some(visible) = slot.visible.as_deref_mut() else {
                return false;
            };
            let Some(text) = event[if delta { "delta" } else { "text" }].as_str() else {
                return false;
            };
            let observed = if summary {
                &mut visible.summary
            } else {
                &mut visible.text
            };
            if delta {
                observed.delta(text)
            } else {
                observed.close(text)
            }
        });
        self.invalid_projection |= !valid;
    }

    fn observe_part(&mut self, event: &Value, summary: bool, done: bool) {
        let valid = self.owner(event).is_some_and(|slot| {
            let kind = match (slot.kind.as_str(), summary) {
                ("message", false) => "output_text",
                ("reasoning", false) => "reasoning_text",
                ("reasoning", true) => "summary_text",
                _ => return false,
            };
            let Some(text) = plain_part(&event["part"], kind) else {
                return false;
            };
            let Some(visible) = slot.visible.as_deref_mut() else {
                return false;
            };
            let observed = if summary {
                &mut visible.summary
            } else {
                &mut visible.text
            };
            if done {
                observed.close(text)
            } else {
                observed.open_part(text)
            }
        });
        self.invalid_projection |= !valid;
    }

    /// Remember unsupported emissions even before the first extension. A later
    /// clock item must not retroactively legitimize an orphan or lost boundary.
    pub(super) fn observe_event(&mut self, kind: &str, event: &Value) -> Result<()> {
        match kind {
            "response.output_text.delta" => self.observe_text(event, "message", false, true),
            "response.output_text.done" => self.observe_text(event, "message", false, false),
            "response.reasoning_text.delta" => self.observe_text(event, "reasoning", false, true),
            "response.reasoning_text.done" => self.observe_text(event, "reasoning", false, false),
            "response.reasoning_summary_text.delta" => {
                self.observe_text(event, "reasoning", true, true)
            }
            "response.reasoning_summary_text.done" => {
                self.observe_text(event, "reasoning", true, false)
            }
            "response.content_part.added" => self.observe_part(event, false, false),
            "response.content_part.done" => self.observe_part(event, false, true),
            "response.reasoning_summary_part.added" => self.observe_part(event, true, false),
            "response.reasoning_summary_part.done" => self.observe_part(event, true, true),
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                let valid = self
                    .owner(event)
                    .is_some_and(|slot| slot.kind == "function_call");
                self.invalid_projection |= !valid;
            }
            "response.custom_tool_call_input.delta" | "response.custom_tool_call_input.done" => {
                let valid = self
                    .owner(event)
                    .is_some_and(|slot| slot.kind == "custom_tool_call");
                self.invalid_projection |= !valid;
            }
            "response.output_item.added" | "response.output_item.done" => {
                self.invalid_projection |=
                    !event["item"].is_object() || event["output_index"].as_u64().is_none();
            }
            "response.created"
            | "response.in_progress"
            | "response.queued"
            | "response.completed"
            | "response.incomplete"
            | "response.failed"
            | "error"
            | "keepalive" => {}
            _ => self.invalid_projection = true,
        }
        self.require_representable()
    }

    pub(super) fn pending(&self) -> bool {
        self.items.values().any(|item| item.completed.is_none())
    }

    pub(super) fn added(&mut self, event: &Value, overlapping: bool) -> Result<()> {
        let item = &event["item"];
        let index = tool_index(event)?
            .ok_or_else(|| invalid_responses_tool("native extension requires output index"))?;
        let id = item["id"].as_str();
        if overlapping
            || self.pending()
            || !valid_identity(item)
            || self.items.contains_key(&index)
            || id.is_some_and(|id| self.items.values().any(|state| state.opening["id"] == id))
            || item["type"] == "configuration_update"
        {
            return Err(invalid_responses_tool(
                "invalid native extension item opening",
            ));
        }
        self.items.insert(
            index,
            Item {
                opening: item.clone(),
                completed: None,
            },
        );
        Ok(())
    }

    pub(super) fn done(&mut self, event: &Value) -> Result<StreamPart> {
        let item = &event["item"];
        validate(item, true)?;
        let state = tool_index(event)?
            .and_then(|index| self.items.get_mut(&index))
            .ok_or_else(|| invalid_responses_tool("unknown native extension completion"))?;
        if state.completed.is_some()
            || state.opening.get("id") != item.get("id")
            || state.opening["type"] != item["type"]
            || (matches!(
                state.opening["type"].as_str(),
                Some("clock_call" | "clock_call_output")
            ) && state
                .opening
                .get("call_id")
                .is_some_and(|call_id| Some(call_id) != item.get("call_id")))
        {
            return Err(invalid_responses_tool("native extension identity changed"));
        }
        state.completed = Some(item.clone());
        Ok(StreamPart::ResponsesItem { item: item.clone() })
    }

    pub(super) fn terminal(&self, output: Option<&Value>) -> Result<()> {
        if !self.items.is_empty() {
            let output = output
                .and_then(Value::as_array)
                .ok_or_else(|| invalid_responses_tool("native terminal omitted its output"))?;
            if self.invalid_projection || output.len() != self.openings.len() {
                return Err(invalid_responses_tool(
                    "terminal output slots contradict emitted order or identity",
                ));
            }
            for (slot, item) in self.openings.iter().zip(output) {
                if !slot.closed
                    || item["type"].as_str() != Some(slot.kind.as_str())
                    || item.get("id") != slot.id.as_ref()
                    || slot.completed != Some(item_digest(item)?)
                {
                    return Err(invalid_responses_tool(
                        "terminal content contradicts the completed output slot",
                    ));
                }
            }
        }
        let mut seen = 0;
        for (index, item) in output
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            if item["type"].as_str().is_some_and(is_item) {
                validate(item, true)?;
                if self
                    .items
                    .get(&(index as u64))
                    .and_then(|state| state.completed.as_ref())
                    != Some(item)
                {
                    return Err(invalid_responses_tool(
                        "terminal native extension contradicts streamed output",
                    ));
                }
                seen += 1;
            }
        }
        if seen != self.items.len() || self.pending() {
            return Err(invalid_responses_tool(
                "terminal omitted a native extension",
            ));
        }
        Ok(())
    }
}

pub(super) fn record_output_id(seen: &mut HashSet<String>, item: &Value) -> Result<()> {
    if let Some(id) = item["id"].as_str() {
        record_id(seen, id)?;
    }
    Ok(())
}

pub(super) fn record_id(seen: &mut HashSet<String>, id: &str) -> Result<()> {
    if !seen.insert(id.to_owned()) {
        return Err(invalid_responses_tool(
            "duplicate Responses output item identity",
        ));
    }
    Ok(())
}

/// Check the final wire items, regardless of which canonical branch produced
/// them. A generic provider tool must not synthesize a malformed clock item.
pub(super) fn validate_output<'a>(items: impl IntoIterator<Item = &'a Value>) -> Result<()> {
    let mut seen = HashSet::new();
    for item in items {
        if item["type"].as_str().is_some_and(is_item) {
            validate(item, true)?;
        }
        record_output_id(&mut seen, item)?;
    }
    Ok(())
}
