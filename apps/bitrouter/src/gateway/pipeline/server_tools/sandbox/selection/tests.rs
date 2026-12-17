use anyhow::anyhow;
use serde_json::json;

use super::*;
use crate::gateway::caller::CallerContext;
use crate::gateway::pipeline::types::PipelineRequest;
use bitrouter_ai::types::{GenerationParams, Message, ProviderMetadata, Role};

type TestResult = anyhow::Result<()>;

fn settings(network: &str, allow_network_mismatch: bool) -> anyhow::Result<SandboxSettings> {
    Ok(serde_saphyr::from_str(&format!(
        "driver: {{kind: docker, image: unused}}\nnetwork: {network}\n\
         allow_network_mismatch: {allow_network_mismatch}\n"
    ))?)
}

fn hook() -> anyhow::Result<SandboxSelectionHook> {
    Ok(SandboxSelectionHook::new(&settings("none", false)?))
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
    let hook = hook()?;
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
    let hook = hook()?;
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
    let hook = hook()?;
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
    let hook = SandboxSelectionHook::new(&settings("open", false)?);
    for id in ["cntr_abc123", "container_br00ff", ""] {
        let request = prompt(vec![shell(json!({
            "type": "container_reference",
            "container_id": id,
            "network_policy": {"type": "allowlist", "allowed_domains": ["example.com"]}
        }))]);
        assert_eq!(plan(&hook, request).await?, None, "{id:?}");
    }
    for container in [json!("container_011abc"), json!({"id": "cntr_br00ff"})] {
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
    let hook = SandboxSelectionHook::new(&settings("open", false)?);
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
    let hook = hook()?;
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
    let open = SandboxSelectionHook::new(&settings("open", false)?);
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
    let allowed = SandboxSelectionHook::new(&settings("open", true)?);
    assert_eq!(
        plan(&allowed, prompt(vec![code_execution("20260120")])).await?,
        emulated(ClientProtocol::Messages, None)
    );
    Ok(())
}

#[tokio::test]
async fn refuses_features_an_emulated_sandbox_cannot_serve() -> TestResult {
    let hook = hook()?;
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
    Ok(())
}

#[tokio::test]
async fn refuses_a_client_tool_named_like_an_injected_tool() -> TestResult {
    let hook = hook()?;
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
