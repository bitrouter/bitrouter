//! How emulated sandbox calls look to a Responses client.
//!
//! See "Responses clients" in `specs/behavior/gateway/hosted-sandbox-tools.md`.
//! Each upstream call becomes one provider-executed `shell_call` in the
//! request's container, answered by a `completed` `shell_call_output` with one
//! `{stdout, stderr, outcome}` for each command. A `shell` call keeps its
//! commands and limits. Every other call runs one command with the default
//! limits: the `bash` command, the restart marker, the `apply_patch` heredoc,
//! or the `str_replace_based_edit_tool` heredoc of the editor input. The
//! gateway never shows a hosted `apply_patch_call`.
//!
//! A call the loop could not run exits 1 with its reason and a [`NOT_RUN`]
//! line on stderr. The line tells it apart from a command that exited 1 with
//! the same stderr, which the upstream saw differently.

use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{
    CommandDetail, Detail, Field, Shown, command, command_input, field, heredoc, heredoc_text,
    render,
};
use crate::gateway::pipeline::server_tools::classify::RouterCall;
use crate::gateway::pipeline::server_tools::sandbox::calls::{CallKind, ShellAction};
use crate::gateway::pipeline::server_tools::sandbox::exec::{ExecOutcome, ExecStatus};
use crate::gateway::pipeline::server_tools::sandbox::registry::ClientProtocol;
use crate::gateway::pipeline::server_tools::sandbox::results;
use crate::gateway::pipeline::server_tools::sandbox::toolset::{
    EDITOR_TOOL, SHELL_TOOL, result_text,
};
use crate::gateway::pipeline::server_tools::toolset::{RenderedItem, ToolExecution};
use bitrouter_ai::types::{ProviderMetadata, ToolResultOutput};

/// The last stderr line of a call the loop could not run.
const NOT_RUN: &str = "[not run]";
/// The start of a rendered `shell_call` item id: OpenAI's shape and the
/// gateway marker.
const CALL_ITEM_PREFIX: &str = "sh_br";
/// The start of a rendered `shell_call_output` item id.
const OUTPUT_ITEM_PREFIX: &str = "sho_br";

/// A `shell` action.
fn action(commands: &[String], timeout_ms: Value, max_output_length: Value) -> Value {
    json!({
        "commands": commands,
        "timeout_ms": timeout_ms,
        "max_output_length": max_output_length,
    })
}

/// What a Responses client sees of an input of `kind`, from what a Messages
/// client sees of it (`shown`): one `shell` action. A `shell` call shows its
/// commands and limits, a missing limit as null; any other call shows its one
/// command, and an editor call the heredoc of its input as compact JSON.
pub(super) fn shown(kind: CallKind, input: Option<&Map<String, Value>>, shown: Shown) -> Shown {
    let commands: Vec<String> = shown
        .inputs
        .iter()
        .map(|input| match kind {
            CallKind::Editor => heredoc(EDITOR_TOOL, &input.to_string()),
            _ => command(input).unwrap_or_default().to_owned(),
        })
        .collect();
    match kind {
        CallKind::NativeShell | CallKind::FunctionShell => {
            let limit = |key: &str| {
                input
                    .and_then(|input| input.get(key))
                    .cloned()
                    .unwrap_or(Value::Null)
            };
            let (timeout_ms, max_output_length) = (limit("timeout_ms"), limit("max_output_length"));
            Shown {
                inputs: vec![action(
                    &commands,
                    timeout_ms.clone(),
                    max_output_length.clone(),
                )],
                fields: vec![
                    field(&["commands"], json!(commands)),
                    field(&["timeout_ms"], timeout_ms),
                    field(&["max_output_length"], max_output_length),
                ],
                ending: shown.ending,
            }
        }
        _ => Shown {
            inputs: vec![action(&commands, Value::Null, Value::Null)],
            ..shown
        },
    }
}

/// What a Responses client sees of an input the rendering cannot show, from
/// what a Messages client sees of it: the restart marker or an empty command.
pub(super) fn unshown(messages: &Value) -> Value {
    action(
        &[command(messages).unwrap_or_default().to_owned()],
        Value::Null,
        Value::Null,
    )
}

/// The input values that the rendered `shell` action of a call of `kind`
/// shows: the inverse of [`shown`]. `ending` is [`super::RenderedId::e`].
pub(in super::super) fn shown_fields(
    kind: CallKind,
    ending: Option<&str>,
    action: &Value,
) -> Option<Vec<Field>> {
    let commands = action
        .get("commands")?
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<&str>>>()?;
    let limit = |key: &str| action.get(key).cloned().unwrap_or(Value::Null);
    match (kind, commands.as_slice()) {
        (CallKind::NativeShell | CallKind::FunctionShell, _) => Some(vec![
            field(&["commands"], json!(commands)),
            field(&["timeout_ms"], limit("timeout_ms")),
            field(&["max_output_length"], limit("max_output_length")),
        ]),
        (CallKind::Editor, [command]) => {
            let input: Value = serde_json::from_str(heredoc_text(EDITOR_TOOL, command)?).ok()?;
            super::shown_fields(kind, ending, &[&input])
        }
        (_, [command]) => super::shown_fields(kind, ending, &[&command_input(command)]),
        _ => None,
    }
}

/// An id of a rendered item: `prefix`, then 128 bits of a digest of the
/// request id and the rendered call id. It is unique within a response
/// whenever the call ids are, which pairing a call with its output needs
/// anyway, and across responses because request ids are.
fn item_id(prefix: &str, request_id: &str, call_id: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(request_id.as_bytes());
    digest.update([0]);
    digest.update(call_id.as_bytes());
    let digest = digest.finalize();
    format!(
        "{prefix}{}",
        hex::encode(digest.get(..16).unwrap_or_default())
    )
}

fn openai(fields: Value) -> ProviderMetadata {
    ProviderMetadata::from([("openai".to_owned(), fields)])
}

/// How a Responses client sees `call`: one provider-executed `shell_call` in
/// the container `container_id`. `None` when `call` is not a sandbox call.
pub(in super::super) fn calls(
    call: &RouterCall,
    container_id: &str,
    request_id: &str,
) -> Option<Vec<RenderedItem>> {
    let (_, rendered) = render(call, ClientProtocol::Responses)?;
    Some(
        rendered
            .into_iter()
            .map(|rendered| RenderedItem::Call {
                name: SHELL_TOOL.to_owned(),
                arguments: rendered.input.to_string(),
                provider_metadata: openai(json!({
                    "type": "shell_call",
                    "item": {
                        "id": item_id(CALL_ITEM_PREFIX, request_id, &rendered.id),
                        "status": "completed",
                        "environment": {
                            "type": "container_reference",
                            "container_id": container_id,
                        },
                    },
                })),
                id: rendered.id,
            })
            .collect(),
    )
}

fn exited(code: i32, stdout: &str, stderr: &str) -> ExecOutcome {
    ExecOutcome {
        status: ExecStatus::Exited(code),
        stdout: stdout.to_owned(),
        stderr: stderr.to_owned(),
    }
}

/// What a Responses client sees of a call the loop could not run: it exited
/// 1 with `message` and a [`NOT_RUN`] line on stderr.
fn not_run(message: &str) -> ExecOutcome {
    if message.is_empty() {
        exited(1, "", NOT_RUN)
    } else {
        exited(1, "", &format!("{message}\n{NOT_RUN}"))
    }
}

/// The message of a call the loop could not run, when `outcome` is what
/// [`not_run`] showed for it. A command that really exited 1 with no stdout
/// and that last stderr line reads as one.
pub(in super::super) fn not_run_message(outcome: &ExecOutcome) -> Option<&str> {
    if outcome.status != ExecStatus::Exited(1) || !outcome.stdout.is_empty() {
        return None;
    }
    match outcome.stderr.strip_suffix(NOT_RUN)? {
        "" => Some(""),
        rest => rest.strip_suffix('\n'),
    }
}

/// The commands' outcomes a Responses client sees for a call whose result
/// carries `detail`: a patch or an editor command as one command that
/// printed its result, a restart as a command without output.
fn outcomes(detail: Option<&Detail>, output: &ToolResultOutput) -> Vec<ExecOutcome> {
    match detail {
        Some(Detail::Commands { commands }) => {
            commands.iter().map(CommandDetail::outcome).collect()
        }
        Some(Detail::Restart) => vec![exited(0, "", "")],
        Some(Detail::Patch {
            exit_code,
            stdout,
            stderr,
        }) => vec![exited(*exit_code, stdout, stderr)],
        Some(Detail::View { .. } | Detail::Create { .. } | Detail::Edit { .. }) => {
            vec![exited(0, &result_text(output), "")]
        }
        Some(Detail::EditError { error_message, .. }) => vec![exited(1, "", error_message)],
        Some(Detail::Failed { message }) => vec![not_run(message)],
        None => vec![not_run(&result_text(output))],
    }
}

/// How a Responses client sees the result of `call`: one `completed`
/// `shell_call_output`, which echoes a `shell` call's `max_output_length`
/// when it set one.
pub(in super::super) fn results(
    call: &RouterCall,
    execution: &ToolExecution,
    request_id: &str,
) -> Vec<RenderedItem> {
    let Some((kind, rendered)) = render(call, ClientProtocol::Responses) else {
        return Vec::new();
    };
    let detail = execution
        .detail
        .as_ref()
        .and_then(|detail| Detail::deserialize(detail).ok());
    let output: Vec<Value> = outcomes(detail.as_ref(), &execution.output)
        .iter()
        .map(results::command_json)
        .collect();
    let max_output_length = match kind {
        CallKind::NativeShell | CallKind::FunctionShell => {
            ShellAction::max_output_length_of(&call.arguments)
        }
        _ => None,
    };
    rendered
        .into_iter()
        .map(|rendered| {
            let mut item = json!({
                "id": item_id(OUTPUT_ITEM_PREFIX, request_id, &rendered.id),
                "status": "completed",
            });
            if let Some(length) = max_output_length {
                item["max_output_length"] = json!(length);
            }
            RenderedItem::Result {
                call_id: rendered.id,
                tool_name: Some(SHELL_TOOL.to_owned()),
                output: ToolResultOutput::Json {
                    value: Value::Array(output.clone()),
                },
                provider_metadata: openai(json!({"type": "shell_call_output", "item": item})),
            }
        })
        .collect()
}

/// The commands' outcomes in the `output` of a replayed `shell_call_output`.
pub(in super::super) fn output_outcomes(output: &Value) -> Option<Vec<ExecOutcome>> {
    Vec::<CommandDetail>::deserialize(output)
        .ok()
        .map(|commands| commands.iter().map(CommandDetail::outcome).collect())
}

#[cfg(test)]
mod tests;
