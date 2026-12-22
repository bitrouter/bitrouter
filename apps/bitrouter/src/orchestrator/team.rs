//! Host-owned teams bind logical identities to execution grants across Responses.
use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::state::{ROOT, Run};
use crate::config::orchestrator::OrchestratorConfig;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct TeamBinding {
    pub name: String,
    pub fingerprint: String,
    pub root: String,
    pub members: Vec<String>,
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

fn resolve(config: &OrchestratorConfig, owner: &str, name: &str) -> Result<TeamBinding> {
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
    for definition in std::iter::once(&team.root).chain(&team.members) {
        let agent = config
            .agents
            .get(definition)
            .context("unsupported_value: team agent is unavailable")?;
        definitions.insert(definition, agent);
    }
    // Preserve native stored bindings when the optional adapter extension is
    // installed with its defaults and no execution grants have changed.
    let fingerprint = hex::encode(Sha256::digest(serde_json::to_vec(&json!({
        "team":team,"agents":definitions,"harnesses":{},"acp":false,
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
    let resolved = resolve(config, owner, name)?;
    if let Some(old) = inherited {
        ensure!(
            old == &resolved,
            "unsupported_value: team configuration or grants changed"
        );
    }
    Ok(Some(resolved))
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

pub(super) fn binding(config: &OrchestratorConfig, run: &Run, name: &str) -> Result<String> {
    let root_model = run.request["model"].as_str().context("model is required")?;
    let Some(team) = &run.team else {
        return Ok(root_model.into());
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

    Ok(model)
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
        ensure!(binding(&config, &run, ROOT)? == "provider/root");
        ensure!(binding(&config, &run, "/root/review_api")? == "provider/review");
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
}
