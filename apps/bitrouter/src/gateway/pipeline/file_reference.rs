//! Route affinity for provider file references.
//!
//! A file id issued by a provider's file API resolves only at the provider
//! account that issued it, whatever wire protocol carries it. A request that
//! carries one is therefore routed to one provider, within the protocol family
//! the reference arrived on, and dispatched to exactly one target: candidates
//! that cannot represent the request are skipped as usual, and the first
//! dispatched target's failure is final ([`SingleDispatch`]).
//! See `specs/behavior/gateway/file-inputs.md`.

use crate::gateway::error::{BitrouterError, Result};
use crate::gateway::pipeline::types::RoutingTarget;
use bitrouter_ai::types::{
    ApiProtocol, Content, DataContent, Prompt, ToolResultContentPart, ToolResultOutput,
};

/// Whether any message content or tool-result part carries a provider file
/// reference.
pub(crate) fn carries_provider_file(prompt: &Prompt) -> bool {
    prompt
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .any(|content| match content {
            Content::Document { document, .. } => document.file_ids().next().is_some(),
            Content::ResponsesVideo { video } => video.file_id().is_some(),
            Content::File {
                data: DataContent::ProviderFile { .. },
                ..
            } => true,
            Content::ToolResult {
                output: ToolResultOutput::Content { value },
                ..
            } => value.iter().any(|part| {
                matches!(
                    part,
                    ToolResultContentPart::FileId { .. }
                        | ToolResultContentPart::Media {
                            data: DataContent::ProviderFile { .. },
                            ..
                        }
                )
            }),
            _ => false,
        })
}

/// Request extension: an upstream failure is final, with no fallback to a
/// later candidate.
#[derive(Debug)]
pub(crate) struct SingleDispatch;

/// Restrict the chain to targets that can resolve the request's provider file
/// references, keeping their order, or refuse the request. A request built in
/// code, with no inbound protocol, keeps every protocol of the provider.
pub(crate) fn pin_provider_file_route(
    chain: &mut Vec<RoutingTarget>,
    inbound: Option<&ApiProtocol>,
) -> Result<()> {
    if let Some(first) = chain.first()
        && chain
            .iter()
            .any(|target| target.provider_name != first.provider_name)
    {
        return Err(BitrouterError::bad_request(
            "a provider file reference resolves only at the provider that issued it; \
             route the request to one provider as provider:model",
        ));
    }
    let family: &[ApiProtocol] = match inbound {
        None => return Ok(()),
        Some(ApiProtocol::Messages) => &[ApiProtocol::Messages],
        Some(ApiProtocol::ChatCompletions | ApiProtocol::Responses) => {
            &[ApiProtocol::ChatCompletions, ApiProtocol::Responses]
        }
        Some(_) => {
            return Err(BitrouterError::bad_request(
                "a provider file reference needs a Chat Completions, Responses or Messages request",
            ));
        }
    };
    chain.retain(|target| family.contains(&target.api_protocol));
    if chain.is_empty() {
        return Err(BitrouterError::bad_request(
            "no route target speaks the protocol family of the provider file reference",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(provider: &str, account: Option<&str>, protocol: ApiProtocol) -> RoutingTarget {
        RoutingTarget {
            executions: None,
            registry: None,
            provider_name: provider.to_string(),
            service_id: "model".to_string(),
            api_base: "https://example.invalid".to_string(),
            api_key: String::new(),
            api_protocol: protocol,
            chat_token_limit_field: None,
            chat_supports_store: None,
            chat_supports_stream_options: None,
            chat_google_extensions: false,
            compatibility: Default::default(),
            reasoning_effort: None,
            model_constraints: Default::default(),
            account_label: account.map(str::to_string),
            api_key_override: None,
            api_base_override: None,
            auth_scheme: Default::default(),
            headers: Default::default(),
        }
    }

    fn prompt_with(content: Content) -> Prompt {
        Prompt {
            model: "model".to_string(),
            system: None,
            system_provider_metadata: Default::default(),
            messages: vec![bitrouter_ai::types::Message {
                prefix: None,
                role: bitrouter_ai::types::Role::User,
                content: vec![content],
            }],
            tools: Vec::new(),
            params: Default::default(),
            response_format: None,
            tool_choice: None,
            stream: false,
        }
    }

    #[test]
    fn detects_references_in_content_and_tool_output() {
        let file = |data| Content::File {
            media_type: "application/pdf".to_string(),
            data,
            filename: None,
            provider_metadata: Default::default(),
        };
        assert!(carries_provider_file(&prompt_with(file(
            DataContent::ProviderFile {
                id: "file-1".to_string()
            }
        ))));
        assert!(!carries_provider_file(&prompt_with(file(
            DataContent::Url {
                url: "https://example.invalid/a.pdf".to_string()
            }
        ))));
        assert!(carries_provider_file(&prompt_with(Content::ToolResult {
            call_id: "c".to_string(),
            tool_name: None,
            output: ToolResultOutput::Content {
                value: vec![ToolResultContentPart::FileId {
                    media_type: None,
                    id: "file-2".to_string(),
                }],
            },
            dynamic: false,
            provider_metadata: Default::default(),
        })));
    }

    #[test]
    fn deepseek_system_and_tool_references_keep_existing_affinity() -> Result<()> {
        use bitrouter_ai::conversion::protocol::{
            InboundAdapter, chat_completions::ChatCompletionsAdapter,
        };
        for role in ["system", "developer", "tool"] {
            let prompt = ChatCompletionsAdapter.parse_request(serde_json::json!({
                "model":"model",
                "messages":[{"role":role,"tool_call_id":"call","content":[{"type":"file","file_id":"file-api-one"}]}]
            })).map_err(|error| BitrouterError::bad_request(error.to_string()))?;
            assert!(carries_provider_file(&prompt));
            let mut mixed = vec![
                target("deepseek", Some("primary"), ApiProtocol::ChatCompletions),
                target("other", Some("backup"), ApiProtocol::ChatCompletions),
            ];
            assert!(
                pin_provider_file_route(&mut mixed, Some(&ApiProtocol::ChatCompletions)).is_err()
            );
            let mut family = vec![
                target("deepseek", Some("primary"), ApiProtocol::Messages),
                target("deepseek", Some("primary"), ApiProtocol::ChatCompletions),
            ];
            pin_provider_file_route(&mut family, Some(&ApiProtocol::ChatCompletions))?;
            assert_eq!(family.len(), 1);
            assert_eq!(family[0].api_protocol, ApiProtocol::ChatCompletions);
        }
        Ok(())
    }

    #[test]
    fn keeps_declared_account_order() -> Result<()> {
        let mut chain = vec![
            target("openai", Some("primary"), ApiProtocol::Responses),
            target("openai", Some("backup"), ApiProtocol::Responses),
        ];
        pin_provider_file_route(&mut chain, Some(&ApiProtocol::ChatCompletions))?;
        assert_eq!(chain[0].account_label.as_deref(), Some("primary"));
        Ok(())
    }

    #[test]
    fn native_audio_references_use_the_existing_provider_affinity_boundary() -> Result<()> {
        use bitrouter_ai::conversion::protocol::{
            InboundAdapter, OutboundAdapter, responses::ResponsesAdapter,
        };
        let prompt = ResponsesAdapter
            .parse_request(serde_json::json!({
                "model":"fixture","input":[{"role":"user","content":[
                    {"type":"input_audio","file_id":"file-recording"}
                ]}]
            }))
            .map_err(|error| BitrouterError::bad_request(error.to_string()))?;
        assert!(carries_provider_file(&prompt));
        let mut mixed = vec![
            target("issuer", Some("primary"), ApiProtocol::Responses),
            target("other", Some("primary"), ApiProtocol::Responses),
        ];
        assert!(pin_provider_file_route(&mut mixed, Some(&ApiProtocol::Responses)).is_err());
        let mut chain = vec![
            target("issuer", Some("primary"), ApiProtocol::Responses),
            target("issuer", Some("backup"), ApiProtocol::Responses),
        ];
        pin_provider_file_route(&mut chain, Some(&ApiProtocol::Responses))?;
        assert_eq!(chain[0].account_label.as_deref(), Some("primary"));
        assert!(
            bitrouter_ai::conversion::protocol::chat_completions::ChatCompletionsAdapter
                .render_request(&prompt)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn hosted_video_sources_keep_provider_and_account_affinity() -> Result<()> {
        use bitrouter_ai::conversion::protocol::{InboundAdapter, responses::ResponsesAdapter};
        let prompt = ResponsesAdapter
            .parse_request(serde_json::json!({"model":"fixture",
            "tools":[{"type":"video_read","execution":"server"}],"input":[{"role":"user","content":[
                {"type":"input_video_reference","execution":"server","file_id":"file-video"}
            ]}]}))
            .map_err(|error| BitrouterError::bad_request(error.to_string()))?;
        assert!(carries_provider_file(&prompt));
        let video = serde_json::from_value(serde_json::json!({
            "type":"video_read_call","id":"item","call_id":"call","file_id":"file-video",
            "execution":"server","status":"completed"
        }))
        .map_err(|_| BitrouterError::internal("invalid video fixture"))?;
        assert!(carries_provider_file(&prompt_with(
            Content::ResponsesVideo {
                video: Box::new(video)
            }
        )));
        let mut chain = vec![
            target("issuer", Some("primary"), ApiProtocol::Responses),
            target("other", Some("backup"), ApiProtocol::Responses),
        ];
        assert!(pin_provider_file_route(&mut chain, Some(&ApiProtocol::Responses)).is_err());
        let mut chain = vec![
            target("issuer", Some("primary"), ApiProtocol::Responses),
            target("issuer", Some("backup"), ApiProtocol::Responses),
        ];
        pin_provider_file_route(&mut chain, Some(&ApiProtocol::Responses))?;
        assert_eq!(chain[0].account_label.as_deref(), Some("primary"));
        Ok(())
    }

    #[test]
    fn client_video_ids_are_not_provider_file_references() -> Result<()> {
        use bitrouter_ai::conversion::protocol::{InboundAdapter, responses::ResponsesAdapter};
        let prompt=ResponsesAdapter.parse_request(serde_json::json!({"model":"fixture",
            "tools":[{"type":"video_read","execution":"client"}],"input":[{"role":"user","content":[
                {"type":"input_video_reference","execution":"client","video_id":"file-application-handle"}
            ]}]})).map_err(|error|BitrouterError::bad_request(error.to_string()))?;
        assert!(!carries_provider_file(&prompt));
        let video=serde_json::from_value(serde_json::json!({
            "type":"video_read_call","id":"item","call_id":"call","video_id":"file-application-handle",
            "execution":"client","status":"completed"
        })).map_err(|_|BitrouterError::internal("invalid video fixture"))?;
        assert!(!carries_provider_file(&prompt_with(
            Content::ResponsesVideo {
                video: Box::new(video)
            }
        )));
        Ok(())
    }

    #[test]
    fn refuses_more_than_one_provider() {
        let mut chain = vec![
            target("openai", None, ApiProtocol::Responses),
            target("azure", None, ApiProtocol::Responses),
        ];
        assert!(pin_provider_file_route(&mut chain, Some(&ApiProtocol::Responses)).is_err());
    }

    #[test]
    fn keeps_the_reference_in_its_protocol_family() -> Result<()> {
        let mut chain = vec![
            target("gateway", None, ApiProtocol::ChatCompletions),
            target("gateway", None, ApiProtocol::Messages),
        ];
        pin_provider_file_route(&mut chain, Some(&ApiProtocol::Messages))?;
        assert_eq!(chain[0].api_protocol, ApiProtocol::Messages);

        let mut chain = vec![target("gateway", None, ApiProtocol::Messages)];
        assert!(pin_provider_file_route(&mut chain, Some(&ApiProtocol::Responses)).is_err());
        Ok(())
    }
}
