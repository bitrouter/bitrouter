//! Sandbox call results as the upstream model sees them.
//!
//! See "Upstream results" in `specs/behavior/gateway/hosted-sandbox-tools.md`.
//! Every result comes from a fixed, deterministic formatter over the call's
//! outcome: the stdout, stderr and exit status of each command, the result of
//! a patch, or the outcome of an editor command. Inverting a client's replayed
//! history rebuilds what the upstream saw by running the same formatter over
//! the values the client saw, so changing any format here changes the
//! rendering version.
//!
//! Native OpenAI calls get their native outputs (`shell_call_output`,
//! `apply_patch_call_output`). Every other dialect gets text:
//!
//! - A command: its stdout; then, when stderr is not empty, a `[stderr]` line
//!   and stderr; then, unless it exited 0, an `[exit code N]` or
//!   `[timed out]` line. Each line starts on a new line. A command with no
//!   output that exited 0 gives `[no output]`.
//! - Several commands of one function `shell` call: for each, a
//!   `[command N]` line (1-based) and the command's text, each on a new line.
//! - A `bash` restart: `[session restarted]`.
//! - A function `apply_patch`: the text of a command that printed the
//!   patch's stdout and stderr and exited with its exit code.
//! - An editor `view` of a file: ``Here's the result of running `cat -n` on
//!   PATH:`` and the lines, each as its number right-aligned in six columns,
//!   a tab and the line, numbered from the first line shown; the marker line
//!   of a view past the output cap follows them unnumbered. A directory:
//!   `Here's the files and directories up to 2 levels deep in PATH, excluding
//!   hidden items:` and the listing. `create`: `File created successfully at:
//!   PATH`, or `overwritten` for an existing file. `str_replace` and `insert`:
//!   `The file PATH has been edited:` and the unified diff hunk. A failure is
//!   an error result with its message. PATH is resolved against the working
//!   directory.
//! - A call the loop could not run (its input is invalid, its container is
//!   not found, the sandbox failed, it timed out or it was denied): an error
//!   result with the reason.
//!
//! Each result also carries its outcome as [`ToolExecution::detail`], for
//! rendering the call to the client:
//!
//! - `{"kind": "commands", "commands": [{"stdout", "stderr", "outcome"}]}`,
//!   where `outcome` is `{"type": "exit", "exit_code": N}` or
//!   `{"type": "timeout"}`, as in a `shell_call_output`.
//! - `{"kind": "restart"}`.
//! - `{"kind": "patch", "exit_code", "stdout", "stderr"}`.
//! - `{"kind": "view", "file_type": "text" | "directory", "content",
//!   "num_lines", "start_line", "total_lines"}`, `{"kind": "create",
//!   "is_file_update"}`, `{"kind": "edit", "old_start", "old_lines",
//!   "new_start", "new_lines", "lines"}` and `{"kind": "edit_error",
//!   "error_code", "error_message"}`.
//! - `{"kind": "failed", "message"}` for a call that could not run.

use serde_json::{Value, json};

use super::edit::{EditError, EditOutcome, Hunk, View};
use super::exec::{ExecOutcome, ExecStatus};
use super::patch::PatchOutcome;
use crate::gateway::pipeline::server_tools::toolset::ToolExecution;
use bitrouter_ai::types::{ProviderMetadata, ToolResultOutput};

/// The result of a native `shell_call`: its `shell_call_output`, which echoes
/// the call's `max_output_length` when it set one.
pub(super) fn native_shell(
    outcomes: &[ExecOutcome],
    max_output_length: Option<u64>,
) -> ToolExecution {
    let commands: Vec<Value> = outcomes.iter().map(command_json).collect();
    shell_call_output(commands, max_output_length)
}

/// The result of a function `shell` call.
pub(super) fn function_shell(outcomes: &[ExecOutcome]) -> ToolExecution {
    text_result(commands_text(outcomes), commands_detail(outcomes))
}

/// The result of a `bash` command.
pub(super) fn bash(outcome: &ExecOutcome) -> ToolExecution {
    text_result(
        command_text(outcome),
        commands_detail(std::slice::from_ref(outcome)),
    )
}

/// The result of a `bash` restart.
pub(super) fn bash_restart() -> ToolExecution {
    text_result("[session restarted]".to_owned(), json!({"kind": "restart"}))
}

/// The result of a native `apply_patch_call`: its `apply_patch_call_output`,
/// `completed` with the patch's summary or `failed` with its error.
pub(super) fn native_apply_patch(outcome: &PatchOutcome) -> ToolExecution {
    let status = if outcome.exit_code == 0 {
        "completed"
    } else {
        "failed"
    };
    let output = format!("{}{}", outcome.stdout, outcome.stderr);
    ToolExecution {
        output: ToolResultOutput::Json {
            value: json!({"status": status, "output": output}),
        },
        provider_metadata: openai("apply_patch_call_output", None),
        detail: Some(patch_detail(outcome)),
    }
}

/// The result of a function `apply_patch` call: the text of the patch run as
/// a command.
pub(super) fn function_apply_patch(outcome: &PatchOutcome) -> ToolExecution {
    let run = ExecOutcome {
        status: ExecStatus::Exited(outcome.exit_code),
        stdout: outcome.stdout.clone(),
        stderr: outcome.stderr.clone(),
    };
    text_result(command_text(&run), patch_detail(outcome))
}

/// The result of an editor command on `path`, resolved against the working
/// directory.
pub(super) fn editor(path: &str, outcome: &EditOutcome) -> ToolExecution {
    match outcome {
        EditOutcome::View(view) => text_result(view_text(path, view), view_detail(view)),
        EditOutcome::Created { is_file_update } => {
            let verb = if *is_file_update {
                "overwritten"
            } else {
                "created"
            };
            text_result(
                format!("File {verb} successfully at: {path}"),
                json!({"kind": "create", "is_file_update": is_file_update}),
            )
        }
        EditOutcome::Edited(hunk) => text_result(
            format!("The file {path} has been edited:\n{}", hunk_text(hunk)),
            hunk_detail(hunk),
        ),
        EditOutcome::Failed(error) => editor_error(error),
    }
}

/// The result of an editor command that failed, including an input that
/// does not parse.
pub(super) fn editor_error(error: &EditError) -> ToolExecution {
    ToolExecution {
        output: ToolResultOutput::ErrorText {
            value: error.message.clone(),
        },
        provider_metadata: ProviderMetadata::new(),
        detail: Some(json!({
            "kind": "edit_error",
            "error_code": error.code.as_str(),
            "error_message": error.message,
        })),
    }
}

/// The result [`editor`] gave the upstream, from what a Responses client saw
/// of it: the editor text, or the failure's message.
pub(super) fn editor_text(text: Result<&str, &str>) -> ToolExecution {
    ToolExecution::plain(match text {
        Ok(text) => ToolResultOutput::Text {
            value: text.to_owned(),
        },
        Err(message) => ToolResultOutput::ErrorText {
            value: message.to_owned(),
        },
    })
}

/// A native `shell_call` the loop could not run: a valid `shell_call_output`
/// with one command that failed with `message` on stderr.
pub(super) fn failed_native_shell(message: &str, max_output_length: Option<u64>) -> ToolExecution {
    let mut execution = shell_call_output(
        vec![json!({
            "stdout": "",
            "stderr": message,
            "outcome": {"type": "exit", "exit_code": 1},
        })],
        max_output_length,
    );
    execution.detail = Some(failed_detail(message));
    execution
}

/// A native `apply_patch_call` the loop could not run: a `failed`
/// `apply_patch_call_output` with `message`.
pub(super) fn failed_native_apply_patch(message: &str) -> ToolExecution {
    ToolExecution {
        output: ToolResultOutput::Json {
            value: json!({"status": "failed", "output": message}),
        },
        provider_metadata: openai("apply_patch_call_output", None),
        detail: Some(failed_detail(message)),
    }
}

/// Any other call the loop could not run: an error result with `message`,
/// whether the call failed, timed out or was denied.
pub(super) fn failed(message: &str) -> ToolExecution {
    ToolExecution {
        output: ToolResultOutput::ErrorText {
            value: message.to_owned(),
        },
        provider_metadata: ProviderMetadata::new(),
        detail: Some(failed_detail(message)),
    }
}

/// The text of one command's outcome.
fn command_text(outcome: &ExecOutcome) -> String {
    let mut text = outcome.stdout.clone();
    if !outcome.stderr.is_empty() {
        push_line(&mut text, "[stderr]\n");
        text.push_str(&outcome.stderr);
    }
    match outcome.status {
        ExecStatus::Exited(0) => {}
        ExecStatus::Exited(code) => push_line(&mut text, &format!("[exit code {code}]")),
        ExecStatus::TimedOut => push_line(&mut text, "[timed out]"),
    }
    if text.is_empty() {
        text.push_str("[no output]");
    }
    text
}

/// The text of the outcomes of one call's commands.
fn commands_text(outcomes: &[ExecOutcome]) -> String {
    if let [outcome] = outcomes {
        return command_text(outcome);
    }
    let mut text = String::new();
    for (index, outcome) in outcomes.iter().enumerate() {
        push_line(&mut text, &format!("[command {}]\n", index + 1));
        text.push_str(&command_text(outcome));
    }
    text
}

/// Append `line` to `text`, starting it on a new line.
fn push_line(text: &mut String, line: &str) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(line);
}

fn view_text(path: &str, view: &View) -> String {
    if view.directory {
        return format!(
            "Here's the files and directories up to 2 levels deep in {path}, excluding hidden \
             items:\n{}",
            view.content
        );
    }
    // The shown lines are numbered; a truncation marker after them is not.
    let mut lines = view.content.split('\n');
    let shown = usize::try_from(view.num_lines).unwrap_or(usize::MAX);
    let mut numbered: Vec<String> = lines
        .by_ref()
        .take(shown)
        .zip(view.start_line..)
        .map(|(line, number)| format!("{number:6}\t{line}"))
        .collect();
    numbered.extend(lines.map(str::to_owned));
    format!(
        "Here's the result of running `cat -n` on {path}:\n{}",
        numbered.join("\n")
    )
}

fn hunk_text(hunk: &Hunk) -> String {
    format!(
        "@@ -{},{} +{},{} @@\n{}",
        hunk.old_start,
        hunk.old_lines,
        hunk.new_start,
        hunk.new_lines,
        hunk.lines.join("\n")
    )
}

fn outcome_json(status: ExecStatus) -> Value {
    match status {
        ExecStatus::Exited(code) => json!({"type": "exit", "exit_code": code}),
        ExecStatus::TimedOut => json!({"type": "timeout"}),
    }
}

/// One command's entry of a `shell_call_output`.
pub(super) fn command_json(outcome: &ExecOutcome) -> Value {
    json!({
        "stdout": outcome.stdout,
        "stderr": outcome.stderr,
        "outcome": outcome_json(outcome.status),
    })
}

fn commands_detail(outcomes: &[ExecOutcome]) -> Value {
    let commands: Vec<Value> = outcomes.iter().map(command_json).collect();
    json!({"kind": "commands", "commands": commands})
}

fn patch_detail(outcome: &PatchOutcome) -> Value {
    json!({
        "kind": "patch",
        "exit_code": outcome.exit_code,
        "stdout": outcome.stdout,
        "stderr": outcome.stderr,
    })
}

fn view_detail(view: &View) -> Value {
    let file_type = if view.directory { "directory" } else { "text" };
    json!({
        "kind": "view",
        "file_type": file_type,
        "content": view.content,
        "num_lines": view.num_lines,
        "start_line": view.start_line,
        "total_lines": view.total_lines,
    })
}

fn hunk_detail(hunk: &Hunk) -> Value {
    json!({
        "kind": "edit",
        "old_start": hunk.old_start,
        "old_lines": hunk.old_lines,
        "new_start": hunk.new_start,
        "new_lines": hunk.new_lines,
        "lines": hunk.lines,
    })
}

fn failed_detail(message: &str) -> Value {
    json!({"kind": "failed", "message": message})
}

fn text_result(text: String, detail: Value) -> ToolExecution {
    ToolExecution {
        output: ToolResultOutput::Text { value: text },
        provider_metadata: ProviderMetadata::new(),
        detail: Some(detail),
    }
}

/// A `shell_call_output` of `commands`. Its status is `completed`: a client
/// treats an `in_progress` output as pending.
fn shell_call_output(commands: Vec<Value>, max_output_length: Option<u64>) -> ToolExecution {
    let mut item = json!({"status": "completed"});
    if let Some(length) = max_output_length {
        item["max_output_length"] = json!(length);
    }
    ToolExecution {
        output: ToolResultOutput::Json {
            value: Value::Array(commands.clone()),
        },
        provider_metadata: openai("shell_call_output", Some(item)),
        detail: Some(json!({"kind": "commands", "commands": commands})),
    }
}

/// OpenAI metadata naming a native item `kind`, with its other fields.
fn openai(kind: &str, item: Option<Value>) -> ProviderMetadata {
    let mut fields = json!({"type": kind});
    if let Some(item) = item {
        fields["item"] = item;
    }
    ProviderMetadata::from([("openai".to_owned(), fields)])
}

#[cfg(test)]
mod tests;
