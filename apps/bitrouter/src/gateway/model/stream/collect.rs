//! Collect canonical stream events into one model result.
//!
//! Only information carried by `StreamPart` can be retained. The collector does
//! not reconstruct provider-native fields absent from that representation.

use std::collections::{BTreeMap, HashMap};

use futures::{Stream, StreamExt};

use crate::gateway::model::error::ModelError;
use bitrouter_ai::protocol::responses::video::VideoStreamStage;
use bitrouter_ai::types::{
    Content, FinishReason, GenerateResult, ProviderMetadata, ReasoningTextKind, StreamPart, Usage,
    set_provider_metadata,
};

/// Consume through EOF so a late failure cannot become a successful result.
/// Dropping this future drops its owned stream. Cancellation and HTTP deadlines
/// are supplied by the stream's owner; collection starts no I/O or retry itself.
///
/// The error type is preserved for callers that already apply gateway policy.
/// Usage reports are snapshots: the last report wins rather than being summed.
pub async fn collect_generate<S, E>(mut stream: S) -> std::result::Result<GenerateResult, E>
where
    S: Stream<Item = std::result::Result<StreamPart, E>> + Unpin,
    E: From<ModelError>,
{
    let mut collector = Collector::default();
    while let Some(part) = stream.next().await {
        collector.push(part?)?;
    }
    collector.finish().map_err(E::from)
}

/// Builds one model result from the parts of a single response.
#[derive(Default)]
pub(crate) struct Collector {
    content: Vec<Content>,
    native_ids: HashMap<String, u64>,
    positions: HashMap<usize, u64>,
    native_pending: Option<u64>,
    videos: BTreeMap<u64, (usize, bool)>,
    tool_indices: HashMap<String, usize>,
    text_block: Option<(String, usize)>,
    reasoning_block: Option<(String, usize)>,
    reasoning_summaries: HashMap<usize, String>,
    usage: Option<Usage>,
    usage_unavailable: bool,
    finish_reason: Option<FinishReason>,
    response_id: Option<String>,
    provider_metadata: ProviderMetadata,
}

impl Collector {
    /// Add the next part. Only usage may follow the terminal part.
    pub(crate) fn push(&mut self, part: StreamPart) -> Result<(), ModelError> {
        if self.finish_reason.is_some()
            && !matches!(
                part,
                StreamPart::Usage { .. } | StreamPart::UsageUnavailable
            )
        {
            return Err(invalid(
                "model stream emitted content or another terminal after completion",
            ));
        }
        let before = self.content.len();
        match part {
            StreamPart::ResponsesOutputItemStart { output_index, id } => {
                if output_index > u32::MAX as u64
                    || id.is_empty()
                    || self
                        .native_ids
                        .get(&id)
                        .is_some_and(|old| *old != output_index)
                    || self
                        .native_ids
                        .iter()
                        .any(|(old_id, index)| old_id != &id && *index == output_index)
                {
                    return Err(invalid("contradictory collected native item position"));
                }
                self.native_ids.insert(id, output_index);
                self.native_pending = Some(output_index);
            }
            StreamPart::ResponsesVideo {
                output_index,
                video,
                stage,
            } => {
                if output_index > u32::MAX as u64 || video.is_reference() || video.id().is_none() {
                    return Err(invalid("invalid collected video output"));
                }
                if stage == VideoStreamStage::Added {
                    video.validate_partial().map_err(invalid)?;
                } else {
                    video.validate_output().map_err(invalid)?;
                }
                let done = stage != VideoStreamStage::Added;
                if let Some((index, closed)) = self.videos.get(&output_index).copied() {
                    let Some(Content::ResponsesVideo { video: old }) = self.content.get_mut(index)
                    else {
                        return Err(invalid("collected video lost its authoritative payload"));
                    };
                    if closed || !done || !old.accepts_completion(&video) {
                        return Err(invalid("contradictory collected video snapshot"));
                    }
                    *old = video;
                    self.videos.insert(output_index, (index, done));
                } else {
                    let index = self.content.len();
                    self.content.push(Content::ResponsesVideo { video });
                    self.positions.insert(index, output_index);
                    self.videos.insert(output_index, (index, done));
                }
            }
            StreamPart::ResponsesItem { item } => {
                self.content.push(Content::ResponsesItem { item })
            }
            StreamPart::TextStart { id } => {
                self.text_block = Some((id, self.content.len()));
                self.content.push(Content::Text {
                    text: String::new(),
                    provider_metadata: Default::default(),
                });
            }
            StreamPart::TextDelta { text } => {
                append_text(
                    &mut self.content,
                    self.text_block.as_ref().map(|(_, index)| *index),
                    text,
                    false,
                )?;
            }
            StreamPart::TextEnd { id } => {
                close_block(&mut self.text_block, &id)?;
            }
            StreamPart::ReasoningStart { id, .. } => {
                self.reasoning_block = Some((id, self.content.len()));
                self.content.push(Content::Reasoning {
                    text: String::new(),
                    provider_metadata: Default::default(),
                    native: None,
                });
            }
            StreamPart::ReasoningDelta { text, source_kind } => {
                let index = append_text(
                    &mut self.content,
                    self.reasoning_block.as_ref().map(|(_, index)| *index),
                    String::new(),
                    true,
                )?;
                if source_kind == Some(ReasoningTextKind::Summary) {
                    // Summary suffixes can arrive after reasoning-text deltas.
                    // Accumulate each lane independently until the block closes.
                    self.reasoning_summaries
                        .entry(index)
                        .or_default()
                        .push_str(&text);
                } else {
                    append_text(&mut self.content, Some(index), text, true)?;
                }
            }
            StreamPart::ReasoningEnd {
                id,
                signature,
                native,
            } => {
                let index = close_block(&mut self.reasoning_block, &id)?;
                if let Some(index) = index
                    && let Some(summary) = self.reasoning_summaries.remove(&index)
                {
                    prepend_reasoning_summary(&mut self.content, index, summary)?;
                }
                if let Some(native) = native {
                    let Some(Content::Reasoning {
                        native: saved,
                        text,
                        ..
                    }) = index.and_then(|index| self.content.get_mut(index))
                    else {
                        return Err(invalid("native reasoning has no matching block"));
                    };
                    if native.visible_text() != *text {
                        return Err(invalid(
                            "native reasoning text differs from the observed block",
                        ));
                    }
                    *saved = Some(native);
                }
                if let Some(signature) = signature {
                    let Some(Content::Reasoning {
                        provider_metadata, ..
                    }) = index.and_then(|index| self.content.get_mut(index))
                    else {
                        return Err(invalid("reasoning signature has no matching block"));
                    };
                    set_provider_metadata(
                        provider_metadata,
                        "anthropic",
                        "signature",
                        signature.into(),
                    );
                }
            }
            StreamPart::ToolCallDelta {
                id,
                name,
                arguments,
                provider_metadata,
            } => {
                let index = *self.tool_indices.entry(id.clone()).or_insert_with(|| {
                    let index = self.content.len();
                    self.content.push(Content::ToolCall {
                        id,
                        name: String::new(),
                        arguments: String::new(),
                        provider_executed: false,
                        dynamic: false,
                        provider_metadata: Default::default(),
                    });
                    index
                });
                let Some(Content::ToolCall {
                    name: current_name,
                    arguments: current_arguments,
                    provider_metadata: current_metadata,
                    ..
                }) = self.content.get_mut(index)
                else {
                    return Err(invalid("tool delta has no matching call"));
                };
                if let Some(name) = name {
                    if !current_name.is_empty() && *current_name != name {
                        return Err(invalid("tool delta changed the selected call name"));
                    }
                    *current_name = name;
                }
                for (namespace, value) in provider_metadata {
                    if current_metadata
                        .get(&namespace)
                        .is_some_and(|existing| *existing != value)
                    {
                        return Err(invalid("tool delta changed native call metadata"));
                    }
                    current_metadata.insert(namespace, value);
                }
                current_arguments.push_str(&arguments);
            }
            StreamPart::ToolCallEnd { .. } => {}
            StreamPart::ServerToolCall {
                id,
                name,
                arguments,
                server_name,
                dynamic,
                mut provider_metadata,
            } => {
                if dynamic {
                    set_provider_metadata(
                        &mut provider_metadata,
                        "anthropic",
                        "type",
                        "mcp-tool-use".into(),
                    );
                    if let Some(server_name) = server_name {
                        set_provider_metadata(
                            &mut provider_metadata,
                            "anthropic",
                            "serverName",
                            server_name.into(),
                        );
                    }
                }
                self.content.push(Content::ToolCall {
                    id,
                    name,
                    arguments,
                    provider_executed: true,
                    dynamic,
                    provider_metadata,
                });
            }
            StreamPart::ServerToolResult {
                call_id,
                tool_name,
                output,
                dynamic,
                provider_metadata,
            } => self.content.push(Content::ToolResult {
                call_id,
                tool_name,
                output,
                dynamic,
                provider_metadata,
            }),
            StreamPart::File { media_type, data } => self.content.push(Content::File {
                media_type,
                data,
                filename: None,
                provider_metadata: Default::default(),
            }),
            StreamPart::Source {
                source,
                provider_metadata,
            } => {
                let active = self.text_block.as_ref().and_then(|(id, index)| {
                    self.content
                        .get_mut(*index)
                        .map(|content| (id.as_str(), content))
                });
                if !bitrouter_ai::conversion::protocol::messages::citations::collect(
                    &provider_metadata,
                    active,
                )
                .map_err(|_| invalid("invalid collected native citation"))?
                {
                    self.content.push(Content::Source {
                        source,
                        provider_metadata,
                    });
                }
            }
            StreamPart::Usage { usage: reported } => {
                if !self.usage_unavailable {
                    self.usage = Some(reported);
                }
            }
            StreamPart::UsageUnavailable => {
                self.usage_unavailable = true;
                self.usage = None;
            }
            StreamPart::ResponseStarted { id, .. } => self.response_id = Some(id),
            StreamPart::ResponseMetadata {
                provider_metadata: observed,
            } => {
                for (namespace, fields) in observed {
                    for (key, value) in fields.as_object().into_iter().flatten() {
                        set_provider_metadata(
                            &mut self.provider_metadata,
                            &namespace,
                            key,
                            value.clone(),
                        );
                    }
                }
            }
            // Marks describe stream framing, which a collected result has not.
            StreamPart::MessagesResumption { .. } => {}
            StreamPart::Finish { reason } => self.finish_reason = Some(reason),
            StreamPart::ResponseCompleted {
                id,
                status,
                incomplete_details,
                usage: reported,
                finish_reason: terminal_reason,
                source_protocol,
                ..
            } => {
                if self
                    .response_id
                    .as_ref()
                    .is_some_and(|started| *started != id)
                {
                    return Err(invalid(
                        "terminal response id differs from the started response",
                    ));
                }
                self.finish_reason = Some(match status.as_str() {
                    "completed" => terminal_reason.unwrap_or(FinishReason::Stop),
                    "incomplete" => terminal_reason.unwrap_or(FinishReason::Length),
                    _ => {
                        return Err(invalid("model stream has no successful terminal status"));
                    }
                });
                self.response_id = Some(id);
                if status == "incomplete"
                    && source_protocol == bitrouter_ai::types::ApiProtocol::Responses
                {
                    set_provider_metadata(
                        &mut self.provider_metadata,
                        "openai",
                        "incompleteFinish",
                        serde_json::json!(
                            if self.finish_reason == Some(FinishReason::ContentFilter) {
                                "content_filter"
                            } else {
                                "length"
                            }
                        ),
                    );
                }
                if let Some(details) = incomplete_details {
                    set_provider_metadata(
                        &mut self.provider_metadata,
                        "openai",
                        "incompleteDetails",
                        details,
                    );
                }
                if reported.is_some() && !self.usage_unavailable {
                    self.usage = reported;
                }
            }
        }
        for index in before..self.content.len() {
            if let Some(position) = self.native_pending {
                self.positions.entry(index).or_insert(position);
            }
        }
        Ok(())
    }

    /// The result of a response that has reached its terminal part.
    pub(crate) fn finish(mut self) -> Result<GenerateResult, ModelError> {
        if self.finish_reason.is_none() {
            return Err(invalid("model stream ended without a terminal part"));
        }
        for (index, summary) in self.reasoning_summaries {
            prepend_reasoning_summary(&mut self.content, index, summary)?;
        }
        if !self.videos.is_empty() {
            if self.videos.values().any(|(_, closed)| !closed)
                || self.positions.len() != self.content.len()
            {
                return Err(invalid(
                    "video stream has incomplete or unpositioned content",
                ));
            }
            let mut indexed: Vec<_> = self.content.into_iter().enumerate().collect();
            indexed.sort_by_key(|(index, _)| (self.positions.get(index).copied(), *index));
            self.content = indexed.into_iter().map(|(_, part)| part).collect();
        }
        if self.finish_reason == Some(FinishReason::Stop)
            && self.content.iter().any(
                |item| matches!(item,Content::ResponsesVideo {video} if video.is_client_call()),
            )
        {
            self.finish_reason = Some(FinishReason::ToolCalls);
        }
        Ok(GenerateResult {
            content: self.content,
            usage: self.usage,
            finish_reason: self.finish_reason,
            response_id: self.response_id,
            stop_details: None,
            provider_metadata: self.provider_metadata,
        })
    }
}

fn invalid(message: &str) -> ModelError {
    ModelError::InvalidResponse {
        message: message.into(),
        usage: None,
    }
}

fn prepend_reasoning_summary(
    content: &mut [Content],
    index: usize,
    mut summary: String,
) -> Result<(), ModelError> {
    let Some(Content::Reasoning { text, .. }) = content.get_mut(index) else {
        return Err(invalid("reasoning summary has no matching content block"));
    };
    summary.push_str(text);
    *text = summary;
    Ok(())
}

fn close_block(block: &mut Option<(String, usize)>, id: &str) -> Result<Option<usize>, ModelError> {
    match block.take() {
        Some((opened, index)) if opened == id => Ok(Some(index)),
        Some(_) => Err(invalid("stream block end does not match its start")),
        None => Ok(None),
    }
}

fn append_text(
    content: &mut Vec<Content>,
    index: Option<usize>,
    text: String,
    reasoning: bool,
) -> Result<usize, ModelError> {
    let actual_index = index.unwrap_or_else(|| content.len().saturating_sub(1));
    let block = if let Some(index) = index {
        content.get_mut(index)
    } else {
        content.last_mut()
    };
    match block {
        Some(Content::Text { text: current, .. }) if !reasoning => current.push_str(&text),
        Some(Content::Reasoning { text: current, .. }) if reasoning => current.push_str(&text),
        _ if index.is_some() => return Err(invalid("stream delta has no matching content block")),
        _ => {
            let index = content.len();
            content.push(if reasoning {
                Content::Reasoning {
                    text,
                    provider_metadata: Default::default(),
                    native: None,
                }
            } else {
                Content::Text {
                    text,
                    provider_metadata: Default::default(),
                }
            });
            return Ok(index);
        }
    }
    Ok(actual_index)
}

#[cfg(test)]
mod tests;
