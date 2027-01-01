//! Sandbox calls: what an upstream dialect call asks for, and running it in
//! a sandbox.
//!
//! See "Execution semantics" in
//! `specs/behavior/gateway/hosted-sandbox-tools.md`. A call's dialect is its
//! name and, for OpenAI's native items, its item kind. `shell` commands run
//! concurrently, each in a fresh shell; `bash` commands run in the container's
//! persistent session; edits and patches run through the sandbox's file
//! operations. [`super::results`] shapes each outcome for the upstream.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use super::audit::{CallAudit, Operation};
use super::driver::SandboxError;
use super::edit::{self, EditCommand, EditError, resolve};
use super::exec::{ExecOutcome, ExecRequest, Sandbox, later};
use super::patch::apply_patch;
use super::results;
use super::toolset::{APPLY_PATCH_TOOL, BASH_TOOL, EDITOR_TOOL, SHELL_TOOL, openai_type};
use crate::config::server_tools::sandbox::SandboxSettings;
use crate::gateway::pipeline::server_tools::classify::RouterCall;
use crate::gateway::pipeline::server_tools::toolset::ToolExecution;

/// The dialect of an upstream sandbox call. Rendered call ids record it in
/// snake case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CallKind {
    /// OpenAI's native `shell_call`.
    NativeShell,
    /// The function `shell`.
    FunctionShell,
    /// OpenAI's native `apply_patch_call`.
    NativeApplyPatch,
    /// The function `apply_patch`.
    FunctionApplyPatch,
    /// Anthropic's native or the function `bash`.
    Bash,
    /// Anthropic's native or the function `str_replace_based_edit_tool`.
    Editor,
}

impl CallKind {
    /// The dialect of `call`, if it is a sandbox call.
    pub(super) fn of(call: &RouterCall) -> Option<Self> {
        Some(
            match (call.name.as_str(), openai_type(&call.provider_metadata)) {
                (SHELL_TOOL, Some("shell_call")) => Self::NativeShell,
                (APPLY_PATCH_TOOL, Some("apply_patch_call")) => Self::NativeApplyPatch,
                (SHELL_TOOL, _) => Self::FunctionShell,
                (APPLY_PATCH_TOOL, _) => Self::FunctionApplyPatch,
                (BASH_TOOL, _) => Self::Bash,
                (EDITOR_TOOL, _) => Self::Editor,
                _ => return None,
            },
        )
    }

    /// Whether a call of this kind runs alone, after the calls before it and
    /// before the calls after it: edits keep their order relative to the
    /// commands around them.
    pub(super) fn exclusive(self) -> bool {
        matches!(
            self,
            Self::NativeApplyPatch | Self::FunctionApplyPatch | Self::Editor
        )
    }

    /// The tool name of a call of this kind.
    pub(super) fn tool(self) -> &'static str {
        match self {
            Self::NativeShell | Self::FunctionShell => SHELL_TOOL,
            Self::NativeApplyPatch | Self::FunctionApplyPatch => APPLY_PATCH_TOOL,
            Self::Bash => BASH_TOOL,
            Self::Editor => EDITOR_TOOL,
        }
    }
}

/// OpenAI's `shell` call `action`, also the function `shell` input.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct ShellAction {
    /// The commands, run concurrently.
    pub(super) commands: Vec<String>,
    /// Each command's timeout; `None` uses the configured default.
    #[serde(default)]
    pub(super) timeout_ms: Option<u64>,
    /// Characters kept of each stream; `None` uses the configured cap.
    #[serde(default)]
    pub(super) max_output_length: Option<u64>,
}

impl ShellAction {
    /// The `max_output_length` of a `shell` call, if its input parses.
    pub(super) fn max_output_length_of(arguments: &str) -> Option<u64> {
        serde_json::from_str::<Self>(arguments)
            .ok()
            .and_then(|action| action.max_output_length)
    }
}

/// Anthropic's `bash` input.
#[derive(Debug, Deserialize)]
struct BashInput {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    restart: Option<bool>,
}

/// OpenAI's `apply_patch_call` payload.
#[derive(Debug, Deserialize)]
struct NativePatch {
    operation: PatchOperation,
}

/// One file operation of an `apply_patch_call`. A `diff` is the body of a V4A
/// file section: `+` lines for a new file, `@@` hunks for an update.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type")]
pub(super) enum PatchOperation {
    /// `create_file`: create a file with the diff's `+` lines.
    #[serde(rename = "create_file")]
    Create {
        /// The file.
        path: String,
        /// Its contents as V4A `+` lines.
        diff: String,
    },
    /// `update_file`: apply the diff's hunks to a file.
    #[serde(rename = "update_file")]
    Update {
        /// The file.
        path: String,
        /// V4A hunks.
        diff: String,
    },
    /// `delete_file`: delete a file.
    #[serde(rename = "delete_file")]
    Delete {
        /// The file.
        path: String,
    },
}

/// Each `apply_patch_call` operation `type` with its V4A file section.
pub(super) const PATCH_SECTIONS: [(&str, &str); 3] = [
    ("create_file", "Add File"),
    ("update_file", "Update File"),
    ("delete_file", "Delete File"),
];

/// A diff without its final line ending, and that ending: `\r\n`, `\n` or
/// nothing.
pub(super) fn split_diff(diff: &str) -> (&str, &str) {
    for ending in ["\r\n", "\n"] {
        if let Some(body) = diff.strip_suffix(ending) {
            return (body, ending);
        }
    }
    (diff, "")
}

impl PatchOperation {
    /// The operation of an `apply_patch_call`'s `arguments`.
    pub(super) fn of_native(arguments: &str) -> Result<Self, String> {
        Ok(parse_json::<NativePatch>(arguments)?.operation)
    }

    /// The operation's `type`, path and diff.
    pub(super) fn parts(&self) -> (&'static str, &str, Option<&str>) {
        match self {
            Self::Create { path, diff } => ("create_file", path, Some(diff)),
            Self::Update { path, diff } => ("update_file", path, Some(diff)),
            Self::Delete { path } => ("delete_file", path, None),
        }
    }

    /// The operation as a whole V4A patch. A path spanning lines would
    /// smuggle in other sections, so it is refused.
    pub(super) fn to_v4a(&self) -> Result<String, String> {
        let (kind, path, diff) = self.parts();
        let section = PATCH_SECTIONS
            .iter()
            .find_map(|(operation, section)| (*operation == kind).then_some(*section))
            .ok_or_else(|| format!("unknown operation {kind}"))?;
        if path.trim().is_empty() || path.contains(['\n', '\r']) {
            return Err(format!("invalid path {path:?}"));
        }
        let mut patch = format!("*** Begin Patch\n*** {section}: {path}\n");
        if let Some(diff) = diff {
            let (body, _) = split_diff(diff);
            if !body.is_empty() {
                patch.push_str(body);
                patch.push('\n');
            }
        }
        patch.push_str("*** End Patch\n");
        Ok(patch)
    }
}

/// The function `apply_patch` input.
#[derive(Debug, Deserialize)]
struct FunctionPatch {
    input: String,
}

/// What a `bash` call asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Bash {
    /// Run a command in the persistent session.
    Command(String),
    /// Replace the session.
    Restart,
}

/// A parsed sandbox call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SandboxCall {
    /// `shell`: commands run concurrently, each in a fresh shell.
    Shell {
        /// The commands and their limits.
        action: ShellAction,
        /// Whether the call is a native `shell_call`.
        native: bool,
    },
    /// `apply_patch`: a V4A patch.
    ApplyPatch {
        /// The whole patch.
        patch: String,
        /// Whether the call is a native `apply_patch_call`.
        native: bool,
    },
    /// `bash`.
    Bash(Bash),
    /// `str_replace_based_edit_tool`. An input that does not parse is an
    /// `invalid_tool_input` failure reported to the model.
    Edit(Result<EditCommand, EditError>),
}

impl SandboxCall {
    /// Parse the `arguments` of a call of `kind`. An error describes an
    /// input the call cannot run with.
    pub(super) fn parse(kind: CallKind, arguments: &str) -> Result<Self, String> {
        Ok(match kind {
            CallKind::NativeShell | CallKind::FunctionShell => {
                let action: ShellAction = parse_json(arguments)?;
                if action.commands.is_empty() {
                    return Err("`commands` must not be empty".to_owned());
                }
                // A zero timeout would kill every command before it runs;
                // null asks for the default.
                if action.timeout_ms == Some(0) {
                    return Err("`timeout_ms` must be positive or null".to_owned());
                }
                Self::Shell {
                    action,
                    native: kind == CallKind::NativeShell,
                }
            }
            CallKind::NativeApplyPatch => Self::ApplyPatch {
                patch: PatchOperation::of_native(arguments)?.to_v4a()?,
                native: true,
            },
            CallKind::FunctionApplyPatch => Self::ApplyPatch {
                patch: parse_json::<FunctionPatch>(arguments)?.input,
                native: false,
            },
            CallKind::Bash => {
                let input: BashInput = parse_json(arguments)?;
                match (input.restart, input.command) {
                    (Some(true), _) => Self::Bash(Bash::Restart),
                    (_, Some(command)) => Self::Bash(Bash::Command(command)),
                    _ => return Err("`command` is required unless `restart` is true".to_owned()),
                }
            }
            CallKind::Editor => Self::Edit(
                serde_json::from_str(arguments)
                    .map_err(|error| EditError::invalid(error.to_string()))
                    .and_then(|input| EditCommand::from_input(&input)),
            ),
        })
    }

    /// Run the call in `sandbox`, where relative paths and new shells start
    /// in `cwd`. Output files are named after `call_id`, with the command
    /// index for `shell` commands. Its commands stop at `deadline` (see
    /// [`CallLimits::deadline`]), and so does its wait for one of the
    /// gateway's slots to edit a file's text (see [`Sandbox::edit_slots`]).
    /// Each operation the call runs in the sandbox is recorded in `audit`.
    pub(super) async fn run(
        &self,
        sandbox: &Sandbox,
        call_id: &str,
        cwd: &str,
        limits: &CallLimits,
        deadline: Instant,
        audit: &CallAudit<'_>,
    ) -> Result<ToolExecution, SandboxError> {
        match self {
            Self::Shell { action, native } => {
                let outcomes =
                    run_commands(sandbox, call_id, cwd, action, limits, deadline, audit).await?;
                Ok(if *native {
                    results::native_shell(&outcomes, action.max_output_length)
                } else {
                    results::function_shell(&outcomes)
                })
            }
            Self::ApplyPatch { patch, native } => {
                let running = audit.start(Operation::ApplyPatch(patch));
                let gate = sandbox.edit_slots().until(deadline);
                let outcome = apply_patch(sandbox, cwd, patch, gate).await;
                running.patch(&outcome);
                let outcome = outcome?;
                Ok(if *native {
                    results::native_apply_patch(&outcome)
                } else {
                    results::function_apply_patch(&outcome)
                })
            }
            Self::Bash(Bash::Command(command)) => {
                let request = ExecRequest {
                    name: call_id,
                    command,
                    cwd,
                    timeout: limits.default_timeout,
                    deadline,
                    output_cap: limits.output_cap,
                };
                let running = audit.start(Operation::Bash(command));
                let executed = sandbox.session_exec(&request).await;
                running.command(&executed);
                Ok(results::bash(&executed?.outcome))
            }
            Self::Bash(Bash::Restart) => {
                let running = audit.start(Operation::BashRestart);
                let restarted = sandbox.restart_session().await;
                running.restart(&restarted);
                restarted?;
                Ok(results::bash_restart())
            }
            Self::Edit(Ok(command)) => {
                let running = audit.start(Operation::Editor(command));
                let gate = sandbox.edit_slots().until(deadline);
                match edit::run(sandbox, cwd, command, limits.output_cap, gate).await {
                    Ok(outcome) => {
                        let execution = results::editor(&resolve(cwd, command.path()), &outcome);
                        running.edit(&outcome, &execution);
                        Ok(execution)
                    }
                    Err(error) => {
                        running.error(&error);
                        Err(error)
                    }
                }
            }
            Self::Edit(Err(error)) => Ok(results::editor_error(error)),
        }
    }
}

fn parse_json<T: serde::de::DeserializeOwned>(arguments: &str) -> Result<T, String> {
    serde_json::from_str(arguments).map_err(|error| error.to_string())
}

/// Run the commands of a `shell` call concurrently, each with its own
/// outcome and its own audit record. A command without a command slot by
/// `deadline` does not start and one still running then is killed, so the
/// call reports every outcome before the loop's limit for it.
async fn run_commands(
    sandbox: &Sandbox,
    call_id: &str,
    cwd: &str,
    action: &ShellAction,
    limits: &CallLimits,
    deadline: Instant,
    audit: &CallAudit<'_>,
) -> Result<Vec<ExecOutcome>, SandboxError> {
    let timeout = limits.shell_timeout(action.timeout_ms);
    let output_cap = limits.output_cap(action.max_output_length);
    let names: Vec<String> = (0..action.commands.len())
        .map(|index| format!("{call_id}-{index}"))
        .collect();
    let requests: Vec<ExecRequest<'_>> = action
        .commands
        .iter()
        .zip(&names)
        .map(|(command, name)| ExecRequest {
            name,
            command,
            cwd,
            timeout,
            deadline,
            output_cap,
        })
        .collect();
    let runs = requests
        .iter()
        .enumerate()
        .map(|(index, request)| async move {
            let running = audit.start(Operation::Shell {
                index,
                command: request.command,
            });
            let executed = sandbox.exec(request).await;
            running.command(&executed);
            executed.map(|executed| executed.outcome)
        });
    futures::future::join_all(runs).await.into_iter().collect()
}

/// How much longer than the longest command timeout the loop lets a call
/// take: room to wait for a command slot or the persistent session, and to
/// kill a timed-out command and read its output.
const CALL_TIMEOUT_MARGIN: Duration = Duration::from_secs(60);
/// How long before the loop's limit for a call its commands stop: room to
/// kill the commands still running and read their output.
const WIND_DOWN: Duration = Duration::from_secs(30);

/// The configured command limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CallLimits {
    /// A command's timeout when the call sets none.
    pub(super) default_timeout: Duration,
    /// The longest timeout a call may set.
    pub(super) max_timeout: Duration,
    /// Characters kept of each stream when the call sets no limit.
    pub(super) output_cap: usize,
}

impl CallLimits {
    pub(super) fn new(settings: &SandboxSettings) -> Self {
        Self {
            default_timeout: Duration::from_secs(settings.command_timeout_secs),
            max_timeout: Duration::from_secs(settings.command_timeout_max_secs),
            output_cap: usize::try_from(settings.output_cap).unwrap_or(usize::MAX),
        }
    }

    /// The loop's limit for one call: the longest command timeout and
    /// [`CALL_TIMEOUT_MARGIN`].
    pub(super) fn call_timeout(&self) -> Duration {
        self.max_timeout.saturating_add(CALL_TIMEOUT_MARGIN)
    }

    /// When the commands of a call that started at `start` stop:
    /// [`WIND_DOWN`] before the loop's limit for the call. A command still
    /// waiting for a command slot or the session then does not start, and
    /// one still running is killed.
    pub(super) fn deadline(&self, start: Instant) -> Instant {
        later(start, self.call_timeout().saturating_sub(WIND_DOWN))
    }

    /// A `shell` command's timeout: the call's `timeout_ms` capped by the
    /// maximum, or the default when the call sets none.
    fn shell_timeout(&self, timeout_ms: Option<u64>) -> Duration {
        timeout_ms.map_or(self.default_timeout, |millis| {
            Duration::from_millis(millis).min(self.max_timeout)
        })
    }

    /// Characters kept of each stream: the call's `max_output_length`, or
    /// the configured cap.
    fn output_cap(&self, max_output_length: Option<u64>) -> usize {
        max_output_length.map_or(self.output_cap, |length| {
            usize::try_from(length).unwrap_or(usize::MAX)
        })
    }
}

#[cfg(test)]
mod tests;
