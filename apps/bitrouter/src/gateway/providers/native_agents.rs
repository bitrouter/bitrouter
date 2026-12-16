//! Selected-target policy for native client agents. Codecs own representation;
//! Core owns whether the selected service implements those semantics.

use bitrouter_ai::conversion::admission::ReportAdmission;
use bitrouter_ai::conversion::conversion_report::{
    ConversionEffect, ConversionLocation, ConversionReason, ConversionReport,
};
use bitrouter_ai::types::{ApiProtocol, Content, NativeReasoning, Prompt, Tool};

use crate::gateway::model::target::ModelTarget;

pub(crate) fn admission(prompt: &Prompt, target: &ModelTarget) -> ConversionReport {
    let protocol = &target.api_protocol;
    let mut report = ConversionReport::default();
    let mut refuse = |location, reason, effect| {
        report.push_projection(protocol, location, reason, effect);
    };
    if bitrouter_ai::conversion::protocol::responses::has_native_video(prompt)
        && (*protocol != ApiProtocol::Responses
            || bitrouter_ai::conversion::protocol::responses::has_hosted_video(prompt)
                && !target.compatibility.responses.hosted_video
            || bitrouter_ai::conversion::protocol::responses::has_client_video(prompt)
                && !target.compatibility.responses.client_video)
    {
        refuse(
            ConversionLocation::GenerationOptions,
            ConversionReason::InputContentUnrepresentable,
            ConversionEffect::TaskSemantics,
        );
    }
    for (message, entry) in prompt.messages.iter().enumerate() {
        for (block, content) in entry.content.iter().enumerate() {
            if target.compatibility.responses.stateless
                && matches!(content, Content::ToolCall { provider_metadata, .. } | Content::ToolResult { provider_metadata, .. }
                    if bitrouter_ai::types::provider_namespace(provider_metadata, "openai").is_some_and(|fields|
                        fields.get("execution").and_then(serde_json::Value::as_str) == Some("server")
                            && matches!(fields.get("type").and_then(serde_json::Value::as_str),
                                Some("tool_search_call" | "tool_search_output"))))
            {
                refuse(
                    ConversionLocation::MessageContent { message, block },
                    ConversionReason::ProviderToolHistoryUnrepresentable,
                    ConversionEffect::TaskSemantics,
                );
            }
            if matches!(
                content,
                Content::Reasoning {
                    native: Some(NativeReasoning::Messages(_)),
                    ..
                }
            ) && (*protocol != ApiProtocol::Messages
                || !target.compatibility.messages.unsigned_thinking)
            {
                refuse(
                    ConversionLocation::MessageContent { message, block },
                    ConversionReason::ReasoningContinuityMissing,
                    ConversionEffect::TaskSemantics,
                );
            }
            if target.compatibility.responses.stateless
                && let Content::Reasoning {
                    native: Some(NativeReasoning::Responses(item)),
                    ..
                } = content
                && bitrouter_ai::conversion::admission::encrypted_content(item).is_some()
            {
                refuse(
                    ConversionLocation::MessageContent { message, block },
                    ConversionReason::NativeReasoningUnrepresentable,
                    ConversionEffect::ReplayAuthority,
                );
            }
            if *protocol == ApiProtocol::Messages
                && target.compatibility.messages.unsigned_thinking
                && let Content::Reasoning {
                    provider_metadata, ..
                } = content
                && bitrouter_ai::types::provider_namespace(provider_metadata, "anthropic")
                    .is_some_and(|fields| {
                        fields.contains_key("redactedData")
                            || fields
                                .get("redactedThinking")
                                .and_then(serde_json::Value::as_bool)
                                == Some(true)
                    })
            {
                refuse(
                    ConversionLocation::MessageContent { message, block },
                    ConversionReason::NativeReasoningUnrepresentable,
                    ConversionEffect::ReplayAuthority,
                );
            }
        }
    }
    if *protocol == ApiProtocol::Messages
        && (bitrouter_ai::conversion::protocol::agent_tools::messages_loading_history(prompt)
            || (target.compatibility.messages.unsigned_thinking
                && bitrouter_ai::conversion::protocol::agent_tools::messages_loading(prompt)))
        && !target.compatibility.messages.deferred_tool_loading
    {
        refuse(
            ConversionLocation::GenerationOptions,
            ConversionReason::HistoryContentUnrepresentable,
            ConversionEffect::TaskSemantics,
        );
    }
    if *protocol == ApiProtocol::Responses {
        if bitrouter_ai::conversion::protocol::agent_tools::responses_loading(prompt)
            && !target.compatibility.responses.client_tool_search
        {
            refuse(
                ConversionLocation::GenerationOptions,
                ConversionReason::HistoryContentUnrepresentable,
                ConversionEffect::TaskSemantics,
            );
        }
        if target.compatibility.responses.stateless {
            if ["previous_response_id", "conversation"].iter().any(|key| {
                prompt
                    .params
                    .extra
                    .get(*key)
                    .is_some_and(|value| !value.is_null())
            }) || prompt.params.store == Some(true)
            {
                refuse(
                    ConversionLocation::GenerationOptions,
                    ConversionReason::HistoryContentUnrepresentable,
                    ConversionEffect::TaskSemantics,
                );
            }
            for (tool, definition) in prompt.tools.iter().enumerate() {
                if let Tool::ProviderDefined { id, args, .. } = definition
                    && id == "openai.tool_search"
                    && args["execution"] != "client"
                {
                    refuse(
                        ConversionLocation::ToolDefinition { tool },
                        ConversionReason::ProviderToolDefinitionUnrepresentable,
                        ConversionEffect::TaskSemantics,
                    );
                }
                if let Tool::ProviderDefined { id, name, .. } = definition
                    && id == "openai.custom"
                    && name != "apply_patch"
                {
                    refuse(
                        ConversionLocation::ToolDefinition { tool },
                        ConversionReason::ProviderToolDefinitionUnrepresentable,
                        ConversionEffect::TaskSemantics,
                    );
                }
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Result, ensure};
    use bitrouter_ai::conversion::protocol::{
        InboundAdapter, OutboundAdapter,
        messages::{MessagesAdapter, MessagesDialect},
        responses::ResponsesAdapter,
    };
    use serde_json::json;

    fn target(protocol: ApiProtocol) -> ModelTarget {
        ModelTarget {
            provider_name: "fixture".into(),
            service_id: "fixture".into(),
            api_protocol: protocol,
            api_base: "http://127.0.0.1:1".into(),
            api_key: String::new(),
            credential_priority: Default::default(),
            account_label: None,
            auth_scheme: Default::default(),
            compatibility: Default::default(),
        }
    }

    #[test]
    fn stateless_target_rejects_state_and_store_without_changing_other_targets() -> Result<()> {
        let mut selected = target(ApiProtocol::Responses);
        for field in ["previous_response_id", "conversation", "store"] {
            let mut body = json!({"model":"fixture","input":"hello"});
            body[field] = if field == "store" {
                true.into()
            } else {
                "state-id".into()
            };
            let prompt = ResponsesAdapter.parse_request(body)?;
            ensure!(admission(&prompt, &selected).issues.is_empty());
            selected.compatibility.responses.stateless = true;
            ensure!(!admission(&prompt, &selected).issues.is_empty());
            selected.compatibility.responses.stateless = false;
        }
        selected.compatibility.responses.stateless = true;
        let prompt = ResponsesAdapter
            .parse_request(json!({"model":"fixture","store":false,"input":"full history"}))?;
        ensure!(admission(&prompt, &selected).issues.is_empty());
        Ok(())
    }

    #[test]
    fn unsigned_native_data_does_not_grant_selected_target_authority() -> Result<()> {
        let prompt = MessagesDialect::Deepseek.parse_request(json!({
            "model":"fixture","messages":[{"role":"assistant","content":[
                {"type":"thinking","thinking":"retained plain text"},{"type":"text","text":"answer"}
            ]}]
        }))?;
        let mut selected = target(ApiProtocol::Messages);
        ensure!(!admission(&prompt, &selected).issues.is_empty());
        selected.compatibility.messages.unsigned_thinking = true;
        ensure!(admission(&prompt, &selected).issues.is_empty());
        selected.api_protocol = ApiProtocol::Responses;
        ensure!(!admission(&prompt, &selected).issues.is_empty());
        Ok(())
    }

    #[test]
    fn pro_style_target_excludes_ignored_client_loading() -> Result<()> {
        let prompt = ResponsesAdapter.parse_request(json!({
            "model":"fixture","input":"hello",
            "tools":[{"type":"tool_search","execution":"client","parameters":{"type":"object"}}]
        }))?;
        let mut selected = target(ApiProtocol::Responses);
        selected.compatibility.responses.stateless = true;
        ensure!(!admission(&prompt, &selected).issues.is_empty());
        selected.compatibility.responses.client_tool_search = true;
        ensure!(admission(&prompt, &selected).issues.is_empty());
        Ok(())
    }

    #[test]
    fn legacy_messages_declarations_are_not_new_loading_history() -> Result<()> {
        let body = json!({
            "model":"fixture","messages":[{"role":"user","content":"hello"}],
            "tools":[
                {"name":"search","description":"Search","input_schema":{"type":"object"}},
                {"name":"weather","description":"Weather","input_schema":{"type":"object"},"defer_loading":true}
            ]
        });
        let prompt = MessagesAdapter.parse_request(body.clone())?;
        let mut selected = target(ApiProtocol::Messages);
        ensure!(admission(&prompt, &selected).issues.is_empty());
        ensure!(MessagesAdapter.render_request(&prompt)?["tools"] == body["tools"]);
        selected.compatibility.messages.unsigned_thinking = true;
        ensure!(!admission(&prompt, &selected).issues.is_empty());
        selected.compatibility.messages.deferred_tool_loading = true;
        ensure!(admission(&prompt, &selected).issues.is_empty());
        ensure!(MessagesDialect::Deepseek.render_request(&prompt)?["tools"] == body["tools"]);
        Ok(())
    }

    #[test]
    fn new_messages_loading_history_requires_an_explicit_capability() -> Result<()> {
        let prompt = MessagesAdapter.parse_request(json!({
            "model":"fixture",
            "tools":[
                {"name":"search","input_schema":{"type":"object"}},
                {"name":"weather","input_schema":{"type":"object"},"defer_loading":true}
            ],
            "messages":[
                {"role":"user","content":"hello"},
                {"role":"system","content":[{"type":"tool_addition","tool":{
                    "type":"tool_reference","name":"weather"
                }}]}
            ]
        }))?;
        let mut selected = target(ApiProtocol::Messages);
        ensure!(!admission(&prompt, &selected).issues.is_empty());
        selected.compatibility.messages.deferred_tool_loading = true;
        ensure!(admission(&prompt, &selected).issues.is_empty());
        Ok(())
    }

    #[test]
    fn server_search_is_preserved_for_stateful_targets_but_rejected_when_stateless() -> Result<()> {
        for tool in [
            json!({"type":"tool_search","execution":"server"}),
            json!({"type":"tool_search"}),
        ] {
            let body = json!({"model":"fixture","input":"hello","tools":[tool]});
            let prompt = ResponsesAdapter.parse_request(body.clone())?;
            let mut selected = target(ApiProtocol::Responses);
            ensure!(admission(&prompt, &selected).issues.is_empty());
            ensure!(ResponsesAdapter.render_request(&prompt)?["tools"] == body["tools"]);
            selected.compatibility.responses.stateless = true;
            selected.compatibility.responses.client_tool_search = true;
            ensure!(!admission(&prompt, &selected).issues.is_empty());
        }
        Ok(())
    }
}
