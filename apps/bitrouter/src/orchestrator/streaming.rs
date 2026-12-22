//! Incremental native Responses events projected into one interleaved agent output.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::state::Run;

#[derive(Default)]
pub(super) struct StreamState {
    agents: BTreeMap<String, BTreeMap<u64, Item>>,
}

struct Item {
    native_id: String,
    id: String,
    call_id: Option<String>,
    index: usize,
    arguments: bool,
    text: BTreeSet<u64>,
    closed: BTreeSet<String>,
}

impl StreamState {
    pub fn begin(&mut self, agent: &str) {
        self.agents.insert(agent.into(), BTreeMap::new());
    }

    pub fn public_item(&self, agent: &str, native: &Value) -> Option<Value> {
        let item = self
            .agents
            .get(agent)?
            .values()
            .find(|item| native["id"] == item.native_id)?;
        let mut public = native.clone();
        public["id"] = json!(item.id);
        if let Some(call_id) = &item.call_id {
            public["call_id"] = json!(call_id);
        }
        Some(public)
    }

    pub fn abort(&mut self, agent: &str, run: &mut Run) -> Result<Vec<Value>> {
        let items = self
            .agents
            .get(agent)
            .into_iter()
            .flat_map(|items| items.values())
            .map(|item| (item.native_id.clone(), item.index))
            .collect::<Vec<_>>();
        let mut events = Vec::new();
        for (native_id, index) in items {
            let mut public = run
                .output()
                .get(index)
                .context("streamed output missing")?
                .clone();
            if public["status"] == "in_progress" {
                public["status"] = json!("incomplete");
            }
            run.push(public, agent)?;
            let public = run
                .output()
                .get(index)
                .context("streamed output missing")?
                .clone();
            events.extend(self.finish_item(agent, &json!({"id":native_id}), &public, run)?);
        }
        Ok(events)
    }

    pub fn abort_all(&mut self, run: &mut Run) -> Result<Vec<Value>> {
        let agents = self.agents.keys().cloned().collect::<Vec<_>>();
        let mut events = Vec::new();
        for agent in agents {
            events.extend(self.abort(&agent, run)?);
        }
        Ok(events)
    }

    pub fn event(&mut self, agent: &str, mut event: Value, run: &mut Run) -> Result<Vec<Value>> {
        let kind = event["type"].as_str().unwrap_or("").to_owned();
        let Some(native_index) = event["output_index"].as_u64() else {
            return Ok(Vec::new());
        };
        let entries = self.agents.entry(agent.into()).or_default();
        let mut result = Vec::new();
        if matches!(
            kind.as_str(),
            "response.output_item.added" | "response.output_item.done"
        ) {
            let native = &event["item"];
            if !matches!(
                native["type"].as_str(),
                Some("message" | "reasoning" | "function_call")
            ) {
                return Ok(result);
            }
            if let std::collections::btree_map::Entry::Vacant(entry) = entries.entry(native_index) {
                let call_id = (native["type"] == "function_call")
                    .then(|| format!("call_br_{}", uuid::Uuid::new_v4().simple()));
                let id = call_id
                    .as_ref()
                    .map(|call| format!("fc_{call}"))
                    .unwrap_or_else(|| format!("item_br_{}", uuid::Uuid::new_v4().simple()));
                let index = run.output().len();
                let mut public = native.clone();
                public["id"] = json!(id);
                public["agent"] = json!({"agent_name":agent});
                if let Some(call_id) = &call_id {
                    public["call_id"] = json!(call_id);
                }
                let added = opening(&public);
                run.push(added.clone(), agent)?;
                result.push(json!({"type":"response.output_item.added","output_index":index,"item":added,"agent":{"agent_name":agent}}));
                entry.insert(Item {
                    native_id: native["id"]
                        .as_str()
                        .context("streamed output needs item id")?
                        .into(),
                    id,
                    call_id,
                    index,
                    arguments: false,
                    text: BTreeSet::new(),
                    closed: BTreeSet::new(),
                });
            }
            if kind == "response.output_item.added" {
                return Ok(result);
            }
        }
        let Some(item) = entries.get_mut(&native_index) else {
            return Ok(result);
        };
        if kind == "response.output_item.done" {
            // The scheduler commits the final phase and emits exactly one item terminal.
            let mut public = event["item"].clone();
            public["id"] = json!(item.id);
            if let Some(call_id) = &item.call_id {
                public["call_id"] = json!(call_id);
            }
            run.push(public, agent)?;
            return Ok(result);
        }
        event["output_index"] = json!(item.index);
        event["item_id"] = json!(item.id);
        event["agent"] = json!({"agent_name":agent});
        if let Some(object) = event.as_object_mut() {
            object.remove("sequence_number");
        }
        let content_index = event["content_index"].as_u64().unwrap_or(0);
        let public = &mut run.response["output"][item.index];
        match kind.as_str() {
            "response.content_part.added" | "response.content_part.done" => {
                let index = usize::try_from(content_index)?;
                let content = public["content"]
                    .as_array_mut()
                    .context("message content missing")?;
                if index == content.len() {
                    content.push(event["part"].clone());
                } else if let Some(part) = content.get_mut(index) {
                    *part = event["part"].clone();
                }
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                item.text.insert(content_index);
                let field = if kind == "response.output_text.delta" {
                    "text"
                } else {
                    "refusal"
                };
                let index = usize::try_from(content_index)?;
                let content = public["content"]
                    .as_array_mut()
                    .context("message content missing")?;
                while content.len() <= index {
                    let mut part = json!({"type":if field == "text" {"output_text"} else {"refusal"},"annotations":[],"logprobs":[]});
                    part[field] = json!("");
                    content.push(part);
                }
                let mut text = content[index][field].as_str().unwrap_or("").to_owned();
                text.push_str(event["delta"].as_str().unwrap_or(""));
                content[index][field] = json!(text);
            }
            "response.function_call_arguments.delta" => {
                item.arguments = true;
                let mut arguments = public["arguments"].as_str().unwrap_or("").to_owned();
                arguments.push_str(event["delta"].as_str().unwrap_or(""));
                public["arguments"] = json!(arguments);
            }
            _ => {}
        }
        item.closed.insert(format!("{kind}:{content_index}"));
        result.push(event);
        Ok(result)
    }

    /// Complete an already committed public item, filling only events absent upstream.
    pub fn finish_item(
        &mut self,
        agent: &str,
        native: &Value,
        public: &Value,
        run: &Run,
    ) -> Result<Vec<Value>> {
        let entry = self.agents.get_mut(agent).and_then(|items| {
            items
                .values_mut()
                .find(|item| native["id"] == item.native_id)
        });
        let Some(entry) = entry else {
            let index = run
                .output()
                .iter()
                .position(|item| item["id"] == public["id"])
                .context("committed output item missing")?;
            return Ok(item_events(index, public));
        };
        let all = item_events(entry.index, public);
        Ok(all
            .into_iter()
            .filter(|event| {
                let kind = event["type"].as_str().unwrap_or("");
                let content_index = event["content_index"].as_u64().unwrap_or(0);
                let emit = match kind {
                    "response.output_item.added" => false,
                    "response.output_text.delta" => !entry.text.contains(&content_index),
                    "response.refusal.delta" => !entry.text.contains(&content_index),
                    "response.function_call_arguments.delta" => !entry.arguments,
                    _ => !entry.closed.contains(&format!("{kind}:{content_index}")),
                };
                if emit {
                    entry.closed.insert(format!("{kind}:{content_index}"));
                    if matches!(
                        kind,
                        "response.output_text.delta" | "response.refusal.delta"
                    ) {
                        entry.text.insert(content_index);
                    }
                    if kind == "response.function_call_arguments.delta" {
                        entry.arguments = true;
                    }
                }
                emit
            })
            .collect())
    }
}

fn opening(item: &Value) -> Value {
    let mut item = item.clone();
    if item.get("status").is_some()
        || matches!(item["type"].as_str(), Some("message" | "function_call"))
    {
        item["status"] = json!("in_progress");
    }
    match item["type"].as_str() {
        Some("message") => {
            item["content"] = json!([]);
        }
        Some("function_call") => {
            item["arguments"] = json!("");
        }
        _ => {}
    }
    item
}

pub(super) fn item_events(index: usize, item: &Value) -> Vec<Value> {
    let agent = &item["agent"];
    let mut events = vec![
        json!({"type":"response.output_item.added","output_index":index,"item":opening(item),"agent":agent}),
    ];
    if item["type"] == "message" {
        if let Some(parts) = item["content"].as_array() {
            for (content_index, part) in parts.iter().enumerate() {
                if !matches!(part["type"].as_str(), Some("output_text" | "refusal")) {
                    continue;
                }
                let mut added = part.clone();
                let field = if part["type"] == "output_text" {
                    "text"
                } else {
                    "refusal"
                };
                added[field] = json!("");
                events.push(json!({"type":"response.content_part.added","item_id":item["id"],"output_index":index,"content_index":content_index,"part":added,"agent":agent}));
                let prefix = if part["type"] == "output_text" {
                    "response.output_text"
                } else {
                    "response.refusal"
                };
                let mut delta = json!({"type":format!("{prefix}.delta"),"item_id":item["id"],"output_index":index,"content_index":content_index,"delta":part[field],"agent":agent});
                let mut done = json!({"type":format!("{prefix}.done"),"item_id":item["id"],"output_index":index,"content_index":content_index,"agent":agent});
                done[field] = part[field].clone();
                if field == "text" {
                    delta["logprobs"] = json!([]);
                    done["logprobs"] = part.get("logprobs").cloned().unwrap_or_else(|| json!([]));
                }
                events.extend([delta, done, json!({"type":"response.content_part.done","item_id":item["id"],"output_index":index,"content_index":content_index,"part":part,"agent":agent})]);
            }
        }
    } else if item["type"] == "function_call" {
        events.push(json!({"type":"response.function_call_arguments.delta","item_id":item["id"],"output_index":index,"delta":item["arguments"],"agent":agent}));
        events.push(json!({"type":"response.function_call_arguments.done","item_id":item["id"],"output_index":index,"arguments":item["arguments"],"name":item["name"],"agent":agent}));
    }
    events.push(
        json!({"type":"response.output_item.done","output_index":index,"item":item,"agent":agent}),
    );
    events
}

#[cfg(test)]
mod tests {
    use anyhow::ensure;

    use super::*;

    #[test]
    fn abort_finalizes_partial_text_without_repeating_its_delta() -> Result<()> {
        let mut run = Run::new(
            "owner".into(),
            json!({"model":"fixture/model","input":"run"}),
        )?;
        let mut state = StreamState::default();
        state.event(
            "/root",
            json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"message","id":"native","role":"assistant","content":[]}}),
            &mut run,
        )?;
        state.event(
            "/root",
            json!({"type":"response.output_text.delta","output_index":0,
            "item_id":"native","content_index":0,"delta":"partial"}),
            &mut run,
        )?;
        let events = state.abort("/root", &mut run)?;
        ensure!(run.output()[0]["status"] == "incomplete");
        ensure!(run.output()[0]["content"][0]["text"] == "partial");
        ensure!(
            !events
                .iter()
                .any(|event| event["type"] == "response.output_text.delta")
        );
        ensure!(
            events
                .last()
                .is_some_and(|event| event["type"] == "response.output_item.done"
                    && event["item"] == run.output()[0])
        );
        ensure!(state.abort("/root", &mut run)?.is_empty());
        Ok(())
    }

    #[test]
    fn interleaved_agents_reserve_distinct_indices_and_public_call_ids() -> Result<()> {
        let mut run = Run::new(
            "owner".into(),
            json!({"model":"fixture/model","input":"run"}),
        )?;
        let mut state = StreamState::default();
        let native = json!({"type":"function_call","id":"same","call_id":"same","name":"client","arguments":"{}","status":"completed"});
        for (index, agent) in ["/root/left", "/root/right"].into_iter().enumerate() {
            state.begin(agent);
            let added = state.event(
                agent,
                json!({"type":"response.output_item.added","output_index":0,"item":native}),
                &mut run,
            )?;
            ensure!(added[0]["output_index"] == index);
            ensure!(added[0]["agent"]["agent_name"] == agent);
            let delta = state.event(agent, json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"same","delta":"{}"}), &mut run)?;
            ensure!(delta[0]["item_id"] == added[0]["item"]["id"]);
            ensure!(delta[0]["output_index"] == index);
        }
        let left = state
            .public_item("/root/left", &native)
            .context("left mapping missing")?;
        let right = state
            .public_item("/root/right", &native)
            .context("right mapping missing")?;
        ensure!(left["id"] != right["id"] && left["call_id"] != right["call_id"]);
        run.push(left, "/root/left")?;
        run.push(right, "/root/right")?;
        ensure!(
            run.output().len() == 2,
            "finalization duplicated stream reservations"
        );
        let done = state.finish_item("/root/left", &native, &run.output()[0], &run)?;
        ensure!(
            !done
                .iter()
                .any(|event| event["type"] == "response.function_call_arguments.delta")
        );
        ensure!(
            done.iter()
                .filter(|event| event["type"] == "response.output_item.done")
                .count()
                == 1
        );
        ensure!(
            state
                .finish_item("/root/left", &native, &run.output()[0], &run)?
                .is_empty()
        );
        Ok(())
    }
}
