//! The results of router calls in the prompt one fallback candidate of a
//! loop turn receives.
//!
//! The loop sends a failed router tool call upstream as an error result. Only
//! Messages can send the error status of a tool result: Chat Completions and
//! Responses send the value alone, and GenerateContent cannot send an error
//! result at all, so admission excludes those targets. Each candidate's copy
//! of the turn's prompt carries those results in the form its target can
//! send (see [`ServerToolLoop::prompt_for_candidate`]).
//!
//! [`ServerToolLoop::prompt_for_candidate`]:
//! super::loop_controller::ServerToolLoop::prompt_for_candidate

use std::collections::HashSet;

use bitrouter_ai::types::{ApiProtocol, Content, Prompt, ToolResultOutput};

/// Carry the results of router calls in `prompt` in the form a target
/// speaking `protocol` can send. A target other than Messages gets them
/// without their error status, as the same value, so a failed call does not
/// exclude it. A router call is a call made by the upstream, not executed by
/// a provider, to a tool `router` names. Results of client tools keep their
/// status.
pub(crate) fn carry_router_results(
    prompt: &mut Prompt,
    router: impl Fn(&str) -> bool,
    protocol: &ApiProtocol,
) {
    if *protocol == ApiProtocol::Messages {
        return;
    }
    let router_calls: HashSet<String> = prompt
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| match content {
            Content::ToolCall {
                id,
                name,
                provider_executed: false,
                ..
            } if router(name) => Some(id.clone()),
            _ => None,
        })
        .collect();
    if router_calls.is_empty() {
        return;
    }
    for content in prompt
        .messages
        .iter_mut()
        .flat_map(|message| &mut message.content)
    {
        if let Content::ToolResult {
            call_id, output, ..
        } = content
            && router_calls.contains(call_id.as_str())
        {
            clear_error_status(output);
        }
    }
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

    fn router(name: &str) -> bool {
        matches!(name, "search" | "fetch")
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
        for protocol in [
            ApiProtocol::ChatCompletions,
            ApiProtocol::Responses,
            ApiProtocol::Custom("generate_content".into()),
        ] {
            let mut prompt = history();
            carry_router_results(&mut prompt, router, &protocol);
            assert_eq!(
                results(&prompt),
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
    fn messages_and_client_tools_keep_the_error_status() {
        let mut prompt = history();
        carry_router_results(&mut prompt, router, &ApiProtocol::Messages);
        assert_eq!(prompt, history());
        // When no call in the history is to a router tool, every failure
        // keeps its status.
        carry_router_results(&mut prompt, |_| false, &ApiProtocol::ChatCompletions);
        assert_eq!(prompt, history());
    }
}
