//! Native video admission, observation and replay. No tool execution.

use crate::conversion::error::{ModelError, Result};
use crate::protocol::responses::video::VideoStreamStage;
use crate::protocol::responses::video::{
    ResponsesVideoContent, ResponsesVideoReadTool, ResponsesVideoReplay, VideoExecution,
    VideoMetadataResult, VideoModality, VideoReadResult, present,
};
use crate::types::{ApiProtocol, Content, Prompt, Role, StreamPart, Tool};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn is_item(value: &Value) -> bool {
    // Unknown members of this native family are errors, not silently skipped
    // forward-compatible output. The closed DTO decides the supported grammar.
    value["type"]
        .as_str()
        .is_some_and(|kind| kind.starts_with("video_") || kind == "input_video_reference")
}

/// Whether this decoder actually emits a canonical output item. Other native
/// builtins keep their existing nonvideo omission behavior, not a raw fallback.
fn projected_item(value: &Value) -> bool {
    is_item(value)
        || value["type"].as_str().is_some_and(|kind| {
            super::extensions::is_item(kind)
                || super::shell::is_item(kind)
                || super::native_items::is_item(kind)
        })
        || matches!(
            value["type"].as_str(),
            Some(
                "message"
                    | "reasoning"
                    | "function_call"
                    | "custom_tool_call"
                    | "tool_search_call"
                    | "tool_search_output"
            )
        )
}

pub(super) fn validate_output_family(items: &[Value]) -> Result<()> {
    if items.iter().any(is_item)
        && items.iter().any(|item| {
            !is_item(item)
                && !matches!(item["type"].as_str(), Some("message" | "reasoning"))
                && !(matches!(
                    item["type"].as_str(),
                    Some("tool_search_call" | "tool_search_output")
                ) && item["execution"] == "server")
        })
    {
        return Err(invalid("video output contains unrepresented native work"));
    }
    Ok(())
}

enum OutputFamily {
    Video,
    Readable,
    Discovery,
    Unsupported,
}

/// Shared JSON/post-hook SSE admission. Remember unsupported semantics even
/// before video arrives; tracking a family never retains media or a transcript.
#[derive(Default)]
struct OutputFamilies {
    video: bool,
    unsupported: bool,
}

impl OutputFamilies {
    fn observe(&mut self, family: OutputFamily) {
        match family {
            OutputFamily::Video => self.video = true,
            OutputFamily::Unsupported => self.unsupported = true,
            OutputFamily::Readable | OutputFamily::Discovery => {}
        }
    }
    fn require_supported(&self) -> Result<()> {
        if self.video && self.unsupported {
            return Err(invalid("video result contains unrepresented native work"));
        }
        Ok(())
    }
}

fn content_family(content: &Content) -> OutputFamily {
    match content {
        Content::ResponsesVideo { .. } => OutputFamily::Video,
        Content::Text { .. } | Content::Reasoning { .. } => OutputFamily::Readable,
        other if super::server_search_commitment(other).is_some() => OutputFamily::Discovery,
        _ => OutputFamily::Unsupported,
    }
}

pub(super) fn validate_content_family(content: &[Content]) -> Result<()> {
    let mut families = OutputFamilies::default();
    for item in content {
        families.observe(content_family(item));
    }
    families.require_supported()
}

/// Only discovery needs canonical semantic validation. Reject other server
/// work before cloning its arguments/results (which may themselves be media).
fn discovery_content(part: &StreamPart) -> Option<Content> {
    match part {
        StreamPart::ServerToolCall {
            id,
            name,
            arguments,
            dynamic,
            provider_metadata,
            ..
        } if super::server_search_metadata(provider_metadata) => Some(Content::ToolCall {
            id: id.clone(),
            name: name.clone(),
            arguments: arguments.clone(),
            provider_executed: true,
            dynamic: *dynamic,
            provider_metadata: provider_metadata.clone(),
        }),
        StreamPart::ServerToolResult {
            call_id,
            tool_name,
            output,
            dynamic,
            provider_metadata,
        } if super::server_search_metadata(provider_metadata) => Some(Content::ToolResult {
            call_id: call_id.clone(),
            tool_name: tool_name.clone(),
            output: output.clone(),
            dynamic: *dynamic,
            provider_metadata: provider_metadata.clone(),
        }),
        _ => None,
    }
}

fn part_family(part: &StreamPart) -> Option<OutputFamily> {
    if let Some(content) = discovery_content(part) {
        return Some(content_family(&content));
    }
    Some(match part {
        StreamPart::ResponsesVideo { .. } => OutputFamily::Video,
        StreamPart::TextStart { .. }
        | StreamPart::TextDelta { .. }
        | StreamPart::TextEnd { .. }
        | StreamPart::ReasoningStart { .. }
        | StreamPart::ReasoningDelta { .. }
        | StreamPart::ReasoningEnd { .. } => OutputFamily::Readable,
        StreamPart::File { .. }
        | StreamPart::ResponsesItem { .. }
        | StreamPart::Source { .. }
        | StreamPart::ToolCallDelta { .. }
        | StreamPart::ToolCallEnd { .. }
        | StreamPart::ServerToolCall { .. }
        | StreamPart::ServerToolResult { .. }
        | StreamPart::McpToolListing { .. }
        | StreamPart::ToolApprovalRequest { .. } => OutputFamily::Unsupported,
        StreamPart::ResponsesOutputItemStart { .. }
        | StreamPart::Usage { .. }
        | StreamPart::UsageUnavailable
        | StreamPart::ResponseStarted { .. }
        | StreamPart::ResponseMetadata { .. }
        | StreamPart::MessagesResumption { .. }
        | StreamPart::ResponseCompleted { .. }
        | StreamPart::Finish { .. } => return None,
    })
}

pub(super) fn reference(value: &Value) -> Option<Content> {
    let video: ResponsesVideoContent = serde_json::from_value(value.clone()).ok()?;
    if !video.is_reference() || video.validate_partial().is_err() {
        return None;
    }
    Some(Content::ResponsesVideo {
        video: Box::new(video),
    })
}

pub(super) fn input(value: &Value) -> Result<Content> {
    let video: ResponsesVideoReplay = serde_json::from_value(value.clone())
        .map_err(|_| ModelError::invalid_request("invalid native video replay item"))?;
    Ok(Content::ResponsesVideo {
        video: Box::new(video.into_inner()),
    })
}

pub(super) fn output(value: &Value, partial: bool) -> Result<ResponsesVideoContent> {
    let video: ResponsesVideoContent = serde_json::from_value(value.clone())
        .map_err(|_| invalid("invalid native video output shape"))?;
    if video.is_reference() {
        return Err(invalid("video reference is not provider output"));
    }
    if partial {
        video.validate_partial().map_err(invalid)?;
        if video.id().is_none() {
            return Err(invalid("video observation has no item ID"));
        }
    } else {
        video.validate_output().map_err(invalid)?;
    }
    Ok(video)
}

pub(super) fn invalid(message: impl Into<String>) -> ModelError {
    ModelError::InvalidResponse {
        message: message.into(),
        usage: None,
    }
}

pub(super) fn has_video(prompt: &Prompt) -> bool {
    prompt
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .any(|content| matches!(content, Content::ResponsesVideo { .. }))
        || prompt.tools.iter().any(
            |tool| matches!(tool, Tool::ProviderDefined { id, .. } if id == "openai.video_read"),
        )
}

pub(super) fn has_mode(prompt: &Prompt, mode: VideoExecution) -> bool {
    prompt.messages.iter().flat_map(|message|&message.content).any(|content|
        matches!(content,Content::ResponsesVideo {video} if video.execution()==Some(mode)))
        || prompt.tools.iter().any(|tool| matches!(tool,Tool::ProviderDefined {id,args,..}
            if id=="openai.video_read" && args["execution"]==match mode {
                VideoExecution::Server=>"server",VideoExecution::Client=>"client"
            }))
}

pub(super) fn validate_tool(value: &Value) -> Result<()> {
    serde_json::from_value::<ResponsesVideoReadTool>(value.clone())
        .map_err(|_| ModelError::invalid_request("invalid native video_read declaration"))?;
    Ok(())
}

pub(super) fn validate_request(
    prompt: &Prompt,
    protocol: &ApiProtocol,
) -> std::result::Result<(), &'static str> {
    if !has_video(prompt) {
        return Ok(());
    }
    if *protocol != ApiProtocol::Responses {
        return Err("video has no foreign projection");
    }
    if super::has_persistent_reasoning(prompt) {
        return Err("video with persistent reasoning is unsupported");
    }
    let declarations: Vec<_> = prompt
        .tools
        .iter()
        .filter_map(|tool| match tool {
            Tool::ProviderDefined { id, name, args, .. } if id == "openai.video_read" => {
                Some((name, args))
            }
            _ => None,
        })
        .collect();
    if declarations.len() != 1 || declarations[0].0 != "video_read" {
        return Err("video requires one matching native video_read tool");
    }
    let mode = if declarations[0].1 == &serde_json::json!({"execution":"server"}) {
        VideoExecution::Server
    } else if declarations[0].1 == &serde_json::json!({"execution":"client"}) {
        VideoExecution::Client
    } else {
        return Err("video_read requires explicit execution");
    };
    if prompt.tools.iter().any(|tool| !matches!(tool,
        Tool::ProviderDefined {id,args,..}
            if (id=="openai.video_read" && args==declarations[0].1)
                || (mode==VideoExecution::Server && id=="openai.tool_search" && args["execution"]=="server")
    )) {
        return Err("video supports only client video or hosted video with server tool discovery");
    }
    let extra = |key| {
        crate::conversion::protocol::values::extra_value_for_protocol(
            &prompt.params,
            &ApiProtocol::Responses,
            key,
        )
    };
    if extra("background").is_some_and(|value| !value.is_null() && *value != false)
        || ["context_management", "conversation"]
            .iter()
            .any(|key| extra(key).is_some_and(|value| !value.is_null()))
        || extra("multi_agent").and_then(|value| value.get("enabled")) == Some(&Value::Bool(true))
    {
        return Err("video background, compaction and Conversations are unsupported");
    }
    for message in &prompt.messages {
        for content in &message.content {
            if matches!(content, Content::ResponsesItem { .. }) {
                return Err("video with native timing or clock history is unsupported");
            }
            if let Content::ResponsesVideo { video } = content {
                if video.execution() != Some(mode) {
                    return Err("video reference/history execution disagrees with tool");
                }
                if video.is_reference() {
                    if message.role != Role::User {
                        return Err("video references require a user message");
                    }
                    video.validate_partial()?;
                } else if message.role != Role::Assistant {
                    return Err("native video standalone history requires assistant items");
                }
            }
        }
    }
    if mode == VideoExecution::Client {
        return validate_client_request(prompt);
    }
    let mut sources = BTreeSet::new();
    let mut pending = BTreeMap::new();
    let mut completed = BTreeSet::new();
    for message in &prompt.messages {
        for content in &message.content {
            let Content::ResponsesVideo { video } = content else {
                continue;
            };
            if video.is_reference() {
                if let Some(id) = video.file_id() {
                    sources.insert(id);
                }
                continue;
            }
            let replay = video.replay()?;
            let call_id = video.call_id().ok_or("missing video call identity")?;
            match &replay {
                ResponsesVideoContent::MetadataCall(_) | ResponsesVideoContent::ReadCall(_) => {
                    let source = replay.file_id().ok_or("missing video source")?;
                    if !sources.contains(source)
                        || pending.contains_key(call_id)
                        || completed.contains(call_id)
                    {
                        return Err("unbound or repeated hosted video call");
                    }
                    pending.insert(call_id, replay);
                }
                ResponsesVideoContent::MetadataOutput(_) => {
                    if !matches!(
                        pending.remove(call_id),
                        Some(ResponsesVideoContent::MetadataCall(_))
                    ) {
                        return Err("unpaired hosted video metadata result");
                    }
                    completed.insert(call_id);
                }
                ResponsesVideoContent::ReadOutput(output) => {
                    let Some(ResponsesVideoContent::ReadCall(call)) = pending.remove(call_id)
                    else {
                        return Err("unpaired hosted video read result");
                    };
                    if let Some(VideoReadResult::Media(media)) = present(&output.output) {
                        let modalities =
                            present(&call.modalities).ok_or("missing video modalities")?;
                        if present(&media.audio).is_some()
                            && !modalities.contains(&VideoModality::Audio)
                        {
                            return Err("unexpected hosted video audio");
                        }
                        if let Some(frames) = present(&media.frames) {
                            let start =
                                present(&call.start_seconds).ok_or("missing video start")?;
                            let end = present(&call.end_seconds).ok_or("missing video end")?;
                            if !frames.is_empty()
                                && (!modalities.contains(&VideoModality::Frames)
                                    || frames.iter().any(|frame| {
                                        frame.timestamp_seconds < *start
                                            || frame.timestamp_seconds >= *end
                                    }))
                            {
                                return Err("hosted video frames fall outside the requested read");
                            }
                        }
                    }
                    completed.insert(call_id);
                }
                ResponsesVideoContent::Reference(_) => {}
            }
        }
    }
    if !pending.is_empty() {
        return Err("hosted video calls require matching results");
    }
    Ok(())
}

fn validate_client_request(prompt: &Prompt) -> std::result::Result<(), &'static str> {
    let stored = prompt.params.store == Some(true)
        && crate::conversion::protocol::values::extra_value_for_protocol(
            &prompt.params,
            &ApiProtocol::Responses,
            "previous_response_id",
        )
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty());
    let mut sources = BTreeSet::new();
    let mut pending = BTreeMap::new();
    let mut completed = BTreeSet::new();
    let mut metadata = BTreeMap::new();
    for message in &prompt.messages {
        for content in &message.content {
            let Content::ResponsesVideo { video } = content else {
                continue;
            };
            let replay = video.replay()?;
            if video.is_reference() {
                sources.insert(video.video_id().ok_or("missing client video source")?);
                continue;
            }
            let id = video
                .call_id()
                .ok_or("missing client video call identity")?;
            if completed.contains(id) {
                return Err("repeated client video call identity");
            }
            match replay {
                call @ (ResponsesVideoContent::MetadataCall(_)
                | ResponsesVideoContent::ReadCall(_)) => {
                    if !sources.contains(video.video_id().ok_or("missing client video source")?)
                        || pending.insert(id, call).is_some()
                    {
                        return Err("unbound or repeated client video call");
                    }
                }
                ResponsesVideoContent::MetadataOutput(output) => {
                    match pending.remove(id) {
                        Some(ResponsesVideoContent::MetadataCall(call)) => {
                            let source =
                                present(&call.video_id).ok_or("missing metadata source")?;
                            let Some(VideoMetadataResult::Metadata(value)) =
                                present(&output.output)
                            else {
                                return Err("client metadata must be structured");
                            };
                            metadata.insert(source.clone(), value.clone());
                        }
                        None if stored => {}
                        _ => return Err("unpaired client metadata result"),
                    }
                    completed.insert(id);
                }
                ResponsesVideoContent::ReadOutput(output) => {
                    match pending.remove(id) {
                        Some(ResponsesVideoContent::ReadCall(call)) => {
                            if let Some(VideoReadResult::Media(media)) = present(&output.output) {
                                let source =
                                    present(&call.video_id).ok_or("missing read source")?;
                                let info = metadata.get(source);
                                let start =
                                    *present(&call.start_seconds).ok_or("missing read start")?;
                                let mut end =
                                    *present(&call.end_seconds).ok_or("missing read end")?;
                                if let Some(duration) =
                                    info.and_then(|info| present(&info.duration_seconds))
                                {
                                    end = end.min(*duration);
                                }
                                let modalities =
                                    present(&call.modalities).ok_or("missing read modalities")?;
                                let frames = present(&media.frames)
                                    .map(Vec::as_slice)
                                    .unwrap_or_default();
                                let audio = present(&media.audio);
                                if modalities.contains(&VideoModality::Frames) && frames.is_empty()
                                    || !modalities.contains(&VideoModality::Frames)
                                        && !frames.is_empty()
                                    || frames.iter().any(|frame| {
                                        frame.timestamp_seconds < start
                                            || frame.timestamp_seconds >= end
                                    })
                                    || audio.is_some_and(|audio| {
                                        !modalities.contains(&VideoModality::Audio)
                                            || audio.start_seconds != start
                                            || info.and_then(|info| present(&info.has_audio))
                                                == Some(&false)
                                    })
                                    || modalities.contains(&VideoModality::Audio)
                                        && audio.is_none()
                                        && info.and_then(|info| present(&info.has_audio))
                                            == Some(&true)
                                    || frames.is_empty() && audio.is_none()
                                {
                                    return Err(
                                        "client media does not fulfill the requested interval/modalities",
                                    );
                                }
                            }
                        }
                        None if stored => {}
                        _ => return Err("unpaired client video read result"),
                    }
                    completed.insert(id);
                }
                ResponsesVideoContent::Reference(_) => {}
            }
        }
    }
    if !pending.is_empty() {
        return Err("client full history requires matching results");
    }
    Ok(())
}

/// Only known typed video payloads are retained. Other native item reservations
/// hold identity and bounded text digests, never a hidden replay transcript.
#[derive(Default)]
pub(super) struct VideoStreamState {
    positions: BTreeMap<u64, String>,
    kinds: BTreeMap<u64, String>,
    identities: BTreeMap<String, u64>,
    videos: BTreeMap<u64, ObservedVideo>,
    text: BTreeMap<String, ObservedText>,
    active_text: Option<String>,
    unindexed_text: bool,
    closed: BTreeSet<String>,
    omitted: BTreeSet<u64>,
    projected: BTreeMap<u64, u64>,
}

struct ObservedVideo {
    video: ResponsesVideoContent,
    done: bool,
}

#[derive(Default)]
struct ObservedText {
    hash: Sha256,
    len: usize,
    closed: bool,
}

pub(super) enum TerminalAction {
    Video {
        output_index: u64,
        video: Box<ResponsesVideoContent>,
    },
    Message(u64),
    Reasoning(u64),
}

pub(super) fn output_index(value: &Value) -> Result<u64> {
    value
        .get("output_index")
        .and_then(Value::as_u64)
        .filter(|index| *index <= u32::MAX as u64)
        .ok_or_else(|| invalid("invalid native output index"))
}

impl VideoStreamState {
    fn dense_index(&self, index: u64) -> Result<u64> {
        index
            .checked_sub(
                u64::try_from(self.omitted.range(..index).count())
                    .map_err(|_| invalid("native output index overflow"))?,
            )
            .ok_or_else(|| invalid("invalid native output projection"))
    }
    fn project(&mut self, index: u64) -> Result<u64> {
        let dense = self.dense_index(index)?;
        if self.projected.get(&index).is_some_and(|old| *old != dense) {
            return Err(invalid("native output projection changed after emission"));
        }
        self.projected.insert(index, dense);
        Ok(dense)
    }
    fn omit(&mut self, index: u64) -> Result<()> {
        if !self.videos.is_empty() {
            return Err(invalid("video stream contains unrepresented native work"));
        }
        self.omitted.insert(index);
        for (source, emitted) in &self.projected {
            if self.dense_index(*source)? != *emitted {
                return Err(invalid(
                    "late omitted native item invalidated emitted output order",
                ));
            }
        }
        Ok(())
    }
    fn reserve_kind(&mut self, index: u64, kind: &str) -> Result<()> {
        if self.kinds.get(&index).is_some_and(|old| old != kind) {
            return Err(invalid("contradictory native output discriminator"));
        }
        self.kinds.insert(index, kind.to_owned());
        Ok(())
    }
    fn reserve(&mut self, index: u64, id: &str) -> Result<bool> {
        if index > u32::MAX as u64
            || id.is_empty()
            || self.positions.get(&index).is_some_and(|old| old != id)
            || self.identities.get(id).is_some_and(|old| *old != index)
        {
            return Err(invalid("contradictory native output identity or position"));
        }
        let fresh = self.positions.insert(index, id.to_string()).is_none();
        self.identities.insert(id.to_string(), index);
        Ok(fresh)
    }
    pub(super) fn start(&mut self, event: &Value) -> Result<Option<StreamPart>> {
        let Some(id) = event["item"]["id"].as_str().filter(|id| !id.is_empty()) else {
            return Ok(None);
        };
        let Ok(index) = output_index(event) else {
            return Ok(None);
        };
        self.reserve(index, id)?;
        if let Some(kind) = event["item"]["type"].as_str() {
            self.reserve_kind(index, kind)?;
        }
        if !projected_item(&event["item"]) {
            self.omit(index)?;
            return Ok(None);
        }
        if event["item"]["type"]
            .as_str()
            .is_some_and(super::extensions::is_item)
        {
            return Ok(None);
        }
        // Established server-discovery openings remain silent until their
        // complete semantic item arrives. Their overlap refusal is unchanged.
        if event["type"] == "response.output_item.added"
            && event["item"]["execution"] == "server"
            && matches!(
                event["item"]["type"].as_str(),
                Some("tool_search_call" | "tool_search_output")
            )
        {
            return Ok(None);
        }
        if event["item"]["type"] == "message" {
            self.active_text = Some(id.to_string());
        }
        Ok(Some(StreamPart::ResponsesOutputItemStart {
            output_index: self.project(index)?,
            id: id.to_string(),
        }))
    }
    pub(super) fn observe(&mut self, event: &Value, done: bool) -> Result<StreamPart> {
        if !self.omitted.is_empty() {
            return Err(invalid("video stream contains omitted native work"));
        }
        let index = output_index(event)?;
        let video = output(&event["item"], !done)?;
        let id = video.id().ok_or_else(|| invalid("missing video item ID"))?;
        self.reserve(index, id)?;
        if let Some(kind) = event["item"]["type"].as_str() {
            self.reserve_kind(index, kind)?;
        }
        if let Some(old) = self.videos.get(&index)
            && (old.done || !done || !old.video.accepts_completion(&video))
        {
            return Err(invalid("contradictory or repeated video snapshot"));
        }
        self.videos.insert(
            index,
            ObservedVideo {
                video: video.clone(),
                done,
            },
        );
        Ok(StreamPart::ResponsesVideo {
            output_index: index,
            video: Box::new(video),
            stage: if done {
                VideoStreamStage::Done
            } else {
                VideoStreamStage::Added
            },
        })
    }
    pub(super) fn text_delta(&mut self, event: &Value) -> Result<Option<StreamPart>> {
        let Some(text) = event["delta"].as_str() else {
            return Ok(None);
        };
        let id = event["item_id"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| self.active_text.clone());
        let Some(id) = id else {
            self.unindexed_text |= !text.is_empty();
            return Ok(None);
        };
        let index = event
            .get("output_index")
            .and_then(Value::as_u64)
            .or_else(|| self.identities.get(&id).copied());
        let Some(index) = index else {
            self.unindexed_text |= !text.is_empty();
            return Ok(None);
        };
        let fresh = self.reserve(index, &id)?;
        self.reserve_kind(index, "message")?;
        self.active_text = Some(id.clone());
        let observed = self.text.entry(id.clone()).or_default();
        if observed.closed {
            return Err(invalid("text delta after native item completion"));
        }
        observed.hash.update(text.as_bytes());
        observed.len = observed
            .len
            .checked_add(text.len())
            .ok_or_else(|| invalid("native text length overflow"))?;
        Ok(fresh.then_some(StreamPart::ResponsesOutputItemStart {
            output_index: self.project(index)?,
            id,
        }))
    }
    /// Append only newly observed text from an authoritative final snapshot.
    /// Previously emitted prefixes are checked, never restored from raw output.
    pub(super) fn finish_message(&mut self, item: &Value) -> Result<Option<String>> {
        let Some(id) = item["id"].as_str() else {
            return Ok(None);
        };
        let Some(parts) = item["content"].as_array() else {
            return Ok(None);
        };
        let mut text = String::new();
        for part in parts {
            let Some(fragment) = part["text"].as_str() else {
                return Ok(None);
            };
            text.push_str(fragment);
        }
        let observed = self.text.entry(id.to_string()).or_default();
        let Some(prefix) = text.get(..observed.len) else {
            return Err(invalid("terminal text contradicts deltas"));
        };
        let digest: [u8; 32] = observed.hash.clone().finalize().into();
        if <[u8; 32]>::from(Sha256::digest(prefix.as_bytes())) != digest
            || observed.closed && text.len() != observed.len
        {
            return Err(invalid("terminal text contradicts completed native item"));
        }
        let suffix = text
            .get(observed.len..)
            .ok_or_else(|| invalid("invalid native text boundary"))?
            .to_owned();
        observed.hash = Sha256::new();
        observed.hash.update(text.as_bytes());
        observed.len = text.len();
        observed.closed = true;
        Ok((!suffix.is_empty()).then_some(suffix))
    }
    pub(super) fn message_closed(&self, id: &str) -> bool {
        self.text.get(id).is_some_and(|item| item.closed)
    }
    pub(super) fn known(&self, id: &str) -> bool {
        self.identities.contains_key(id)
    }
    pub(super) fn mark_done(&mut self, item: &Value) {
        if let Some(id) = item["id"].as_str() {
            self.closed.insert(id.to_owned());
            if item["type"] == "message" {
                self.text.entry(id.to_owned()).or_default().closed = true;
                if self.active_text.as_deref() == Some(id) {
                    self.active_text = None;
                }
            }
        }
    }
    pub(super) fn terminal(&mut self, output_items: Option<&Value>) -> Result<Vec<TerminalAction>> {
        let has_video = !self.videos.is_empty()
            || output_items
                .and_then(Value::as_array)
                .is_some_and(|items| items.iter().any(is_item));
        if !has_video {
            return Ok(Vec::new());
        }
        if self.unindexed_text {
            return Err(invalid("video stream has unindexed text"));
        }
        let items = output_items
            .and_then(Value::as_array)
            .ok_or_else(|| invalid("missing video terminal output"))?;
        validate_output_family(items)?;
        if !self.omitted.is_empty() {
            return Err(invalid("video terminal follows omitted native work"));
        }
        for (index, identity) in &self.positions {
            let item = usize::try_from(*index)
                .ok()
                .and_then(|index| items.get(index));
            let observed = item.and_then(|item| item["id"].as_str());
            let kind = item.and_then(|item| item["type"].as_str());
            if observed != Some(identity.as_str())
                || self
                    .kinds
                    .get(index)
                    .is_some_and(|expected| kind != Some(expected.as_str()))
            {
                return Err(invalid(
                    "terminal native item identity or position mismatch",
                ));
            }
        }
        let mut actions = Vec::new();
        for (index, item) in items.iter().enumerate() {
            let index =
                u64::try_from(index).map_err(|_| invalid("native output index overflow"))?;
            if is_item(item) {
                let video = output(item, false)?;
                let id = video
                    .id()
                    .ok_or_else(|| invalid("missing video identity"))?;
                self.reserve(index, id)?;
                if let Some(old) = self.videos.get(&index) {
                    if old.done {
                        if old.video != video {
                            return Err(invalid("terminal video contradicts completed item"));
                        }
                        continue;
                    }
                    if !old.video.accepts_completion(&video) {
                        return Err(invalid("terminal video contradicts added item"));
                    }
                }
                self.videos.insert(
                    index,
                    ObservedVideo {
                        video: video.clone(),
                        done: true,
                    },
                );
                actions.push(TerminalAction::Video {
                    output_index: index,
                    video: Box::new(video),
                });
            } else {
                match item["type"].as_str() {
                    Some("message") => actions.push(TerminalAction::Message(index)),
                    Some("reasoning")
                        if !self
                            .closed
                            .contains(item["id"].as_str().unwrap_or_default()) =>
                    {
                        actions.push(TerminalAction::Reasoning(index))
                    }
                    _ => {}
                }
            }
        }
        Ok(actions)
    }
}

const MAX_COMMITMENT_ITEMS: usize = 1024;
const VIDEO_TURN_DOMAIN: &[u8] = b"bitrouter.responses.video-turn.v1";

struct HashWriter(Sha256);
impl std::io::Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn video_digest(video: &ResponsesVideoContent) -> Option<[u8; 32]> {
    video.validate_output().ok()?;
    let mut writer = HashWriter(Sha256::new());
    serde_json::to_writer(&mut writer, video).ok()?;
    Some(writer.0.finalize().into())
}

enum CommitmentSlot {
    Scalar { tag: u8, hash: Sha256, closed: bool },
    Video(Option<[u8; 32]>),
    ServerSearch([u8; 32]),
}

/// This separate domain is used only for video turns. Historical nonvideo
/// commitments stay on their established encoding.
pub(super) struct VideoTurnCommitment {
    positions: BTreeMap<String, u64>,
    slots: BTreeMap<u64, CommitmentSlot>,
    pending: Option<u64>,
    text: Option<u64>,
    reasoning: Option<u64>,
    video: bool,
    valid: bool,
}

impl Default for VideoTurnCommitment {
    fn default() -> Self {
        Self {
            positions: BTreeMap::new(),
            slots: BTreeMap::new(),
            pending: None,
            text: None,
            reasoning: None,
            video: false,
            valid: true,
        }
    }
}

impl VideoTurnCommitment {
    pub(super) fn has_video(&self) -> bool {
        self.video
    }
    fn start_scalar(&mut self, id: &str, tag: u8) {
        let Some(index) = self.positions.get(id).copied().or(self.pending) else {
            self.valid = false;
            return;
        };
        if self
            .slots
            .insert(
                index,
                CommitmentSlot::Scalar {
                    tag,
                    hash: Sha256::new(),
                    closed: false,
                },
            )
            .is_some()
        {
            self.valid = false;
        }
        if tag == 1 {
            self.text = Some(index);
        } else {
            self.reasoning = Some(index);
        }
    }
    fn delta(&mut self, text: &str, tag: u8) {
        let active = if tag == 1 { self.text } else { self.reasoning };
        let index = match active {
            Some(index) => index,
            None => {
                let Some(index) = self.pending else {
                    self.valid = false;
                    return;
                };
                if self.slots.contains_key(&index) {
                    self.valid = false;
                    return;
                }
                self.slots.insert(
                    index,
                    CommitmentSlot::Scalar {
                        tag,
                        hash: Sha256::new(),
                        closed: false,
                    },
                );
                if tag == 1 {
                    self.text = Some(index);
                } else {
                    self.reasoning = Some(index);
                }
                index
            }
        };
        match self.slots.get_mut(&index) {
            Some(CommitmentSlot::Scalar {
                tag: old,
                hash,
                closed: false,
            }) if *old == tag => hash.update(text.as_bytes()),
            _ => self.valid = false,
        }
    }
    fn close(&mut self, tag: u8) {
        let active = if tag == 1 {
            self.text.take()
        } else {
            self.reasoning.take()
        };
        if let Some(index) = active {
            match self.slots.get_mut(&index) {
                Some(CommitmentSlot::Scalar { closed, .. }) => *closed = true,
                _ => self.valid = false,
            }
        }
    }
    pub(super) fn observe(&mut self, part: &StreamPart) {
        match part {
            StreamPart::ResponsesOutputItemStart { output_index, id } => {
                if self.positions.len() >= MAX_COMMITMENT_ITEMS
                    || *output_index > u32::MAX as u64
                    || self
                        .positions
                        .get(id)
                        .is_some_and(|old| old != output_index)
                {
                    self.valid = false;
                }
                self.positions.insert(id.clone(), *output_index);
                self.pending = Some(*output_index);
            }
            StreamPart::ResponsesVideo {
                output_index,
                video,
                stage,
            } => {
                self.video = true;
                if self.slots.len() >= MAX_COMMITMENT_ITEMS || *output_index > u32::MAX as u64 {
                    self.valid = false;
                    return;
                }
                if video
                    .id()
                    .and_then(|id| self.positions.get(id))
                    .is_some_and(|index| index != output_index)
                {
                    self.valid = false;
                }
                match stage {
                    VideoStreamStage::Added => {
                        if self
                            .slots
                            .insert(*output_index, CommitmentSlot::Video(None))
                            .is_some()
                        {
                            self.valid = false;
                        }
                    }
                    VideoStreamStage::Done | VideoStreamStage::Terminal => {
                        let digest = video_digest(video);
                        if digest.is_none()
                            || matches!(
                                self.slots.get(output_index),
                                Some(CommitmentSlot::Scalar { .. })
                                    | Some(CommitmentSlot::Video(Some(_)))
                            )
                        {
                            self.valid = false;
                        }
                        self.slots
                            .insert(*output_index, CommitmentSlot::Video(digest));
                    }
                }
            }
            StreamPart::TextStart { id } => self.start_scalar(id, 1),
            StreamPart::TextDelta { text } => self.delta(text, 1),
            StreamPart::TextEnd { .. } => self.close(1),
            StreamPart::ReasoningStart { id, .. } => self.start_scalar(id, 2),
            StreamPart::ReasoningDelta { text, .. } => self.delta(text, 2),
            StreamPart::ReasoningEnd { .. } => self.close(2),
            StreamPart::ServerToolCall { .. } | StreamPart::ServerToolResult { .. } => {
                if let Some(content) = discovery_content(part) {
                    self.observe_search(&content);
                } else {
                    self.valid = false;
                }
            }
            StreamPart::Usage { .. }
            | StreamPart::UsageUnavailable
            | StreamPart::ResponseStarted { .. }
            | StreamPart::ResponseMetadata { .. }
            | StreamPart::MessagesResumption { .. }
            | StreamPart::ResponseCompleted { .. }
            | StreamPart::Finish { .. } => {}
            _ => self.valid = false,
        }
    }
    fn observe_search(&mut self, content: &Content) {
        let Some(index) = self.pending else {
            self.valid = false;
            return;
        };
        let Some(digest) = super::server_search_commitment(content) else {
            self.valid = false;
            return;
        };
        if self.slots.len() >= MAX_COMMITMENT_ITEMS
            || self
                .slots
                .insert(index, CommitmentSlot::ServerSearch(digest))
                .is_some()
        {
            self.valid = false;
        }
    }
    pub(super) fn finish(self) -> Option<super::AssistantTurnCommitment> {
        if !self.valid || !self.video || self.slots.is_empty() {
            return None;
        }
        let mut hash = Sha256::new();
        hash.update(VIDEO_TURN_DOMAIN);
        hash.update(u64::try_from(self.slots.len()).ok()?.to_be_bytes());
        for (expected, (index, slot)) in self.slots.into_iter().enumerate() {
            if u64::try_from(expected).ok()? != index {
                return None;
            }
            let (tag, digest) = match slot {
                CommitmentSlot::Scalar {
                    tag,
                    hash,
                    closed: true,
                } => (tag, <[u8; 32]>::from(hash.finalize())),
                CommitmentSlot::Video(Some(digest)) => (3, digest),
                CommitmentSlot::ServerSearch(digest) => (4, digest),
                _ => return None,
            };
            hash.update([tag]);
            hash.update(digest);
        }
        Some(super::AssistantTurnCommitment::from_digest(
            hash.finalize().into(),
        ))
    }
}

pub(super) fn content_commitment(content: &[Content]) -> Option<super::AssistantTurnCommitment> {
    let mut turn = VideoTurnCommitment::default();
    for (index, content) in content.iter().enumerate() {
        let index = u64::try_from(index).ok()?;
        match content {
            Content::ResponsesVideo { video } => {
                turn.video = true;
                turn.slots
                    .insert(index, CommitmentSlot::Video(Some(video_digest(video)?)));
            }
            Content::Text {
                text,
                provider_metadata,
            } => {
                if crate::types::provider_namespace(provider_metadata, "openai")
                    .is_some_and(|fields| fields.contains_key("messagePhase"))
                {
                    return None;
                }
                turn.slots.insert(
                    index,
                    CommitmentSlot::Scalar {
                        tag: 1,
                        hash: Sha256::new_with_prefix(text.as_bytes()),
                        closed: true,
                    },
                );
            }
            Content::Reasoning { text, .. } => {
                turn.slots.insert(
                    index,
                    CommitmentSlot::Scalar {
                        tag: 2,
                        hash: Sha256::new_with_prefix(text.as_bytes()),
                        closed: true,
                    },
                );
            }
            content => {
                let digest = super::server_search_commitment(content)?;
                turn.slots
                    .insert(index, CommitmentSlot::ServerSearch(digest));
            }
        }
        if turn.slots.len() > MAX_COMMITMENT_ITEMS {
            return None;
        }
    }
    turn.finish()
}

pub(super) fn terminal_commitment(items: &[Value]) -> Option<super::AssistantTurnCommitment> {
    let mut content = Vec::new();
    for item in items {
        if is_item(item) {
            content.push(Content::ResponsesVideo {
                video: Box::new(output(item, false).ok()?),
            });
        } else {
            match item["type"].as_str()? {
                "message"
                    if item["role"] == "assistant"
                        && item.get("phase").is_none_or(Value::is_null) =>
                {
                    let parts = item["content"].as_array()?;
                    if parts.len() != 1 {
                        return None;
                    }
                    let part = &parts[0];
                    if !matches!(part["type"].as_str(), Some("text" | "output_text"))
                        || part
                            .get("annotations")
                            .is_some_and(|value| !value.as_array().is_some_and(Vec::is_empty))
                    {
                        return None;
                    }
                    content.push(Content::Text {
                        text: part["text"].as_str()?.to_owned(),
                        provider_metadata: Default::default(),
                    });
                }
                "reasoning" => {
                    let native = crate::types::NativeReasoning::Responses(item.clone());
                    content.push(Content::Reasoning {
                        text: native.visible_text(),
                        provider_metadata: Default::default(),
                        native: Some(native),
                    });
                }
                "tool_search_call" | "tool_search_output" if item["execution"] == "server" => {
                    content.push(super::search_content(item).ok()?);
                }
                _ => return None,
            }
        }
    }
    content_commitment(&content)
}

#[derive(Default)]
pub(super) struct VideoWireState {
    positions: BTreeMap<u64, String>,
    videos: BTreeMap<u64, ObservedVideo>,
    pending: Option<(u64, String)>,
    families: OutputFamilies,
}

impl VideoWireState {
    pub(super) fn observe_family(&mut self, part: &StreamPart) {
        if let Some(family) = part_family(part) {
            self.families.observe(family);
        }
    }
    pub(super) fn require_supported_family(&self) -> Result<()> {
        self.families.require_supported()
    }
    pub(super) fn take_pending(&mut self) -> Option<u64> {
        self.pending.take().map(|(index, _)| index)
    }
    pub(super) fn clear_pending(&mut self, id: &str) {
        if self.pending.as_ref().is_some_and(|(_, old)| old == id) {
            self.pending = None;
        }
    }
    fn reserve(&mut self, index: u64, id: &str) -> Result<()> {
        if index > u32::MAX as u64
            || id.is_empty()
            || self.positions.get(&index).is_some_and(|old| old != id)
            || self
                .positions
                .iter()
                .any(|(old_index, old_id)| *old_index != index && old_id == id)
        {
            return Err(invalid(
                "post-hook native output identity or position mismatch",
            ));
        }
        self.positions.insert(index, id.to_owned());
        Ok(())
    }
    pub(super) fn require_closed(&self) -> Result<()> {
        if self.videos.values().any(|item| !item.done) {
            return Err(invalid("native video disappeared before terminal delivery"));
        }
        Ok(())
    }
}

impl super::ResponsesStreamEncoder {
    pub(super) fn reserve_native_item(&mut self, index: u64, id: &str) -> Result<()> {
        self.video_items.reserve(index, id)?;
        self.video_items.pending = Some((index, id.to_owned()));
        Ok(())
    }
    pub(super) fn encode_video_item(
        &mut self,
        frames: &mut Vec<crate::conversion::stream::SseFrame>,
        index: u64,
        video: &ResponsesVideoContent,
        stage: VideoStreamStage,
    ) -> Result<()> {
        if video.is_reference() {
            return Err(invalid("video reference is not stream output"));
        }
        if stage == VideoStreamStage::Added {
            video.validate_partial().map_err(invalid)?;
        } else {
            video.validate_output().map_err(invalid)?;
        }
        let id = video
            .id()
            .ok_or_else(|| invalid("post-hook video lost its identity"))?;
        self.video_items.clear_pending(id);
        self.video_items.reserve(index, id)?;
        let value = serde_json::to_value(video)
            .map_err(|_| invalid("cannot serialize video observation"))?;
        let fresh = !self.video_items.videos.contains_key(&index);
        if fresh
            && (self.output_items.contains_key(&index)
                || self
                    .text_item
                    .as_ref()
                    .is_some_and(|item| item.output_index == index)
                || self
                    .reasoning_item
                    .as_ref()
                    .is_some_and(|item| item.output_index == index)
                || self
                    .tool_items
                    .values()
                    .any(|item| item.output_index == index))
        {
            return Err(invalid("video overlaps another native output position"));
        }
        if let Some(previous) = self.video_items.videos.get(&index)
            && (previous.done
                || stage == VideoStreamStage::Added
                || !previous.video.accepts_completion(video))
        {
            return Err(invalid(
                "post-hook video snapshot contradicts earlier content",
            ));
        }
        if fresh {
            super::extensions::record_id(&mut self.output_ids, id)?;
        }
        self.next_output_index = self.next_output_index.max(
            index
                .checked_add(1)
                .ok_or_else(|| invalid("native output index overflow"))?,
        );
        self.video_items.videos.insert(
            index,
            ObservedVideo {
                video: video.clone(),
                done: stage != VideoStreamStage::Added,
            },
        );
        self.output_items.insert(index, value.clone());
        if stage == VideoStreamStage::Added || fresh && stage == VideoStreamStage::Done {
            frames.push(self.ev(
                "response.output_item.added",
                serde_json::json!({"output_index":index,"item":value}),
            ));
        }
        if stage == VideoStreamStage::Done {
            frames.push(self.ev(
                "response.output_item.done",
                serde_json::json!({"output_index":index,"item":value}),
            ));
        }
        Ok(())
    }
}
