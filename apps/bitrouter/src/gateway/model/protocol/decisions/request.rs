//! Admission for the current OpenAI Decisions request contract.
//! Reference: <https://developers.openai.com/api/reference/resources/decisions/methods/create>

use std::collections::{HashMap, HashSet};

use base64::Engine;
use bitrouter_ai::decisions::{
    DecisionChoiceValue, DecisionContent, DecisionInput, DecisionInputItem, DecisionInputPart,
    DecisionQuestion, DecisionRequest, DecisionRole, DecisionToolItem,
};

use super::{Result, request_error};

pub(super) fn validate_request(request: &DecisionRequest) -> Result<()> {
    text_limit(&request.model, 1_048_576, "model")?;
    if let Some(Some(identifier)) = &request.safety_identifier {
        text_limit(identifier, 128, "safety_identifier")?;
    }
    if let Some(Some(key)) = &request.prompt_cache_key {
        text_limit(key, 64, "prompt_cache_key")?;
    }
    if !(1..=400).contains(&request.questions.len()) {
        return Err(request_error("questions"));
    }
    if request.image_count() > 128 {
        return Err(request_error("input.images"));
    }
    match &request.input {
        DecisionInput::Text(text) => text_limit(text, 10_485_760, "input")?,
        DecisionInput::Messages(items) => {
            if items.len() > 131_072 {
                return Err(request_error("input"));
            }
            let mut calls = HashMap::new();
            let mut outputs = HashSet::new();
            for (index, item) in items.iter().enumerate() {
                let location = format!("input[{index}]");
                match item {
                    DecisionInputItem::Message(message) => {
                        if message.role != DecisionRole::Assistant && message.phase.is_some() {
                            return Err(request_error(&location));
                        }
                        let context = match message.role {
                            DecisionRole::User => ContentContext::User,
                            DecisionRole::Developer | DecisionRole::System => {
                                ContentContext::Instructions
                            }
                            DecisionRole::Assistant => ContentContext::Assistant,
                        };
                        validate_content(&message.content, context, &location)?;
                    }
                    DecisionInputItem::Tool(tool) => {
                        let (call_id, id, call) = match tool {
                            DecisionToolItem::FunctionCall {
                                call_id,
                                name,
                                arguments,
                                namespace,
                                id,
                                ..
                            } => {
                                validate_tool_name(name, 128, true, &location)?;
                                validate_namespace(namespace, 128, &location)?;
                                text_limit(arguments, 1_048_576, &location)?;
                                (call_id, id, Some(false))
                            }
                            DecisionToolItem::CustomToolCall {
                                call_id,
                                name,
                                input,
                                namespace,
                                id,
                                ..
                            } => {
                                validate_tool_name(name, 64, false, &location)?;
                                validate_namespace(namespace, 64, &location)?;
                                text_limit(input, 1_048_576, &location)?;
                                (call_id, id, Some(true))
                            }
                            DecisionToolItem::FunctionCallOutput {
                                call_id,
                                output,
                                id,
                                ..
                            }
                            | DecisionToolItem::CustomToolCallOutput {
                                call_id,
                                output,
                                id,
                                ..
                            } => {
                                let custom =
                                    matches!(tool, DecisionToolItem::CustomToolCallOutput { .. });
                                if calls.get(call_id) != Some(&custom) || !outputs.insert(call_id) {
                                    return Err(request_error(&location));
                                }
                                validate_content(output, ContentContext::ToolOutput, &location)?;
                                (call_id, id, None)
                            }
                        };
                        if call_id.is_empty() {
                            return Err(request_error(&location));
                        }
                        text_limit(call_id, 64, &location)?;
                        if let Some(Some(id)) = id {
                            text_limit(id, 1_048_576, &location)?;
                        }
                        if let Some(custom) = call
                            && calls.insert(call_id, custom).is_some()
                        {
                            return Err(request_error(&location));
                        }
                    }
                }
            }
        }
    }
    for (index, question) in request.questions.iter().enumerate() {
        let location = format!("questions[{index}]");
        validate_content(
            question.instructions(),
            ContentContext::Question,
            &format!("{location}.instructions"),
        )?;
        if let Some(name) = question.name() {
            text_limit(name, 1_048_576, &location)?;
        }
        match question {
            DecisionQuestion::Predicate { .. } => {}
            DecisionQuestion::Choice { choices, .. } => {
                if !(2..=255).contains(&choices.len()) {
                    return Err(request_error(&format!("{location}.choices")));
                }
                let mut seen = HashSet::new();
                for choice in choices {
                    if let DecisionChoiceValue::String(value) = &choice.value {
                        text_limit(value, 1_048_576, &location)?;
                    }
                    if !seen.insert(&choice.value) {
                        return Err(request_error(&format!("{location}.choices")));
                    }
                    if let Some(description) = &choice.description {
                        text_limit(description, 1_048_576, &location)?;
                    }
                }
            }
            DecisionQuestion::Score { levels, .. } => {
                if !(2..=10).contains(&levels.len()) {
                    return Err(request_error(&format!("{location}.levels")));
                }
                for level in levels {
                    text_limit(&level.label, 1_048_576, &location)?;
                    if let Some(description) = &level.description {
                        text_limit(description, 1_048_576, &location)?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn text_limit(text: &str, max: usize, location: &str) -> Result<()> {
    if text.chars().take(max + 1).count() > max {
        return Err(request_error(location));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ContentContext {
    User,
    Instructions,
    Assistant,
    ToolOutput,
    Question,
}

fn validate_content(
    content: &DecisionContent,
    context: ContentContext,
    location: &str,
) -> Result<()> {
    let DecisionContent::Parts(parts) = content else {
        if let DecisionContent::Text(text) = content {
            text_limit(
                text,
                if matches!(context, ContentContext::Question) {
                    1_048_576
                } else {
                    10_485_760
                },
                location,
            )?;
        }
        return Ok(());
    };
    if parts.len() > 16_384 || (matches!(context, ContentContext::Question) && parts.is_empty()) {
        return Err(request_error(location));
    }
    for part in parts {
        match part {
            DecisionInputPart::InputText {
                text,
                prompt_cache_breakpoint,
            } if !matches!(context, ContentContext::Assistant) => {
                if matches!(context, ContentContext::Question) && prompt_cache_breakpoint.is_some()
                {
                    return Err(request_error(location));
                }
                text_limit(text, 10_485_760, location)?;
            }
            DecisionInputPart::InputImage {
                image_url,
                prompt_cache_breakpoint,
                ..
            } if matches!(
                context,
                ContentContext::User | ContentContext::ToolOutput | ContentContext::Question
            ) =>
            {
                if matches!(context, ContentContext::Question) && prompt_cache_breakpoint.is_some()
                {
                    return Err(request_error(location));
                }
                validate_image(image_url, location)?;
            }
            DecisionInputPart::InputJson { .. }
                if matches!(context, ContentContext::User | ContentContext::Question) => {}
            DecisionInputPart::OutputText { text }
                if matches!(context, ContentContext::Assistant) =>
            {
                text_limit(text, 10_485_760, location)?
            }
            DecisionInputPart::Refusal { refusal }
                if matches!(context, ContentContext::Assistant) =>
            {
                text_limit(refusal, 10_485_760, location)?
            }
            _ => return Err(request_error(location)),
        }
    }
    Ok(())
}

fn validate_image(image_url: &str, location: &str) -> Result<()> {
    if image_url.len() > 1_073_741_824 {
        return Err(request_error(location));
    }
    if image_url.starts_with("http://") || image_url.starts_with("https://") {
        let url = reqwest::Url::parse(image_url).map_err(|_| request_error(location))?;
        if url.host_str().is_none() {
            return Err(request_error(location));
        }
        // Pass through to the provider. Never fetch caller-supplied URLs locally.
        return Ok(());
    }
    let (metadata, bytes) = image_url
        .split_once(',')
        .ok_or_else(|| request_error(location))?;
    if !metadata.starts_with("data:image/")
        || !metadata.ends_with(";base64")
        || bytes.is_empty()
        || base64::engine::general_purpose::STANDARD
            .decode(bytes)
            .is_err()
    {
        return Err(request_error(location));
    }
    Ok(())
}

fn validate_tool_name(name: &str, max: usize, dotted: bool, location: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > max
        || !name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-' || (dotted && byte == b'.')
        })
    {
        return Err(request_error(location));
    }
    Ok(())
}

fn validate_namespace(
    namespace: &Option<Option<String>>,
    max: usize,
    location: &str,
) -> Result<()> {
    if let Some(Some(namespace)) = namespace {
        validate_tool_name(namespace, max, false, location)?;
    }
    Ok(())
}
