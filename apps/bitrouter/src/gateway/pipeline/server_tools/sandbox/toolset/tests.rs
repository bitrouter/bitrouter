use std::collections::HashMap;
use std::sync::Arc;

use anyhow::ensure;

use super::*;
use crate::gateway::caller::CallerContext;
use crate::gateway::pipeline::server_tools::approval::AllowAll;
use crate::gateway::pipeline::server_tools::config::ServerToolLoopConfig;
use crate::gateway::pipeline::server_tools::loop_controller::ServerToolLoop;
use crate::gateway::pipeline::server_tools::sandbox::registry::ClientProtocol;
use crate::gateway::pipeline::server_tools::sandbox::selection::sandbox_plan_plugin_id;
use crate::gateway::pipeline::server_tools::toolset::ToolsetRegistry;
use bitrouter_ai::conversion::protocol::messages::MessagesAdapter;
use bitrouter_ai::conversion::protocol::responses::ResponsesAdapter;
use bitrouter_ai::conversion::protocol::{InboundAdapter, OutboundAdapter};
use bitrouter_ai::types::{
    GenerationParams, Message, MessagesCompatibility, ModelCompatibility, ResponsesCompatibility,
    Role, ToolChoice,
};

type TestResult = anyhow::Result<()>;

fn target(protocol: ApiProtocol, client_shell: bool, client_bash_editor: bool) -> RoutingTarget {
    RoutingTarget {
        executions: None,
        registry: None,
        provider_name: format!("{protocol:?}"),
        service_id: "m".to_owned(),
        api_base: "https://example.invalid".to_owned(),
        api_key: "k".to_owned(),
        api_protocol: protocol,
        compatibility: ModelCompatibility {
            responses: ResponsesCompatibility {
                client_shell,
                ..Default::default()
            },
            messages: MessagesCompatibility {
                client_bash_editor,
                ..Default::default()
            },
            ..Default::default()
        },
        chat_token_limit_field: None,
        chat_supports_store: None,
        chat_supports_stream_options: None,
        chat_google_extensions: false,
        reasoning_effort: None,
        model_constraints: Default::default(),
        account_label: None,
        api_key_override: None,
        api_base_override: None,
        auth_scheme: Default::default(),
        headers: Vec::new(),
    }
}

/// Every kind of target, labeled.
fn targets() -> [(&'static str, RoutingTarget); 5] {
    [
        (
            "responses+client_shell",
            target(ApiProtocol::Responses, true, false),
        ),
        ("responses", target(ApiProtocol::Responses, false, false)),
        (
            "messages+client_bash_editor",
            target(ApiProtocol::Messages, false, true),
        ),
        ("messages", target(ApiProtocol::Messages, false, false)),
        ("chat", target(ApiProtocol::ChatCompletions, false, false)),
    ]
}

fn ctx(plan: Option<SandboxPlan>) -> anyhow::Result<ToolContext> {
    let mut metadata = HashMap::new();
    if let Some(plan) = plan {
        metadata.insert(
            sandbox_plan_plugin_id().clone(),
            serde_json::to_value(plan)?,
        );
    }
    Ok(ToolContext::new(CallerContext::local(), metadata))
}

fn plan(protocol: ClientProtocol) -> Option<SandboxPlan> {
    Some(SandboxPlan {
        protocol,
        container_id: None,
    })
}

fn client_function(name: &str) -> Tool {
    Tool::Function {
        name: name.to_owned(),
        description: None,
        parameters: json!({"type": "object"}),
        strict: None,
        provider_metadata: ProviderMetadata::new(),
    }
}

fn base(tools: Vec<Tool>) -> Prompt {
    Prompt {
        model: "m".to_owned(),
        system: None,
        system_provider_metadata: ProviderMetadata::new(),
        messages: vec![Message::text(Role::User, "hi")],
        tools,
        params: GenerationParams::default(),
        response_format: None,
        tool_choice: None,
        stream: false,
    }
}

/// A Responses client's request with a container `shell`.
fn responses_request() -> Prompt {
    base(vec![
        client_function("lookup"),
        native(
            "openai.shell",
            "shell",
            json!({"environment": {"type": "container_auto"}}),
        ),
    ])
}

/// A Messages client's request with `code_execution` and a container.
fn messages_request() -> Prompt {
    let mut prompt = base(vec![
        client_function("lookup"),
        native(
            "anthropic.code_execution_20260120",
            "code_execution",
            json!({}),
        ),
    ]);
    prompt.params.extra_protocol = Some(ApiProtocol::Messages);
    prompt
        .params
        .extra
        .insert("container".to_owned(), json!("container_br00ff"));
    prompt
}

/// The loop's working prompt for `base`.
async fn working(base: &Prompt, ctx: &ToolContext) -> anyhow::Result<Prompt> {
    let loop_ = ServerToolLoop::new(
        ToolsetRegistry::new(vec![Arc::new(SandboxToolset)]),
        ServerToolLoopConfig::default(),
        Arc::new(AllowAll),
    );
    Ok(loop_.inject(base, ctx).await?.0)
}

fn describe(tools: &[Tool]) -> Vec<String> {
    tools
        .iter()
        .map(|tool| match tool {
            Tool::Function { name, .. } => format!("function {name}"),
            Tool::ProviderDefined { id, name, args, .. } => format!("{id} {name} {args}"),
        })
        .collect()
}

fn adapted(prompt: &Prompt, target: &RoutingTarget, ctx: &ToolContext) -> anyhow::Result<Prompt> {
    let mut adapted = prompt.clone();
    ensure!(
        SandboxToolset.adapt_for_target(&mut adapted, target, ctx)?,
        "{target:?} was excluded"
    );
    Ok(adapted)
}

#[tokio::test]
async fn advertises_the_portable_tools_only_with_a_plan() -> TestResult {
    let emulated = ctx(plan(ClientProtocol::Responses))?;
    assert_eq!(
        describe(&SandboxToolset.list_tools(&emulated).await?),
        [
            "function shell",
            "function apply_patch",
            "function bash",
            "function str_replace_based_edit_tool"
        ]
    );
    assert!(SandboxToolset.list_tools(&ctx(None)?).await?.is_empty());
    // The loop strips the hosted `shell` it replaces. `code_execution` has
    // another name and is left for the adaptation.
    assert_eq!(
        describe(&working(&responses_request(), &emulated).await?.tools),
        [
            "function lookup",
            "function shell",
            "function apply_patch",
            "function bash",
            "function str_replace_based_edit_tool"
        ]
    );
    let messages = working(&messages_request(), &ctx(plan(ClientProtocol::Messages))?).await?;
    assert_eq!(
        describe(&messages.tools[..2]),
        [
            "function lookup",
            "anthropic.code_execution_20260120 code_execution {}"
        ]
    );
    Ok(())
}

#[tokio::test]
async fn each_target_gets_its_dialect_in_place_of_the_hosted_tool() -> TestResult {
    let native_openai = [
        "function lookup",
        r#"openai.shell shell {"environment":{"type":"local"}}"#,
        "openai.apply_patch apply_patch {}",
    ];
    let function_shell = ["function lookup", "function shell"];
    let native_anthropic = [
        "function lookup",
        "anthropic.bash_20250124 bash {}",
        "anthropic.text_editor_20250728 str_replace_based_edit_tool {}",
    ];
    let function_bash = [
        "function lookup",
        "function bash",
        "function str_replace_based_edit_tool",
    ];
    for (request, protocol) in [
        (responses_request(), ClientProtocol::Responses),
        (messages_request(), ClientProtocol::Messages),
    ] {
        let ctx = ctx(plan(protocol))?;
        let working = working(&request, &ctx).await?;
        for ((label, target), expected) in targets().into_iter().zip([
            &native_openai[..],
            &function_shell[..],
            &native_anthropic[..],
            &function_bash[..],
            &function_bash[..],
        ]) {
            let adapted = adapted(&working, &target, &ctx)?;
            assert_eq!(describe(&adapted.tools), expected, "{protocol:?} {label}");
            assert!(
                !adapted.params.extra.contains_key("container"),
                "{protocol:?} {label}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn function_dialects_copy_the_native_input_shapes() -> TestResult {
    let ctx = ctx(plan(ClientProtocol::Responses))?;
    let working = working(&responses_request(), &ctx).await?;
    let shell = adapted(
        &working,
        &target(ApiProtocol::Responses, false, false),
        &ctx,
    )?;
    let Some(Tool::Function { parameters, .. }) = shell.tools.last() else {
        anyhow::bail!("no function shell");
    };
    assert_eq!(
        parameters["required"],
        json!(["commands", "timeout_ms", "max_output_length"])
    );
    let bash = adapted(
        &working,
        &target(ApiProtocol::ChatCompletions, false, false),
        &ctx,
    )?;
    let [
        _,
        Tool::Function {
            parameters: bash_input,
            ..
        },
        Tool::Function {
            parameters: editor_input,
            ..
        },
    ] = bash.tools.as_slice()
    else {
        anyhow::bail!("no function bash and editor");
    };
    assert_eq!(bash_input["properties"]["restart"]["type"], "boolean");
    assert_eq!(
        editor_input["properties"]["command"]["enum"],
        json!(["view", "create", "str_replace", "insert"])
    );
    assert_eq!(editor_input["required"], json!(["command", "path"]));
    Ok(())
}

/// Render `prompt` for `protocol` and parse the body back as a client
/// request of the same protocol.
fn round_trip(protocol: &ApiProtocol, prompt: &Prompt) -> anyhow::Result<(Value, Prompt)> {
    let (outbound, inbound): (&dyn OutboundAdapter, &dyn InboundAdapter) = match protocol {
        ApiProtocol::Responses => (&ResponsesAdapter, &ResponsesAdapter),
        _ => (&MessagesAdapter, &MessagesAdapter),
    };
    let body = outbound.render_request(prompt)?;
    Ok((body.clone(), inbound.parse_request(body)?))
}

fn natives(tools: &[Tool]) -> Vec<Tool> {
    tools
        .iter()
        .filter(|tool| matches!(tool, Tool::ProviderDefined { .. }))
        .cloned()
        .collect()
}

#[tokio::test]
async fn native_dialects_round_trip_through_their_codecs() -> TestResult {
    let ctx = ctx(plan(ClientProtocol::Responses))?;
    let working = working(&responses_request(), &ctx).await?;
    for (target, wire) in [
        (
            target(ApiProtocol::Responses, true, false),
            json!([
                {"type": "shell", "environment": {"type": "local"}},
                {"type": "apply_patch"}
            ]),
        ),
        (
            target(ApiProtocol::Messages, false, true),
            json!([
                {"type": "bash_20250124", "name": "bash"},
                {"type": "text_editor_20250728", "name": "str_replace_based_edit_tool"}
            ]),
        ),
    ] {
        let adapted = adapted(&working, &target, &ctx)?;
        let (body, parsed) = round_trip(&target.api_protocol, &adapted)?;
        // The native declarations, without the client's function tool.
        let rendered: Vec<Value> = body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|tool| tool["type"] != "function" && tool.get("input_schema").is_none())
            .cloned()
            .collect();
        assert_eq!(Value::Array(rendered), wire, "{target:?}");
        assert_eq!(
            natives(&parsed.tools),
            natives(&adapted.tools),
            "{target:?}"
        );
    }
    Ok(())
}

fn call(name: &str, provider_metadata: ProviderMetadata, provider_executed: bool) -> Content {
    Content::ToolCall {
        id: format!("call-{name}"),
        name: name.to_owned(),
        arguments: "{}".to_owned(),
        provider_executed,
        dynamic: false,
        provider_metadata,
    }
}

fn openai(fields: Value) -> ProviderMetadata {
    ProviderMetadata::from([("openai".to_owned(), fields)])
}

#[tokio::test]
async fn earlier_sandbox_calls_pin_the_dialect() -> TestResult {
    let ctx = ctx(plan(ClientProtocol::Responses))?;
    let working = working(&responses_request(), &ctx).await?;
    let all = vec![
        "responses+client_shell",
        "responses",
        "messages+client_bash_editor",
        "messages",
        "chat",
    ];
    let bash_targets = vec!["messages+client_bash_editor", "messages", "chat"];
    let plain = ProviderMetadata::new;
    for (history, expected) in [
        (Vec::new(), all.clone()),
        (
            vec![call(
                "shell",
                openai(json!({"type": "shell_call", "item": {"environment": null}})),
                false,
            )],
            vec!["responses+client_shell"],
        ),
        (
            vec![call(
                "apply_patch",
                openai(json!({"type": "apply_patch_call", "item": {}})),
                false,
            )],
            vec!["responses+client_shell"],
        ),
        (vec![call("shell", plain(), false)], vec!["responses"]),
        (vec![call("apply_patch", plain(), false)], vec!["responses"]),
        (vec![call("bash", plain(), false)], bash_targets.clone()),
        // Native Anthropic and function calls look alike, so either bash
        // dialect continues the other's history.
        (
            vec![call(
                "str_replace_based_edit_tool",
                ProviderMetadata::from([(
                    "anthropic".to_owned(),
                    json!({"blockExtra": {"caller": {"type": "direct"}}}),
                )]),
                false,
            )],
            bash_targets.clone(),
        ),
        // A call that ran in a hosted container, or at the provider, is not
        // an upstream dialect call.
        (
            vec![call(
                "shell",
                openai(json!({
                    "type": "shell_call",
                    "item": {"environment": {"type": "container_reference", "container_id": "cntr_br1"}}
                })),
                false,
            )],
            all.clone(),
        ),
        (vec![call("shell", plain(), true)], all.clone()),
        (vec![call("lookup", plain(), false)], all.clone()),
        // A history that mixes dialects fits no target.
        (
            vec![call("shell", plain(), false), call("bash", plain(), false)],
            Vec::new(),
        ),
    ] {
        let mut prompt = working.clone();
        prompt.messages.push(Message {
            prefix: None,
            role: Role::Assistant,
            content: history.clone(),
        });
        let mut admitted = Vec::new();
        for (label, target) in targets() {
            if SandboxToolset.adapt_for_target(&mut prompt.clone(), &target, &ctx)? {
                admitted.push(label);
            }
        }
        assert_eq!(admitted, expected, "{history:?}");
    }
    Ok(())
}

#[tokio::test]
async fn without_a_plan_nothing_changes() -> TestResult {
    let ctx = ctx(None)?;
    let mut request = messages_request();
    request.messages.push(Message {
        prefix: None,
        role: Role::Assistant,
        content: vec![call(
            "shell",
            openai(json!({"type": "shell_call", "item": {}})),
            false,
        )],
    });
    for (label, target) in targets() {
        let mut prompt = request.clone();
        assert!(
            SandboxToolset.adapt_for_target(&mut prompt, &target, &ctx)?,
            "{label}"
        );
        assert_eq!(prompt, request, "{label}");
    }
    Ok(())
}

#[tokio::test]
async fn a_request_without_tools_gets_no_dialect() -> TestResult {
    let ctx = ctx(plan(ClientProtocol::Responses))?;
    let mut request = responses_request();
    request.tool_choice = Some(ToolChoice::None);
    let working = working(&request, &ctx).await?;
    for (label, target) in targets() {
        let adapted = adapted(&working, &target, &ctx)?;
        assert_eq!(describe(&adapted.tools), ["function lookup"], "{label}");
    }
    Ok(())
}

#[test]
fn owns_dialect_calls_and_hands_back_other_native_calls() {
    let plain = ProviderMetadata::new;
    for (name, metadata) in [
        ("shell", plain()),
        ("apply_patch", plain()),
        ("bash", plain()),
        ("str_replace_based_edit_tool", plain()),
        ("shell", openai(json!({"type": "shell_call", "item": {}}))),
        (
            "apply_patch",
            openai(json!({"type": "apply_patch_call", "item": {}})),
        ),
        (
            "bash",
            ProviderMetadata::from([(
                "anthropic".to_owned(),
                json!({"blockExtra": {"caller": {"type": "direct"}}}),
            )]),
        ),
    ] {
        assert!(
            SandboxToolset.owns_call(name, &metadata),
            "{name} {metadata:?}"
        );
    }
    for (name, metadata) in [
        ("lookup", plain()),
        ("shell", openai(json!({"type": "custom_tool_call"}))),
        (
            "shell",
            openai(json!({"type": "apply_patch_call", "item": {}})),
        ),
        (
            "apply_patch",
            openai(json!({"type": "shell_call", "item": {}})),
        ),
        (
            "bash",
            ProviderMetadata::from([("anthropic".to_owned(), json!({"type": "server_tool_use"}))]),
        ),
    ] {
        assert!(
            !SandboxToolset.owns_call(name, &metadata),
            "{name} {metadata:?}"
        );
    }
}
