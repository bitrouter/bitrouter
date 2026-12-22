//! Durable execution state; wire responses are projections of this state.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(super) const ROOT: &str = "/root";

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) enum Status {
    Ready,
    ModelIntent,
    Waiting,
    WaitingTool,
    Idle,
    Interrupted,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Agent {
    pub history: Vec<Value>,
    pub status: Status,
    pub parent: Option<String>,
    pub mailbox: Vec<Value>,
    pub last_task_message: String,
    pub wait_call: Option<String>,
    pub wait_public_call: Option<String>,
    pub followup: bool,
    pub request_id: Option<String>,
    #[serde(default)]
    pub server_tool_rounds: u32,
    #[serde(default)]
    pub memory: super::compaction::Memory,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Pending {
    pub agent: String,
    pub name: String,
    pub arguments: String,
    pub upstream_call_id: String,
    #[serde(default)]
    pub sequence: usize,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Run {
    pub format: String,
    pub owner: String,
    pub response: Value,
    pub request: Value,
    pub agents: BTreeMap<String, Agent>,
    pub pending: BTreeMap<String, Pending>,
    pub hosted_pending: BTreeMap<String, Pending>,
    #[serde(default)]
    pub hosted_results: BTreeMap<String, Value>,
    #[serde(default)]
    pub tool_sequence: usize,
    pub nested_intents: BTreeMap<String, Value>,
    pub executions: Vec<Value>,
    pub model_calls: usize,
    pub tool_calls: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub reasoning_tokens: u64,
    pub usage_known: bool,
    pub recovery_required: bool,
    pub tool_intent: Option<Value>,
    #[serde(default)]
    pub tool_intents: BTreeMap<String, Value>,
    #[serde(default)]
    pub context: super::compaction::ContextState,
    #[serde(default)]
    pub cache_write_tokens: u64,
}

impl Run {
    pub fn forced_compaction_committed(&self) -> bool {
        self.context.enabled
            && self.context.mode != super::compaction::Mode::Automatic
            && self.context.phase == super::compaction::Phase::Completed
            && self.response["status"] == "completed"
            && self.context.children.values().any(|child| {
                child.summary
                    && child.phase == super::compaction::Phase::Accepted
                    && self.response["id"].as_str() == Some(child.parent.as_str())
                    && child.accepted_generation.is_some_and(|generation| {
                        self.agents
                            .get(&child.agent)
                            .is_some_and(|agent| agent.memory.generation == generation)
                    })
            })
    }

    pub fn uncertain(&self) -> bool {
        self.context.uncertain()
            || self.tool_intent.is_some()
            || !self.tool_intents.is_empty()
            || !self.nested_intents.is_empty()
            || self
                .agents
                .values()
                .any(|agent| agent.status == Status::ModelIntent)
    }

    pub fn inject(&mut self, items: Vec<Value>) -> anyhow::Result<()> {
        let mut seen = std::collections::BTreeSet::new();
        for item in &items {
            let id = item["call_id"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("tool output needs call_id"))?;
            anyhow::ensure!(
                item["type"] == "function_call_output"
                    && item.get("output").is_some()
                    && self.pending.contains_key(id)
                    && seen.insert(id.to_owned()),
                "unknown or duplicate function output"
            );
        }
        for mut item in items {
            let id = item["call_id"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing call identity"))?;
            let pending = self
                .pending
                .remove(id)
                .ok_or_else(|| anyhow::anyhow!("unknown function output"))?;
            item["call_id"] = json!(pending.upstream_call_id);
            let agent = self
                .agents
                .get_mut(&pending.agent)
                .ok_or_else(|| anyhow::anyhow!("missing agent"))?;
            agent.history.push(item);
            if !matches!(agent.status, Status::Interrupted | Status::ModelIntent)
                && !self
                    .pending
                    .values()
                    .chain(self.hosted_pending.values())
                    .any(|p| p.agent == pending.agent)
            {
                agent.status = if agent.wait_call.is_some() {
                    Status::Waiting
                } else {
                    Status::Ready
                };
            }
        }
        Ok(())
    }

    pub fn new(owner: String, mut request: Value) -> anyhow::Result<Self> {
        let input = match request.get("input") {
            Some(Value::String(text)) => vec![json!({"role":"user","content":text})],
            Some(Value::Array(items)) => items.clone(),
            _ => anyhow::bail!("input must be a string or an array"),
        };
        let message = input
            .iter()
            .filter_map(|v| v.get("content"))
            .next_back()
            .map(ToString::to_string)
            .unwrap_or_default();
        let root = Agent {
            history: input,
            status: Status::Ready,
            parent: None,
            mailbox: Vec::new(),
            last_task_message: message,
            wait_call: None,
            wait_public_call: None,
            followup: false,
            request_id: None,
            server_tool_rounds: 0,
            memory: Default::default(),
        };
        request["input"] = json!([]);
        let mut run = Self {
            format: "bitrouter-orchestrator/1".into(),
            owner,
            response: Value::Null,
            request,
            agents: BTreeMap::from([(ROOT.into(), root)]),
            pending: BTreeMap::new(),
            hosted_pending: BTreeMap::new(),
            hosted_results: BTreeMap::new(),
            tool_sequence: 0,
            nested_intents: BTreeMap::new(),
            executions: Vec::new(),
            model_calls: 0,
            tool_calls: 0,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            reasoning_tokens: 0,
            usage_known: true,
            recovery_required: false,
            tool_intent: None,
            tool_intents: BTreeMap::new(),
            context: Default::default(),
            cache_write_tokens: 0,
        };
        run.begin_response(None);
        Ok(run)
    }

    pub fn begin_response(&mut self, previous: Option<&str>) {
        self.input_tokens = 0;
        self.output_tokens = 0;
        self.cached_tokens = 0;
        self.reasoning_tokens = 0;
        self.cache_write_tokens = 0;
        self.usage_known = true;
        self.context.phase = super::compaction::Phase::Admitted;
        self.context.children.clear();
        self.response = json!({
            "id":format!("resp_br_{}",uuid::Uuid::new_v4().simple()),
            "object":"response", "created_at":chrono::Utc::now().timestamp(),
            "status":"in_progress", "error":null,"incomplete_details":null,
            "model":self.request["model"], "output":[], "usage":null,
            "access_programs":self.request.get("access_programs").cloned().unwrap_or(Value::Null),
            "instructions":self.request.get("instructions").cloned().unwrap_or(Value::Null),
            "temperature":self.request.get("temperature").cloned().unwrap_or(Value::Null),
            "top_p":self.request.get("top_p").cloned().unwrap_or(Value::Null),
            "tool_choice":self.request.get("tool_choice").cloned().unwrap_or(json!("auto")),
            "previous_response_id":previous, "store":self.request.get("store").and_then(Value::as_bool).unwrap_or(true),
            "parallel_tool_calls":self.request.get("parallel_tool_calls").and_then(Value::as_bool).unwrap_or(true),"metadata":self.request.get("metadata").cloned().unwrap_or(json!({})),
            "tools":self.request.get("tools").cloned().unwrap_or(json!([])),
            "multi_agent":self.request.get("multi_agent").cloned().unwrap_or(json!({"enabled":false}))
        });
    }

    pub fn id(&self) -> anyhow::Result<&str> {
        self.response["id"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing response identity"))
    }

    pub fn push(&mut self, mut item: Value, agent: &str) -> anyhow::Result<()> {
        anyhow::ensure!(item.is_object(), "upstream output item must be an object");
        if matches!(
            item["type"].as_str(),
            Some("message" | "reasoning" | "mcp_call")
        ) && !item["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("item_br_"))
        {
            item["id"] = json!(format!("item_br_{}", uuid::Uuid::new_v4().simple()));
        }
        if item["type"] == "message" {
            if item.get("status").is_none() {
                item["status"] = json!("completed");
            }
            if let Some(parts) = item["content"].as_array_mut() {
                for part in parts {
                    if part["type"] == "output_text" {
                        if part.get("annotations").is_none() {
                            part["annotations"] = json!([]);
                        }
                        if part.get("logprobs").is_none() {
                            part["logprobs"] = json!([]);
                        }
                    }
                }
            }
        }
        item["agent"] = json!({"agent_name":agent});
        let output = self.response["output"]
            .as_array_mut()
            .ok_or_else(|| anyhow::anyhow!("invalid response output"))?;
        if let Some(existing) = output
            .iter_mut()
            .find(|existing| item["id"].is_string() && existing["id"] == item["id"])
        {
            *existing = item;
        } else {
            output.push(item);
        }
        Ok(())
    }

    pub fn output(&self) -> &[Value] {
        self.response["output"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub fn tool_result(&mut self, agent: &str, call_id: &str, output: Value) -> anyhow::Result<()> {
        self.agents.get_mut(agent).ok_or_else(|| anyhow::anyhow!("unknown agent"))?
            .history.push(json!({"type":"function_call_output","call_id":call_id,"output":output.to_string()}));
        Ok(())
    }

    pub fn finish(&mut self, status: &str) {
        self.context.phase = super::compaction::Phase::Completed;
        self.response["status"] = json!(status);
        self.response["usage"] = json!({
            "input_tokens":self.input_tokens,"output_tokens":self.output_tokens,
            "total_tokens":self.input_tokens.saturating_add(self.output_tokens),
            "input_tokens_details":{"cached_tokens":self.cached_tokens,"cache_write_tokens":self.cache_write_tokens},
            "output_tokens_details":{"reasoning_tokens":self.reasoning_tokens}
        });
        if !self.usage_known {
            self.response["usage"] = Value::Null;
        }
    }
}
