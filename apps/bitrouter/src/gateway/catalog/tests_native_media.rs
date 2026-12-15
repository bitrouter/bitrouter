//! Manually configured native targets need positive image support, not a
//! provider-name guess. Local fixtures establish no live provider acceptance.

use super::validate_generation;
use crate::config::routing_table::resolve_route_chain;
use crate::gateway::caller::CallerContext;
use crate::gateway::error::BitrouterError;
use crate::gateway::pipeline::builder::PipelineBuilder;
use crate::gateway::pipeline::context::PipelineContext;
use crate::gateway::pipeline::executor::{Executor, HttpExecutor};
use crate::gateway::pipeline::routing::{RoutingPrefs, StaticRoutingTable};
use crate::gateway::pipeline::types::{PipelineRequest, RoutingTarget};
use anyhow::{Context, Result, ensure};
use bitrouter_ai::conversion::protocol::{
    InboundAdapter, chat_completions::ChatCompletionsAdapter, messages::MessagesAdapter,
    responses::ResponsesAdapter,
};
use bitrouter_ai::types::{
    ApiProtocol, Capability, Content, Prompt, Role, ToolResultContentPart, ToolResultOutput,
};
use serde_json::{Value, json};
use std::sync::Arc;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn native_settings(protocol: &ApiProtocol) -> Value {
    match protocol {
        ApiProtocol::ChatCompletions => {
            json!({"chat_completions":{"file_format":"deepseek_flat"}})
        }
        ApiProtocol::Messages => json!({"messages":{"unsigned_thinking":true}}),
        ApiProtocol::Responses => json!({"responses":{"stateless":true}}),
        _ => json!({}),
    }
}

fn configured_target(
    protocol: &ApiProtocol,
    base: &str,
    compatibility: Value,
    capabilities: Option<Value>,
) -> Result<RoutingTarget> {
    let mut model = json!({
        "id":"fixture-model", "api_protocol":protocol.as_str(), "compatibility":compatibility
    });
    if let Some(capabilities) = capabilities {
        model["capabilities"] = capabilities;
    }
    let config = crate::config::parse(&serde_json::to_string(&json!({
        "registry":{"enabled":false},
        "providers":{"fixture":{
            "api_base":base, "api_key":"fixture-key", "models":[model]
        }}
    }))?)?;
    let selected = resolve_route_chain(&config, "fixture-model", &RoutingPrefs::default())?
        .into_iter()
        .next()
        .context("missing configured target")?;
    ensure!(selected.registry.is_none());
    ensure!(selected.api_protocol == *protocol);
    Ok(selected)
}

fn image_requests(protocol: &ApiProtocol) -> Result<Vec<Prompt>> {
    let url = "https://example.invalid/known-image.png";
    match protocol {
        ApiProtocol::ChatCompletions => {
            let image = json!({"type":"image_url","image_url":{"url":url}});
            let mut prompts = Vec::new();
            for role in ["user", "system", "developer"] {
                prompts.push(ChatCompletionsAdapter.parse_request(json!({
                    "model":"fixture-model","messages":[{"role":role,"content":[image]}]
                }))?);
            }
            prompts.push(ChatCompletionsAdapter.parse_request(json!({
                "model":"fixture-model","messages":[
                    {"role":"assistant","content":null,"tool_calls":[
                        {"id":"call-one","type":"function","function":{"name":"screenshot","arguments":"{}"}}
                    ]},
                    {"role":"tool","tool_call_id":"call-one","content":[image]}
                ]
            }))?);
            Ok(prompts)
        }
        ApiProtocol::Messages => {
            let mut prompts = Vec::new();
            for source in [
                json!({"type":"url","url":url}),
                json!({"type":"file","file_id":"file-api-image"}),
            ] {
                let image = json!({"type":"image","source":source});
                prompts.push(MessagesAdapter.parse_request(json!({
                    "model":"fixture-model","max_tokens":16,
                    "messages":[{"role":"user","content":[image]}]
                }))?);
                prompts.push(MessagesAdapter.parse_request(json!({
                    "model":"fixture-model","max_tokens":16,"messages":[
                        {"role":"assistant","content":[
                            {"type":"tool_use","id":"call-one","name":"screenshot","input":{}}
                        ]},
                        {"role":"user","content":[
                            {"type":"tool_result","tool_use_id":"call-one","content":[image]}
                        ]}
                    ]
                }))?);
            }
            Ok(prompts)
        }
        ApiProtocol::Responses => {
            let image = json!({"type":"input_image","image_url":url});
            let mut prompts = Vec::new();
            for role in ["user", "system", "developer"] {
                prompts.push(ResponsesAdapter.parse_request(json!({
                    "model":"fixture-model","input":[{"role":role,"content":[image]}]
                }))?);
            }
            for image in [
                image,
                json!({"type":"input_image","file_id":"file-api-image"}),
            ] {
                prompts.push(ResponsesAdapter.parse_request(json!({
                    "model":"fixture-model","input":[
                        {"type":"function_call","call_id":"call-one","name":"screenshot","arguments":"{}"},
                        {"type":"function_call_output","call_id":"call-one","output":[image]}
                    ]
                }))?);
            }
            Ok(prompts)
        }
        _ => anyhow::bail!("fixture requires a native generation protocol"),
    }
}

#[test]
fn configured_native_images_require_positive_support_on_the_selected_wire() -> Result<()> {
    let executor = HttpExecutor::with_defaults()?;
    for protocol in [
        ApiProtocol::ChatCompletions,
        ApiProtocol::Messages,
        ApiProtocol::Responses,
    ] {
        let prompts = image_requests(&protocol)?;
        for capabilities in [
            None,
            Some(json!([])),
            Some(json!(["tools", "reasoning", "file_input"])),
        ] {
            let target = configured_target(
                &protocol,
                "https://example.invalid",
                native_settings(&protocol),
                capabilities,
            )?;
            for prompt in &prompts {
                ensure!(matches!(
                    validate_generation(&target, prompt),
                    Err(BitrouterError::Incompatible { .. })
                ));
                for stream in [false, true] {
                    ensure!(matches!(
                        executor.preflight(&target, prompt, stream),
                        Err(BitrouterError::Incompatible { .. })
                    ));
                }
            }
        }
        let target = configured_target(
            &protocol,
            "https://example.invalid",
            native_settings(&protocol),
            Some(json!(["image_input"])),
        )?;
        ensure!(target.model_constraints.capabilities == vec![Capability::ImageInput]);
        for prompt in &prompts {
            validate_generation(&target, prompt)?;
            executor.preflight(&target, prompt, false)?;
        }
    }
    Ok(())
}

#[test]
fn unannotated_generic_targets_and_other_wire_settings_keep_legacy_admission() -> Result<()> {
    for protocol in [
        ApiProtocol::ChatCompletions,
        ApiProtocol::Messages,
        ApiProtocol::Responses,
    ] {
        let other_wire = if protocol == ApiProtocol::ChatCompletions {
            ApiProtocol::Messages
        } else {
            ApiProtocol::ChatCompletions
        };
        for settings in [json!({}), native_settings(&other_wire)] {
            let target = configured_target(
                &protocol,
                "https://api.deepseek.com",
                settings,
                Some(json!(["tools"])),
            )?;
            for prompt in image_requests(&protocol)? {
                validate_generation(&target, &prompt)?;
            }
        }
    }
    Ok(())
}

#[test]
fn opaque_file_ids_do_not_prove_images_even_inside_tool_results() -> Result<()> {
    let mut prompt = ChatCompletionsAdapter.parse_request(json!({
        "model":"fixture-model",
        "messages":[{"role":"user","content":[{"type":"file","file_id":"file-api-opaque"}]}]
    }))?;
    for protocol in [
        ApiProtocol::ChatCompletions,
        ApiProtocol::Messages,
        ApiProtocol::Responses,
    ] {
        for capabilities in [None, Some(json!(["image_input"]))] {
            let target = configured_target(
                &protocol,
                "https://example.invalid",
                native_settings(&protocol),
                capabilities,
            )?;
            ensure!(matches!(
                validate_generation(&target, &prompt),
                Err(BitrouterError::Incompatible { .. })
            ));
        }
        let target = configured_target(
            &protocol,
            "https://example.invalid",
            native_settings(&protocol),
            Some(json!(["file_input"])),
        )?;
        validate_generation(&target, &prompt)?;
    }
    let first = prompt.messages.first_mut().context("missing opaque file")?;
    first.role = Role::Tool;
    first.content = vec![Content::ToolResult {
        call_id: "call-one".into(),
        tool_name: None,
        output: ToolResultOutput::Content {
            value: vec![ToolResultContentPart::FileId {
                media_type: None,
                id: "file-api-opaque".into(),
            }],
        },
        dynamic: false,
        provider_metadata: Default::default(),
    }];
    let target = configured_target(
        &ApiProtocol::ChatCompletions,
        "https://example.invalid",
        native_settings(&ApiProtocol::ChatCompletions),
        Some(json!(["file_input"])),
    )?;
    validate_generation(&target, &prompt)?;
    let image_only = configured_target(
        &ApiProtocol::ChatCompletions,
        "https://example.invalid",
        native_settings(&ApiProtocol::ChatCompletions),
        Some(json!(["image_input"])),
    )?;
    ensure!(matches!(
        validate_generation(&image_only, &prompt),
        Err(BitrouterError::Incompatible { .. })
    ));
    if let Content::ToolResult {
        output: ToolResultOutput::Content { value },
        ..
    } = &mut prompt.messages[0].content[0]
    {
        value[0] = ToolResultContentPart::FileId {
            media_type: Some("image/png".into()),
            id: "file-api-opaque".into(),
        };
    }
    ensure!(matches!(
        validate_generation(&target, &prompt),
        Err(BitrouterError::Incompatible { .. })
    ));
    validate_generation(&image_only, &prompt)?;
    Ok(())
}

#[tokio::test]
async fn configured_native_image_rejection_keeps_supported_fallback_eligible() -> Result<()> {
    for protocol in [
        ApiProtocol::ChatCompletions,
        ApiProtocol::Messages,
        ApiProtocol::Responses,
    ] {
        let server = MockServer::start().await;
        let (suffix, response) = match protocol {
            ApiProtocol::ChatCompletions => (
                "/chat/completions",
                json!({
                    "id":"image-result","object":"chat.completion","model":"fixture-model",
                    "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
                }),
            ),
            ApiProtocol::Messages => (
                "/messages",
                json!({
                    "id":"image-result","type":"message","role":"assistant","model":"fixture-model",
                    "content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn",
                    "usage":{"input_tokens":1,"output_tokens":1}
                }),
            ),
            ApiProtocol::Responses => (
                "/responses",
                json!({
                    "id":"image-result","object":"response","status":"completed","model":"fixture-model",
                    "output":[{"type":"message","id":"message-one","role":"assistant","status":"completed",
                        "content":[{"type":"output_text","text":"ok","annotations":[]}]}],
                    "usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}
                }),
            ),
            _ => anyhow::bail!("fixture requires a native generation protocol"),
        };
        Mock::given(method("POST"))
            .and(path(suffix))
            .respond_with(ResponseTemplate::new(200).set_body_json(response))
            .expect(1)
            .mount(&server)
            .await;
        let mut unsupported = configured_target(
            &protocol,
            &format!("{}/no-send", server.uri()),
            native_settings(&protocol),
            None,
        )?;
        unsupported.provider_name = "unsupported".into();
        let mut supported = configured_target(
            &protocol,
            &server.uri(),
            native_settings(&protocol),
            Some(json!(["image_input"])),
        )?;
        supported.provider_name = "supported".into();
        let table = Arc::new(StaticRoutingTable::new());
        table.insert("fixture-model", vec![unsupported, supported]);
        let mut builder = PipelineBuilder::new();
        builder
            .routing_table(table)
            .executor(Arc::new(HttpExecutor::with_defaults()?));
        let pipeline = Arc::new(builder.build()?);
        let prompt = image_requests(&protocol)?
            .into_iter()
            .next()
            .context("missing user image")?;
        let result = pipeline
            .execute(PipelineRequest::new(
                "fixture-model",
                CallerContext::local(),
                prompt,
            ))
            .await?;
        ensure!(result.result.generation().is_some());
        let sent = server
            .received_requests()
            .await
            .context("missing HTTP inventory")?;
        ensure!(sent.len() == 1 && sent[0].url.path() == suffix);
    }
    Ok(())
}

#[tokio::test]
async fn unsupported_configured_native_images_never_send_a_provider_request() -> Result<()> {
    let server = MockServer::start().await;
    let executor = HttpExecutor::with_defaults()?;
    for protocol in [
        ApiProtocol::ChatCompletions,
        ApiProtocol::Messages,
        ApiProtocol::Responses,
    ] {
        let target = configured_target(
            &protocol,
            &server.uri(),
            native_settings(&protocol),
            Some(json!(["tools", "reasoning", "file_input"])),
        )?;
        for prompt in image_requests(&protocol)? {
            let context = PipelineContext::new(PipelineRequest::new(
                "fixture-model",
                CallerContext::local(),
                prompt.clone(),
            ));
            ensure!(matches!(
                executor.execute(&target, &prompt, &context).await,
                Err(BitrouterError::Incompatible { .. })
            ));
            ensure!(matches!(
                executor.execute_stream(&target, &prompt, &context).await,
                Err(BitrouterError::Incompatible { .. })
            ));
        }
    }
    ensure!(
        server
            .received_requests()
            .await
            .context("missing HTTP inventory")?
            .is_empty()
    );
    Ok(())
}
