//! The upstream side of a Responses client's replayed history.
//!
//! A Responses client replays each output item as an input item, so each
//! rendered `shell_call` and `shell_call_output` arrives as a message of its
//! own. The inverse joins each run of assistant messages that holds rendered
//! calls, with the run of tool messages right after it, back into the
//! upstream's assistant turn and its tool results. A rendered call is one
//! upstream call: a `shell_call` shows all of its commands.

use std::collections::HashMap;

use serde_json::Value;

use super::{Outcome, Piece, Recovered, Segment, is_rendered, uninvertible};
use crate::gateway::error::Result;
use crate::gateway::pipeline::server_tools::sandbox::calls::{
    Bash, CallKind, SandboxCall, ShellAction,
};
use crate::gateway::pipeline::server_tools::sandbox::exec::{ExecOutcome, ExecStatus};
use crate::gateway::pipeline::server_tools::sandbox::patch::PatchOutcome;
use crate::gateway::pipeline::server_tools::sandbox::registry::ClientProtocol;
use crate::gateway::pipeline::server_tools::sandbox::rendering::responses::{
    not_run_message, output_outcomes, shown_fields,
};
use crate::gateway::pipeline::server_tools::sandbox::rendering::{RenderedId, restore};
use crate::gateway::pipeline::server_tools::sandbox::toolset::{History, SHELL_TOOL, openai_type};
use bitrouter_ai::types::{Content, Message, Role, ToolResultOutput};

/// One part of a replayed history: a message kept as it is, or an upstream
/// turn rebuilt from rendered items with the prefix of its last assistant
/// message.
pub(super) enum Part<'a> {
    Kept(&'a Message),
    Turn(Segment, Option<bool>),
}

/// Where the run of `role` messages that starts at `start` ends.
fn run_end(messages: &[Message], start: usize, role: Role) -> usize {
    messages.get(start..).map_or(start, |rest| {
        start
            + rest
                .iter()
                .take_while(|message| message.role == role)
                .count()
    })
}

/// Split `messages` into the messages to keep and the upstream turns the
/// rendered items came from. Each run of assistant messages and the run of
/// tool messages after it is one turn when either holds a rendered item.
pub(super) fn turns(messages: &[Message]) -> Result<Vec<Part<'_>>> {
    let mut parts = Vec::with_capacity(messages.len());
    let mut index = 0;
    while let Some(message) = messages.get(index) {
        let calls_end = run_end(messages, index, Role::Assistant);
        let end = run_end(messages, calls_end, Role::Tool);
        if end == index {
            if message.content.iter().any(is_rendered) {
                return Err(uninvertible(
                    "a gateway-rendered item is outside an assistant or tool message",
                ));
            }
            parts.push(Part::Kept(message));
            index += 1;
            continue;
        }
        let assistant = messages.get(index..calls_end).unwrap_or_default();
        let tool = messages.get(calls_end..end).unwrap_or_default();
        let group = || assistant.iter().chain(tool);
        if group()
            .flat_map(|message| &message.content)
            .any(is_rendered)
        {
            let prefix = assistant.last().and_then(|message| message.prefix);
            parts.push(Part::Turn(turn(assistant, tool)?, prefix));
        } else {
            parts.extend(group().map(Part::Kept));
        }
        index = end;
    }
    Ok(parts)
}

/// Replace the rendered items of `messages` with the upstream calls and
/// results they were rendered from, in the dialect of `history`.
pub(super) fn invert(messages: &[Message], history: History) -> Result<Vec<Message>> {
    let mut inverted = Vec::with_capacity(messages.len());
    for part in turns(messages)? {
        match part {
            Part::Kept(message) => inverted.push(message.clone()),
            Part::Turn(segment, prefix) => {
                let emitted = segment.emit(history);
                let first = inverted.len();
                inverted.extend(emitted);
                if let Some(assistant) = inverted
                    .get_mut(first)
                    .filter(|message| message.role == Role::Assistant)
                {
                    assistant.prefix = prefix;
                }
            }
        }
    }
    Ok(inverted)
}

/// A rendered `shell_call` as the client replayed it.
struct ShellCall {
    raw: String,
    id: RenderedId,
    action: Value,
}

/// The upstream turn that the rendered calls of `assistant` and their
/// outputs in `tool` came from.
fn turn(assistant: &[Message], tool: &[Message]) -> Result<Segment> {
    let not_hosted = || uninvertible("a gateway-rendered id is not on a hosted call or result");
    let mut pieces = Vec::new();
    let mut calls = Vec::new();
    for content in assistant.iter().flat_map(|message| &message.content) {
        if !is_rendered(content) {
            pieces.push(Piece::Content(content.clone()));
            continue;
        }
        let Content::ToolCall {
            id,
            name,
            arguments,
            provider_metadata,
            ..
        } = content
        else {
            return Err(not_hosted());
        };
        if name != SHELL_TOOL || openai_type(provider_metadata) != Some("shell_call") {
            return Err(not_hosted());
        }
        let action = serde_json::from_str(arguments)
            .map_err(|error| uninvertible(format!("a rendered action: {error}")))?;
        pieces.push(Piece::Call(calls.len()));
        calls.push(ShellCall {
            raw: id.clone(),
            id: RenderedId::decode(id, ClientProtocol::Responses).map_err(uninvertible)?,
            action,
        });
    }
    let mut outputs: HashMap<&str, &Value> = HashMap::new();
    let mut others = Vec::new();
    for content in tool.iter().flat_map(|message| &message.content) {
        if !is_rendered(content) {
            others.push(content.clone());
            continue;
        }
        let Content::ToolResult {
            call_id,
            output: ToolResultOutput::Json { value },
            provider_metadata,
            ..
        } = content
        else {
            return Err(not_hosted());
        };
        if openai_type(provider_metadata) != Some("shell_call_output") {
            return Err(not_hosted());
        }
        if outputs.insert(call_id.as_str(), value).is_some() {
            return Err(uninvertible("a rendered call has two results"));
        }
    }
    let recovered = calls
        .iter()
        .map(|call| {
            let output = outputs
                .remove(call.raw.as_str())
                .ok_or_else(|| uninvertible("a rendered call has no result"))?;
            recover(call, output)
        })
        .collect::<Result<Vec<_>>>()?;
    if !outputs.is_empty() {
        return Err(uninvertible(
            "a rendered result does not follow its call in the same turn",
        ));
    }
    Ok(Segment {
        pieces,
        calls: recovered,
        others,
    })
}

/// Rebuild the upstream call that `call` rendered, from it and its `output`.
fn recover(call: &ShellCall, output: &Value) -> Result<Recovered> {
    let id = call.id.clone();
    if id.n != 1 {
        return Err(uninvertible(
            "a rendered shell_call names one command of several",
        ));
    }
    let outcomes = output_outcomes(output)
        .ok_or_else(|| uninvertible("a rendered output is not a shell_call_output"))?;
    let arguments = match &id.a {
        Some(raw) => raw.clone(),
        None => {
            let fields = shown_fields(id.k, id.e.as_deref(), &call.action)
                .ok_or_else(|| uninvertible("a rendered action is not the rendering's"))?;
            restore(id.x.as_ref(), &fields).to_string()
        }
    };
    let outcome = outcome(id.k, &arguments, &outcomes)
        .ok_or_else(|| uninvertible("a rendered result does not fit its call"))?;
    Ok(Recovered {
        id,
        arguments,
        outcome,
    })
}

/// What the `outcomes` of a call of `kind` with `arguments` report.
fn outcome(kind: CallKind, arguments: &str, outcomes: &[ExecOutcome]) -> Option<Outcome> {
    if let [only] = outcomes
        && let Some(message) = not_run_message(only)
    {
        return Some(Outcome::Failed(message.to_owned()));
    }
    match (kind, outcomes) {
        (CallKind::Bash, [only]) => match SandboxCall::parse(kind, arguments).ok()? {
            SandboxCall::Bash(Bash::Restart) => (only.status == ExecStatus::Exited(0)
                && only.stdout.is_empty()
                && only.stderr.is_empty())
            .then_some(Outcome::Restart),
            SandboxCall::Bash(Bash::Command(_)) => Some(Outcome::Command(only.clone())),
            _ => None,
        },
        (CallKind::NativeShell | CallKind::FunctionShell, _) => {
            let action: ShellAction = serde_json::from_str(arguments).ok()?;
            (action.commands.len() == outcomes.len()).then(|| Outcome::Commands(outcomes.to_vec()))
        }
        (CallKind::NativeApplyPatch | CallKind::FunctionApplyPatch, [only]) => match only.status {
            ExecStatus::Exited(exit_code) => Some(Outcome::Patch(PatchOutcome {
                exit_code,
                stdout: only.stdout.clone(),
                stderr: only.stderr.clone(),
            })),
            ExecStatus::TimedOut => None,
        },
        (CallKind::Editor, [only]) => match only.status {
            ExecStatus::Exited(0) if only.stderr.is_empty() => {
                Some(Outcome::EditText(Ok(only.stdout.clone())))
            }
            ExecStatus::Exited(1) if only.stdout.is_empty() => {
                Some(Outcome::EditText(Err(only.stderr.clone())))
            }
            _ => None,
        },
        _ => None,
    }
}
