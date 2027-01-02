//! MCP history in the form that any upstream model can read.
//!
//! Listings leave the prompt. A call becomes an ordinary function call, and
//! its result or the client's refusal follows it. A call that the client has
//! just approved gets an empty result, which is filled in once it has run.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use bitrouter_ai::types::{
    Content, Message, Prompt, ProviderMetadata, Role, ToolResultOutput, provider_namespace,
    set_provider_metadata,
};
use serde_json::Value;

use super::declare::{Server, ToolDefinition};
use super::names::tool_name;
use super::refuse;
use super::wire::{Call, Wire, denied};
use crate::gateway::error::Result;

/// A call from long ago must not run now: the conversation went on without it.
const LOST: &str = "The result of this call is not in the conversation.";

#[derive(Default)]
pub(super) struct History {
    /// The latest recorded tools of each server.
    pub(super) listings: HashMap<String, Vec<ToolDefinition>>,
    /// Calls to run before the model continues, in order.
    pub(super) pending: Vec<Call>,
    /// The upstream names of all recorded calls.
    pub(super) names: BTreeSet<String>,
}

impl History {
    /// Whether the conversation had no MCP in it.
    pub(super) fn is_empty(&self) -> bool {
        self.listings.is_empty() && self.names.is_empty()
    }
}

/// Rewrite the MCP parts of `prompt` and return what they said.
pub(super) fn rewrite(prompt: &mut Prompt, wire: Wire, servers: &[Server]) -> Result<History> {
    let mut rewriter = Rewriter::read(&prompt.messages, wire)?;
    if !rewriter.found {
        return Ok(History::default());
    }
    for message in std::mem::take(&mut prompt.messages) {
        rewriter.message(message);
    }
    let (messages, history) = rewriter.finish(servers)?;
    prompt.messages = messages;
    Ok(history)
}

struct Rewriter {
    wire: Wire,
    found: bool,
    history: History,
    /// Results that are apart from their calls.
    results: HashMap<String, VecDeque<Value>>,
    /// Finished calls by the approval that allowed them.
    approved: HashMap<String, Value>,
    requests: HashSet<String>,
    /// The client's answers, and whether a request took them.
    answers: BTreeMap<String, Answer>,
    unanswered: Vec<String>,
    calls: HashSet<String>,
    out: Vec<Message>,
    /// The assistant turn being collected and the results that follow it.
    turn: Vec<Content>,
    owed: Vec<Content>,
    waiting: Vec<Call>,
    /// The turn's results have started, so other content is a new turn.
    closed: bool,
    /// Waiting calls with the place of their result.
    pending: Vec<(Call, usize)>,
}

struct Answer {
    approved: bool,
    reason: Option<String>,
    used: bool,
}

impl Rewriter {
    /// Collect what calls refer to, wherever it is.
    fn read(messages: &[Message], wire: Wire) -> Result<Self> {
        let mut read = Self {
            wire,
            found: false,
            history: History::default(),
            results: HashMap::new(),
            approved: HashMap::new(),
            requests: HashSet::new(),
            answers: BTreeMap::new(),
            unanswered: Vec::new(),
            calls: HashSet::new(),
            out: Vec::new(),
            turn: Vec::new(),
            owed: Vec::new(),
            waiting: Vec::new(),
            closed: false,
            pending: Vec::new(),
        };
        for message in messages {
            for content in &message.content {
                if let Content::ToolApprovalResponse {
                    approval_id,
                    approved,
                    reason,
                    ..
                } = content
                {
                    read.found = true;
                    read.answers.insert(
                        approval_id.clone(),
                        Answer {
                            approved: *approved,
                            reason: reason.clone(),
                            used: false,
                        },
                    );
                    continue;
                }
                if let Some(item) = wire.read(content, &message.content) {
                    read.item(item)?;
                }
            }
        }
        Ok(read)
    }

    fn item(&mut self, item: Value) -> Result<()> {
        let text = |field: &str| item[field].as_str().map(str::to_owned);
        self.found = true;
        match item["type"].as_str() {
            Some("mcp_list_tools" | "mcp_tool_listing") => {
                let server = text("server_label").or_else(|| text("mcp_server_name"));
                let tools: Option<Vec<_>> = item["tools"]
                    .as_array()
                    .map(|tools| tools.iter().filter_map(ToolDefinition::recorded).collect());
                if let (Some(server), Some(tools), true) = (server, tools, item["error"].is_null())
                {
                    self.history.listings.insert(server, tools);
                }
            }
            Some("mcp_call") => {
                if let Some(approval) = text("approval_request_id") {
                    self.approved.insert(approval, item);
                }
            }
            Some("mcp_approval_request") => self.requests.extend(text("id")),
            Some("mcp_tool_use") => self.calls.extend(text("id")),
            Some("mcp_tool_result") => {
                let has_image = item["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "image"));
                if has_image && !matches!(self.wire, Wire::Messages { images: true, .. }) {
                    return Err(refuse(
                        "an mcp_tool_result with an image needs the beta header mcp-client-2026-11-21",
                    ));
                }
                if let Some(id) = text("tool_use_id") {
                    self.results.entry(id).or_default().push_back(item);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn message(&mut self, mut message: Message) {
        if message.role == Role::Assistant {
            let content = &message.content;
            // A Responses turn has a message for each of its items. Some models
            // refuse a call that comes back apart from what was said with it.
            let whole = self.wire != Wire::Responses;
            if whole && self.owed.is_empty() {
                self.flush();
                let has_mcp = content
                    .iter()
                    .any(|part| self.wire.read(part, content).is_some());
                if !has_mcp {
                    self.out.push(message);
                    return;
                }
            }
            for part in content {
                self.assistant(part, content);
            }
            if whole && self.owed.is_empty() {
                self.flush();
            }
            return;
        }
        if message.content.iter().any(is_answer) {
            message.content.retain(|content| !is_answer(content));
            if message.content.is_empty() {
                // What the assistant says next, it says with the results.
                self.closed = !self.owed.is_empty();
                return;
            }
        }
        // Results of the client's tools belong to the same turn.
        if message.role == Role::Tool && !self.owed.is_empty() {
            self.owed.append(&mut message.content);
            self.flush();
        } else {
            self.flush();
            self.out.push(message);
        }
    }

    fn assistant(&mut self, part: &Content, turn: &[Content]) {
        let item = self.wire.read(part, turn);
        let kind = item.as_ref().and_then(|item| item["type"].as_str());
        match (kind, &item) {
            (Some("mcp_list_tools" | "mcp_tool_listing"), _) => {}
            (Some("mcp_call"), Some(item)) => {
                let requested = item["approval_request_id"]
                    .as_str()
                    .is_some_and(|approval| self.requests.contains(approval));
                // The call is where its approval was requested. Items do not
                // say which calls were made together, and most are made alone.
                if !requested {
                    self.call(item, Some(self.wire.output(item)));
                    self.closed = true;
                }
            }
            (Some("mcp_approval_request"), Some(item)) => {
                let result = item["id"]
                    .as_str()
                    .and_then(|id| self.approved.get(id))
                    .map(|call| self.wire.output(call));
                self.request(item, result);
            }
            (Some("mcp_tool_use"), Some(item)) => {
                let result = item["id"]
                    .as_str()
                    .and_then(|id| self.results.get_mut(id)?.pop_front())
                    .map(|result| self.wire.output(&result));
                if item["evaluated_permission"] == "ask" {
                    self.request(item, result);
                } else {
                    self.call(item, result);
                }
            }
            (Some("mcp_tool_result"), Some(item))
                if item["tool_use_id"]
                    .as_str()
                    .is_some_and(|id| self.calls.contains(id)) =>
            {
                self.closed = !self.owed.is_empty();
            }
            // The item of a Responses call carries its result.
            (None, _)
                if self.wire == Wire::Responses
                    && matches!(part, Content::ToolResult { dynamic: true, .. }) => {}
            _ => {
                if self.closed {
                    self.flush();
                }
                self.turn.push(part.clone());
            }
        }
    }

    /// A call that needed an approval.
    fn request(&mut self, item: &Value, result: Option<ToolResultOutput>) {
        let Some(id) = item["id"].as_str() else {
            return;
        };
        let answer = self.answers.get_mut(id).map(|answer| {
            answer.used = true;
            (answer.approved, answer.reason.clone())
        });
        let result = match (result, answer) {
            (Some(result), _) => Some(result),
            (None, Some((true, _))) => None,
            (None, Some((false, reason))) => Some(denied(reason.as_deref())),
            (None, None) => {
                self.unanswered.push(id.to_owned());
                None
            }
        };
        self.call(item, result);
    }

    /// Add a call and the place of its result. Without a result it waits.
    fn call(&mut self, item: &Value, result: Option<ToolResultOutput>) {
        let Some(mut call) = self.wire.call(item) else {
            return;
        };
        if self.closed {
            self.flush();
        }
        let name = tool_name(&call.server, &call.tool);
        let mut metadata = ProviderMetadata::new();
        if let Some(cache_control) = item.get("cache_control") {
            set_provider_metadata(
                &mut metadata,
                "anthropic",
                "cacheControl",
                cache_control.clone(),
            );
        }
        self.turn.push(Content::ToolCall {
            id: call.id.clone(),
            name: name.clone(),
            arguments: call.arguments.clone(),
            provider_executed: false,
            dynamic: false,
            provider_metadata: metadata,
        });
        self.owed.push(Content::ToolResult {
            call_id: call.id.clone(),
            tool_name: Some(name.clone()),
            output: result.clone().unwrap_or(ToolResultOutput::Text {
                value: String::new(),
            }),
            dynamic: false,
            provider_metadata: ProviderMetadata::new(),
        });
        self.history.names.insert(name);
        if result.is_none() {
            if self.wire == Wire::Responses {
                call.approval = item["id"].as_str().map(str::to_owned);
            }
            self.waiting.push(call);
        }
    }

    /// End the collected turn.
    fn flush(&mut self) {
        let message = |role, content| Message {
            role,
            content,
            prefix: None,
        };
        if !self.turn.is_empty() {
            let turn = std::mem::take(&mut self.turn);
            self.out.push(message(Role::Assistant, turn));
        }
        let place = self.out.len();
        self.pending
            .extend(self.waiting.drain(..).map(|call| (call, place)));
        if !self.owed.is_empty() {
            let owed = std::mem::take(&mut self.owed);
            self.out.push(message(Role::Tool, owed));
        }
        self.closed = false;
    }

    fn finish(mut self, servers: &[Server]) -> Result<(Vec<Message>, History)> {
        self.flush();
        let approvals = self.wire == Wire::Responses;
        if !self.unanswered.is_empty() {
            let ids = self.unanswered.join(", ");
            return Err(refuse(if approvals {
                format!("The following MCP approval requests do not have an approval: {ids}")
            } else {
                format!("These mcp_tool_use blocks need an mcp_tool_confirmation: {ids}")
            }));
        }
        let unknown: Vec<&str> = self
            .answers
            .iter()
            .filter(|(_, answer)| !answer.used)
            .map(|(id, _)| id.as_str())
            .collect();
        if !unknown.is_empty() {
            let ids = unknown.join(", ");
            return Err(refuse(if approvals {
                format!(
                    "The following MCP approval requests have approval responses but weren't passed as input: {ids}"
                )
            } else {
                format!("No mcp_tool_use block waits for these mcp_tool_confirmation ids: {ids}")
            }));
        }
        let last = self
            .out
            .iter()
            .rposition(|message| message.role == Role::Assistant);
        for (call, place) in self.pending {
            if last.is_some_and(|last| last > place) {
                fill(&mut self.out, &call.id, || ToolResultOutput::ErrorText {
                    value: LOST.into(),
                });
                continue;
            }
            if !servers.iter().any(|server| server.label == call.server) {
                let server = &call.server;
                return Err(refuse(match &call.approval {
                    Some(id) => format!(
                        "Approval request {id} is for an MCP server that is not enabled (server_label={server})"
                    ),
                    None => format!(
                        "The mcp_tool_use {} is for an MCP server that is not declared: {server}",
                        call.id
                    ),
                }));
            }
            self.history.pending.push(call);
        }
        Ok((self.out, self.history))
    }
}

/// Set the result of a waiting call.
pub(super) fn fill(messages: &mut [Message], id: &str, result: impl Fn() -> ToolResultOutput) {
    for content in messages
        .iter_mut()
        .rev()
        .filter(|message| message.role == Role::Tool)
        .flat_map(|message| &mut message.content)
    {
        if let Content::ToolResult {
            call_id, output, ..
        } = content
            && call_id == id
        {
            *output = result();
            return;
        }
    }
}

/// Whether the content answers an approval request. Responses also yields a
/// result for a denial.
fn is_answer(content: &Content) -> bool {
    match content {
        Content::ToolApprovalResponse { .. } => true,
        Content::ToolResult {
            output: ToolResultOutput::ExecutionDenied { .. },
            provider_metadata,
            ..
        } => provider_namespace(provider_metadata, "openai")
            .is_some_and(|fields| fields.contains_key("approvalId")),
        _ => false,
    }
}
