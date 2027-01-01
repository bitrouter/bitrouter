use anyhow::anyhow;
use serde_json::json;

use super::super::fake::FakeDriver;
use super::super::registry::unix_now;
use super::*;
use crate::continuation::{ContinuationKey, ContinuationKeySource};
use crate::gateway::pipeline::types::PipelineRequest;
use bitrouter_ai::types::{Content, GenerationParams, Message, ProviderMetadata, Role};

type TestResult = anyhow::Result<()>;

fn settings(network: &str, allow_network_mismatch: bool) -> anyhow::Result<SandboxSettings> {
    Ok(serde_saphyr::from_str(&format!(
        "driver: {{kind: docker, image: unused}}\nnetwork: {network}\n\
         allow_network_mismatch: {allow_network_mismatch}\n"
    ))?)
}

/// A hook over a registry that holds the containers `cntr_br00ff` (Responses)
/// and `container_br00ff` (Messages) of the local caller.
async fn hook_with(
    network: &str,
    allow_network_mismatch: bool,
) -> anyhow::Result<SandboxSelectionHook> {
    let settings = settings(network, allow_network_mismatch)?;
    let (registry, _) = registry(&settings).await?;
    for (id, protocol) in [
        ("cntr_br00ff", ClientProtocol::Responses),
        ("container_br00ff", ClientProtocol::Messages),
    ] {
        registry
            .acquire_or_create(id, &CallerContext::local(), protocol, unix_now())
            .await?
            .release(unix_now())
            .await?;
    }
    Ok(SandboxSelectionHook::new(&settings, registry))
}

async fn hook() -> anyhow::Result<SandboxSelectionHook> {
    hook_with("none", false).await
}

/// A registry over the fake driver and an in-memory database.
async fn registry(
    settings: &SandboxSettings,
) -> anyhow::Result<(Arc<ContainerRegistry>, sea_orm::DatabaseConnection)> {
    let db = crate::db::connect("sqlite::memory:").await?;
    crate::db::run_migrations(&db).await?;
    let keys = ContinuationKeySource::fixed(ContinuationKey::from_bytes([7; 32])?);
    let registry = ContainerRegistry::new(
        db.clone(),
        Arc::new(FakeDriver::default()),
        "fake",
        keys,
        settings,
    );
    Ok((Arc::new(registry), db))
}

fn declared(id: &str, name: &str, args: Value) -> Tool {
    Tool::ProviderDefined {
        id: id.to_owned(),
        name: name.to_owned(),
        args,
        provider_metadata: ProviderMetadata::new(),
    }
}

fn shell(environment: Value) -> Tool {
    declared(
        "openai.shell",
        "shell",
        json!({ "environment": environment }),
    )
}

fn code_execution(version: &str) -> Tool {
    declared(
        &format!("anthropic.code_execution_{version}"),
        "code_execution",
        json!({}),
    )
}

fn function(name: &str) -> Tool {
    Tool::Function {
        name: name.to_owned(),
        description: None,
        parameters: json!({"type": "object"}),
        strict: None,
        provider_metadata: ProviderMetadata::new(),
    }
}

fn prompt(tools: Vec<Tool>) -> Prompt {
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

/// `prompt` carrying a request field of `protocol`.
fn with_extra(mut prompt: Prompt, protocol: ApiProtocol, key: &str, value: Value) -> Prompt {
    prompt.params.extra_protocol = Some(protocol);
    prompt.params.extra.insert(key.to_owned(), value);
    prompt
}

/// Run the hook and read back the plan it stashed.
async fn stashed(hook: &SandboxSelectionHook, prompt: Prompt) -> Result<Option<SandboxPlan>> {
    let mut ctx = PipelineContext::new(PipelineRequest::new("m", CallerContext::local(), prompt));
    if !matches!(hook.check(&mut ctx).await?, HookDecision::Allow) {
        return Err(BitrouterError::internal(
            "the hook denied instead of refusing",
        ));
    }
    Ok(SandboxPlan::from_context(&ToolContext::from_pipeline(&ctx)))
}

/// What a plan emulates: its protocol and the container the client
/// referenced, or `None` for a new container. A minted id is random, so it is
/// checked for its shape and left out.
type Emulation = (ClientProtocol, Option<String>);

/// The emulation the hook plans for `prompt`.
async fn plan(hook: &SandboxSelectionHook, prompt: Prompt) -> Result<Option<Emulation>> {
    let Some(plan) = stashed(hook, prompt).await? else {
        return Ok(None);
    };
    if plan.minted && !plan.protocol.is_gateway_id(&plan.container_id) {
        return Err(BitrouterError::internal(format!(
            "minted a malformed container id {}",
            plan.container_id
        )));
    }
    Ok(Some((
        plan.protocol,
        (!plan.minted).then_some(plan.container_id),
    )))
}

/// The message of the 400 the hook refuses `prompt` with.
async fn refusal(hook: &SandboxSelectionHook, prompt: Prompt) -> anyhow::Result<String> {
    match plan(hook, prompt).await {
        Err(error @ BitrouterError::BadRequest { .. }) if error.status() == 400 => {
            Ok(error.to_string())
        }
        other => Err(anyhow!("expected a 400 refusal, got {other:?}")),
    }
}

fn emulated(protocol: ClientProtocol, container_id: Option<&str>) -> Option<Emulation> {
    Some((protocol, container_id.map(str::to_owned)))
}

#[tokio::test]
async fn a_new_container_gets_a_minted_id_per_request() -> TestResult {
    let hook = hook().await?;
    let auto = || prompt(vec![shell(json!({"type": "container_auto"}))]);
    let missing = || anyhow!("no plan");
    let first = stashed(&hook, auto()).await?.ok_or_else(missing)?;
    let second = stashed(&hook, auto()).await?.ok_or_else(missing)?;
    assert!(first.minted && second.minted);
    assert!(ClientProtocol::Responses.is_gateway_id(&first.container_id));
    assert_ne!(first.container_id, second.container_id);
    let messages = stashed(&hook, prompt(vec![code_execution("20260120")]))
        .await?
        .ok_or_else(missing)?;
    assert!(messages.minted);
    assert!(ClientProtocol::Messages.is_gateway_id(&messages.container_id));

    let reference = prompt(vec![shell(
        json!({"type": "container_reference", "container_id": "cntr_br00ff"}),
    )]);
    assert_eq!(
        stashed(&hook, reference).await?,
        Some(SandboxPlan {
            protocol: ClientProtocol::Responses,
            container_id: "cntr_br00ff".to_owned(),
            minted: false,
        })
    );
    Ok(())
}

#[tokio::test]
async fn emulates_a_container_shell() -> TestResult {
    let hook = hook().await?;
    let auto = prompt(vec![shell(json!({"type": "container_auto"}))]);
    assert_eq!(
        plan(&hook, auto).await?,
        emulated(ClientProtocol::Responses, None)
    );
    // Empty lists ask for nothing the sandbox cannot honor.
    let empty = prompt(vec![shell(json!({
        "type": "container_auto",
        "file_ids": [],
        "skills": [],
        "network_policy": {"type": "disabled"}
    }))]);
    assert_eq!(
        plan(&hook, empty).await?,
        emulated(ClientProtocol::Responses, None)
    );
    let reference = prompt(vec![shell(
        json!({"type": "container_reference", "container_id": "cntr_br00ff"}),
    )]);
    assert_eq!(
        plan(&hook, reference).await?,
        emulated(ClientProtocol::Responses, Some("cntr_br00ff"))
    );
    Ok(())
}

#[tokio::test]
async fn emulates_code_execution_from_its_first_version() -> TestResult {
    let hook = hook().await?;
    for version in ["20260120", "20260521"] {
        assert_eq!(
            plan(&hook, prompt(vec![code_execution(version)])).await?,
            emulated(ClientProtocol::Messages, None),
            "{version}"
        );
    }
    for container in [json!("container_br00ff"), json!({"id": "container_br00ff"})] {
        let request = with_extra(
            prompt(vec![code_execution("20260120")]),
            ApiProtocol::Messages,
            "container",
            container,
        );
        assert_eq!(
            plan(&hook, request).await?,
            emulated(ClientProtocol::Messages, Some("container_br00ff"))
        );
    }
    Ok(())
}

#[tokio::test]
async fn delegates_a_container_the_gateway_did_not_issue() -> TestResult {
    // A refusal that would apply to an emulated request does not apply to a
    // delegated one: the vendor decides.
    // A gateway id of the other protocol's shape is not delegated (see
    // `a_reference_that_does_not_resolve_is_not_found_before_routing`).
    let hook = hook_with("open", false).await?;
    for id in ["cntr_abc123", ""] {
        let request = prompt(vec![shell(json!({
            "type": "container_reference",
            "container_id": id,
            "network_policy": {"type": "allowlist", "allowed_domains": ["example.com"]}
        }))]);
        assert_eq!(plan(&hook, request).await?, None, "{id:?}");
    }
    for container in [json!("container_011abc"), json!({"id": "cntr_abc123"})] {
        let request = with_extra(
            prompt(vec![code_execution("20260120")]),
            ApiProtocol::Messages,
            "container",
            container,
        );
        assert_eq!(plan(&hook, request).await?, None);
    }
    Ok(())
}

#[tokio::test]
async fn leaves_out_of_scope_declarations_alone() -> TestResult {
    // Nothing here is emulated, so not even an open network refuses it.
    let hook = hook_with("open", false).await?;
    for tools in [
        vec![shell(json!({"type": "local"}))],
        vec![declared("openai.shell", "shell", json!({}))],
        vec![code_execution("20250825")],
        vec![code_execution("latest")],
        vec![
            function("bash"),
            declared("openai.apply_patch", "apply_patch", json!({})),
        ],
        Vec::new(),
    ] {
        assert_eq!(plan(&hook, prompt(tools.clone())).await?, None, "{tools:?}");
    }
    Ok(())
}

#[tokio::test]
async fn refuses_shell_environments_the_sandbox_cannot_honor() -> TestResult {
    let hook = hook().await?;
    for (environment, reason) in [
        (
            json!({"type": "container_auto", "network_policy": {"type": "allowlist", "allowed_domains": ["a.com"]}}),
            "network_policy",
        ),
        (
            json!({"type": "container_auto", "network_policy": {"type": "disabled", "domain_secrets": [{"domain": "a.com"}]}}),
            "domain_secrets",
        ),
        (
            json!({"type": "container_auto", "domain_secrets": [{"domain": "a.com"}]}),
            "domain_secrets",
        ),
        (
            json!({"type": "container_auto", "skills": [{"type": "skill_reference"}]}),
            "skills",
        ),
        (
            json!({"type": "container_auto", "file_ids": ["file_1"]}),
            "file_ids",
        ),
        (
            json!({"type": "container_auto", "memory_limit": "4g"}),
            "memory_limit",
        ),
    ] {
        let message = refusal(&hook, prompt(vec![shell(environment)])).await?;
        assert!(message.contains(reason), "{reason}: {message}");
    }
    let skills = with_extra(
        prompt(vec![code_execution("20260120")]),
        ApiProtocol::Messages,
        "container",
        json!({"skills": [{"type": "anthropic", "skill_id": "pdf"}]}),
    );
    let message = refusal(&hook, skills).await?;
    assert!(message.contains("skills"), "{message}");
    Ok(())
}

#[tokio::test]
async fn refuses_a_network_mismatch_unless_allowed() -> TestResult {
    let open = hook_with("open", false).await?;
    for tools in [
        vec![shell(json!({"type": "container_auto"}))],
        vec![shell(
            json!({"type": "container_auto", "network_policy": {"type": "disabled"}}),
        )],
        vec![code_execution("20260120")],
    ] {
        let message = refusal(&open, prompt(tools)).await?;
        assert!(message.contains("network: open"), "{message}");
        assert!(message.contains("allow_network_mismatch"), "{message}");
    }
    let allowed = hook_with("open", true).await?;
    assert_eq!(
        plan(&allowed, prompt(vec![code_execution("20260120")])).await?,
        emulated(ClientProtocol::Messages, None)
    );
    Ok(())
}

#[tokio::test]
async fn refuses_features_an_emulated_sandbox_cannot_serve() -> TestResult {
    let hook = hook().await?;
    let container_shell = || shell(json!({"type": "container_auto"}));
    let mut programmatic_tool = function("lookup");
    if let Tool::Function {
        provider_metadata, ..
    } = &mut programmatic_tool
    {
        provider_metadata.insert(
            "anthropic".to_owned(),
            json!({"toolExtra": {"allowed_callers": ["code_execution_20260120"]}}),
        );
    }
    for (request, reason) in [
        (
            prompt(vec![
                container_shell(),
                declared("openai.code_interpreter", "code_interpreter", json!({})),
            ]),
            "code_interpreter",
        ),
        (
            with_extra(
                prompt(vec![container_shell()]),
                ApiProtocol::Responses,
                "background",
                json!(true),
            ),
            "background",
        ),
        (
            with_extra(
                prompt(vec![container_shell()]),
                ApiProtocol::Responses,
                "multi_agent",
                json!({"enabled": true}),
            ),
            "multi_agent",
        ),
        (
            prompt(vec![code_execution("20260120"), programmatic_tool]),
            "programmatic",
        ),
        (
            with_extra(
                prompt(vec![container_shell()]),
                ApiProtocol::Responses,
                "conversation",
                json!("conv_123"),
            ),
            "conversation",
        ),
    ] {
        let message = refusal(&hook, request).await?;
        assert!(message.contains(reason), "{reason}: {message}");
    }
    // Explicitly off is no refusal.
    let foreground = with_extra(
        prompt(vec![container_shell()]),
        ApiProtocol::Responses,
        "background",
        json!(false),
    );
    assert_eq!(
        plan(&hook, foreground).await?,
        emulated(ClientProtocol::Responses, None)
    );
    // A provider continuation keeps the upstream's own transcript, so it is
    // no refusal either.
    let continued = with_extra(
        prompt(vec![container_shell()]),
        ApiProtocol::Responses,
        "previous_response_id",
        json!("brc_previous"),
    );
    assert_eq!(
        plan(&hook, continued).await?,
        emulated(ClientProtocol::Responses, None)
    );
    Ok(())
}

#[tokio::test]
async fn refuses_a_client_tool_named_like_an_injected_tool() -> TestResult {
    let hook = hook().await?;
    for (tools, name) in [
        (
            vec![
                shell(json!({"type": "container_auto"})),
                function("apply_patch"),
            ],
            "apply_patch",
        ),
        (
            vec![
                shell(json!({"type": "container_auto"})),
                declared("openai.apply_patch", "apply_patch", json!({})),
            ],
            "apply_patch",
        ),
        (
            vec![
                shell(json!({"type": "container_auto"})),
                shell(json!({"type": "local"})),
            ],
            "shell",
        ),
        (
            vec![
                code_execution("20260120"),
                declared("anthropic.bash_20250124", "bash", json!({})),
            ],
            "bash",
        ),
        (
            vec![
                code_execution("20260120"),
                function("str_replace_based_edit_tool"),
            ],
            "str_replace_based_edit_tool",
        ),
    ] {
        let message = refusal(&hook, prompt(tools)).await?;
        assert!(
            message.contains(&format!("`{name}` collides")),
            "{name}: {message}"
        );
    }
    Ok(())
}

/// Run the hook for `caller` and read back the plan it stashed.
async fn check_as(
    hook: &SandboxSelectionHook,
    caller: CallerContext,
    prompt: Prompt,
) -> Result<Option<SandboxPlan>> {
    let mut ctx = PipelineContext::new(PipelineRequest::new("m", caller, prompt));
    hook.check(&mut ctx).await?;
    Ok(SandboxPlan::from_context(&ToolContext::from_pipeline(&ctx)))
}

fn messages_reference(id: &str) -> Prompt {
    with_extra(
        prompt(vec![code_execution("20260120")]),
        ApiProtocol::Messages,
        "container",
        json!(id),
    )
}

#[tokio::test]
async fn a_reference_that_does_not_resolve_is_not_found_before_routing() -> TestResult {
    use super::super::registry::entity;
    use sea_orm::ActiveValue::Set;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let settings = settings("none", false)?;
    let (registry, db) = registry(&settings).await?;
    let hook = SandboxSelectionHook::new(&settings, registry.clone());
    let alice = CallerContext::new("key-a", "alice");
    for id in ["container_br01", "container_br02", "container_br03"] {
        registry
            .acquire_or_create(id, &alice, ClientProtocol::Messages, unix_now())
            .await?
            .release(unix_now())
            .await?;
    }
    // One is destroyed, and one is recorded for the other protocol.
    for (id, change) in [
        (
            "container_br02",
            entity::ActiveModel {
                state: Set("destroyed".to_owned()),
                ..Default::default()
            },
        ),
        (
            "container_br03",
            entity::ActiveModel {
                protocol: Set("responses".to_owned()),
                ..Default::default()
            },
        ),
    ] {
        entity::Entity::update_many()
            .set(change)
            .filter(entity::Column::Id.eq(id))
            .exec(&db)
            .await?;
    }
    for (label, caller, id) in [
        ("unknown", alice.clone(), "container_br99"),
        (
            "foreign",
            CallerContext::new("key-b", "bob"),
            "container_br01",
        ),
        ("destroyed", alice.clone(), "container_br02"),
        ("wrong protocol", alice.clone(), "container_br03"),
    ] {
        match check_as(&hook, caller, messages_reference(id)).await {
            Err(error @ BitrouterError::NotFound(_)) => {
                assert_eq!(error.status(), 404, "{label}");
                // Every miss reads alike.
                assert_eq!(
                    error.to_string(),
                    container_not_found(id).to_string(),
                    "{label}"
                );
            }
            other => anyhow::bail!("{label}: expected not found, got {other:?}"),
        }
    }
    // The owner reaches its container with any of its keys.
    assert_eq!(
        check_as(
            &hook,
            CallerContext::new("key-a2", "alice"),
            messages_reference("container_br01")
        )
        .await?,
        Some(SandboxPlan {
            protocol: ClientProtocol::Messages,
            container_id: "container_br01".to_owned(),
            minted: false,
        })
    );
    // A Responses reference resolves alike, and a gateway id of the other
    // protocol's shape is not found rather than delegated.
    let shell_reference = |id: &str| {
        prompt(vec![shell(
            json!({"type": "container_reference", "container_id": id}),
        )])
    };
    for (protocol, prompt) in [
        ("responses", shell_reference("cntr_br99")),
        ("responses", shell_reference("container_br01")),
        ("messages", messages_reference("cntr_br01")),
    ] {
        match check_as(&hook, alice.clone(), prompt).await {
            Err(error @ BitrouterError::NotFound(_)) => assert_eq!(error.status(), 404),
            other => anyhow::bail!("{protocol}: expected not found, got {other:?}"),
        }
    }
    Ok(())
}

/// A request replaying one rendered `bash` call and its result after
/// declaring `tools`.
fn replaying(tools: Vec<Tool>) -> anyhow::Result<Prompt> {
    use crate::gateway::pipeline::server_tools::classify::RouterCall;
    use crate::gateway::pipeline::server_tools::toolset::RenderedItem;

    let call = RouterCall {
        id: "toolu_1".to_owned(),
        name: "bash".to_owned(),
        arguments: json!({"command": "ls"}).to_string(),
        provider_metadata: ProviderMetadata::new(),
    };
    let execution = super::super::results::bash(&super::super::exec::ExecOutcome {
        status: super::super::exec::ExecStatus::Exited(0),
        stdout: "a\n".to_owned(),
        stderr: String::new(),
    });
    let mut content: Vec<bitrouter_ai::types::Content> =
        super::super::rendering::messages_calls(&call)
            .ok_or_else(|| anyhow!("no rendering"))?
            .into_iter()
            .map(RenderedItem::into_content)
            .collect();
    content.extend(
        super::super::rendering::messages_results(&call, &execution)
            .into_iter()
            .map(RenderedItem::into_content),
    );
    let mut request = prompt(tools);
    request.messages.push(Message {
        role: Role::Assistant,
        content,
        prefix: None,
    });
    request.messages.push(Message::text(Role::User, "next"));
    Ok(request)
}

#[tokio::test]
async fn replayed_rendered_items_need_an_emulated_tool_and_history_that_inverts() -> TestResult {
    let hook = hook().await?;
    assert_eq!(
        plan(&hook, replaying(vec![code_execution("20260120")])?).await?,
        emulated(ClientProtocol::Messages, None)
    );
    // Without the declaration, or delegated to the vendor's container, the
    // rendered items cannot reach the upstream.
    let undeclared = refusal(&hook, replaying(Vec::new())?).await?;
    assert!(undeclared.contains("gateway-rendered"), "{undeclared}");
    let delegated = with_extra(
        replaying(vec![code_execution("20260120")])?,
        ApiProtocol::Messages,
        "container",
        json!("container_011abc"),
    );
    let message = refusal(&hook, delegated).await?;
    assert!(message.contains("gateway-rendered"), "{message}");
    // A rendered call without its result does not invert.
    let mut broken = replaying(vec![code_execution("20260120")])?;
    if let Some(assistant) = broken.messages.get_mut(1) {
        assistant.content.truncate(1);
    }
    let message = refusal(&hook, broken).await?;
    assert!(message.contains("history cannot be inverted"), "{message}");
    Ok(())
}

/// A Responses request replaying one rendered `bash` call and its output, as
/// two items, after declaring `tools`.
fn replaying_responses(tools: Vec<Tool>) -> anyhow::Result<Prompt> {
    use crate::gateway::pipeline::server_tools::classify::RouterCall;

    let call = RouterCall {
        id: "toolu_1".to_owned(),
        name: "bash".to_owned(),
        arguments: json!({"command": "ls"}).to_string(),
        provider_metadata: ProviderMetadata::new(),
    };
    let execution = super::super::results::bash(&super::super::exec::ExecOutcome {
        status: super::super::exec::ExecStatus::Exited(0),
        stdout: "a\n".to_owned(),
        stderr: String::new(),
    });
    let calls = super::super::rendering::responses::calls(&call, "cntr_br00ff", "req-1")
        .ok_or_else(|| anyhow!("no rendering"))?;
    let results = super::super::rendering::responses::results(&call, &execution, "req-1");
    let mut request = prompt(tools);
    for (role, item) in calls
        .into_iter()
        .map(|item| (Role::Assistant, item))
        .chain(results.into_iter().map(|item| (Role::Tool, item)))
    {
        request.messages.push(Message {
            role,
            content: vec![item.into_content()],
            prefix: None,
        });
    }
    request.messages.push(Message::text(Role::User, "next"));
    Ok(request)
}

#[tokio::test]
async fn replayed_responses_items_need_an_emulated_tool_and_history_that_inverts() -> TestResult {
    let hook = hook().await?;
    let reference = || shell(json!({"type": "container_reference", "container_id": "cntr_br00ff"}));
    assert_eq!(
        plan(&hook, replaying_responses(vec![reference()])?).await?,
        emulated(ClientProtocol::Responses, Some("cntr_br00ff"))
    );
    let undeclared = refusal(&hook, replaying_responses(Vec::new())?).await?;
    assert!(undeclared.contains("gateway-rendered"), "{undeclared}");
    let delegated = replaying_responses(vec![shell(
        json!({"type": "container_reference", "container_id": "cntr_abc123"}),
    )])?;
    let message = refusal(&hook, delegated).await?;
    assert!(message.contains("gateway-rendered"), "{message}");
    // A call without its output does not invert, nor do items rendered for
    // a Messages client.
    let mut broken = replaying_responses(vec![reference()])?;
    broken.messages.remove(2);
    let message = refusal(&hook, broken).await?;
    assert!(message.contains("history cannot be inverted"), "{message}");
    let foreign = replaying(vec![reference()])?;
    let message = refusal(&hook, foreign).await?;
    assert!(message.contains("other client protocol"), "{message}");
    Ok(())
}

/// A Responses request replaying one rendered call in `container_id`, with
/// `tools`.
fn replaying_container(tools: Vec<Tool>, container_id: &str) -> anyhow::Result<Prompt> {
    let mut request = replaying_responses(tools)?;
    for message in &mut request.messages {
        for content in &mut message.content {
            if let Content::ToolCall {
                provider_metadata, ..
            } = content
                && let Some(fields) = provider_metadata.get_mut("openai")
            {
                fields["item"]["environment"]["container_id"] = json!(container_id);
            }
        }
    }
    Ok(request)
}

/// Run the hook for `caller` on a request continuing a response whose
/// request used `continued`, and read back the plan it stashed and the
/// container the request's own continuation records.
async fn continuing(
    hook: &SandboxSelectionHook,
    caller: CallerContext,
    continued: Option<&str>,
    prompt: Prompt,
) -> anyhow::Result<(Option<SandboxPlan>, Option<String>)> {
    let mut ctx = PipelineContext::new(PipelineRequest::new("m", caller, prompt));
    if let Some(id) = continued {
        ctx.insert_extension(Arc::new(ContinuationRequestPlan::continuing(id)?));
    }
    hook.check(&mut ctx).await?;
    Ok((
        SandboxPlan::of_request(&ctx),
        ctx.required_finalization_context(false).sandbox_container,
    ))
}

#[tokio::test]
async fn container_auto_continues_in_the_container_of_its_context() -> TestResult {
    let hook = hook().await?;
    let auto = || shell(json!({"type": "container_auto"}));
    let local = CallerContext::local;
    let reused = Some(SandboxPlan {
        protocol: ClientProtocol::Responses,
        container_id: "cntr_br00ff".to_owned(),
        minted: false,
    });
    // The last replayed call names the container, and a continuation of the
    // response records the one its request used.
    for (label, continued, prompt) in [
        ("replayed", None, replaying_responses(vec![auto()])?),
        ("continued", Some("cntr_br00ff"), prompt(vec![auto()])),
        (
            "replayed after a continuation",
            Some("cntr_br99"),
            replaying_responses(vec![auto()])?,
        ),
    ] {
        let (plan, recorded) = continuing(&hook, local(), continued, prompt).await?;
        assert_eq!(plan, reused, "{label}");
        assert_eq!(recorded.as_deref(), Some("cntr_br00ff"), "{label}");
    }
    // A container that does not resolve for the caller, and a context
    // without one, get a new container instead of an error.
    let bob = || CallerContext::new("key-b", "bob");
    for (label, caller, continued, prompt) in [
        ("foreign", bob(), None, replaying_responses(vec![auto()])?),
        (
            "unknown",
            local(),
            None,
            replaying_container(vec![auto()], "cntr_br99")?,
        ),
        (
            "foreign continued",
            bob(),
            Some("cntr_br00ff"),
            prompt(vec![auto()]),
        ),
        (
            "other protocol",
            local(),
            Some("container_br00ff"),
            prompt(vec![auto()]),
        ),
        ("none", local(), None, prompt(vec![auto()])),
    ] {
        let (plan, recorded) = continuing(&hook, caller, continued, prompt).await?;
        let plan = plan.ok_or_else(|| anyhow!("{label}: not emulated"))?;
        assert!(plan.minted, "{label}: {plan:?}");
        assert!(
            ClientProtocol::Responses.is_gateway_id(&plan.container_id),
            "{label}: {plan:?}"
        );
        assert_ne!(plan.container_id, "cntr_br00ff", "{label}");
        assert_eq!(recorded, Some(plan.container_id), "{label}");
    }
    // A reference and a Messages request are not affected.
    let reference = prompt(vec![shell(
        json!({"type": "container_reference", "container_id": "cntr_br99"}),
    )]);
    match continuing(&hook, local(), Some("cntr_br00ff"), reference).await {
        Err(error) if matches!(error.downcast_ref(), Some(BitrouterError::NotFound(_))) => {}
        other => anyhow::bail!("expected the reference not found, got {other:?}"),
    }
    let (plan, _) = continuing(
        &hook,
        local(),
        Some("container_br00ff"),
        prompt(vec![code_execution("20260120")]),
    )
    .await?;
    assert!(plan.is_some_and(|plan| plan.minted));
    Ok(())
}
