//! Rebuild native context from public history without dispatching historical effects.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::state::{Agent, Pending, ROOT, Run, Status};
use crate::config::orchestrator::OrchestratorConfig;
use crate::runtime_crypto::DeploymentKey;

pub(super) fn reject_legacy(request: &Value) -> Result<()> {
    fn legacy(value: &Value) -> bool {
        match value {
            Value::Array(values) => values.iter().any(legacy),
            Value::Object(values) => values.iter().any(|(name, value)| {
                name == "encrypted_content"
                    && value
                        .as_str()
                        .is_some_and(|value| value.starts_with("enc_br_"))
                    || (value.is_object() || value.is_array()) && legacy(value)
            }),
            _ => false,
        }
    }
    ensure!(
        !legacy(&request["input"]),
        "legacy_checkpoint_unsupported: whole-run checkpoints are no longer accepted; submit complete public history"
    );
    Ok(())
}

pub(super) fn has_history(request: &Value) -> bool {
    request["input"].as_array().is_some_and(|items| {
        items.iter().any(|item| {
            matches!(
                item["type"].as_str(),
                Some("multi_agent_call" | "multi_agent_call_output" | "agent_message")
            ) || item.get("agent").is_some()
        })
    })
}

fn identity(item: &Value, field: &str) -> Result<String> {
    item[field]
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .with_context(|| format!("missing {field}"))
}

fn agent_name(item: &Value) -> Result<String> {
    identity(&item["agent"], "agent_name")
}

/// Agent attribution and message phase belong to the public scheduler projection.
/// They are not provider-native replay metadata in the reconstructed context.
fn model_item(item: &Value) -> Value {
    let mut item = item.clone();
    let message = item["type"] == "message";
    if let Some(fields) = item.as_object_mut() {
        fields.remove("agent");
        if message {
            fields.remove("phase");
        }
    }
    item
}

fn result_value(item: &Value, key: &DeploymentKey, owner: &str) -> Result<Value> {
    let output = item["output"]
        .as_array()
        .context("invalid collaboration result")?;
    ensure!(
        output.len() == 1 && output[0]["type"] == "output_text",
        "unsupported collaboration result"
    );
    super::messages::unredact(
        key,
        owner,
        &serde_json::from_str::<Value>(
            output[0]["text"]
                .as_str()
                .context("missing collaboration result text")?,
        )?,
    )
}

fn observe(run: &mut Run, name: &str, reserved: &[Value]) -> Result<()> {
    let pending = run.pending.values().any(|pending| pending.agent == name);
    let agent = run.agents.get_mut(name).context("unknown output agent")?;
    if !pending && agent.wait_call.is_none() && agent.status != Status::Interrupted {
        // A reply can arrive during inference and be consumed by that step's
        // immediate wait. Keep the queued prefix of its authenticated result.
        let kept = (0..=agent.mailbox.len().min(reserved.len()))
            .rev()
            .find(|count| agent.mailbox.ends_with(&reserved[..*count]))
            .unwrap_or(0);
        let retained = agent.mailbox.split_off(agent.mailbox.len() - kept);
        for message in std::mem::replace(&mut agent.mailbox, retained) {
            agent
                .history
                .push(json!({"role":"user","content":format!("Agent message: {message}")}));
        }
        agent.followup = false;
        agent.status = Status::Idle;
    }
    Ok(())
}

fn matches_answer(parts: &[String], answer: &str) -> bool {
    let mut remaining = answer;
    for part in parts.iter().rev() {
        let Some(prefix) = remaining.strip_suffix(part.as_str()) else {
            return false;
        };
        remaining = prefix;
        if remaining.is_empty() {
            return true;
        }
    }
    false
}

fn target(run: &Run, author: &str, args: &Value) -> Result<String> {
    let value = identity(args, "target")?;
    let name = if run.agents.contains_key(&value) {
        value
    } else {
        format!("{author}/{value}")
    };
    ensure!(
        run.agents.contains_key(&name),
        "unknown collaboration target"
    );
    Ok(name)
}

fn queue(run: &mut Run, author: &str, recipient: &str, payload: &Value) -> Result<()> {
    ensure!(run.agents.contains_key(author), "unknown message author");
    let agent = run
        .agents
        .get_mut(recipient)
        .context("unknown message recipient")?;
    let mut message = payload.clone();
    ensure!(message.is_object(), "invalid message payload");
    message["author"] = json!(author);
    agent.mailbox.push(message);
    if agent.status != Status::Interrupted {
        agent.followup = true;
    }
    Ok(())
}

/// Historical calls and their public results only describe context. Only tail inputs
/// can make an agent ready; all counters are owned by this new request.
pub(super) fn rehydrate(
    owner: String,
    request: Value,
    key: &DeploymentKey,
    config: &OrchestratorConfig,
) -> Result<Run> {
    ensure!(
        serde_json::to_vec(&request)?.len() <= config.max_state_bytes,
        "history exceeds byte limit"
    );
    let items = request["input"]
        .as_array()
        .context("history must be an array")?;
    let mut ids = BTreeSet::new();
    let mut calls = BTreeMap::new();
    let mut results = BTreeMap::new();
    let mut last_public = None;
    for (index, item) in items.iter().enumerate() {
        ensure!(item.is_object(), "history items must be objects");
        if item.get("agent").is_some() {
            identity(item, "id")?;
        }
        if let Some(id) = item.get("id") {
            ensure!(
                id.as_str().is_some_and(|id| !id.is_empty()) && ids.insert(id.clone().to_string()),
                "duplicate or invalid item id"
            );
        }
        match item["type"].as_str() {
            Some("function_call" | "multi_agent_call") => {
                let id = identity(item, "call_id")?;
                ensure!(calls.insert(id, index).is_none(), "duplicate call id");
                ensure!(
                    calls.len() <= config.max_state_bytes / 64,
                    "history exceeds call limit"
                );
                last_public = Some(index);
            }
            Some("function_call_output" | "multi_agent_call_output") => {
                let id = identity(item, "call_id")?;
                ensure!(results.insert(id, index).is_none(), "duplicate call output");
                if item["type"] == "multi_agent_call_output" {
                    last_public = Some(index);
                }
            }
            _ if item.get("agent").is_some() => last_public = Some(index),
            _ => {}
        }
    }
    let last_public = last_public.context("missing public history")?;
    let mut wait_messages = BTreeMap::<String, BTreeMap<usize, Vec<Value>>>::new();
    for (id, index) in &results {
        let call = *calls.get(id).context("unknown call output")?;
        ensure!(call < *index, "result precedes call");
        ensure!(
            (items[call]["type"] == "multi_agent_call")
                == (items[*index]["type"] == "multi_agent_call_output"),
            "call/result kind mismatch"
        );
        if items[*index]["type"] == "multi_agent_call_output"
            && items[*index]["action"] == "wait_agent"
        {
            let name = agent_name(&items[*index])?;
            ensure!(
                items[call]["action"] == "wait_agent" && agent_name(&items[call])? == name,
                "collaboration result ownership mismatch"
            );
            let result = result_value(&items[*index], key, &owner)?;
            if result.get("error").is_none()
                && let Some(messages) = result["messages"].as_array()
            {
                wait_messages
                    .entry(name)
                    .or_default()
                    .insert(*index, messages.clone());
            }
        }
    }
    let first_public = items
        .iter()
        .position(|item| item.get("agent").is_some())
        .context("missing ownership")?;
    ensure!(
        items[..first_public]
            .iter()
            .any(|item| item["role"] == "user"),
        "complete history must include the initial user input"
    );
    let mut empty = request.clone();
    empty["input"] = json!([]);
    let mut run = Run::new(owner, empty)?;
    run.agents.get_mut(ROOT).context("missing root")?.status = Status::Idle;
    let mut expected_messages = Vec::<(String, String, Value)>::new();
    let mut answers = BTreeMap::<String, Vec<String>>::new();
    let mut fresh_results = Vec::new();
    let mut fresh_prompts = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let kind = item["type"].as_str().unwrap_or("");
        if matches!(item["role"].as_str(), Some("user" | "system" | "developer")) {
            ensure!(
                item.get("agent").is_none(),
                "input messages must belong to root"
            );
            if index > last_public {
                fresh_prompts.push(item.clone());
            } else {
                run.agents
                    .get_mut(ROOT)
                    .context("missing root")?
                    .history
                    .push(item.clone());
            }
            continue;
        }
        if kind == "function_call_output" {
            let id = identity(item, "call_id")?;
            let call = &items[*calls.get(&id).context("unknown client result")?];
            ensure!(
                item.get("agent").is_none() || item["agent"] == call["agent"],
                "client result ownership mismatch"
            );
            ensure!(item.get("output").is_some(), "client result needs output");
            if index > last_public {
                fresh_results.push(model_item(item));
            } else {
                let name = run
                    .pending
                    .get(&id)
                    .context("unknown historical result")?
                    .agent
                    .clone();
                run.inject(vec![model_item(item)])?;
                let agent = run
                    .agents
                    .get_mut(&name)
                    .context("missing historical agent")?;
                if agent.status == Status::Ready {
                    agent.status = Status::Idle;
                }
            }
            continue;
        }
        let name = agent_name(item)?;
        let reserved = wait_messages
            .get(&name)
            .and_then(|waits| waits.range(index..).next())
            .map(|(_, messages)| messages.as_slice())
            .unwrap_or_default();
        ensure!(
            run.agents.contains_key(&name),
            "unknown output agent: {name}"
        );
        ensure!(
            item.get("status")
                .is_none_or(|status| status == "completed"),
            "nonterminal public item"
        );
        match kind {
            "multi_agent_call" => {
                answers.remove(&name);
                let id = identity(item, "call_id")?;
                let action = identity(item, "action")?;
                let args = super::messages::unredact(
                    key,
                    &run.owner,
                    &serde_json::from_str::<Value>(
                        item["arguments"]
                            .as_str()
                            .context("missing collaboration arguments")?,
                    )?,
                )?;
                ensure!(args.is_object(), "invalid collaboration arguments");
                let result = results
                    .get(&id)
                    .map(|index| result_value(&items[*index], key, &run.owner))
                    .transpose()?;
                if let Some(result_index) = results.get(&id) {
                    ensure!(
                        items[*result_index]["action"] == item["action"]
                            && agent_name(&items[*result_index])? == name,
                        "collaboration result ownership mismatch"
                    );
                }
                observe(&mut run, &name, reserved)?;
                ensure!(
                    result.is_some() || action == "wait_agent",
                    "missing collaboration result"
                );
                let successful = result
                    .as_ref()
                    .is_none_or(|result| result.get("error").is_none());
                if successful {
                    match action.as_str() {
                        "spawn_agent" => {
                            let task = identity(&args, "task_name")?;
                            ensure!(
                                task.len() <= 64
                                    && task.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'),
                                "invalid task name"
                            );
                            let child = format!("{name}/{task}");
                            ensure!(
                                run.agents.len() < config.max_agents
                                    && !run.agents.contains_key(&child),
                                "invalid or excessive agent tree"
                            );
                            ensure!(
                                result
                                    .as_ref()
                                    .is_some_and(|result| result["task_name"] == child),
                                "spawn result does not match child"
                            );
                            let message = identity(&args, "message")?;
                            let mut history = match args["fork_turns"].as_str().unwrap_or("all") {
                                "all" => {
                                    let history = &run.agents[&name].history;
                                    history
                                        .iter()
                                        .filter(|item| {
                                            item["type"] != "function_call"
                                                || history.iter().any(|result| {
                                                    result["type"] == "function_call_output"
                                                        && result["call_id"] == item["call_id"]
                                                })
                                        })
                                        .cloned()
                                        .collect()
                                }
                                "none" => Vec::new(),
                                _ => anyhow::bail!("invalid fork_turns"),
                            };
                            history.push(json!({"role":"user","content":message}));
                            run.agents.insert(
                                child.clone(),
                                Agent {
                                    history,
                                    status: Status::Idle,
                                    parent: Some(name.clone()),
                                    mailbox: Vec::new(),
                                    last_task_message: message.clone(),
                                    wait_call: None,
                                    wait_public_call: None,
                                    followup: false,
                                    request_id: None,
                                    server_tool_rounds: 0,
                                    server_tool_consecutive_errors: 0,
                                    server_tool_round_failed: false,
                                    definition: args["agent"].as_str().map(str::to_owned),
                                },
                            );
                            expected_messages.push((
                                name.clone(),
                                child,
                                json!({"message":message}),
                            ));
                        }
                        "send_message" | "followup_task" => {
                            let recipient = target(&run, &name, &args)?;
                            ensure!(
                                action != "followup_task" || recipient != ROOT,
                                "root followup is invalid"
                            );
                            ensure!(
                                result
                                    .as_ref()
                                    .is_some_and(|result| result["queued"] == true
                                        && result["task_name"] == recipient),
                                "invalid message result"
                            );
                            let message = identity(&args, "message")?;
                            let payload = json!({"message":message});
                            queue(&mut run, &name, &recipient, &payload)?;
                            let pending = run
                                .pending
                                .values()
                                .any(|pending| pending.agent == recipient);
                            let child = run
                                .agents
                                .get_mut(&recipient)
                                .context("missing recipient")?;
                            if action == "followup_task" {
                                child.last_task_message = message;
                                child.followup = true;
                                if matches!(child.status, Status::Interrupted | Status::Idle) {
                                    child.status = if pending {
                                        Status::WaitingTool
                                    } else if child.wait_call.is_some() {
                                        Status::Waiting
                                    } else {
                                        Status::Idle
                                    };
                                }
                            }
                            expected_messages.push((name.clone(), recipient, payload));
                        }
                        "wait_agent" => {
                            let pending = run.pending.values().any(|pending| pending.agent == name);
                            let agent =
                                run.agents.get_mut(&name).context("missing waiting agent")?;
                            ensure!(agent.wait_call.is_none(), "overlapping waits");
                            agent.wait_call = Some(id.clone());
                            agent.wait_public_call = Some(id.clone());
                            if agent.status != Status::Interrupted {
                                agent.status = if pending {
                                    Status::WaitingTool
                                } else {
                                    Status::Waiting
                                };
                            }
                        }
                        "interrupt_agent" => {
                            let recipient = target(&run, &name, &args)?;
                            ensure!(
                                recipient != name
                                    && result
                                        .as_ref()
                                        .is_some_and(|result| result["interrupted"] == recipient),
                                "invalid interrupt result"
                            );
                            run.agents
                                .get_mut(&recipient)
                                .context("missing interrupted agent")?
                                .status = Status::Interrupted;
                        }
                        "list_agents" => {}
                        _ => anyhow::bail!("unsupported collaboration action"),
                    }
                }
                run.agents.get_mut(&name).context("missing caller")?.history.push(json!({
                    "type":"function_call","call_id":id,"name":format!("{}{action}",super::collaboration::PREFIX),"arguments":args.to_string()
                }));
            }
            "multi_agent_call_output" => {
                let id = identity(item, "call_id")?;
                let result = result_value(item, key, &run.owner)?;
                if item["action"] == "wait_agent" && result.get("error").is_none() {
                    let agent = run.agents.get_mut(&name).context("missing waiting agent")?;
                    ensure!(
                        agent.wait_call.as_deref() == Some(&id),
                        "wait result has no pending wait"
                    );
                    if let Some(messages) = result["messages"].as_array() {
                        if messages.as_slice() == [json!({"timeout":true})] {
                            ensure!(
                                agent.mailbox.is_empty(),
                                "timeout discarded queued messages"
                            );
                        } else {
                            ensure!(
                                *messages == agent.mailbox,
                                "wait result does not match queued messages"
                            );
                            agent.mailbox.clear();
                        }
                    } else {
                        ensure!(
                            result["interrupted"] == true && agent.status == Status::Interrupted,
                            "invalid wait result"
                        );
                    }
                    agent.wait_call = None;
                    agent.wait_public_call = None;
                    if agent.status != Status::Interrupted {
                        agent.status = if run.pending.values().any(|pending| pending.agent == name)
                        {
                            Status::WaitingTool
                        } else {
                            Status::Idle
                        };
                    }
                }
                run.tool_result(&name, &id, result)?;
            }
            "agent_message" => {
                let author = identity(item, "author")?;
                let payload = super::messages::open(key, &run.owner, item)?;
                if let Some(position) = expected_messages.iter().position(|(from, to, value)| {
                    from == &author && to == &name && value == &payload
                }) {
                    expected_messages.remove(position);
                } else {
                    ensure!(
                        run.agents
                            .get(&author)
                            .and_then(|agent| agent.parent.as_deref())
                            == Some(name.as_str())
                            && payload["answer"].as_str().is_some_and(|answer| answers
                                .get(&author)
                                .is_some_and(|expected| matches_answer(expected, answer)))
                            && payload
                                .as_object()
                                .is_some_and(|payload| payload.len() == 1),
                        "message has no matching collaboration action or child answer"
                    );
                    answers.remove(&author);
                    queue(&mut run, &author, &name, &payload)?;
                }
            }
            "function_call" => {
                answers.remove(&name);
                observe(&mut run, &name, reserved)?;
                let id = identity(item, "call_id")?;
                let tool = identity(item, "name")?;
                ensure!(
                    !tool.starts_with(super::collaboration::PREFIX)
                        && !super::local::LocalTools::owns(&tool),
                    "client call cannot prove a hosted effect"
                );
                let arguments = identity(item, "arguments")?;
                serde_json::from_str::<Value>(&arguments).context("invalid function arguments")?;
                if !results.contains_key(&id)
                    || results.get(&id).is_some_and(|result| *result > last_public)
                {
                    ensure!(
                        request["tools"].as_array().is_some_and(|tools| tools
                            .iter()
                            .any(|declaration| declaration["type"] == "function"
                                && declaration["name"] == tool)),
                        "pending client function is no longer available"
                    );
                }
                run.pending.insert(
                    id.clone(),
                    Pending {
                        agent: name.clone(),
                        name: tool,
                        arguments,
                        upstream_call_id: id,
                        sequence: index,
                    },
                );
                let agent = run.agents.get_mut(&name).context("missing client agent")?;
                agent.history.push(model_item(item));
                if agent.status != Status::Interrupted {
                    agent.status = Status::WaitingTool;
                }
            }
            "message"
            | "reasoning"
            | "mcp_call"
            | "web_search_call"
            | "file_search_call"
            | "code_interpreter_call" => {
                observe(&mut run, &name, reserved)?;
                ensure!(
                    kind != "message" || item["role"] == "assistant",
                    "invalid output message role"
                );
                // Public history has no Native model-step boundaries. A child
                // answer must match complete trailing observations; earlier
                // commentary may belong to a turn that received a follow-up.
                let mut answer = String::new();
                if kind == "message" {
                    for part in item["content"]
                        .as_array()
                        .context("invalid message content")?
                    {
                        if let Some(text) = part["text"].as_str() {
                            answer.push_str(text);
                        }
                    }
                }
                answers.entry(name.clone()).or_default().push(answer);
                run.agents
                    .get_mut(&name)
                    .context("missing output agent")?
                    .history
                    .push(model_item(item));
            }
            _ => anyhow::bail!("unsupported history item: {kind}"),
        }
    }
    ensure!(
        expected_messages.is_empty(),
        "missing directed collaboration message"
    );
    ensure!(
        !fresh_results.is_empty() || !fresh_prompts.is_empty(),
        "history contains no new work"
    );
    ensure!(
        fresh_prompts.is_empty() || run.pending.len() == fresh_results.len(),
        "pending functions must settle before a new task"
    );
    run.inject(fresh_results)?;
    if !fresh_prompts.is_empty() {
        let root = run.agents.get_mut(ROOT).context("missing root")?;
        root.history.extend(fresh_prompts);
        root.status = if root.wait_call.is_some() {
            Status::Waiting
        } else {
            Status::Ready
        };
    }
    // No historic output, usage or execution intent belongs to this response.
    ensure!(
        serde_json::to_vec(&run)?.len() <= config.max_state_bytes,
        "reconstructed history exceeds byte limit"
    );
    Ok(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(
        key: &DeploymentKey,
        agent: &str,
        id: &str,
        action: &str,
        args: Value,
    ) -> Result<Value> {
        Ok(
            json!({"type":"multi_agent_call","id":format!("mac_{id}"),"call_id":id,"action":action,
            "arguments":super::super::messages::redact(key,"owner",&args)?.to_string(),"agent":{"agent_name":agent}}),
        )
    }

    fn output(
        key: &DeploymentKey,
        agent: &str,
        id: &str,
        action: &str,
        value: Value,
    ) -> Result<Value> {
        let mut item =
            super::super::collaboration::hosted_result(action, id, &value, key, "owner")?;
        item["agent"] = json!({"agent_name":agent});
        Ok(item)
    }

    fn request(items: Vec<Value>) -> Value {
        json!({"model":"fixture/model","input":items,"store":false,"multi_agent":{"enabled":true},
            "tools":[{"type":"function","name":"read","parameters":{"type":"object"}}]})
    }

    fn client(agent: &str, id: &str) -> Value {
        json!({"type":"function_call","id":format!("fc_{id}"),"call_id":id,"name":"read","arguments":"{}","status":"completed","agent":{"agent_name":agent}})
    }

    fn result(id: &str) -> Value {
        json!({"type":"function_call_output","call_id":id,"output":format!("result-{id}")})
    }

    fn assigned(key: &DeploymentKey) -> Result<Vec<Value>> {
        Ok(vec![
            json!({"role":"user","content":"review"}),
            call(
                key,
                ROOT,
                "spawn",
                "spawn_agent",
                json!({"task_name":"reviewer","message":"read once","fork_turns":"none"}),
            )?,
            super::super::messages::item(
                key,
                "owner",
                ROOT,
                "/root/reviewer",
                &json!({"message":"read once"}),
            )?,
            output(
                key,
                ROOT,
                "spawn",
                "spawn_agent",
                json!({"task_name":"/root/reviewer"}),
            )?,
            client("/root/reviewer", "A"),
            client("/root/reviewer", "B"),
            call(key, ROOT, "wait", "wait_agent", json!({}))?,
        ])
    }

    #[test]
    fn reverse_results_keep_waits_and_reset_only_request_budgets() -> Result<()> {
        let key = DeploymentKey::from_bytes([55; 32])?;
        let mut items = assigned(&key)?;
        items.push(result("B"));
        let partial = rehydrate(
            "owner".into(),
            request(items.clone()),
            &key,
            &OrchestratorConfig::default(),
        )?;
        ensure!(partial.pending.len() == 1 && partial.pending.contains_key("A"));
        ensure!(partial.agents["/root/reviewer"].status == Status::WaitingTool);
        ensure!(partial.agents[ROOT].status == Status::Waiting);
        ensure!(
            partial.agents["/root/reviewer"]
                .history
                .iter()
                .filter(|item| item["content"] == "read once")
                .count()
                == 1
        );
        items.push(result("A"));
        let complete = rehydrate(
            "owner".into(),
            request(items.clone()),
            &key,
            &OrchestratorConfig::default(),
        )?;
        ensure!(
            complete.pending.is_empty()
                && complete.agents["/root/reviewer"].status == Status::Ready
        );
        ensure!(complete.agents[ROOT].wait_call.as_deref() == Some("wait"));
        ensure!(
            complete.model_calls == 0
                && complete.tool_calls == 0
                && complete.executions.is_empty()
                && complete.output().is_empty()
        );
        ensure!(complete.input_tokens == 0 && complete.output_tokens == 0 && !complete.uncertain());
        items.push(result("B"));
        ensure!(
            rehydrate(
                "owner".into(),
                request(items),
                &key,
                &OrchestratorConfig::default()
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn interrupted_agent_settles_late_result_without_becoming_runnable() -> Result<()> {
        let key = DeploymentKey::from_bytes([56; 32])?;
        let mut items = assigned(&key)?;
        // Root's queued wait is interrupted by reviewer; its public result is retained.
        items.extend([
            call(
                &key,
                "/root/reviewer",
                "interrupt",
                "interrupt_agent",
                json!({"target":ROOT}),
            )?,
            output(
                &key,
                ROOT,
                "wait",
                "wait_agent",
                json!({"interrupted":true}),
            )?,
            output(
                &key,
                "/root/reviewer",
                "interrupt",
                "interrupt_agent",
                json!({"interrupted":ROOT}),
            )?,
            call(
                &key,
                ROOT,
                "stop",
                "interrupt_agent",
                json!({"target":"reviewer"}),
            )?,
            output(
                &key,
                ROOT,
                "stop",
                "interrupt_agent",
                json!({"interrupted":"/root/reviewer"}),
            )?,
            result("B"),
            result("A"),
        ]);
        let run = rehydrate(
            "owner".into(),
            request(items),
            &key,
            &OrchestratorConfig::default(),
        )?;
        ensure!(
            run.pending.is_empty() && run.agents["/root/reviewer"].status == Status::Interrupted
        );
        ensure!(
            run.agents[ROOT].status == Status::Interrupted && run.agents[ROOT].wait_call.is_none()
        );
        Ok(())
    }

    #[test]
    fn directed_messages_are_authenticated_and_delivered_once() -> Result<()> {
        let key = DeploymentKey::from_bytes([57; 32])?;
        let mut items = assigned(&key)?;
        items.extend([result("B"), result("A"),
            json!({"type":"message","id":"review_reply","role":"assistant","status":"completed","agent":{"agent_name":"/root/reviewer"},"content":[{"type":"output_text","text":"checked"}]}),
            super::super::messages::item(&key,"owner","/root/reviewer",ROOT,&json!({"answer":"checked"}))?,
            output(&key, ROOT, "wait", "wait_agent", json!({"messages":[{"author":"/root/reviewer","answer":"checked"}]}))?,
            json!({"type":"message","id":"root_reply","role":"assistant","status":"completed","agent":{"agent_name":ROOT},"content":[{"type":"output_text","text":"done"}]}),
            json!({"role":"user","content":"explain"})]);
        let run = rehydrate(
            "owner".into(),
            request(items.clone()),
            &key,
            &OrchestratorConfig::default(),
        )?;
        ensure!(run.agents[ROOT].mailbox.is_empty() && run.agents[ROOT].status == Status::Ready);
        ensure!(
            run.agents[ROOT]
                .history
                .iter()
                .filter(|item| item["type"] == "function_call_output" && item["call_id"] == "wait")
                .count()
                == 1
        );
        ensure!(
            rehydrate(
                "other".into(),
                request(items.clone()),
                &key,
                &OrchestratorConfig::default()
            )
            .is_err()
        );
        items[2]["author"] = json!("/root/reviewer");
        ensure!(
            rehydrate(
                "owner".into(),
                request(items),
                &key,
                &OrchestratorConfig::default()
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn historical_client_results_do_not_schedule_old_work() -> Result<()> {
        let key = DeploymentKey::from_bytes([59; 32])?;
        let mut items = assigned(&key)?;
        items.pop();
        items.extend([
            result("A"),
            result("B"),
            json!({"type":"message","id":"root_done","role":"assistant","agent":{"agent_name":ROOT},
                "content":[{"type":"output_text","text":"previous response ended"}]}),
            json!({"role":"user","content":"new task"}),
        ]);
        let run = rehydrate(
            "owner".into(),
            request(items),
            &key,
            &OrchestratorConfig::default(),
        )?;
        ensure!(
            run.agents["/root/reviewer"].status == Status::Idle,
            "historical result scheduled an old child turn"
        );
        ensure!(run.agents[ROOT].status == Status::Ready && run.pending.is_empty());
        Ok(())
    }

    #[test]
    fn forked_history_excludes_unresolved_parent_calls() -> Result<()> {
        let key = DeploymentKey::from_bytes([60; 32])?;
        for wait in [false, true] {
            let parent_call = if wait {
                call(&key, ROOT, "parent", "wait_agent", json!({}))?
            } else {
                client(ROOT, "parent")
            };
            let items = vec![
                json!({"role":"user","content":"review"}),
                parent_call,
                call(
                    &key,
                    ROOT,
                    "spawn",
                    "spawn_agent",
                    json!({"task_name":"reviewer","message":"review","fork_turns":"all"}),
                )?,
                super::super::messages::item(
                    &key,
                    "owner",
                    ROOT,
                    "/root/reviewer",
                    &json!({"message":"review"}),
                )?,
                output(
                    &key,
                    ROOT,
                    "spawn",
                    "spawn_agent",
                    json!({"task_name":"/root/reviewer"}),
                )?,
                client("/root/reviewer", "child"),
                result("child"),
            ];
            let run = rehydrate(
                "owner".into(),
                request(items),
                &key,
                &OrchestratorConfig::default(),
            )?;
            ensure!(run.agents["/root/reviewer"].status == Status::Ready);
            ensure!(
                !run.agents["/root/reviewer"]
                    .history
                    .iter()
                    .any(|item| item["call_id"] == "parent"),
                "fork inherited an unresolved parent call"
            );
        }
        Ok(())
    }

    #[test]
    fn authenticated_child_answers_match_trailing_turns_and_empty_observations() -> Result<()> {
        let key = DeploymentKey::from_bytes([61; 32])?;
        let commentary = json!({"type":"message","id":"commentary","role":"assistant","phase":"commentary",
            "agent":{"agent_name":"/root/reviewer"},"content":[{"type":"output_text","text":"X"}]});
        let final_answer = json!({"type":"message","id":"final","role":"assistant","phase":"final_answer",
            "agent":{"agent_name":"/root/reviewer"},"content":[{"type":"output_text","text":"Y"}]});
        let reasoning = json!({"type":"reasoning","id":"reasoning","summary":[],"agent":{"agent_name":"/root/reviewer"}});
        for (observations, answer) in [
            (vec![commentary.clone(), final_answer.clone()], "Y"),
            (vec![commentary, final_answer], "XY"),
            (vec![reasoning], ""),
        ] {
            for valid in [true, false] {
                let mut items = assigned(&key)?;
                items.extend([
                    result("A"),
                    result("B"),
                    call(
                        &key,
                        ROOT,
                        "followup",
                        "followup_task",
                        json!({"target":"reviewer","message":"finish your review"}),
                    )?,
                    super::super::messages::item(
                        &key,
                        "owner",
                        ROOT,
                        "/root/reviewer",
                        &json!({"message":"finish your review"}),
                    )?,
                    output(
                        &key,
                        ROOT,
                        "followup",
                        "followup_task",
                        json!({"queued":true,"task_name":"/root/reviewer"}),
                    )?,
                ]);
                items.extend(observations.clone());
                let delivered = if valid { answer } else { "unobserved" };
                items.extend([
                    super::super::messages::item(
                        &key,
                        "owner",
                        "/root/reviewer",
                        ROOT,
                        &json!({"answer":delivered}),
                    )?,
                    output(
                        &key,
                        ROOT,
                        "wait",
                        "wait_agent",
                        json!({"messages":[{"author":"/root/reviewer","answer":delivered}]}),
                    )?,
                    json!({"role":"user","content":"explain"}),
                ]);
                let restored = rehydrate(
                    "owner".into(),
                    request(items),
                    &key,
                    &OrchestratorConfig::default(),
                );
                if valid {
                    let run = restored?;
                    ensure!(run.agents[ROOT].wait_call.is_none());
                    ensure!(run.agents["/root/reviewer"].status == Status::Idle);
                } else {
                    ensure!(
                        restored.is_err(),
                        "an answer without matching public output was accepted"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn immediate_and_parked_waits_consume_authenticated_mail_once() -> Result<()> {
        let key = DeploymentKey::from_bytes([62; 32])?;
        for reply_before_wait in [false, true] {
            for intervening in ["none", "client", "commentary"] {
                let mut items = assigned(&key)?;
                let wait = items.pop().context("missing wait")?;
                items.extend([result("A"), result("B")]);
                let intervening_items = match intervening {
                    "client" => vec![client(ROOT, "A2")],
                    "commentary" => vec![
                        json!({"type":"message","id":"root_commentary","role":"assistant","phase":"commentary",
                    "agent":{"agent_name":ROOT},"content":[{"type":"output_text","text":"waiting for the review"}]}),
                    ],
                    _ => Vec::new(),
                };
                if !reply_before_wait {
                    items.extend(intervening_items.clone());
                    items.push(wait.clone());
                }
                items.extend([
                json!({"type":"message","id":"reply","role":"assistant","agent":{"agent_name":"/root/reviewer"},
                    "content":[{"type":"output_text","text":"checked"}]}),
                super::super::messages::item(&key,"owner","/root/reviewer",ROOT,&json!({"answer":"checked"}))?]);
                if reply_before_wait {
                    items.extend(intervening_items);
                    items.push(wait);
                }
                items.push(output(
                    &key,
                    ROOT,
                    "wait",
                    "wait_agent",
                    json!({"messages":[{"author":"/root/reviewer","answer":"checked"}]}),
                )?);
                if intervening == "client" {
                    items.push(result("A2"));
                }
                items.push(json!({"role":"user","content":"explain"}));
                let run = rehydrate(
                    "owner".into(),
                    request(items),
                    &key,
                    &OrchestratorConfig::default(),
                )?;
                let root = &run.agents[ROOT];
                ensure!(root.mailbox.is_empty() && root.wait_call.is_none());
                ensure!(
                    root.history
                        .iter()
                        .filter(|item| item["type"] == "function_call_output"
                            && item["call_id"] == "wait")
                        .count()
                        == 1
                );
                ensure!(
                    !root.history.iter().any(|item| item["role"] == "user"
                        && item["content"]
                            .as_str()
                            .is_some_and(|text| text.starts_with("Agent message:"))),
                    "wait mail was consumed before the wait result"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn malformed_history_cannot_reexecute_or_skip_client_calls() -> Result<()> {
        let key = DeploymentKey::from_bytes([58; 32])?;
        let items = assigned(&key)?;
        for suffix in [
            vec![],
            vec![result("unknown")],
            vec![json!({"role":"user","content":"skip pending"})],
            vec![result("B"), result("B")],
        ] {
            let mut history = items.clone();
            history.extend(suffix);
            ensure!(
                rehydrate(
                    "owner".into(),
                    request(history),
                    &key,
                    &OrchestratorConfig::default()
                )
                .is_err()
            );
        }
        let mut history = items.clone();
        history[4]["agent"] = json!({"agent_name":"/root/unknown"});
        history.push(result("A"));
        ensure!(
            rehydrate(
                "owner".into(),
                request(history),
                &key,
                &OrchestratorConfig::default()
            )
            .is_err()
        );
        let mut history = items;
        history[5]["id"] = history[4]["id"].clone();
        history.push(result("B"));
        ensure!(
            rehydrate(
                "owner".into(),
                request(history),
                &key,
                &OrchestratorConfig::default()
            )
            .is_err()
        );
        ensure!(reject_legacy(&json!({"input":[{"type":"agent_message","content":[{"type":"encrypted_content","encrypted_content":"enc_br_old"}]}]})).is_err());
        reject_legacy(&json!({"input":"enc_br_ is an old prefix"}))?;
        reject_legacy(
            &json!({"input":[{"type":"function_call_output","call_id":"A","output":"enc_br_ordinary text"}]}),
        )?;
        Ok(())
    }
}
