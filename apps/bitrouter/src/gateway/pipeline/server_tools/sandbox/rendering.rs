//! How emulated sandbox calls look to the client.
//!
//! See "Rendering" and "Reversible rendering" in
//! `specs/behavior/gateway/hosted-sandbox-tools.md`. For a Messages client,
//! each upstream call becomes hosted `server_tool_use` blocks, each answered
//! by a result block: `text_editor_code_execution` for an editor call, and
//! otherwise `bash_code_execution`, one for each command of a `shell` call. A
//! patch shows as the `apply_patch` heredoc and a `bash` restart as
//! [`RESTART_MARKER`]. A Responses client sees one hosted `shell_call` for
//! each upstream call instead (see [`responses`]).
//!
//! Every rendered call id is self-contained (see [`RenderedId`]). With the
//! inputs and results the client saw, it carries everything
//! [`super::history`] needs to rebuild the upstream call and result, so
//! nothing is stored. [`ResultContent`] is the shape of every Messages result
//! block in both directions, and each forward step here sits next to its
//! inverse.

pub(super) mod responses;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::calls::{CallKind, PATCH_SECTIONS, PatchOperation, split_diff};
use super::exec::{ExecOutcome, ExecStatus};
use super::registry::ClientProtocol;
use super::toolset::{APPLY_PATCH_TOOL, EDITOR_TOOL, result_text};
use crate::gateway::pipeline::server_tools::classify::RouterCall;
use crate::gateway::pipeline::server_tools::toolset::{RenderedItem, ToolExecution};
use bitrouter_ai::types::{ProviderMetadata, ToolResultOutput};

/// The rendering version. Changing a rendering or a result format changes it.
const VERSION: &str = "1";

/// The start of a call id rendered for a client of `protocol`: the vendor's
/// call id shape and the gateway marker. The rendering version and `_`
/// follow it.
fn id_marker(protocol: ClientProtocol) -> &'static str {
    match protocol {
        ClientProtocol::Messages => "srvtoolu_br",
        ClientProtocol::Responses => "call_br",
    }
}

/// The client protocol a call id was rendered for, when it has the shape of
/// a gateway-rendered id, whatever its version. Neither shape collides with
/// a vendor id: Anthropic's server tool ids continue `srvtoolu_01`, and an
/// OpenAI call id has no `_` after `call_`.
pub(super) fn rendered_for(id: &str) -> Option<ClientProtocol> {
    if id.starts_with(id_marker(ClientProtocol::Messages)) {
        return Some(ClientProtocol::Messages);
    }
    let (version, _) = id
        .strip_prefix(id_marker(ClientProtocol::Responses))?
        .split_once('_')?;
    (!version.is_empty() && version.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(ClientProtocol::Responses)
}

/// The hosted command tool.
pub(super) const BASH_CODE_EXECUTION: &str = "bash_code_execution";
/// The hosted editor tool.
pub(super) const TEXT_EDITOR_CODE_EXECUTION: &str = "text_editor_code_execution";
/// The command shown for a `bash` restart.
pub(super) const RESTART_MARKER: &str = "# bitrouter: restart the bash session";
/// The last stderr line of a timed-out command.
const TIMEOUT_NOTE: &str = "[timed out]";
/// The `return_code` of a timed-out command, as `timeout(1)` reports one.
const TIMEOUT_RETURN_CODE: i64 = 124;
/// The error code of a call the loop could not run.
pub(super) const UNAVAILABLE: &str = "unavailable";

/// What a rendered call id carries: compact JSON, base64url-encoded without
/// padding after `srvtoolu_br1_` (Messages) or `call_br1_` (Responses). A
/// field the rendering does not need is left out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RenderedId {
    /// The upstream call id.
    pub(super) c: String,
    /// The upstream call's dialect.
    pub(super) k: CallKind,
    /// The command index, for a `shell` call with several commands.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(super) i: usize,
    /// The number of commands of a `shell` call with several.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub(super) n: usize,
    /// The raw arguments, when the rendering cannot show the input: a
    /// restart, or an input the call could not run with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) a: Option<String>,
    /// The input with every value the rendering shows replaced by null in
    /// place, when the shown values alone, in their usual order, do not
    /// rebuild it. A shown value the input lacks stays absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) x: Option<Value>,
    /// The line ending a heredoc dropped, when it is not `\n`: from the
    /// patch of a function `apply_patch`, or from the diff of an
    /// `apply_patch_call`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) e: Option<String>,
    /// The upstream call's provider metadata, without an OpenAI item `id`.
    #[serde(default, skip_serializing_if = "ProviderMetadata::is_empty")]
    pub(super) m: ProviderMetadata,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

fn is_one(value: &usize) -> bool {
    *value == 1
}

fn one() -> usize {
    1
}

impl RenderedId {
    /// The id as a client of `protocol` sees it.
    pub(super) fn encode(&self, protocol: ClientProtocol) -> String {
        // A struct of strings, numbers and JSON values always serializes.
        let json = serde_json::to_vec(self).unwrap_or_default();
        format!(
            "{}{VERSION}_{}",
            id_marker(protocol),
            URL_SAFE_NO_PAD.encode(json)
        )
    }

    /// Decode an id rendered for a client of `protocol`. The error says why
    /// it cannot be inverted.
    pub(super) fn decode(id: &str, protocol: ClientProtocol) -> Result<Self, String> {
        let (version, payload) = id
            .strip_prefix(id_marker(protocol))
            .and_then(|rest| rest.split_once('_'))
            .ok_or_else(|| format!("{id:?} is not a gateway-rendered id"))?;
        if version != VERSION {
            return Err(format!("unknown rendering version {version:?}"));
        }
        let json = URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|error| format!("a rendered id does not decode: {error}"))?;
        let decoded: Self = serde_json::from_slice(&json)
            .map_err(|error| format!("a rendered id does not decode: {error}"))?;
        if decoded.c.is_empty() || decoded.n == 0 || decoded.i >= decoded.n {
            return Err("a rendered id names no command of its call".to_owned());
        }
        Ok(decoded)
    }

    /// The id with its command index cleared: what every rendered call of one
    /// upstream call shares.
    pub(super) fn call(&self) -> Self {
        Self {
            i: 0,
            ..self.clone()
        }
    }
}

/// The `content` of a rendered result block, as the hosted tools return it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub(super) enum ResultContent {
    /// A command's outcome.
    #[serde(rename = "bash_code_execution_result")]
    Command {
        stdout: String,
        stderr: String,
        return_code: i64,
        /// Output files. The gateway returns none.
        #[serde(default)]
        content: Vec<Value>,
    },
    /// A `view`.
    #[serde(rename = "text_editor_code_execution_view_result")]
    View {
        file_type: String,
        content: String,
        num_lines: u64,
        start_line: u64,
        total_lines: u64,
    },
    /// A `create`.
    #[serde(rename = "text_editor_code_execution_create_result")]
    Create { is_file_update: bool },
    /// A `str_replace` or `insert`: one unified diff hunk.
    #[serde(rename = "text_editor_code_execution_str_replace_result")]
    Edit {
        old_start: u64,
        old_lines: u64,
        new_start: u64,
        new_lines: u64,
        lines: Vec<String>,
    },
    /// A command call that failed.
    #[serde(rename = "bash_code_execution_tool_result_error")]
    CommandError {
        error_code: String,
        error_message: String,
    },
    /// An editor call that failed.
    #[serde(rename = "text_editor_code_execution_tool_result_error")]
    EditorError {
        error_code: String,
        error_message: String,
    },
}

impl ResultContent {
    /// The failure of a call rendered as `tool`.
    fn error(tool: &str, code: &str, message: &str) -> Self {
        let (error_code, error_message) = (code.to_owned(), message.to_owned());
        if tool == TEXT_EDITOR_CODE_EXECUTION {
            Self::EditorError {
                error_code,
                error_message,
            }
        } else {
            Self::CommandError {
                error_code,
                error_message,
            }
        }
    }
}

/// A command's outcome as a result block. `bash_code_execution` has no
/// timeout outcome, so a timed-out command reports [`TIMEOUT_RETURN_CODE`]
/// and its stderr ends with a [`TIMEOUT_NOTE`] line.
pub(super) fn command_content(outcome: &ExecOutcome) -> ResultContent {
    let (stderr, return_code) = match outcome.status {
        ExecStatus::Exited(code) => (outcome.stderr.clone(), i64::from(code)),
        ExecStatus::TimedOut if outcome.stderr.is_empty() => {
            (TIMEOUT_NOTE.to_owned(), TIMEOUT_RETURN_CODE)
        }
        ExecStatus::TimedOut => (
            format!("{}\n{TIMEOUT_NOTE}", outcome.stderr),
            TIMEOUT_RETURN_CODE,
        ),
    };
    ResultContent::Command {
        stdout: outcome.stdout.clone(),
        stderr,
        return_code,
        content: Vec::new(),
    }
}

/// The outcome [`command_content`] rendered. A command that exited 124 with
/// the note as its last stderr line reads as timed out.
pub(super) fn command_outcome(stdout: &str, stderr: &str, return_code: i64) -> Option<ExecOutcome> {
    if return_code == TIMEOUT_RETURN_CODE {
        let partial = if stderr == TIMEOUT_NOTE {
            Some("")
        } else {
            stderr
                .strip_suffix(TIMEOUT_NOTE)
                .and_then(|rest| rest.strip_suffix('\n'))
                .filter(|rest| !rest.is_empty())
        };
        if let Some(partial) = partial {
            return Some(ExecOutcome {
                status: ExecStatus::TimedOut,
                stdout: stdout.to_owned(),
                stderr: partial.to_owned(),
            });
        }
    }
    Some(ExecOutcome {
        status: ExecStatus::Exited(i32::try_from(return_code).ok()?),
        stdout: stdout.to_owned(),
        stderr: stderr.to_owned(),
    })
}

/// One input value a rendering shows, by its path in the input object.
pub(super) type Field = (Vec<String>, Value);

fn field(path: &[&str], value: Value) -> Field {
    (path.iter().map(|key| (*key).to_owned()).collect(), value)
}

/// Set the value at `path`, creating objects on the way. An existing key
/// keeps its place.
fn set(mut node: &mut Value, path: &[String], value: Value) {
    for key in path {
        if !node.is_object() {
            *node = Value::Object(Map::new());
        }
        match node {
            Value::Object(object) => node = object.entry(key.as_str()).or_insert(Value::Null),
            _ => return,
        }
    }
    *node = value;
}

/// Replace the value at `path` when there is one. An absent value stays
/// absent.
fn replace(mut node: &mut Value, path: &[String], value: Value) {
    for key in path {
        match node.get_mut(key.as_str()) {
            Some(next) => node = next,
            None => return,
        }
    }
    *node = value;
}

/// The input object holding exactly `fields`, in order.
fn build(fields: &[Field]) -> Value {
    let mut input = Value::Object(Map::new());
    for (path, value) in fields {
        set(&mut input, path, value.clone());
    }
    input
}

/// What [`RenderedId::x`] carries for `input`: nothing when [`build`]
/// rebuilds it with the same key order, otherwise the input with the shown
/// values it has nulled in place. Values compare without regard to key
/// order, so the serialized forms are compared.
fn residual(input: &Value, fields: &[Field]) -> Option<Value> {
    if serde_json::to_string(&build(fields)).ok() == serde_json::to_string(input).ok() {
        return None;
    }
    let mut residual = input.clone();
    for (path, _) in fields {
        replace(&mut residual, path, Value::Null);
    }
    Some(residual)
}

/// The input that [`residual`] reduced to `residual`, from the shown values.
/// A shown value the input lacked, such as the default limits a Responses
/// client sees, stays out.
pub(super) fn restore(residual: Option<&Value>, fields: &[Field]) -> Value {
    match residual {
        Some(residual) => {
            let mut input = residual.clone();
            for (path, value) in fields {
                replace(&mut input, path, value.clone());
            }
            input
        }
        None => build(fields),
    }
}

/// The command that feeds `text` to `program` as a quoted heredoc.
pub(super) fn heredoc(program: &str, text: &str) -> String {
    format!("{program} <<'EOF'\n{text}\nEOF")
}

/// The text of a [`heredoc`] command of `program`.
fn heredoc_text<'a>(program: &str, command: &'a str) -> Option<&'a str> {
    command
        .strip_prefix(program)?
        .strip_prefix(" <<'EOF'\n")?
        .strip_suffix("\nEOF")
}

/// The `type`, path and diff body of a one-operation patch that
/// [`PatchOperation::to_v4a`] wrote, without its final newline.
fn parse_operation(v4a: &str) -> Option<(&'static str, &str, &str)> {
    let (header, rest) = v4a
        .strip_prefix("*** Begin Patch\n*** ")?
        .split_once('\n')?;
    let (section, path) = header.split_once(": ")?;
    let operation = PATCH_SECTIONS
        .iter()
        .find_map(|(operation, name)| (*name == section).then_some(*operation))?;
    let body = if rest == "*** End Patch" {
        ""
    } else {
        rest.strip_suffix("\n*** End Patch")?
    };
    Some((operation, path, body))
}

fn command_input(command: &str) -> Value {
    json!({ "command": command })
}

/// The `command` of a rendered call input.
fn command(input: &Value) -> Option<&str> {
    input.get("command").and_then(Value::as_str)
}

/// What a Messages client sees of an input that renders.
struct Shown {
    /// The input of each rendered call.
    inputs: Vec<Value>,
    /// The input values they show.
    fields: Vec<Field>,
    /// See [`RenderedId::e`].
    ending: Option<String>,
}

impl Shown {
    fn command(command: &str, fields: Vec<Field>, ending: Option<String>) -> Self {
        Self {
            inputs: vec![command_input(command)],
            fields,
            ending,
        }
    }
}

/// The client tool a call of `kind` renders as.
pub(super) fn rendered_tool(kind: CallKind) -> &'static str {
    match kind {
        CallKind::Editor => TEXT_EDITOR_CODE_EXECUTION,
        _ => BASH_CODE_EXECUTION,
    }
}

/// Whether a `bash` input asks for a restart, which wins over a command.
fn restart(input: Option<&Map<String, Value>>) -> bool {
    input.and_then(|input| input.get("restart")) == Some(&Value::Bool(true))
}

/// How a Messages client sees an input of `kind`, or `None` when the
/// rendering cannot show it.
fn show(kind: CallKind, arguments: &str, input: Option<&Map<String, Value>>) -> Option<Shown> {
    match kind {
        CallKind::Bash => {
            let command = input?.get("command")?.as_str()?;
            (!restart(input))
                .then(|| Shown::command(command, vec![field(&["command"], command.into())], None))
        }
        CallKind::NativeShell | CallKind::FunctionShell => {
            let commands = input?
                .get("commands")?
                .as_array()?
                .iter()
                .map(|command| command.as_str().map(str::to_owned))
                .collect::<Option<Vec<String>>>()?;
            (!commands.is_empty()).then(|| Shown {
                inputs: commands
                    .iter()
                    .map(|command| command_input(command))
                    .collect(),
                fields: vec![field(&["commands"], json!(commands))],
                ending: None,
            })
        }
        CallKind::NativeApplyPatch => {
            let operation = PatchOperation::of_native(arguments).ok()?;
            let v4a = operation.to_v4a().ok()?;
            let (kind, path, diff) = operation.parts();
            let mut fields = vec![
                field(&["operation", "type"], kind.into()),
                field(&["operation", "path"], path.into()),
            ];
            let mut ending = None;
            if let Some(diff) = diff {
                fields.push(field(&["operation", "diff"], diff.into()));
                let (_, stripped) = split_diff(diff);
                ending = (stripped != "\n").then(|| stripped.to_owned());
            }
            let body = v4a.strip_suffix('\n').unwrap_or(&v4a);
            Some(Shown::command(
                &heredoc(APPLY_PATCH_TOOL, body),
                fields,
                ending,
            ))
        }
        CallKind::FunctionApplyPatch => {
            let patch = input?.get("input")?.as_str()?;
            let (body, ending) = match patch.strip_suffix('\n') {
                Some(body) => (body, None),
                None => (patch, Some(String::new())),
            };
            Some(Shown::command(
                &heredoc(APPLY_PATCH_TOOL, body),
                vec![field(&["input"], patch.into())],
                ending,
            ))
        }
        CallKind::Editor => {
            let input = input?;
            Some(Shown {
                inputs: vec![Value::Object(input.clone())],
                fields: input
                    .iter()
                    .map(|(key, value)| (vec![key.clone()], value.clone()))
                    .collect(),
                ending: None,
            })
        }
    }
}

/// The input values that the rendered Messages call `inputs` of `kind`
/// show: the inverse of [`show`]. `ending` is [`RenderedId::e`].
pub(super) fn shown_fields(
    kind: CallKind,
    ending: Option<&str>,
    inputs: &[&Value],
) -> Option<Vec<Field>> {
    let ending = ending.unwrap_or("\n");
    match (kind, inputs) {
        (CallKind::Bash, [input]) => Some(vec![field(&["command"], command(input)?.into())]),
        (CallKind::NativeShell | CallKind::FunctionShell, _) => {
            let commands = inputs
                .iter()
                .map(|input| command(input).map(Value::from))
                .collect::<Option<Vec<Value>>>()?;
            Some(vec![field(&["commands"], Value::Array(commands))])
        }
        (CallKind::NativeApplyPatch, [input]) => {
            let (operation, path, body) =
                parse_operation(heredoc_text(APPLY_PATCH_TOOL, command(input)?)?)?;
            let mut fields = vec![
                field(&["operation", "type"], operation.into()),
                field(&["operation", "path"], path.into()),
            ];
            match operation {
                "delete_file" if body.is_empty() => {}
                "delete_file" => return None,
                _ => fields.push(field(
                    &["operation", "diff"],
                    format!("{body}{ending}").into(),
                )),
            }
            Some(fields)
        }
        (CallKind::FunctionApplyPatch, [input]) => {
            let body = heredoc_text(APPLY_PATCH_TOOL, command(input)?)?;
            Some(vec![field(&["input"], format!("{body}{ending}").into())])
        }
        (CallKind::Editor, [input]) => Some(
            input
                .as_object()?
                .iter()
                .map(|(key, value)| (vec![key.clone()], value.clone()))
                .collect(),
        ),
        _ => None,
    }
}

/// The input a Messages client sees for a call whose input the rendering
/// cannot show.
fn unshown(kind: CallKind, input: Option<&Map<String, Value>>) -> Value {
    match kind {
        CallKind::Editor => json!({}),
        CallKind::Bash if restart(input) => command_input(RESTART_MARKER),
        _ => command_input(""),
    }
}

/// One rendered call.
struct Rendered {
    id: String,
    input: Value,
}

/// The dialect of `call` and its calls rendered for a client of `protocol`,
/// or `None` when it is not a sandbox call.
fn render(call: &RouterCall, protocol: ClientProtocol) -> Option<(CallKind, Vec<Rendered>)> {
    let kind = CallKind::of(call)?;
    let input = serde_json::from_str::<Value>(&call.arguments)
        .ok()
        .filter(Value::is_object);
    let object = input.as_ref().and_then(Value::as_object);
    let shown = show(kind, &call.arguments, object).map(|shown| match protocol {
        ClientProtocol::Messages => shown,
        ClientProtocol::Responses => responses::shown(kind, object, shown),
    });
    let (inputs, raw, residual, ending) = match (shown, &input) {
        (Some(shown), Some(input)) => (
            shown.inputs,
            None,
            residual(input, &shown.fields),
            shown.ending,
        ),
        _ => {
            let unshown = unshown(kind, object);
            let input = match protocol {
                ClientProtocol::Messages => unshown,
                ClientProtocol::Responses => responses::unshown(&unshown),
            };
            (vec![input], Some(call.arguments.clone()), None, None)
        }
    };
    let mut m = call.provider_metadata.clone();
    if let Some(item) = m
        .get_mut("openai")
        .and_then(|fields| fields.get_mut("item"))
        .and_then(Value::as_object_mut)
    {
        item.remove("id");
    }
    let id = RenderedId {
        c: call.id.clone(),
        k: kind,
        i: 0,
        n: inputs.len(),
        a: raw,
        x: residual,
        e: ending,
        m,
    };
    let rendered = inputs
        .into_iter()
        .enumerate()
        .map(|(i, input)| Rendered {
            id: RenderedId { i, ..id.clone() }.encode(protocol),
            input,
        })
        .collect();
    Some((kind, rendered))
}

/// The commands a converted call of `kind` runs: the commands its rendering
/// shows, or for an editor call the `str_replace_based_edit_tool` heredoc of
/// its input.
pub(super) fn commands(kind: CallKind, arguments: &str) -> Vec<String> {
    let input = serde_json::from_str::<Value>(arguments)
        .ok()
        .filter(Value::is_object);
    if kind == CallKind::Editor {
        let text = input.map_or_else(|| arguments.to_owned(), |input| input.to_string());
        return vec![heredoc(EDITOR_TOOL, &text)];
    }
    let object = input.as_ref().and_then(Value::as_object);
    let inputs = match show(kind, arguments, object) {
        Some(shown) => shown.inputs,
        None => vec![unshown(kind, object)],
    };
    inputs
        .iter()
        .map(|input| command(input).unwrap_or_default().to_owned())
        .collect()
}

/// Anthropic metadata of a native block kind, with its other fields.
fn anthropic(fields: Value) -> ProviderMetadata {
    ProviderMetadata::from([("anthropic".to_owned(), fields)])
}

/// How a Messages client sees `call`: hosted `server_tool_use` blocks with a
/// direct caller. `None` when `call` is not a sandbox call.
pub(super) fn messages_calls(call: &RouterCall) -> Option<Vec<RenderedItem>> {
    let (kind, rendered) = render(call, ClientProtocol::Messages)?;
    Some(
        rendered
            .into_iter()
            .map(|rendered| RenderedItem::Call {
                id: rendered.id,
                name: rendered_tool(kind).to_owned(),
                arguments: rendered.input.to_string(),
                provider_metadata: anthropic(json!({
                    "type": "server_tool_use",
                    "blockExtra": {"caller": {"type": "direct"}},
                })),
            })
            .collect(),
    )
}

/// One command's outcome in a result detail.
#[derive(Deserialize)]
struct CommandDetail {
    stdout: String,
    stderr: String,
    outcome: OutcomeDetail,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OutcomeDetail {
    Exit { exit_code: i32 },
    Timeout,
}

impl CommandDetail {
    fn outcome(&self) -> ExecOutcome {
        ExecOutcome {
            status: match self.outcome {
                OutcomeDetail::Exit { exit_code } => ExecStatus::Exited(exit_code),
                OutcomeDetail::Timeout => ExecStatus::TimedOut,
            },
            stdout: self.stdout.clone(),
            stderr: self.stderr.clone(),
        }
    }
}

/// [`ToolExecution::detail`] as `results` writes it.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Detail {
    Commands {
        commands: Vec<CommandDetail>,
    },
    Restart,
    Patch {
        exit_code: i32,
        stdout: String,
        stderr: String,
    },
    View {
        file_type: String,
        content: String,
        num_lines: u64,
        start_line: u64,
        total_lines: u64,
    },
    Create {
        is_file_update: bool,
    },
    Edit {
        old_start: u64,
        old_lines: u64,
        new_start: u64,
        new_lines: u64,
        lines: Vec<String>,
    },
    EditError {
        error_code: String,
        error_message: String,
    },
    Failed {
        message: String,
    },
}

/// The result of the rendered call `index` of a call rendered as `tool`.
fn result_content(
    tool: &str,
    detail: Option<&Detail>,
    index: usize,
    output: &ToolResultOutput,
) -> ResultContent {
    match detail {
        Some(Detail::Commands { commands }) => match commands.get(index) {
            Some(command) => command_content(&command.outcome()),
            None => ResultContent::error(tool, UNAVAILABLE, "the command has no outcome"),
        },
        Some(Detail::Restart) => ResultContent::Command {
            stdout: String::new(),
            stderr: String::new(),
            return_code: 0,
            content: Vec::new(),
        },
        Some(Detail::Patch {
            exit_code,
            stdout,
            stderr,
        }) => ResultContent::Command {
            stdout: stdout.clone(),
            stderr: stderr.clone(),
            return_code: i64::from(*exit_code),
            content: Vec::new(),
        },
        Some(Detail::View {
            file_type,
            content,
            num_lines,
            start_line,
            total_lines,
        }) => ResultContent::View {
            file_type: file_type.clone(),
            content: content.clone(),
            num_lines: *num_lines,
            start_line: *start_line,
            total_lines: *total_lines,
        },
        Some(Detail::Create { is_file_update }) => ResultContent::Create {
            is_file_update: *is_file_update,
        },
        Some(Detail::Edit {
            old_start,
            old_lines,
            new_start,
            new_lines,
            lines,
        }) => ResultContent::Edit {
            old_start: *old_start,
            old_lines: *old_lines,
            new_start: *new_start,
            new_lines: *new_lines,
            lines: lines.clone(),
        },
        Some(Detail::EditError {
            error_code,
            error_message,
        }) => ResultContent::error(tool, error_code, error_message),
        Some(Detail::Failed { message }) => ResultContent::error(tool, UNAVAILABLE, message),
        None => ResultContent::error(tool, UNAVAILABLE, &result_text(output)),
    }
}

/// How a Messages client sees the result of `call`: one hosted result block
/// for each rendered call, from the outcome in `execution`.
pub(super) fn messages_results(call: &RouterCall, execution: &ToolExecution) -> Vec<RenderedItem> {
    let Some((kind, rendered)) = render(call, ClientProtocol::Messages) else {
        return Vec::new();
    };
    let tool = rendered_tool(kind);
    let detail = execution
        .detail
        .as_ref()
        .and_then(|detail| Detail::deserialize(detail).ok());
    rendered
        .into_iter()
        .enumerate()
        .map(|(index, rendered)| {
            let content = result_content(tool, detail.as_ref(), index, &execution.output);
            RenderedItem::Result {
                call_id: rendered.id,
                tool_name: None,
                output: ToolResultOutput::Json {
                    // An enum of strings, numbers and lists always serializes.
                    value: serde_json::to_value(content).unwrap_or_default(),
                },
                provider_metadata: anthropic(json!({ "type": format!("{tool}_tool_result") })),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests;
