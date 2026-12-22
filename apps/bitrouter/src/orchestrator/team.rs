//! Host-owned teams bind logical identities to execution grants across Responses.
use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::state::{ROOT, Run};
use crate::config::orchestrator::{AcpHarnessConfig, HarnessConfig, OrchestratorConfig};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct TeamBinding {
    pub name: String,
    pub fingerprint: String,
    pub root: String,
    pub members: Vec<String>,
}

pub(super) enum AgentBinding {
    Native {
        model: String,
    },
    Acp {
        config: AcpHarnessConfig,
        model: String,
        adapter_model: String,
    },
}

pub(super) fn requested(request: &Value) -> Result<Option<&str>> {
    let Some(extension) = request.get("bitrouter") else {
        return Ok(None);
    };
    let fields = extension
        .as_object()
        .context("unsupported_value: bitrouter must contain only a team selector")?;
    ensure!(
        fields.len() == 1 && fields.contains_key("team"),
        "unsupported_value: bitrouter must contain only a team selector"
    );
    let name = fields["team"]
        .as_str()
        .filter(|name| !name.is_empty())
        .context("unsupported_value: bitrouter.team must be a configured team name")?;
    Ok(Some(name))
}

fn resolve(
    config: &OrchestratorConfig,
    owner: &str,
    name: &str,
    model: &str,
) -> Result<TeamBinding> {
    let team = config
        .teams
        .get(name)
        .context("unsupported_value: team is unavailable")?;
    let caller = super::caller(owner);
    ensure!(
        caller.is_local() && team.local
            || !caller.is_local()
                && team
                    .api_key_ids
                    .iter()
                    .any(|key| key == caller.api_key_id()),
        "unsupported_value: team is unavailable"
    );
    let mut definitions = BTreeMap::new();
    let mut harnesses = BTreeMap::new();
    for definition in std::iter::once(&team.root).chain(&team.members) {
        let agent = config
            .agents
            .get(definition)
            .context("unsupported_value: team agent is unavailable")?;
        let selected_model = if definition == &team.root {
            model
        } else {
            agent
                .model
                .as_deref()
                .context("unsupported_value: member model is required")?
        };
        definitions.insert(definition, agent);
        if agent.harness != "native" {
            ensure!(
                config.experimental.acp,
                "unsupported_harness_capability: experimental ACP is disabled"
            );
            let harness = config
                .harnesses
                .get(&agent.harness)
                .context("unsupported_harness_capability: harness is unavailable")?;
            let HarnessConfig::Acp(acp) = harness;
            ensure!(
                acp.allow_unmetered_inference,
                "unsupported_harness_capability: unmetered adapter inference requires explicit deployment permission"
            );
            ensure!(
                acp.models.contains_key(selected_model),
                "unsupported_harness_capability: harness does not permit the selected model"
            );
            let command = acp
                .command
                .canonicalize()
                .context("unsupported_harness_capability: executable grant is unavailable")?;
            let workspace = acp
                .workspace
                .canonicalize()
                .context("unsupported_harness_capability: workspace grant is unavailable")?;
            ensure!(
                command.is_file() && workspace.is_dir(),
                "unsupported_harness_capability: invalid executable or workspace grant"
            );
            harnesses.insert(
                &agent.harness,
                json!({"config":harness,"command":command,"workspace":workspace}),
            );
        }
    }
    let fingerprint = hex::encode(Sha256::digest(serde_json::to_vec(&json!({
        "team":team,"agents":definitions,"harnesses":harnesses,
        "acp":config.experimental.acp,
        "local_tools":config.local_tools,
        "limits":[config.max_model_calls,config.max_tool_calls,config.max_agents,config.max_state_bytes]
    }))?));
    Ok(TeamBinding {
        name: name.into(),
        fingerprint,
        root: team.root.clone(),
        members: team.members.clone(),
    })
}

pub(super) fn admission(
    config: &OrchestratorConfig,
    owner: &str,
    request: &Value,
    previous: Option<&Run>,
) -> Result<Option<TeamBinding>> {
    let selected = requested(request)?;
    let inherited = previous.and_then(|run| run.team.as_ref());
    if let Some(previous) = previous {
        ensure!(
            selected.is_none_or(|name| inherited.is_some_and(|team| team.name == name)),
            "unsupported_value: continuation team cannot change"
        );
        ensure!(previous.owner == owner, "previous response is unavailable");
    }
    let Some(name) = selected.or_else(|| inherited.map(|team| team.name.as_str())) else {
        return Ok(None);
    };
    config
        .validate()
        .map_err(|error| anyhow::anyhow!("unsupported_value: {error}"))?;
    ensure!(
        request["multi_agent"]["enabled"] == true
            || previous.is_some_and(|run| run.request["multi_agent"]["enabled"] == true),
        "unsupported_value: team requires multi_agent.enabled"
    );
    let model = request["model"].as_str().context("model is required")?;
    let resolved = resolve(config, owner, name, model)?;
    if let Some(old) = inherited {
        ensure!(
            old == &resolved,
            "unsupported_value: team configuration or grants changed"
        );
    }
    let has_acp = std::iter::once(&resolved.root)
        .chain(&resolved.members)
        .any(|name| {
            config
                .agents
                .get(name)
                .is_some_and(|agent| agent.harness != "native")
        });
    ensure!(
        !has_acp || request["store"] != false,
        "unsupported_value: store=false is unavailable for teams containing ACP"
    );
    ensure!(
        !has_acp || request.get("access_programs").is_none_or(Value::is_null),
        "unsupported_harness_capability: ACP cannot enforce gateway access programs"
    );
    let tool_choice = request
        .get("tool_choice")
        .or_else(|| previous.and_then(|run| run.request.get("tool_choice")));
    ensure!(
        !has_acp || tool_choice.is_none_or(|choice| choice.is_null() || choice == "auto"),
        "unsupported_harness_capability: ACP cannot enforce tool_choice"
    );
    Ok(Some(resolved))
}

pub(super) fn contains_acp(config: &OrchestratorConfig, team: &TeamBinding) -> bool {
    std::iter::once(&team.root)
        .chain(&team.members)
        .any(|name| {
            config
                .agents
                .get(name)
                .is_some_and(|agent| agent.harness != "native")
        })
}

pub(super) fn apply(run: &mut Run, selected: Option<TeamBinding>) -> Result<()> {
    if let Some(team) = &selected {
        for (path, agent) in &mut run.agents {
            if path == ROOT {
                agent.definition = Some(team.root.clone());
            } else {
                ensure!(
                    agent
                        .definition
                        .as_ref()
                        .is_some_and(|name| team.members.contains(name)),
                    "invalid_history: child does not identify an admitted team member"
                );
            }
        }
        run.request["bitrouter"] = json!({"team":team.name});
    } else {
        ensure!(
            run.agents.values().all(|agent| agent.definition.is_none()),
            "invalid_history: named-team history requires bitrouter.team"
        );
    }
    run.team = selected;
    Ok(())
}

pub(super) fn binding(config: &OrchestratorConfig, run: &Run, name: &str) -> Result<AgentBinding> {
    let root_model = run.request["model"].as_str().context("model is required")?;
    let Some(team) = &run.team else {
        return Ok(AgentBinding::Native {
            model: root_model.into(),
        });
    };
    let definition = run
        .agents
        .get(name)
        .and_then(|agent| agent.definition.as_ref())
        .context("missing agent definition")?;
    ensure!(
        definition == &team.root && name == ROOT || team.members.contains(definition),
        "agent definition is not admitted"
    );
    let agent = config
        .agents
        .get(definition)
        .context("agent configuration is unavailable")?;
    let model = if name == ROOT {
        root_model.to_owned()
    } else {
        agent.model.clone().context("member model is required")?
    };
    if agent.harness == "native" {
        return Ok(AgentBinding::Native { model });
    }
    let Some(HarnessConfig::Acp(acp)) = config.harnesses.get(&agent.harness) else {
        bail!("unsupported_harness_capability: harness is unavailable");
    };
    let adapter_model = acp
        .models
        .get(&model)
        .cloned()
        .context("unsupported_harness_capability: model is unavailable")?;
    Ok(AgentBinding::Acp {
        config: acp.clone(),
        model,
        adapter_model,
    })
}

#[cfg(test)]
mod tests {
    use super::super::collaboration::{self, ExecutionContext};
    use super::*;
    use crate::config::orchestrator::{AgentConfig, TeamConfig};
    use crate::runtime_crypto::DeploymentKey;

    fn config() -> OrchestratorConfig {
        OrchestratorConfig {
            agents: BTreeMap::from([
                (
                    "lead".into(),
                    AgentConfig {
                        harness: "native".into(),
                        model: Some("ignored/root-default".into()),
                    },
                ),
                (
                    "reviewer".into(),
                    AgentConfig {
                        harness: "native".into(),
                        model: Some("provider/review".into()),
                    },
                ),
            ]),
            teams: BTreeMap::from([(
                "engineering".into(),
                TeamConfig {
                    root: "lead".into(),
                    members: vec!["reviewer".into()],
                    local: true,
                    api_key_ids: vec!["key".into()],
                },
            )]),
            ..Default::default()
        }
    }

    fn request() -> Value {
        json!({"model":"provider/root","input":"review","multi_agent":{"enabled":true},"bitrouter":{"team":"engineering"}})
    }

    fn owner() -> String {
        json!(["local", "local"]).to_string()
    }

    #[test]
    fn root_uses_requested_model_and_member_uses_host_model() -> Result<()> {
        let config = config();
        let request = request();
        let selected = admission(&config, &owner(), &request, None)?;
        let mut run = Run::new(owner(), request)?;
        apply(&mut run, selected)?;
        let key = DeploymentKey::from_bytes([42; 32])?;
        collaboration::execute(&mut run,ROOT,"spawn_agent", &json!({"agent":"reviewer","task_name":"review_api","message":"review","fork_turns":"none"}).to_string(),"spawn",ExecutionContext {fork_history:&[],max_agents:8,key:&key})?;
        ensure!(
            matches!(binding(&config,&run,ROOT)?,AgentBinding::Native {model} if model == "provider/root")
        );
        ensure!(
            matches!(binding(&config,&run,"/root/review_api")?,AgentBinding::Native {model} if model == "provider/review")
        );
        let tools = collaboration::tools_for(&run);
        ensure!(tools[0]["parameters"]["properties"]["agent"]["enum"] == json!(["reviewer"]));
        for args in [
            json!({"agent":"lead","task_name":"bad","message":"bad"}),
            json!({"agent":"reviewer","task_name":"bad","message":"bad","model":"override"}),
            json!({"agent":"reviewer","task_name":"bad","message":"bad","command":"override"}),
            json!({"task_name":"bad","message":"bad"}),
        ] {
            ensure!(
                collaboration::execute(
                    &mut run,
                    ROOT,
                    "spawn_agent",
                    &args.to_string(),
                    "bad",
                    ExecutionContext {
                        fork_history: &[],
                        max_agents: 8,
                        key: &key
                    }
                )
                .is_err()
            );
        }
        ensure!(run.agents.len() == 2);
        Ok(())
    }

    #[test]
    fn continuation_inherits_team_and_rejects_drift_and_revoked_grants() -> Result<()> {
        let mut config = config();
        let request = request();
        let selected = admission(&config, &owner(), &request, None)?;
        let mut run = Run::new(owner(), request)?;
        apply(&mut run, selected)?;
        let next = json!({"model":"provider/root","input":"continue"});
        ensure!(admission(&config, &owner(), &next, Some(&run))? == run.team);
        let changed =
            json!({"model":"provider/root","input":"continue","bitrouter":{"team":"other"}});
        ensure!(admission(&config, &owner(), &changed, Some(&run)).is_err());
        config
            .agents
            .get_mut("reviewer")
            .context("missing reviewer")?
            .model = Some("provider/other".into());
        ensure!(admission(&config, &owner(), &next, Some(&run)).is_err());
        config = self::config();
        config
            .teams
            .get_mut("engineering")
            .context("missing team")?
            .local = false;
        ensure!(admission(&config, &owner(), &next, Some(&run)).is_err());
        ensure!(
            admission(
                &config,
                &json!(["user", "key"]).to_string(),
                &self::request(),
                None
            )
            .is_ok()
        );
        ensure!(
            admission(
                &config,
                &json!(["user", "other"]).to_string(),
                &self::request(),
                None
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn acp_requires_explicit_experiment_metering_permission_and_storage() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut config = config();
        config
            .agents
            .get_mut("reviewer")
            .context("missing reviewer")?
            .harness = "codex".into();
        config.harnesses.insert(
            "codex".into(),
            HarnessConfig::Acp(AcpHarnessConfig {
                command: std::env::current_exe()?,
                args: Vec::new(),
                env: BTreeMap::new(),
                workspace: root.path().into(),
                models: BTreeMap::from([("provider/review".into(), "adapter-review".into())]),
                allow_unmetered_inference: false,
            }),
        );
        ensure!(admission(&config, &owner(), &request(), None).is_err());
        config.experimental.acp = true;
        ensure!(admission(&config, &owner(), &request(), None).is_err());
        let Some(HarnessConfig::Acp(harness)) = config.harnesses.get_mut("codex") else {
            bail!("missing harness")
        };
        harness.allow_unmetered_inference = true;
        ensure!(admission(&config, &owner(), &request(), None)?.is_some());
        let mut disabled = request();
        disabled["store"] = json!(false);
        let error = admission(&config, &owner(), &disabled, None)
            .err()
            .context("store=false accepted")?;
        ensure!(error.to_string().starts_with("unsupported_value: store="));
        let mut programs = request();
        programs["access_programs"] = json!({});
        ensure!(admission(&config, &owner(), &programs, None).is_err());
        for choice in [
            json!("none"),
            json!("required"),
            json!({"type":"function","name":"read"}),
        ] {
            let mut constrained = request();
            constrained["tool_choice"] = choice.clone();
            let error = admission(&config, &owner(), &constrained, None)
                .err()
                .context("ACP accepted tool_choice")?;
            ensure!(
                error
                    .to_string()
                    .contains("unsupported_harness_capability: ACP cannot enforce tool_choice")
            );
            let mut previous = Run::new(owner(), request())?;
            previous.request["tool_choice"] = choice;
            previous.team = admission(&config, &owner(), &request(), None)?;
            let next = json!({"model":"provider/root","input":"continue"});
            ensure!(
                admission(&config, &owner(), &next, Some(&previous)).is_err(),
                "inherited ACP tool_choice was ignored"
            );
            let mut reset = next;
            reset["tool_choice"] = json!("auto");
            admission(&config, &owner(), &reset, Some(&previous))?;
        }
        for choice in [Value::Null, json!("auto")] {
            let mut allowed = request();
            allowed["tool_choice"] = choice;
            admission(&config, &owner(), &allowed, None)?;
        }
        Ok(())
    }

    #[test]
    fn dormant_harnesses_do_not_block_native_storage_but_selected_workspaces_are_isolated()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut config = config();
        config.state_dir = root.path().join("state");
        config.harnesses.insert(
            "codex".into(),
            HarnessConfig::Acp(AcpHarnessConfig {
                command: std::env::current_exe()?,
                args: Vec::new(),
                env: BTreeMap::new(),
                workspace: root.path().join("not-installed"),
                models: BTreeMap::from([("provider/review".into(), "adapter-review".into())]),
                allow_unmetered_inference: true,
            }),
        );
        let runtime = |config| {
            super::super::runtime::Runtime::new(
                config,
                sea_orm::DatabaseConnection::Disconnected,
                None,
                true,
            )
        };
        runtime(config.clone()).prepare(owner(), request())?;
        let Some(HarnessConfig::Acp(harness)) = config.harnesses.get_mut("codex") else {
            bail!("missing harness")
        };
        harness.workspace = root.path().into();
        runtime(config.clone()).prepare(owner(), request())?;
        config.experimental.acp = true;
        config
            .agents
            .get_mut("reviewer")
            .context("missing reviewer")?
            .harness = "codex".into();
        let error = runtime(config)
            .prepare(owner(), request())
            .err()
            .context("selected workspace accepted private state")?;
        ensure!(error.to_string().contains("outside the ACP workspace"));
        Ok(())
    }
}
