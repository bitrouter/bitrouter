use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use anyhow::ensure;

use sea_orm::{DatabaseConnection, EntityTrait};

use super::super::fake::FakeDriver;
use super::*;
use crate::continuation::{ContinuationKey, ContinuationKeySource};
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

/// The context of a request with `plan`, from a client of the plan's
/// protocol.
fn ctx(plan: Option<SandboxPlan>) -> anyhow::Result<ToolContext> {
    let mut metadata = HashMap::new();
    let client = plan.as_ref().map(|plan| plan.protocol.api_protocol());
    if let Some(plan) = plan {
        metadata.insert(
            sandbox_plan_plugin_id().clone(),
            serde_json::to_value(plan)?,
        );
    }
    let ctx = ToolContext::new(CallerContext::local(), metadata);
    Ok(match client {
        Some(protocol) => ctx.for_client(protocol),
        None => ctx,
    })
}

fn plan(protocol: ClientProtocol) -> Option<SandboxPlan> {
    Some(SandboxPlan {
        protocol,
        container_id: protocol.mint_id(),
        minted: true,
    })
}

fn settings() -> anyhow::Result<SandboxSettings> {
    Ok(serde_saphyr::from_str(
        "driver: {kind: docker, image: unused}\nnetwork: none\ncommand_timeout_secs: 5\n\
         command_timeout_max_secs: 9\n",
    )?)
}

fn keys() -> anyhow::Result<ContinuationKeySource> {
    Ok(ContinuationKeySource::fixed(ContinuationKey::from_bytes(
        [7; 32],
    )?))
}

/// A toolset for dialect tests, which run no call: its registry has no
/// database.
fn dialects() -> anyhow::Result<SandboxToolset> {
    let settings = settings()?;
    let registry = ContainerRegistry::new(
        DatabaseConnection::default(),
        Arc::new(FakeDriver::default()),
        "fake",
        keys()?,
        &settings,
    );
    Ok(SandboxToolset::new(
        Arc::new(registry),
        &settings,
        Audit::default(),
    ))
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
fn dialect_loop() -> anyhow::Result<ServerToolLoop> {
    Ok(ServerToolLoop::new(
        ToolsetRegistry::new(vec![Arc::new(dialects()?)]),
        ServerToolLoopConfig::default(),
        Arc::new(AllowAll),
    ))
}

async fn working(base: &Prompt, ctx: &ToolContext) -> anyhow::Result<Prompt> {
    Ok(dialect_loop()?.inject(base, ctx).await?.0)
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

/// The prompt `target` receives for a loop turn of `prompt`, as the pipeline
/// makes it. The turn advertises no router tools: the sandbox calls are
/// router calls all the same.
fn adapted(prompt: &Prompt, target: &RoutingTarget, ctx: &ToolContext) -> anyhow::Result<Prompt> {
    dialect_loop()?
        .prompt_for_candidate(prompt, &BTreeSet::new(), target, ctx)?
        .ok_or_else(|| anyhow::anyhow!("{target:?} was excluded"))
}

#[tokio::test]
async fn advertises_the_portable_tools_only_with_a_plan() -> TestResult {
    let emulated = ctx(plan(ClientProtocol::Responses))?;
    assert_eq!(
        describe(&dialects()?.list_tools(&emulated).await?),
        [
            "function shell",
            "function apply_patch",
            "function bash",
            "function str_replace_based_edit_tool"
        ]
    );
    assert!(dialects()?.list_tools(&ctx(None)?).await?.is_empty());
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
            if dialects()?.adapt_for_target(&mut prompt.clone(), &target, &ctx)? {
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
            dialects()?.adapt_for_target(&mut prompt, &target, &ctx)?,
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
fn owns_dialect_calls_and_hands_back_other_native_calls() -> TestResult {
    let toolset = dialects()?;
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
        assert!(toolset.owns_call(name, &metadata), "{name} {metadata:?}");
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
        assert!(!toolset.owns_call(name, &metadata), "{name} {metadata:?}");
    }
    Ok(())
}

/// A toolset over the fake driver and an in-memory registry database, which
/// the test can read.
async fn executing() -> anyhow::Result<(SandboxToolset, Arc<FakeDriver>, DatabaseConnection)> {
    let db = crate::db::connect("sqlite::memory:").await?;
    crate::db::run_migrations(&db).await?;
    let settings = settings()?;
    let driver = Arc::new(FakeDriver::default());
    let registry = ContainerRegistry::new(db.clone(), driver.clone(), "fake", keys()?, &settings);
    Ok((
        SandboxToolset::new(Arc::new(registry), &settings, Audit::default()),
        driver,
        db,
    ))
}

fn router_call(
    id: &str,
    name: &str,
    arguments: Value,
    provider_metadata: ProviderMetadata,
) -> RouterCall {
    RouterCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_string(),
        provider_metadata,
    }
}

fn bash(id: &str) -> RouterCall {
    router_call(
        id,
        "bash",
        json!({"command": "true"}),
        ProviderMetadata::new(),
    )
}

async fn state(db: &DatabaseConnection, id: &str) -> anyhow::Result<String> {
    use crate::gateway::pipeline::server_tools::sandbox::registry::entity;
    entity::Entity::find_by_id(id.to_owned())
        .one(db)
        .await?
        .map(|record| record.state)
        .ok_or_else(|| anyhow::anyhow!("no record for {id}"))
}

#[tokio::test]
async fn the_first_call_creates_the_container_and_each_call_suspends_it_after() -> TestResult {
    let (toolset, driver, db) = executing().await?;
    let plan = plan(ClientProtocol::Messages);
    let id = plan
        .as_ref()
        .map(|plan| plan.container_id.clone())
        .unwrap_or_default();
    let ctx = ctx(plan)?;
    // The fake driver runs no commands, so the calls fail, but each one
    // still leases the container.
    assert!(toolset.execute(&bash("call_1"), &ctx).await.is_err());
    assert_eq!(driver.calls(), ["create fake-0", "suspend fake-0"]);
    assert_eq!(state(&db, &id).await?, "suspended");
    assert!(toolset.execute(&bash("call_2"), &ctx).await.is_err());
    assert_eq!(
        driver.calls(),
        [
            "create fake-0",
            "suspend fake-0",
            "resume fake-0 Suspended",
            "suspend fake-0"
        ]
    );
    Ok(())
}

#[tokio::test]
async fn concurrent_calls_share_one_new_container() -> TestResult {
    let (toolset, driver, db) = executing().await?;
    let plan = plan(ClientProtocol::Responses);
    let id = plan
        .as_ref()
        .map(|plan| plan.container_id.clone())
        .unwrap_or_default();
    let ctx = ctx(plan)?;
    let (first, second) = (bash("call_1"), bash("call_2"));
    let (first, second) = tokio::join!(
        toolset.execute(&first, &ctx),
        toolset.execute(&second, &ctx)
    );
    assert!(first.is_err() && second.is_err());
    let calls = driver.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("create"))
            .count(),
        1,
        "{calls:?}"
    );
    assert_eq!(calls.last().map(String::as_str), Some("suspend fake-0"));
    assert_eq!(state(&db, &id).await?, "suspended");
    Ok(())
}

#[tokio::test]
async fn an_unknown_reference_fails_as_not_found_and_creates_nothing() -> TestResult {
    let (toolset, driver, _db) = executing().await?;
    let ctx = ctx(Some(SandboxPlan {
        protocol: ClientProtocol::Responses,
        container_id: ClientProtocol::Responses.mint_id(),
        minted: false,
    }))?;
    let call = router_call(
        "call_1",
        "shell",
        json!({"commands": ["ls"], "timeout_ms": null, "max_output_length": null}),
        openai(json!({"type": "shell_call", "item": {}})),
    );
    let error = match toolset.execute(&call, &ctx).await {
        Err(error @ BitrouterError::NotFound(_)) => error,
        other => anyhow::bail!("expected not found, got {other:?}"),
    };
    assert!(driver.calls().is_empty());
    // The loop turns the error into a well-formed native result.
    let failed = toolset.failed(
        &call,
        ToolResultOutput::ErrorText {
            value: error.to_string(),
        },
    );
    assert_eq!(
        failed.output,
        ToolResultOutput::Json {
            value: json!([{
                "stdout": "",
                "stderr": error.to_string(),
                "outcome": {"type": "exit", "exit_code": 1}
            }])
        }
    );
    assert_eq!(
        failed.provider_metadata["openai"]["type"],
        "shell_call_output"
    );
    Ok(())
}

#[tokio::test]
async fn an_input_the_call_cannot_run_with_leases_no_container() -> TestResult {
    let (toolset, driver, _db) = executing().await?;
    let ctx = ctx(plan(ClientProtocol::Messages))?;
    let invalid_bash = router_call("call_1", "bash", json!({}), ProviderMetadata::new());
    assert!(matches!(
        toolset.execute(&invalid_bash, &ctx).await,
        Err(BitrouterError::BadRequest { .. })
    ));
    // An editor input that does not parse is the hosted tool's
    // `invalid_tool_input` failure.
    let invalid_edit = router_call(
        "call_2",
        "str_replace_based_edit_tool",
        json!({"command": "undo_edit", "path": "/a"}),
        ProviderMetadata::new(),
    );
    let execution = toolset.execute(&invalid_edit, &ctx).await?;
    assert!(matches!(
        execution.output,
        ToolResultOutput::ErrorText { .. }
    ));
    assert_eq!(
        execution
            .detail
            .as_ref()
            .map(|detail| &detail["error_code"]),
        Some(&json!("invalid_tool_input"))
    );
    assert!(driver.calls().is_empty());
    Ok(())
}

#[test]
fn failed_calls_keep_their_dialect_shape() -> TestResult {
    let toolset = dialects()?;
    let timed_out = || ToolResultOutput::ErrorText {
        value: "tool 'shell' timed out".to_owned(),
    };
    let shell = router_call(
        "call_1",
        "shell",
        json!({"commands": ["sleep 999"], "timeout_ms": null, "max_output_length": 64}),
        openai(json!({"type": "shell_call", "item": {}})),
    );
    let failed = toolset.failed(&shell, timed_out());
    assert_eq!(
        failed.provider_metadata["openai"],
        json!({"type": "shell_call_output", "item": {"status": "completed", "max_output_length": 64}})
    );
    assert_eq!(
        failed.detail,
        Some(json!({"kind": "failed", "message": "tool 'shell' timed out"}))
    );

    let patch = router_call(
        "call_2",
        "apply_patch",
        json!({"operation": {"type": "delete_file", "path": "a"}}),
        openai(json!({"type": "apply_patch_call", "item": {}})),
    );
    let denied = ToolResultOutput::ExecutionDenied { reason: None };
    assert_eq!(
        toolset.failed(&patch, denied).output,
        ToolResultOutput::Json {
            value: json!({"status": "failed", "output": "Tool call execution denied."})
        }
    );

    let function = router_call(
        "call_3",
        "bash",
        json!({"command": "ls"}),
        ProviderMetadata::new(),
    );
    let failed = toolset.failed(&function, timed_out());
    assert_eq!(failed.output, timed_out());
    assert!(failed.provider_metadata.is_empty());
    // A denial is an error result with its reason, like any other failure.
    let denied = ToolResultOutput::ExecutionDenied {
        reason: Some("denied by approval policy".to_owned()),
    };
    assert_eq!(
        toolset.failed(&function, denied).output,
        ToolResultOutput::ErrorText {
            value: "denied by approval policy".to_owned()
        }
    );
    Ok(())
}

/// `prompt` followed by a call to `name` and its `output`.
fn with_result(prompt: &Prompt, name: &str, output: ToolResultOutput) -> Prompt {
    let mut prompt = prompt.clone();
    prompt.messages.push(Message {
        prefix: None,
        role: Role::Assistant,
        content: vec![call(name, ProviderMetadata::new(), false)],
    });
    prompt.messages.push(Message {
        prefix: None,
        role: Role::Tool,
        content: vec![Content::ToolResult {
            call_id: format!("call-{name}"),
            tool_name: Some(name.to_owned()),
            output,
            dynamic: false,
            provider_metadata: ProviderMetadata::new(),
        }],
    });
    prompt
}

/// A failed sandbox call leaves an error result in the loop's history, as
/// does a failed call the client replays. Every target of its dialect still
/// admits the next turn: Messages with the error status, the others with the
/// same text and no status, also when the turn advertises no tools.
#[tokio::test]
async fn a_failed_call_keeps_every_target_of_its_dialect() -> TestResult {
    use bitrouter_ai::conversion::admission::request_admission;

    let ctx = ctx(plan(ClientProtocol::Responses))?;
    let loop_ = dialect_loop()?;
    let error = || ToolResultOutput::ErrorText {
        value: "tool 'bash' timed out".to_owned(),
    };
    let mut without_tools = responses_request();
    without_tools.tool_choice = Some(ToolChoice::None);
    for request in [responses_request(), without_tools] {
        let (working, router_tools) = loop_.inject(&request, &ctx).await?;
        let gemini = target(
            ApiProtocol::Custom("generate_content".to_owned()),
            false,
            false,
        );
        for (name, target, status) in [
            ("shell", target(ApiProtocol::Responses, false, false), false),
            (
                "bash",
                target(ApiProtocol::ChatCompletions, false, false),
                false,
            ),
            ("bash", gemini, false),
            ("bash", target(ApiProtocol::Messages, false, false), true),
            ("bash", target(ApiProtocol::Messages, false, true), true),
        ] {
            let prompt = with_result(&working, name, error());
            let candidate = loop_
                .prompt_for_candidate(&prompt, &router_tools, &target, &ctx)?
                .ok_or_else(|| anyhow::anyhow!("{target:?} was excluded"))?;
            let output = candidate
                .messages
                .iter()
                .flat_map(|message| &message.content)
                .find_map(|content| match content {
                    Content::ToolResult { output, .. } => Some(output.clone()),
                    _ => None,
                });
            let expected = if status {
                error()
            } else {
                ToolResultOutput::Text {
                    value: "tool 'bash' timed out".to_owned(),
                }
            };
            assert_eq!(
                output,
                Some(expected),
                "{:?} {target:?}",
                request.tool_choice
            );
            let report = request_admission(&candidate, &target.api_protocol);
            assert!(report.issues.is_empty(), "{target:?}: {report:?}");
        }

        // A client tool's error result keeps its status: admission decides it.
        let prompt = with_result(&working, "lookup", error());
        let chat = target(ApiProtocol::ChatCompletions, false, false);
        let candidate = loop_
            .prompt_for_candidate(&prompt, &router_tools, &chat, &ctx)?
            .ok_or_else(|| anyhow::anyhow!("chat was excluded"))?;
        assert_eq!(candidate.messages, prompt.messages);
    }
    Ok(())
}

#[test]
fn calls_get_room_for_their_commands_and_edits_run_alone() -> TestResult {
    let toolset = dialects()?;
    assert_eq!(
        toolset.limits(),
        ToolLimits {
            tool_timeout: Some(Duration::from_secs(9 + 60)),
            total_budget: Some(Duration::from_secs(30 * 60)),
        }
    );
    let plain = ProviderMetadata::new;
    for (call, exclusive) in [
        (router_call("c", "shell", json!({}), plain()), false),
        (router_call("c", "bash", json!({}), plain()), false),
        (router_call("c", "apply_patch", json!({}), plain()), true),
        (
            router_call("c", "str_replace_based_edit_tool", json!({}), plain()),
            true,
        ),
        (
            router_call(
                "c",
                "apply_patch",
                json!({}),
                openai(json!({"type": "apply_patch_call", "item": {}})),
            ),
            true,
        ),
    ] {
        assert_eq!(toolset.exclusive(&call), exclusive, "{call:?}");
    }
    Ok(())
}

fn ran(stdout: &str) -> ToolExecution {
    results::bash(&super::super::exec::ExecOutcome {
        status: super::super::exec::ExecStatus::Exited(0),
        stdout: stdout.to_owned(),
        stderr: String::new(),
    })
}

#[test]
fn each_client_sees_hosted_items_of_its_protocol() -> TestResult {
    let toolset = dialects()?;
    let call = bash("call_1");
    let execution = ran("ok\n");
    let messages = ctx(plan(ClientProtocol::Messages))?;
    let rendered = toolset
        .render_call(&call, &messages)
        .ok_or_else(|| anyhow::anyhow!("no rendering"))?;
    assert!(
        matches!(&rendered[..], [RenderedItem::Call { id, name, provider_metadata, .. }]
            if id.starts_with("srvtoolu_br1_")
                && name == "bash_code_execution"
                && provider_metadata["anthropic"]["blockExtra"]["caller"]["type"] == "direct"),
        "{rendered:?}"
    );
    let results = toolset.render_result(&call, &execution, &messages);
    assert!(
        matches!(&results[..], [RenderedItem::Result { provider_metadata, .. }]
            if provider_metadata["anthropic"]["type"] == "bash_code_execution_tool_result"),
        "{results:?}"
    );

    // A Responses client sees a hosted `shell_call` naming its container.
    let responses_plan = plan(ClientProtocol::Responses);
    let container = responses_plan
        .as_ref()
        .map(|plan| plan.container_id.clone())
        .unwrap_or_default();
    let responses = ctx(responses_plan.clone())?;
    let rendered = toolset
        .render_call(&call, &responses)
        .ok_or_else(|| anyhow::anyhow!("no rendering"))?;
    let [
        RenderedItem::Call {
            id,
            name,
            arguments,
            provider_metadata,
        },
    ] = &rendered[..]
    else {
        anyhow::bail!("not one call: {rendered:?}");
    };
    assert!(
        id.starts_with("call_br1_") && name == "shell",
        "{id} {name}"
    );
    assert_eq!(
        serde_json::from_str::<Value>(arguments)?,
        json!({"commands": ["true"], "timeout_ms": null, "max_output_length": null})
    );
    assert_eq!(provider_metadata["openai"]["type"], "shell_call");
    assert_eq!(
        provider_metadata["openai"]["item"]["environment"],
        json!({"type": "container_reference", "container_id": container})
    );
    let results = toolset.render_result(&call, &execution, &responses);
    assert!(
        matches!(&results[..], [RenderedItem::Result { call_id, output: ToolResultOutput::Json { value }, provider_metadata, .. }]
            if call_id == id
                && provider_metadata["openai"]["type"] == "shell_call_output"
                && provider_metadata["openai"]["item"]["status"] == "completed"
                && *value == json!([{"stdout": "ok\n", "stderr": "", "outcome": {"type": "exit", "exit_code": 0}}])),
        "{results:?}"
    );

    // A request without a plan, or from a client of another protocol than
    // its hosted tool, keeps the default router items.
    let mismatched = ctx(None)?;
    let mismatched = match responses_plan {
        Some(plan) => {
            let metadata = HashMap::from([(
                sandbox_plan_plugin_id().clone(),
                serde_json::to_value(plan)?,
            )]);
            ToolContext::new(CallerContext::local(), metadata).for_client(ApiProtocol::Messages)
        }
        None => mismatched,
    };
    for other in [mismatched, ctx(None)?] {
        assert!(toolset.render_call(&call, &other).is_none());
        assert!(toolset.render_result(&call, &execution, &other).is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn a_messages_response_reports_its_container_once_it_exists() -> TestResult {
    let (toolset, _driver, _db) = executing().await?;
    let messages_plan = plan(ClientProtocol::Messages);
    let id = messages_plan
        .as_ref()
        .map(|plan| plan.container_id.clone())
        .unwrap_or_default();
    let messages = ctx(messages_plan)?;
    // A minted id that no call created reports nothing.
    assert!(toolset.response_metadata(&messages).await.is_empty());
    // The fake driver runs no commands, but the call creates the container.
    assert!(toolset.execute(&bash("call_1"), &messages).await.is_err());
    let metadata = toolset.response_metadata(&messages).await;
    let container = &metadata["anthropic"]["container"];
    assert_eq!(container["id"], json!(id));
    let expires_at = container["expires_at"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no expiry in {metadata:?}"))?;
    let expires_at = chrono::DateTime::parse_from_rfc3339(expires_at)?;
    // The default Messages idle TTL is an hour.
    let remaining = expires_at.timestamp() - unix_now();
    assert!((3500..=3600).contains(&remaining), "{remaining}");
    assert_eq!(metadata.len(), 1);

    // A Responses container is not reported this way.
    let responses = ctx(plan(ClientProtocol::Responses))?;
    assert!(toolset.execute(&bash("call_2"), &responses).await.is_err());
    assert!(toolset.response_metadata(&responses).await.is_empty());
    Ok(())
}

#[tokio::test]
async fn replayed_rendered_calls_reach_each_target_in_its_dialect() -> TestResult {
    let ctx = ctx(plan(ClientProtocol::Messages))?;
    let call = router_call(
        "toolu_1",
        "bash",
        json!({"command": "ls"}),
        ProviderMetadata::from([(
            "anthropic".to_owned(),
            json!({"blockExtra": {"caller": {"type": "direct"}}}),
        )]),
    );
    let mut content: Vec<Content> = super::super::rendering::messages_calls(&call)
        .ok_or_else(|| anyhow::anyhow!("no rendering"))?
        .into_iter()
        .map(RenderedItem::into_content)
        .collect();
    content.extend(
        super::super::rendering::messages_results(&call, &ran("a\n"))
            .into_iter()
            .map(RenderedItem::into_content),
    );
    let mut request = messages_request();
    request.messages.push(Message {
        prefix: None,
        role: Role::Assistant,
        content,
    });
    let working = working(&request, &ctx).await?;
    for ((label, target), expected) in targets()
        .into_iter()
        .zip(["shell", "shell", "bash", "bash", "bash"])
    {
        let adapted = adapted(&working, &target, &ctx)?;
        let calls: Vec<(&str, &str)> = adapted
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|content| match content {
                Content::ToolCall {
                    id,
                    name,
                    provider_executed: false,
                    ..
                } => Some((id.as_str(), name.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(calls, [("toolu_1", expected)], "{label}");
        assert_eq!(
            adapted.messages.len(),
            working.messages.len() + 1,
            "{label}: the turn splits into the call and its result"
        );
    }
    Ok(())
}

/// A Responses client replays a rendered `shell_call` and its output as two
/// items. Each target gets the upstream call in its own dialect, and the
/// replayed `shell_call` pins no dialect even without its environment.
#[tokio::test]
async fn replayed_responses_items_reach_each_target_in_its_dialect() -> TestResult {
    let responses_plan = plan(ClientProtocol::Responses);
    let container = responses_plan
        .as_ref()
        .map(|plan| plan.container_id.clone())
        .unwrap_or_default();
    let ctx = ctx(responses_plan)?;
    let call = router_call(
        "toolu_1",
        "bash",
        json!({"command": "ls"}),
        ProviderMetadata::new(),
    );
    let rendered = super::super::rendering::responses::calls(&call, &container, "req-1")
        .ok_or_else(|| anyhow::anyhow!("no rendering"))?;
    let results = super::super::rendering::responses::results(&call, &ran("a\n"), "req-1");
    let mut request = responses_request();
    for (role, item) in rendered
        .into_iter()
        .map(|item| (Role::Assistant, item))
        .chain(results.into_iter().map(|item| (Role::Tool, item)))
    {
        let mut content = item.into_content();
        // As the Responses codec decodes a replayed item, without the
        // environment a client may leave out.
        if let Content::ToolCall {
            provider_executed,
            provider_metadata,
            ..
        } = &mut content
        {
            *provider_executed = false;
            if let Some(item) = provider_metadata
                .get_mut("openai")
                .and_then(|fields| fields.get_mut("item"))
                .and_then(Value::as_object_mut)
            {
                item.remove("environment");
            }
        }
        request.messages.push(Message {
            prefix: None,
            role,
            content: vec![content],
        });
    }
    let working = working(&request, &ctx).await?;
    for ((label, target), expected) in targets()
        .into_iter()
        .zip(["shell", "shell", "bash", "bash", "bash"])
    {
        let adapted = adapted(&working, &target, &ctx)?;
        let calls: Vec<(&str, &str)> = adapted
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|content| match content {
                Content::ToolCall { id, name, .. } => Some((id.as_str(), name.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(calls, [("toolu_1", expected)], "{label}");
        assert_eq!(
            adapted.messages.len(),
            working.messages.len(),
            "{label}: one call item and one output item become one turn each"
        );
    }
    Ok(())
}

/// A toolset over `driver` and an in-memory registry database, auditing in
/// `audit`.
async fn executing_over(driver: Arc<FakeDriver>, audit: Audit) -> anyhow::Result<SandboxToolset> {
    let db = crate::db::connect("sqlite::memory:").await?;
    crate::db::run_migrations(&db).await?;
    let settings = settings()?;
    let registry = ContainerRegistry::new(db, driver, "fake", keys()?, &settings);
    Ok(SandboxToolset::new(Arc::new(registry), &settings, audit))
}

/// On several workers, a release could otherwise suspend the container while
/// the abandoned command's kill is still pending.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_abandoned_command_is_killed_before_its_container_is_suspended() -> TestResult {
    use super::super::fake::Commands;

    for call in [
        router_call(
            "call_1",
            "shell",
            json!({"commands": ["sleep 600"], "timeout_ms": null, "max_output_length": null}),
            ProviderMetadata::new(),
        ),
        router_call(
            "call_1",
            "bash",
            json!({"command": "sleep 600"}),
            ProviderMetadata::new(),
        ),
    ] {
        let driver = Arc::new(FakeDriver::with_commands(Commands::Stalled));
        let toolset = executing_over(driver.clone(), Audit::default()).await?;
        let ctx = ctx(plan(ClientProtocol::Messages))?;
        // The client disconnects while the command runs.
        let abandoned =
            tokio::time::timeout(Duration::from_millis(300), toolset.execute(&call, &ctx))
                .await
                .is_err();
        ensure!(abandoned, "{} finished", call.name);
        for _ in 0..150 {
            if driver
                .calls()
                .iter()
                .any(|line| line.starts_with("suspend"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let calls = driver.calls();
        let position = |verb: &str| calls.iter().position(|line| line.starts_with(verb));
        ensure!(
            matches!((position("kill"), position("suspend")), (Some(kill), Some(suspend)) if kill < suspend),
            "{}: {calls:?}",
            call.name
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_call_runs_all_its_commands_but_only_some_at_once() -> TestResult {
    use super::super::fake::Commands;

    let driver = Arc::new(FakeDriver::with_commands(Commands::Quick));
    let toolset = executing_over(driver.clone(), Audit::default()).await?;
    let ctx = ctx(plan(ClientProtocol::Messages))?;
    let commands: Vec<String> = (0..12).map(|index| format!("echo {index}")).collect();
    let call = router_call(
        "call_1",
        "shell",
        json!({"commands": commands, "timeout_ms": null, "max_output_length": null}),
        ProviderMetadata::new(),
    );
    let execution = toolset.execute(&call, &ctx).await?;
    let detail = execution.detail.unwrap_or_default();
    assert_eq!(
        detail["commands"].as_array().map(Vec::len),
        Some(12),
        "{detail}"
    );
    assert_eq!(driver.most_running(), 8);
    Ok(())
}

/// The JSON lines `audit` recorded at `path`, in order of their command
/// index.
async fn recorded(audit: &Audit, path: &std::path::Path) -> anyhow::Result<Vec<Value>> {
    audit.flush().await;
    let mut lines = std::fs::read_to_string(path)?
        .lines()
        .map(serde_json::from_str)
        .collect::<std::result::Result<Vec<Value>, _>>()?;
    lines.sort_by_key(|line| line["index"].as_u64());
    Ok(lines)
}

#[tokio::test]
async fn each_command_a_call_runs_reaches_the_audit_recorder() -> TestResult {
    use super::super::audit::CommandRecorder;
    use super::super::fake::Commands;

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("sandbox.jsonl");
    let audit = Audit::new(None, Some(CommandRecorder::new(&path)?));
    let toolset = executing_over(
        Arc::new(FakeDriver::with_commands(Commands::Quick)),
        audit.clone(),
    )
    .await?;
    let plan = plan(ClientProtocol::Responses);
    let container_id = plan
        .as_ref()
        .map(|plan| plan.container_id.clone())
        .unwrap_or_default();
    let call = router_call(
        "call_1",
        "shell",
        json!({"commands": ["echo one", "echo two"], "timeout_ms": null, "max_output_length": null}),
        ProviderMetadata::new(),
    );
    toolset.execute(&call, &ctx(plan)?).await?;
    let summary: Vec<Value> = recorded(&audit, &path)
        .await?
        .into_iter()
        .map(|line| {
            json!([
                line["request_id"],
                line["container_id"],
                line["call_id"],
                line["kind"],
                line["index"],
                line["command"],
                line["cwd"],
                line["outcome"]
            ])
        })
        .collect();
    let line = |index: usize, command: &str| {
        json!(["test-request", container_id, "call_1", "shell", index, command, "/mnt/data",
            {"type": "exit", "exit_code": 0}])
    };
    assert_eq!(summary, [line(0, "echo one"), line(1, "echo two")]);
    Ok(())
}

#[tokio::test]
async fn a_command_whose_call_is_abandoned_is_recorded_as_abandoned() -> TestResult {
    use super::super::audit::CommandRecorder;
    use super::super::fake::Commands;

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("sandbox.jsonl");
    let audit = Audit::new(None, Some(CommandRecorder::new(&path)?));
    let toolset = executing_over(
        Arc::new(FakeDriver::with_commands(Commands::Stalled)),
        audit.clone(),
    )
    .await?;
    let call = router_call(
        "call_1",
        "bash",
        json!({"command": "sleep 600"}),
        ProviderMetadata::new(),
    );
    let ctx = ctx(plan(ClientProtocol::Messages))?;
    // The client disconnects while the command runs.
    let abandoned = tokio::time::timeout(Duration::from_millis(300), toolset.execute(&call, &ctx))
        .await
        .is_err();
    ensure!(abandoned, "the command finished");
    let lines = recorded(&audit, &path).await?;
    let [line] = lines.as_slice() else {
        anyhow::bail!("expected one line, got {lines:?}");
    };
    assert_eq!(
        (&line["kind"], &line["command"], &line["outcome"]),
        (
            &json!("bash"),
            &json!("sleep 600"),
            &json!({"type": "abandoned"})
        )
    );
    Ok(())
}

#[tokio::test]
async fn a_call_beyond_the_container_limit_fails_with_a_result_the_model_reads() -> TestResult {
    let db = crate::db::connect("sqlite::memory:").await?;
    crate::db::run_migrations(&db).await?;
    let settings: SandboxSettings = serde_saphyr::from_str(
        "driver: {kind: docker, image: unused}\nnetwork: none\nmax_containers_per_user: 1\n",
    )?;
    let registry = Arc::new(ContainerRegistry::new(
        db,
        Arc::new(FakeDriver::default()),
        "fake",
        keys()?,
        &settings,
    ));
    let loop_ = ServerToolLoop::new(
        ToolsetRegistry::new(vec![Arc::new(SandboxToolset::new(
            registry.clone(),
            &settings,
            Audit::default(),
        ))]),
        ServerToolLoopConfig::default(),
        Arc::new(AllowAll),
    );
    let call = router_call(
        "call_1",
        "shell",
        json!({"commands": ["ls"], "timeout_ms": null, "max_output_length": null}),
        openai(json!({"type": "shell_call", "item": {}})),
    );
    // The first request's container fills the user's limit, and a call of
    // that request still uses it, so it cannot make room.
    let calls = std::slice::from_ref(&call);
    let first = plan(ClientProtocol::Responses);
    let first_id = first
        .as_ref()
        .map(|plan| plan.container_id.clone())
        .unwrap_or_default();
    loop_.execute_round(calls, &ctx(first)?).await;
    let _in_use = registry
        .acquire(
            &first_id,
            &CallerContext::local(),
            ClientProtocol::Responses,
            unix_now(),
        )
        .await?;
    let results = loop_
        .execute_round(calls, &ctx(plan(ClientProtocol::Responses))?)
        .await;
    let [(execution, failed)] = results.as_slice() else {
        anyhow::bail!("expected one result, got {results:?}");
    };
    ensure!(*failed);
    let ToolResultOutput::Json { value } = &execution.output else {
        anyhow::bail!("expected a shell_call_output, got {:?}", execution.output);
    };
    let stderr = value[0]["stderr"].as_str().unwrap_or_default();
    ensure!(
        stderr.contains("sandbox container limit reached")
            && stderr.contains("max_containers_per_user"),
        "{stderr}"
    );
    assert_eq!(value[0]["outcome"], json!({"type": "exit", "exit_code": 1}));
    Ok(())
}

mod turns;
