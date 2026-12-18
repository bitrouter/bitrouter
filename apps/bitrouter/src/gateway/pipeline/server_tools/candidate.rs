//! The prompt each fallback candidate of a loop turn receives.
//!
//! The loop sends a failed router tool call upstream as an error result. Only
//! Messages can send the error status of a tool result: Chat Completions and
//! Responses send the value alone, and GenerateContent cannot send an error
//! result at all, so admission excludes those targets. Each candidate gets
//! its own copy of the turn's prompt instead.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashSet};

use bitrouter_ai::types::{ApiProtocol, Content, Prompt, ToolResultOutput};

/// The prompt a candidate speaking `protocol` receives for a loop turn whose
/// router tools are named in `router_tools`. A target other than Messages
/// gets the results of router tool calls without their error status, as the
/// same value, so a failed call does not exclude it. Results of client tools
/// keep their status.
pub(crate) fn prompt_for_target<'a>(
    prompt: &'a Prompt,
    router_tools: &BTreeSet<String>,
    protocol: &ApiProtocol,
) -> Cow<'a, Prompt> {
    if *protocol == ApiProtocol::Messages {
        return Cow::Borrowed(prompt);
    }
    let router_calls: HashSet<&str> = prompt
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| match content {
            Content::ToolCall {
                id,
                name,
                provider_executed: false,
                ..
            } if router_tools.contains(name) => Some(id.as_str()),
            _ => None,
        })
        .collect();
    let failed_router_call = |content: &Content| {
        matches!(
            content,
            Content::ToolResult { call_id, output, .. }
                if output.is_error() && router_calls.contains(call_id.as_str())
        )
    };
    if !prompt
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .any(failed_router_call)
    {
        return Cow::Borrowed(prompt);
    }
    let mut adapted = prompt.clone();
    for content in adapted
        .messages
        .iter_mut()
        .flat_map(|message| &mut message.content)
    {
        if failed_router_call(content)
            && let Content::ToolResult { output, .. } = content
        {
            clear_error_status(output);
        }
    }
    Cow::Owned(adapted)
}

/// Replace an error result with a result of the same value.
fn clear_error_status(output: &mut ToolResultOutput) {
    match output {
        ToolResultOutput::ErrorText { value } => {
            *output = ToolResultOutput::Text {
                value: std::mem::take(value),
            };
        }
        ToolResultOutput::ErrorJson { value } => {
            *output = ToolResultOutput::Json {
                value: value.take(),
            };
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitrouter_ai::types::{Message, ProviderMetadata, Role};

    fn call(id: &str, name: &str) -> Content {
        Content::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: "{}".into(),
            provider_executed: false,
            dynamic: false,
            provider_metadata: ProviderMetadata::new(),
        }
    }

    fn result(call_id: &str, output: ToolResultOutput) -> Content {
        Content::ToolResult {
            call_id: call_id.into(),
            tool_name: None,
            output,
            dynamic: false,
            provider_metadata: ProviderMetadata::new(),
        }
    }

    fn error_text(value: &str) -> ToolResultOutput {
        ToolResultOutput::ErrorText {
            value: value.into(),
        }
    }

    /// A client tool `lookup` and router tools `search` and `fetch`, each of
    /// which failed, and a router `search` that succeeded.
    fn history() -> Prompt {
        Prompt {
            model: "m".into(),
            system: None,
            system_provider_metadata: ProviderMetadata::new(),
            messages: vec![
                Message::text(Role::User, "hi"),
                Message {
                    prefix: None,
                    role: Role::Assistant,
                    content: vec![
                        call("client", "lookup"),
                        call("text", "search"),
                        call("json", "fetch"),
                        call("ok", "search"),
                    ],
                },
                Message {
                    prefix: None,
                    role: Role::Tool,
                    content: vec![
                        result("client", error_text("client failure")),
                        result("text", error_text("router failure")),
                        result(
                            "json",
                            ToolResultOutput::ErrorJson {
                                value: serde_json::json!({"isError": true}),
                            },
                        ),
                        result(
                            "ok",
                            ToolResultOutput::Text {
                                value: "found".into(),
                            },
                        ),
                    ],
                },
            ],
            tools: Vec::new(),
            params: Default::default(),
            response_format: None,
            tool_choice: None,
            stream: false,
        }
    }

    fn router_tools() -> BTreeSet<String> {
        BTreeSet::from(["search".to_string(), "fetch".to_string()])
    }

    fn results(prompt: &Prompt) -> Vec<&ToolResultOutput> {
        prompt
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|content| match content {
                Content::ToolResult { output, .. } => Some(output),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn other_targets_get_router_results_without_error_status() {
        let prompt = history();
        for protocol in [
            ApiProtocol::ChatCompletions,
            ApiProtocol::Responses,
            ApiProtocol::Custom("generate_content".into()),
        ] {
            let adapted = prompt_for_target(&prompt, &router_tools(), &protocol);
            assert_eq!(
                results(&adapted),
                [
                    &error_text("client failure"),
                    &ToolResultOutput::Text {
                        value: "router failure".into()
                    },
                    &ToolResultOutput::Json {
                        value: serde_json::json!({"isError": true})
                    },
                    &ToolResultOutput::Text {
                        value: "found".into()
                    },
                ],
                "{protocol:?}"
            );
        }
    }

    #[test]
    fn messages_and_prompts_without_router_failures_are_not_copied() {
        let prompt = history();
        assert!(matches!(
            prompt_for_target(&prompt, &router_tools(), &ApiProtocol::Messages),
            Cow::Borrowed(_)
        ));
        // When no call in the history is to a router tool, every failure
        // keeps its status.
        let client_only = BTreeSet::from(["unused".to_string()]);
        assert!(matches!(
            prompt_for_target(&prompt, &client_only, &ApiProtocol::ChatCompletions),
            Cow::Borrowed(_)
        ));
    }
}
