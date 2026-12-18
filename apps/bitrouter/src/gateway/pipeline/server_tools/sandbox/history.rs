//! The upstream side of a client's replayed history.
//!
//! See "Reversible rendering" in
//! `specs/behavior/gateway/hosted-sandbox-tools.md`. A client replays the
//! hosted items [`super::rendering`] showed it. Before each upstream
//! candidate is admitted, [`invert`] turns them back into the upstream calls
//! and results they were rendered from: exactly as the upstream produced and
//! saw them when the candidate speaks the original dialect, and converted to
//! the candidate's dialect otherwise. The results come from the same
//! formatter ([`super::results`]) over the values the client saw.
//!
//! Messages collapses the upstream's alternating assistant and tool turns
//! into one assistant message, so the inverse splits it after each run of
//! rendered result blocks. A Responses client replays each item as a message
//! of its own, so the inverse joins them back into turns (see [`responses`]).
//! The client calls of a mixed turn keep their place in the assistant turn,
//! and the client's results follow the upstream results in its tool turn.
//! Thinking, reasoning and every other block pass through untouched.

mod responses;

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Value, json};

use super::calls::{Bash, CallKind, SandboxCall, ShellAction};
use super::edit::{EditCommand, EditError, EditErrorCode, EditOutcome, Hunk, View, resolve};
use super::exec::{ExecOutcome, ExecStatus};
use super::patch::PatchOutcome;
use super::registry::ClientProtocol;
use super::rendering::{
    RenderedId, ResultContent, UNAVAILABLE, command_outcome, commands, rendered_for, rendered_tool,
    restore, shown_fields,
};
use super::results;
use super::toolset::{BASH_TOOL, History, SHELL_TOOL, result_text};
use crate::gateway::error::{BitrouterError, Result};
use crate::gateway::pipeline::server_tools::toolset::ToolExecution;
use bitrouter_ai::types::{Content, Message, Prompt, ProviderMetadata, Role, ToolResultOutput};

fn uninvertible(reason: impl std::fmt::Display) -> BitrouterError {
    BitrouterError::bad_request(format!("history cannot be inverted: {reason}"))
}

/// The client protocol `content` was rendered for, if it is a
/// gateway-rendered call or result.
pub(super) fn rendered(content: &Content) -> Option<ClientProtocol> {
    match content {
        Content::ToolCall { id, .. } | Content::ToolResult { call_id: id, .. } => rendered_for(id),
        _ => None,
    }
}

/// Whether `content` is a gateway-rendered call or result.
fn is_rendered(content: &Content) -> bool {
    rendered(content).is_some()
}

/// Whether `prompt` replays gateway-rendered calls or results.
pub(super) fn replays_rendered(prompt: &Prompt) -> bool {
    prompt
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .any(is_rendered)
}

/// The container the last replayed gateway-rendered `shell_call` of
/// `prompt` names, if it names one.
pub(super) fn replayed_container(prompt: &Prompt) -> Option<&str> {
    prompt
        .messages
        .iter()
        .rev()
        .flat_map(|message| message.content.iter().rev())
        .find_map(|content| match content {
            Content::ToolCall {
                provider_metadata, ..
            } if rendered(content) == Some(ClientProtocol::Responses) => provider_metadata
                .get("openai")
                .and_then(|fields| fields["item"]["environment"]["container_id"].as_str()),
            _ => None,
        })
}

/// Refuse items rendered for a client of the other protocol than
/// `protocol`.
fn same_protocol(prompt: &Prompt, protocol: ClientProtocol) -> Result<()> {
    if prompt
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(rendered)
        .any(|rendered| rendered != protocol)
    {
        return Err(uninvertible(
            "a gateway-rendered item was rendered for the other client protocol",
        ));
    }
    Ok(())
}

/// Check that every rendered item of `prompt`, a request of a `protocol`
/// client, can be inverted.
pub(super) fn check(prompt: &Prompt, protocol: ClientProtocol) -> Result<()> {
    same_protocol(prompt, protocol)?;
    match protocol {
        ClientProtocol::Messages => {
            for message in &prompt.messages {
                if message.content.iter().any(is_rendered) {
                    segments(message)?;
                }
            }
        }
        ClientProtocol::Responses => {
            responses::turns(&prompt.messages)?;
        }
    }
    Ok(())
}

/// Replace the rendered items of `prompt`, a request of a `protocol` client,
/// with the upstream calls and results they were rendered from, in the
/// dialect of `history`.
pub(super) fn invert(
    prompt: &mut Prompt,
    protocol: ClientProtocol,
    history: History,
) -> Result<()> {
    if !replays_rendered(prompt) {
        return Ok(());
    }
    same_protocol(prompt, protocol)?;
    prompt.messages = match protocol {
        ClientProtocol::Messages => invert_messages(&prompt.messages, history)?,
        ClientProtocol::Responses => responses::invert(&prompt.messages, history)?,
    };
    Ok(())
}

/// [`invert`] for a Messages client. The client's results that answer the
/// client calls of a mixed turn join that turn's results, so one tool turn
/// answers every call of the assistant turn.
fn invert_messages(replayed: &[Message], history: History) -> Result<Vec<Message>> {
    let mut messages: Vec<Message> = Vec::with_capacity(replayed.len());
    // Whether the last message rebuilt is the results of a mixed turn.
    let mut mixed = false;
    for message in replayed {
        if !message.content.iter().any(is_rendered) {
            match messages.last_mut() {
                Some(results) if mixed && message.role == Role::Tool => {
                    results.content.extend(message.content.iter().cloned());
                }
                _ => messages.push(message.clone()),
            }
            mixed = false;
            continue;
        }
        let segments = segments(message)?;
        mixed = segments.last().is_some_and(Segment::hands_back);
        for segment in segments {
            messages.extend(segment.emit(history));
        }
        if let Some(last) = messages.last_mut()
            && last.role == Role::Assistant
        {
            last.prefix = message.prefix;
        }
    }
    Ok(messages)
}

/// The history dialect a call of `kind` belongs to.
fn class(kind: CallKind) -> History {
    match kind {
        CallKind::NativeShell | CallKind::NativeApplyPatch => History::OpenAiNative,
        CallKind::FunctionShell | CallKind::FunctionApplyPatch => History::FunctionShell,
        CallKind::Bash | CallKind::Editor => History::Bash,
    }
}

/// A rendered call as the client replayed it.
struct CallBlock {
    raw: String,
    id: RenderedId,
    name: String,
    input: Value,
}

/// A rendered result as the client replayed it: its block kind and content.
struct ResultBlock {
    call_id: String,
    kind: Option<String>,
    content: Value,
}

/// One block of an assistant message run.
enum Piece {
    Content(Content),
    /// A rendered call, by its index in the run.
    Call(usize),
}

/// Blocks of an assistant message up to the end of a run of rendered
/// results.
#[derive(Default)]
struct Run {
    pieces: Vec<Piece>,
    calls: Vec<CallBlock>,
    results: Vec<ResultBlock>,
}

/// The runs of a message that replays rendered items.
fn segments(message: &Message) -> Result<Vec<Segment>> {
    if message.role != Role::Assistant {
        return Err(uninvertible(
            "a gateway-rendered item is outside an assistant message",
        ));
    }
    let mut segments = Vec::new();
    let mut run = Run::default();
    for block in &message.content {
        let result = matches!(block, Content::ToolResult { .. }) && is_rendered(block);
        if !result && !run.results.is_empty() {
            segments.push(std::mem::take(&mut run).finish()?);
        }
        run.push(block)?;
    }
    if !run.pieces.is_empty() || !run.results.is_empty() {
        segments.push(run.finish()?);
    }
    Ok(segments)
}

impl Run {
    fn push(&mut self, block: &Content) -> Result<()> {
        if !is_rendered(block) {
            self.pieces.push(Piece::Content(block.clone()));
            return Ok(());
        }
        match block {
            Content::ToolCall {
                id,
                name,
                arguments,
                provider_executed: true,
                ..
            } => {
                let input = serde_json::from_str(arguments)
                    .map_err(|error| uninvertible(format!("a rendered input: {error}")))?;
                self.pieces.push(Piece::Call(self.calls.len()));
                self.calls.push(CallBlock {
                    raw: id.clone(),
                    id: RenderedId::decode(id, ClientProtocol::Messages).map_err(uninvertible)?,
                    name: name.clone(),
                    input,
                });
            }
            Content::ToolResult {
                call_id,
                output: ToolResultOutput::Json { value },
                provider_metadata,
                ..
            } => self.results.push(ResultBlock {
                call_id: call_id.clone(),
                kind: provider_metadata
                    .get("anthropic")
                    .and_then(|fields| fields.get("type"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                content: value.clone(),
            }),
            _ => {
                return Err(uninvertible(
                    "a gateway-rendered id is not on a hosted call or result",
                ));
            }
        }
        Ok(())
    }

    /// Pair the run's rendered calls with their results and recover the
    /// upstream calls they came from, in order of appearance.
    fn finish(self) -> Result<Segment> {
        let mut results: HashMap<&str, &ResultBlock> = HashMap::new();
        for result in &self.results {
            if results.insert(result.call_id.as_str(), result).is_some() {
                return Err(uninvertible("a rendered call has two results"));
            }
        }
        let mut groups: Vec<Vec<&CallBlock>> = Vec::new();
        let mut group_of = Vec::with_capacity(self.calls.len());
        for call in &self.calls {
            let position = groups
                .iter()
                .position(|group| group.first().is_some_and(|first| first.id.c == call.id.c));
            let position = match position {
                Some(position) => position,
                None => {
                    groups.push(Vec::new());
                    groups.len() - 1
                }
            };
            if let Some(group) = groups.get_mut(position) {
                group.push(call);
            }
            group_of.push(position);
        }
        let mut calls = Vec::with_capacity(groups.len());
        for mut group in groups {
            group.sort_by_key(|call| call.id.i);
            let answers = group
                .iter()
                .map(|call| {
                    results
                        .remove(call.raw.as_str())
                        .ok_or_else(|| uninvertible("a rendered call has no result"))
                })
                .collect::<Result<Vec<_>>>()?;
            calls.push(recover(&group, &answers)?);
        }
        if !results.is_empty() {
            return Err(uninvertible(
                "a rendered result does not follow its call in the same turn",
            ));
        }
        let pieces = self
            .pieces
            .into_iter()
            .map(|piece| match piece {
                Piece::Call(index) => group_of
                    .get(index)
                    .map(|group| Piece::Call(*group))
                    .ok_or_else(|| uninvertible("a rendered call is lost")),
                content => Ok(content),
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Segment {
            pieces,
            calls,
            others: Vec::new(),
        })
    }
}

/// One upstream turn rebuilt from a run: its blocks, where a rendered call
/// is the index of its upstream call, and those calls. `others` is the tool
/// content that is not a rendered result, which follows the results.
struct Segment {
    pieces: Vec<Piece>,
    calls: Vec<Recovered>,
    others: Vec<Content>,
}

impl Segment {
    /// Whether this turn also called the client's own tools, which the
    /// client answers after it: a mixed turn the loop handed back.
    fn hands_back(&self) -> bool {
        !self.calls.is_empty()
            && self.pieces.iter().any(|piece| {
                matches!(
                    piece,
                    Piece::Content(Content::ToolCall {
                        provider_executed: false,
                        ..
                    })
                )
            })
    }

    /// The upstream assistant turn and its tool results, in the dialect of
    /// `history`. A call takes the place of its first rendered call.
    fn emit(self, history: History) -> Vec<Message> {
        let mut emitted: Vec<Option<(Vec<Content>, Vec<Content>)>> = self
            .calls
            .iter()
            .map(|call| {
                Some(if class(call.id.k) == history {
                    call.exact()
                } else {
                    call.convert(history)
                })
            })
            .collect();
        let (mut assistant, mut tool) = (Vec::new(), Vec::new());
        for piece in self.pieces {
            match piece {
                Piece::Content(content) => assistant.push(content),
                Piece::Call(index) => {
                    if let Some((calls, results)) = emitted.get_mut(index).and_then(Option::take) {
                        assistant.extend(calls);
                        tool.extend(results);
                    }
                }
            }
        }
        tool.extend(self.others);
        [(Role::Assistant, assistant), (Role::Tool, tool)]
            .into_iter()
            .filter(|(_, content)| !content.is_empty())
            .map(|(role, content)| Message {
                role,
                content,
                prefix: None,
            })
            .collect()
    }
}

/// What a rendered call and its results recorded.
enum Outcome {
    /// A `bash` command.
    Command(ExecOutcome),
    /// A `bash` restart.
    Restart,
    /// The commands of a `shell` call.
    Commands(Vec<ExecOutcome>),
    /// A patch.
    Patch(PatchOutcome),
    /// An editor command on `path`, resolved against the working directory.
    Edit { path: String, outcome: EditOutcome },
    /// An editor command as a Responses client saw it: the editor text, or
    /// the failure's message.
    EditText(std::result::Result<String, String>),
    /// A call the loop could not run, and why.
    Failed(String),
}

/// An upstream call rebuilt from its rendering.
struct Recovered {
    /// The rendered id, with its command index cleared.
    id: RenderedId,
    /// The call's arguments.
    arguments: String,
    outcome: Outcome,
}

/// Rebuild the upstream call that `calls` rendered, one per command and in
/// command order, from them and their `results`.
fn recover(calls: &[&CallBlock], results: &[&ResultBlock]) -> Result<Recovered> {
    let first = calls
        .first()
        .ok_or_else(|| uninvertible("a call has no rendering"))?;
    let id = first.id.call();
    let tool = rendered_tool(id.k);
    let numbered = calls.len() == id.n
        && calls
            .iter()
            .enumerate()
            .all(|(index, call)| call.id.i == index && call.id.call() == id && call.name == tool);
    if !numbered {
        return Err(uninvertible(
            "the rendered calls of an upstream call are incomplete",
        ));
    }
    let result_kind = format!("{tool}_tool_result");
    let contents = results
        .iter()
        .map(|result| {
            if result.kind.as_deref() != Some(result_kind.as_str()) {
                return Err(uninvertible(format!("a result is not a {result_kind}")));
            }
            ResultContent::deserialize(&result.content)
                .map_err(|error| uninvertible(format!("a rendered result: {error}")))
        })
        .collect::<Result<Vec<_>>>()?;
    let arguments = match &id.a {
        Some(raw) => raw.clone(),
        None => {
            let inputs: Vec<&Value> = calls.iter().map(|call| &call.input).collect();
            let fields = shown_fields(id.k, id.e.as_deref(), &inputs)
                .ok_or_else(|| uninvertible("a rendered input is not the rendering's"))?;
            restore(id.x.as_ref(), &fields).to_string()
        }
    };
    let outcome = outcome(id.k, &arguments, &contents)
        .ok_or_else(|| uninvertible("a rendered result does not fit its call"))?;
    Ok(Recovered {
        id,
        arguments,
        outcome,
    })
}

/// The message of a call the loop could not run: every result is the same
/// `unavailable` error.
fn failure(contents: &[ResultContent]) -> Option<&str> {
    let first = unavailable(contents.first()?)?;
    contents
        .iter()
        .all(|content| unavailable(content) == Some(first))
        .then_some(first)
}

/// The message of an `unavailable` error.
fn unavailable(content: &ResultContent) -> Option<&str> {
    match content {
        ResultContent::CommandError {
            error_code,
            error_message,
        }
        | ResultContent::EditorError {
            error_code,
            error_message,
        } if error_code == UNAVAILABLE => Some(error_message.as_str()),
        _ => None,
    }
}

/// What the results `contents` of a call of `kind` with `arguments` report.
fn outcome(kind: CallKind, arguments: &str, contents: &[ResultContent]) -> Option<Outcome> {
    if let Some(message) = failure(contents) {
        return Some(Outcome::Failed(message.to_owned()));
    }
    match (kind, contents) {
        (
            CallKind::Bash,
            [
                ResultContent::Command {
                    stdout,
                    stderr,
                    return_code,
                    ..
                },
            ],
        ) => match SandboxCall::parse(kind, arguments).ok()? {
            SandboxCall::Bash(Bash::Restart) => {
                (stdout.is_empty() && stderr.is_empty() && *return_code == 0)
                    .then_some(Outcome::Restart)
            }
            SandboxCall::Bash(Bash::Command(_)) => Some(Outcome::Command(command_outcome(
                stdout,
                stderr,
                *return_code,
            )?)),
            _ => None,
        },
        (CallKind::NativeShell | CallKind::FunctionShell, _) => contents
            .iter()
            .map(|content| match content {
                ResultContent::Command {
                    stdout,
                    stderr,
                    return_code,
                    ..
                } => command_outcome(stdout, stderr, *return_code),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
            .map(Outcome::Commands),
        (
            CallKind::NativeApplyPatch | CallKind::FunctionApplyPatch,
            [
                ResultContent::Command {
                    stdout,
                    stderr,
                    return_code,
                    ..
                },
            ],
        ) => Some(Outcome::Patch(PatchOutcome {
            exit_code: i32::try_from(*return_code).ok()?,
            stdout: stdout.clone(),
            stderr: stderr.clone(),
        })),
        (CallKind::Editor, [answer]) => {
            let outcome = match answer {
                ResultContent::View {
                    file_type,
                    content,
                    num_lines,
                    start_line,
                    total_lines,
                } => EditOutcome::View(View {
                    content: content.clone(),
                    num_lines: *num_lines,
                    start_line: *start_line,
                    total_lines: *total_lines,
                    directory: match file_type.as_str() {
                        "text" => false,
                        "directory" => true,
                        _ => return None,
                    },
                }),
                ResultContent::Create { is_file_update } => EditOutcome::Created {
                    is_file_update: *is_file_update,
                },
                ResultContent::Edit {
                    old_start,
                    old_lines,
                    new_start,
                    new_lines,
                    lines,
                } => EditOutcome::Edited(Hunk {
                    old_start: *old_start,
                    old_lines: *old_lines,
                    new_start: *new_start,
                    new_lines: *new_lines,
                    lines: lines.clone(),
                }),
                ResultContent::EditorError {
                    error_code,
                    error_message,
                } => EditOutcome::Failed(EditError {
                    code: EditErrorCode::parse(error_code)?,
                    message: error_message.clone(),
                }),
                _ => return None,
            };
            // A successful command's text names its file, resolved against
            // the working directory of the Messages container.
            let path = match &outcome {
                EditOutcome::Failed(_) => String::new(),
                _ => {
                    let input = serde_json::from_str(arguments).ok()?;
                    let command = EditCommand::from_input(&input).ok()?;
                    resolve(ClientProtocol::Messages.working_directory(), command.path())
                }
            };
            Some(Outcome::Edit { path, outcome })
        }
        _ => None,
    }
}

fn call(id: &str, name: &str, arguments: String, provider_metadata: ProviderMetadata) -> Content {
    Content::ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments,
        provider_executed: false,
        dynamic: false,
        provider_metadata,
    }
}

fn result(call_id: &str, name: &str, execution: ToolExecution) -> Content {
    Content::ToolResult {
        call_id: call_id.to_owned(),
        tool_name: Some(name.to_owned()),
        output: execution.output,
        dynamic: false,
        provider_metadata: execution.provider_metadata,
    }
}

fn exited(code: i32, stdout: &str, stderr: &str) -> ExecOutcome {
    ExecOutcome {
        status: ExecStatus::Exited(code),
        stdout: stdout.to_owned(),
        stderr: stderr.to_owned(),
    }
}

impl Recovered {
    /// The call and its result exactly as the upstream produced and saw them.
    fn exact(&self) -> (Vec<Content>, Vec<Content>) {
        let kind = self.id.k;
        let max_output_length = || ShellAction::max_output_length_of(&self.arguments);
        let execution = match (&self.outcome, kind) {
            (Outcome::Failed(message), CallKind::NativeShell) => {
                results::failed_native_shell(message, max_output_length())
            }
            (Outcome::Failed(message), CallKind::NativeApplyPatch) => {
                results::failed_native_apply_patch(message)
            }
            (Outcome::Failed(message), _) => results::failed(message),
            (Outcome::Command(outcome), _) => results::bash(outcome),
            (Outcome::Restart, _) => results::bash_restart(),
            (Outcome::Commands(outcomes), CallKind::NativeShell) => {
                results::native_shell(outcomes, max_output_length())
            }
            (Outcome::Commands(outcomes), _) => results::function_shell(outcomes),
            (Outcome::Patch(outcome), CallKind::NativeApplyPatch) => {
                results::native_apply_patch(outcome)
            }
            (Outcome::Patch(outcome), _) => results::function_apply_patch(outcome),
            (Outcome::Edit { path, outcome }, _) => results::editor(path, outcome),
            (Outcome::EditText(text), _) => {
                results::editor_text(text.as_ref().map(String::as_str).map_err(String::as_str))
            }
        };
        (
            vec![call(
                &self.id.c,
                kind.tool(),
                self.arguments.clone(),
                self.id.m.clone(),
            )],
            vec![result(&self.id.c, kind.tool(), execution)],
        )
    }

    /// The outcome of each command of the converted call, or why the call
    /// could not run. An editor command reads as a command that printed its
    /// text, or failed with its message.
    fn command_outcomes(&self) -> std::result::Result<Vec<ExecOutcome>, &str> {
        Ok(match &self.outcome {
            Outcome::Failed(message) => return Err(message.as_str()),
            Outcome::Command(outcome) => vec![outcome.clone()],
            Outcome::Restart => vec![exited(0, "", "")],
            Outcome::Commands(outcomes) => outcomes.clone(),
            Outcome::Patch(outcome) => {
                vec![exited(outcome.exit_code, &outcome.stdout, &outcome.stderr)]
            }
            Outcome::Edit {
                outcome: EditOutcome::Failed(error),
                ..
            } => vec![exited(1, "", &error.message)],
            Outcome::Edit { path, outcome } => {
                vec![exited(
                    0,
                    &result_text(&results::editor(path, outcome).output),
                    "",
                )]
            }
            Outcome::EditText(Ok(text)) => vec![exited(0, text, "")],
            Outcome::EditText(Err(message)) => vec![exited(1, "", message)],
        })
    }

    /// The call and its result converted to the dialect of `history`: the
    /// commands the call ran, as one `shell` call or one `bash` call each.
    fn convert(&self, history: History) -> (Vec<Content>, Vec<Content>) {
        let commands = commands(self.id.k, &self.arguments);
        let outcomes = self.command_outcomes();
        match history {
            History::OpenAiNative | History::FunctionShell => {
                // A `shell` call keeps its input; any other runs its commands
                // with the default limits.
                let shell = matches!(self.id.k, CallKind::NativeShell | CallKind::FunctionShell)
                    && serde_json::from_str::<ShellAction>(&self.arguments).is_ok();
                let arguments = if shell {
                    self.arguments.clone()
                } else {
                    json!({"commands": commands, "timeout_ms": null, "max_output_length": null})
                        .to_string()
                };
                let max_output_length = ShellAction::max_output_length_of(&arguments);
                let native = history == History::OpenAiNative;
                let execution = match (&outcomes, native) {
                    (Ok(outcomes), true) => results::native_shell(outcomes, max_output_length),
                    (Ok(outcomes), false) => results::function_shell(outcomes),
                    (Err(message), true) => {
                        results::failed_native_shell(message, max_output_length)
                    }
                    (Err(message), false) => results::failed(message),
                };
                let metadata = if native {
                    ProviderMetadata::from([(
                        "openai".to_owned(),
                        json!({"type": "shell_call", "item": {"status": "completed"}}),
                    )])
                } else {
                    ProviderMetadata::new()
                };
                (
                    vec![call(&self.id.c, SHELL_TOOL, arguments, metadata)],
                    vec![result(&self.id.c, SHELL_TOOL, execution)],
                )
            }
            History::Bash => {
                let several = commands.len() > 1;
                let (mut calls, mut answers) = (Vec::new(), Vec::new());
                for (index, command) in commands.iter().enumerate() {
                    let id = if several {
                        format!("{}_{index}", self.id.c)
                    } else {
                        self.id.c.clone()
                    };
                    let execution = match &outcomes {
                        Ok(outcomes) => match outcomes.get(index) {
                            Some(outcome) => results::bash(outcome),
                            None => results::failed("the command has no outcome"),
                        },
                        Err(message) => results::failed(message),
                    };
                    calls.push(call(
                        &id,
                        BASH_TOOL,
                        json!({ "command": command }).to_string(),
                        ProviderMetadata::new(),
                    ));
                    answers.push(result(&id, BASH_TOOL, execution));
                }
                (calls, answers)
            }
        }
    }
}

#[cfg(test)]
mod tests;
