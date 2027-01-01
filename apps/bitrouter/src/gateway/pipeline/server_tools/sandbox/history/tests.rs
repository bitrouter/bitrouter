//! Rendering for a client of either protocol, then inverting the client's
//! replay, returns exactly what the upstream produced and saw, for every
//! upstream dialect; another dialect gets well-formed converted history.

use serde_json::{Value, json};

use super::super::exec::ExecStatus;
use super::*;
use crate::gateway::pipeline::server_tools::classify::RouterCall;
use crate::gateway::pipeline::server_tools::sandbox::rendering::{
    RESTART_MARKER, messages_calls, messages_results, responses,
};
use crate::gateway::pipeline::server_tools::toolset::RenderedItem;
use bitrouter_ai::conversion::protocol::chat_completions::ChatCompletionsAdapter;
use bitrouter_ai::conversion::protocol::messages::MessagesAdapter;
use bitrouter_ai::conversion::protocol::responses::ResponsesAdapter;
use bitrouter_ai::conversion::protocol::{InboundAdapter, OutboundAdapter};
use bitrouter_ai::types::{FinishReason, GenerateResult, GenerationParams, Usage};

type TestResult = anyhow::Result<()>;

/// An upstream call and how it ran, as the loop recorded them.
struct Case {
    call: RouterCall,
    execution: ToolExecution,
}

fn metadata(provider: &str, fields: Value) -> ProviderMetadata {
    ProviderMetadata::from([(provider.to_owned(), fields)])
}

fn direct() -> ProviderMetadata {
    metadata(
        "anthropic",
        json!({"blockExtra": {"caller": {"type": "direct"}}}),
    )
}

fn signed() -> ProviderMetadata {
    metadata("google", json!({"thoughtSignature": "c2lnbmF0dXJl"}))
}

fn shell_call() -> ProviderMetadata {
    metadata(
        "openai",
        json!({"type": "shell_call", "item": {"id": "sh_1", "status": "completed"}}),
    )
}

fn apply_patch_call() -> ProviderMetadata {
    metadata(
        "openai",
        json!({"type": "apply_patch_call", "item": {"status": "completed"}}),
    )
}

fn timed_out(stdout: &str, stderr: &str) -> ExecOutcome {
    ExecOutcome {
        status: ExecStatus::TimedOut,
        stdout: stdout.to_owned(),
        stderr: stderr.to_owned(),
    }
}

fn patched(exit_code: i32, stdout: &str, stderr: &str) -> PatchOutcome {
    PatchOutcome {
        exit_code,
        stdout: stdout.to_owned(),
        stderr: stderr.to_owned(),
    }
}

fn case(
    id: &str,
    name: &str,
    arguments: Value,
    provider_metadata: ProviderMetadata,
    execution: ToolExecution,
) -> Case {
    raw_case(
        id,
        name,
        &arguments.to_string(),
        provider_metadata,
        execution,
    )
}

fn raw_case(
    id: &str,
    name: &str,
    arguments: &str,
    provider_metadata: ProviderMetadata,
    execution: ToolExecution,
) -> Case {
    Case {
        call: RouterCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
            provider_metadata,
        },
        execution,
    }
}

const SUCCESS: &str = "Success. Updated the following files:\nA notes.txt\n";

/// Every upstream dialect with calls that cover its inputs and outcomes.
fn cells() -> Vec<(&'static str, Vec<Case>)> {
    let bash = |id: &str, arguments: Value, metadata: ProviderMetadata, execution| {
        case(id, "bash", arguments, metadata, execution)
    };
    let editor = |id: &str, arguments: Value, metadata: ProviderMetadata, execution| {
        case(
            id,
            "str_replace_based_edit_tool",
            arguments,
            metadata,
            execution,
        )
    };
    let hunk = Hunk {
        old_start: 1,
        old_lines: 2,
        new_start: 1,
        new_lines: 2,
        lines: [" alpha", "-beta", "+BETA"].map(str::to_owned).to_vec(),
    };
    let edits = |metadata: fn() -> ProviderMetadata| {
        vec![
            editor(
                "e1",
                json!({"command": "create", "path": "notes.txt", "file_text": "alpha\nbeta\n"}),
                metadata(),
                results::editor(
                    "/notes.txt",
                    &EditOutcome::Created {
                        is_file_update: true,
                    },
                ),
            ),
            editor(
                "e2",
                json!({"command": "view", "path": "/tmp/a.txt", "view_range": [2, -1]}),
                metadata(),
                results::editor(
                    "/tmp/a.txt",
                    &EditOutcome::View(View {
                        content: "beta\n".to_owned(),
                        num_lines: 2,
                        start_line: 2,
                        total_lines: 3,
                        directory: false,
                    }),
                ),
            ),
            editor(
                "e3",
                json!({"command": "view", "path": "/tmp"}),
                metadata(),
                results::editor(
                    "/tmp",
                    &EditOutcome::View(View {
                        content: "/tmp\n/tmp/a.txt".to_owned(),
                        num_lines: 2,
                        start_line: 1,
                        total_lines: 2,
                        directory: true,
                    }),
                ),
            ),
            editor(
                "e4",
                json!({"command": "str_replace", "path": "/tmp/a.txt", "old_str": "beta", "new_str": "BETA"}),
                metadata(),
                results::editor("/tmp/a.txt", &EditOutcome::Edited(hunk.clone())),
            ),
            editor(
                "e5",
                json!({"command": "insert", "path": "/tmp/a.txt", "insert_line": 1, "insert_text": "x"}),
                metadata(),
                results::editor("/tmp/a.txt", &EditOutcome::Edited(hunk.clone())),
            ),
            editor(
                "e6",
                json!({"command": "view", "path": "/gone"}),
                metadata(),
                results::editor_error(&EditError {
                    code: EditErrorCode::FileNotFound,
                    message: "The path /gone does not exist.".to_owned(),
                }),
            ),
            editor(
                "e7",
                json!({"command": "undo_edit", "path": "/tmp/a.txt"}),
                metadata(),
                results::editor_error(&EditError {
                    code: EditErrorCode::InvalidToolInput,
                    message: "unknown variant `undo_edit`".to_owned(),
                }),
            ),
            editor(
                "e8",
                json!({"command": "view", "path": "/tmp/a.txt"}),
                metadata(),
                results::failed("denied by approval policy"),
            ),
        ]
    };
    let commands = |metadata: fn() -> ProviderMetadata| {
        vec![
            bash(
                "b1",
                json!({"command": "echo hi"}),
                metadata(),
                results::bash(&ExecOutcome::exited(0, "hi\n", "")),
            ),
            bash(
                "b2",
                json!({"command": "false; echo oops >&2"}),
                metadata(),
                results::bash(&ExecOutcome::exited(1, "", "oops\n")),
            ),
            bash(
                "b3",
                json!({"command": "echo start; sleep 99"}),
                metadata(),
                results::bash(&timed_out("start\n", "")),
            ),
            bash(
                "b4",
                json!({"command": "sleep 99"}),
                metadata(),
                results::bash(&timed_out("", "warn")),
            ),
            bash(
                "b5",
                json!({"command": "exit 124"}),
                metadata(),
                results::bash(&ExecOutcome::exited(124, "", "plain")),
            ),
            bash(
                "b6",
                json!({"command": "true"}),
                metadata(),
                results::bash(&ExecOutcome::exited(0, "", "")),
            ),
            bash(
                "b7",
                json!({"restart": true}),
                metadata(),
                results::bash_restart(),
            ),
            bash(
                "b8",
                json!({"command": "ls", "restart": true}),
                metadata(),
                results::bash_restart(),
            ),
            bash(
                "b9",
                json!({"restart": false, "command": "pwd"}),
                metadata(),
                results::bash(&ExecOutcome::exited(0, "/\n", "")),
            ),
            bash(
                "b10",
                json!({}),
                metadata(),
                results::failed("invalid `bash` input: `command` is required"),
            ),
            bash(
                "b11",
                json!({"command": "ls"}),
                metadata(),
                results::failed("not found: container container_br00ff"),
            ),
            bash(
                "b12",
                json!({"command": "sleep 99"}),
                metadata(),
                results::bash(&timed_out(
                    "",
                    "[never started: the call ran out of time waiting for the bash session]",
                )),
            ),
        ]
    };
    let none = ProviderMetadata::new;
    let shells = |name: &'static str, native: bool| {
        let metadata = if native {
            shell_call
        } else {
            ProviderMetadata::new
        };
        let ran = |outcomes: &[ExecOutcome], max_output_length: Option<u64>| {
            if native {
                results::native_shell(outcomes, max_output_length)
            } else {
                results::function_shell(outcomes)
            }
        };
        let failed = |message: &str, max_output_length: Option<u64>| {
            if native {
                results::failed_native_shell(message, max_output_length)
            } else {
                results::failed(message)
            }
        };
        vec![
            case(
                &format!("{name}1"),
                "shell",
                json!({"commands": ["pwd", "echo two"], "timeout_ms": 1000, "max_output_length": null}),
                metadata(),
                ran(
                    &[
                        ExecOutcome::exited(0, "/mnt/data\n", ""),
                        timed_out("tw", ""),
                    ],
                    None,
                ),
            ),
            case(
                &format!("{name}2"),
                "shell",
                json!({"commands": ["ls"]}),
                metadata(),
                ran(&[ExecOutcome::exited(2, "", "ls: nope\n")], None),
            ),
            case(
                &format!("{name}3"),
                "shell",
                json!({"max_output_length": 64, "commands": ["a", "b", "c"], "timeout_ms": null}),
                metadata(),
                ran(
                    &[
                        ExecOutcome::exited(0, "1\n", ""),
                        ExecOutcome::exited(0, "", ""),
                        ExecOutcome::exited(3, "x", "y"),
                    ],
                    Some(64),
                ),
            ),
            case(
                &format!("{name}4"),
                "shell",
                json!({"commands": ["sleep 1", "sleep 2"], "timeout_ms": null, "max_output_length": 64}),
                metadata(),
                failed("tool 'shell' timed out", Some(64)),
            ),
            case(
                &format!("{name}5"),
                "shell",
                json!({"commands": []}),
                metadata(),
                failed("invalid `shell` input: `commands` must not be empty", None),
            ),
            // The deadline killed the first command and left the second
            // waiting for a command slot.
            case(
                &format!("{name}6"),
                "shell",
                json!({"commands": ["sleep 25", "sleep 25"], "timeout_ms": 30000, "max_output_length": null}),
                metadata(),
                ran(
                    &[
                        timed_out("", ""),
                        timed_out(
                            "",
                            "[never started: the call ran out of time waiting for a command slot]",
                        ),
                    ],
                    None,
                ),
            ),
        ]
    };
    let native_patch = |id: &str, operation: Value, execution| {
        case(
            id,
            "apply_patch",
            json!({ "operation": operation }),
            apply_patch_call(),
            execution,
        )
    };
    let function_patch = |id: &str, patch: &str, execution| {
        case(
            id,
            "apply_patch",
            json!({ "input": patch }),
            ProviderMetadata::new(),
            execution,
        )
    };
    vec![
        ("native bash", commands(direct)),
        ("function bash", commands(none)),
        ("signed function bash", commands(signed)),
        ("native editor", edits(direct)),
        ("function editor", edits(none)),
        ("native shell", shells("ns", true)),
        ("function shell", shells("fs", false)),
        (
            "native apply_patch",
            vec![
                native_patch(
                    "np1",
                    json!({"type": "create_file", "path": "notes.txt", "diff": "+alpha\n+beta\n"}),
                    results::native_apply_patch(&patched(0, SUCCESS, "")),
                ),
                native_patch(
                    "np2",
                    json!({"type": "update_file", "path": "notes.txt", "diff": "@@\n-alpha\n+ALPHA"}),
                    results::native_apply_patch(&patched(1, "", "Failed to find context\n")),
                ),
                native_patch(
                    "np3",
                    json!({"type": "update_file", "path": "a: b.txt", "diff": "@@\r\n-x\r\n+y\r\n"}),
                    results::native_apply_patch(&patched(0, SUCCESS, "")),
                ),
                native_patch(
                    "np4",
                    json!({"type": "delete_file", "path": "notes.txt"}),
                    results::native_apply_patch(&patched(0, SUCCESS, "")),
                ),
                native_patch(
                    "np5",
                    json!({"type": "create_file", "path": "empty.txt", "diff": ""}),
                    results::native_apply_patch(&patched(0, SUCCESS, "")),
                ),
                native_patch(
                    "np6",
                    json!({"path": "notes.txt", "diff": "\n", "type": "update_file"}),
                    results::native_apply_patch(&patched(0, SUCCESS, "")),
                ),
                native_patch(
                    "np7",
                    json!({"type": "delete_file", "path": "two\nlines"}),
                    results::failed_native_apply_patch("invalid `apply_patch` input"),
                ),
                native_patch(
                    "np8",
                    json!({"type": "update_file", "path": "notes.txt", "diff": "@@\n-a\n+b\n"}),
                    results::failed_native_apply_patch("denied by approval policy"),
                ),
            ],
        ),
        (
            "function apply_patch",
            vec![
                function_patch(
                    "fp1",
                    "*** Begin Patch\n*** Add File: notes.txt\n+alpha\n*** End Patch\n",
                    results::function_apply_patch(&patched(0, SUCCESS, "")),
                ),
                function_patch(
                    "fp2",
                    "*** Begin Patch\n*** Update File: notes.txt\n@@\n-x\n+y\n*** End Patch",
                    results::function_apply_patch(&patched(1, "", "Failed to find context\n")),
                ),
                function_patch(
                    "fp3",
                    "",
                    results::function_apply_patch(&patched(1, "", "empty patch\n")),
                ),
                function_patch(
                    "fp4",
                    "*** Begin Patch\n*** End Patch\n",
                    results::failed("sandbox failed"),
                ),
                raw_case(
                    "fp5",
                    "apply_patch",
                    "{\"input\": 7}",
                    ProviderMetadata::new(),
                    results::failed("invalid `apply_patch` input"),
                ),
            ],
        ),
    ]
}

fn class_of(case: &Case) -> anyhow::Result<History> {
    CallKind::of(&case.call)
        .map(class)
        .ok_or_else(|| anyhow::anyhow!("{} is not a sandbox call", case.call.name))
}

fn text(value: &str) -> Content {
    Content::Text {
        text: value.to_owned(),
        provider_metadata: ProviderMetadata::new(),
    }
}

/// Every client protocol.
const PROTOCOLS: [ClientProtocol; 2] = [ClientProtocol::Messages, ClientProtocol::Responses];

/// The container and request a Responses rendering names.
const CONTAINER: &str = "cntr_br00ff";
const REQUEST: &str = "req-1";

/// How a client of `protocol` sees `case`: its rendered calls, then its
/// rendered results.
fn rendered(protocol: ClientProtocol, case: &Case) -> anyhow::Result<(Vec<Content>, Vec<Content>)> {
    let (calls, results) = match protocol {
        ClientProtocol::Messages => (
            messages_calls(&case.call),
            messages_results(&case.call, &case.execution),
        ),
        ClientProtocol::Responses => (
            responses::calls(&case.call, CONTAINER, REQUEST),
            responses::results(&case.call, &case.execution, REQUEST),
        ),
    };
    let calls = calls.ok_or_else(|| anyhow::anyhow!("{} has no rendering", case.call.id))?;
    Ok((
        calls.into_iter().map(RenderedItem::into_content).collect(),
        results
            .into_iter()
            .map(RenderedItem::into_content)
            .collect(),
    ))
}

/// The client's request replaying a response whose rounds rendered
/// `rounds`, as the adapter of `protocol` renders the response and parses
/// the request.
fn replay(protocol: ClientProtocol, rounds: &[Vec<&Case>]) -> anyhow::Result<Prompt> {
    let mut content = Vec::new();
    for (index, round) in rounds.iter().enumerate() {
        content.push(text(&format!("round {index}")));
        let mut results = Vec::new();
        for case in round {
            let (calls, answers) = rendered(protocol, case)?;
            content.extend(calls);
            results.extend(answers);
        }
        content.extend(results);
    }
    content.push(text("done"));
    let result = GenerateResult {
        content,
        usage: Some(Usage {
            prompt_tokens: 1,
            completion_tokens: 1,
            ..Default::default()
        }),
        finish_reason: Some(FinishReason::Stop),
        response_id: None,
        stop_details: None,
        provider_metadata: ProviderMetadata::new(),
    };
    let prompt = Prompt {
        model: "m".to_owned(),
        system: None,
        system_provider_metadata: ProviderMetadata::new(),
        messages: Vec::new(),
        tools: Vec::new(),
        params: GenerationParams::default(),
        response_format: None,
        tool_choice: None,
        stream: false,
    };
    match protocol {
        ClientProtocol::Messages => {
            let response = MessagesAdapter.render_response(&result, &prompt, "msg_1")?;
            let request = json!({
                "model": "m",
                "max_tokens": 64,
                "tools": [{"type": "code_execution_20260120", "name": "code_execution"}],
                "messages": [
                    {"role": "user", "content": "go"},
                    {"role": "assistant", "content": response["content"]},
                    {"role": "user", "content": "next"}
                ]
            });
            Ok(MessagesAdapter.parse_request(request)?)
        }
        ClientProtocol::Responses => {
            let response = ResponsesAdapter.render_response(&result, &prompt, REQUEST)?;
            let mut input = vec![json!({"role": "user", "content": "go"})];
            input.extend(response["output"].as_array().cloned().unwrap_or_default());
            input.push(json!({"role": "user", "content": "next"}));
            let request = json!({
                "model": "m",
                "tools": [{"type": "shell", "environment": {"type": "container_reference", "container_id": CONTAINER}}],
                "input": input
            });
            Ok(ResponsesAdapter.parse_request(request)?)
        }
    }
}

/// What the upstream produced and saw for `case`. An OpenAI item `id` is
/// never replayed upstream, so the inverse leaves it out.
fn upstream(case: &Case) -> (Content, Content) {
    let mut provider_metadata = case.call.provider_metadata.clone();
    if let Some(item) = provider_metadata
        .get_mut("openai")
        .and_then(|fields| fields.get_mut("item"))
        .and_then(Value::as_object_mut)
    {
        item.remove("id");
    }
    (
        Content::ToolCall {
            id: case.call.id.clone(),
            name: case.call.name.clone(),
            arguments: case.call.arguments.clone(),
            provider_executed: false,
            dynamic: false,
            provider_metadata,
        },
        Content::ToolResult {
            call_id: case.call.id.clone(),
            tool_name: Some(case.call.name.clone()),
            output: case.execution.output.clone(),
            dynamic: false,
            provider_metadata: case.execution.provider_metadata.clone(),
        },
    )
}

/// The upstream turns `rounds` came from.
fn turns(rounds: &[Vec<&Case>]) -> Vec<Message> {
    let mut messages = Vec::new();
    for (index, round) in rounds.iter().enumerate() {
        let (calls, results): (Vec<Content>, Vec<Content>) =
            round.iter().copied().map(upstream).unzip();
        let mut assistant = vec![text(&format!("round {index}"))];
        assistant.extend(calls);
        messages.push(Message {
            role: Role::Assistant,
            content: assistant,
            prefix: None,
        });
        messages.push(Message {
            role: Role::Tool,
            content: results,
            prefix: None,
        });
    }
    messages.push(Message {
        role: Role::Assistant,
        content: vec![text("done")],
        prefix: None,
    });
    messages
}

/// The messages between the replay's first and last user messages.
fn between(prompt: &Prompt) -> anyhow::Result<&[Message]> {
    prompt
        .messages
        .get(1..prompt.messages.len().saturating_sub(1))
        .ok_or_else(|| anyhow::anyhow!("no history in {prompt:?}"))
}

#[test]
fn every_cell_inverts_to_exactly_what_the_upstream_produced() -> TestResult {
    for (label, cases) in cells() {
        let history = cases
            .first()
            .map(class_of)
            .ok_or_else(|| anyhow::anyhow!("{label} has no case"))??;
        // Each call alone, all calls in one parallel round, and each call in
        // a round of its own.
        let mut layouts: Vec<Vec<Vec<&Case>>> = cases.iter().map(|case| vec![vec![case]]).collect();
        layouts.push(vec![cases.iter().collect()]);
        layouts.push(cases.iter().map(|case| vec![case]).collect());
        for (rounds, protocol) in layouts
            .iter()
            .flat_map(|rounds| PROTOCOLS.map(|protocol| (rounds, protocol)))
        {
            let context = format!("{label} for a {protocol:?} client");
            let mut prompt = replay(protocol, rounds)?;
            check(&prompt, protocol)?;
            invert(&mut prompt, protocol, history)?;
            assert_eq!(between(&prompt)?, turns(rounds), "{context}");
            // Inverting again changes nothing.
            let inverted = prompt.clone();
            invert(&mut prompt, protocol, history)?;
            assert_eq!(prompt, inverted, "{context}");
        }
    }
    Ok(())
}

fn router_call(content: &Content) -> Option<RouterCall> {
    match content {
        Content::ToolCall {
            id,
            name,
            arguments,
            provider_executed: false,
            provider_metadata,
            ..
        } => Some(RouterCall {
            id: id.clone(),
            name: name.clone(),
            arguments: arguments.clone(),
            provider_metadata: provider_metadata.clone(),
        }),
        _ => None,
    }
}

/// Check that `messages` are one upstream turn of calls of the dialect
/// `history`, then their results. The calls run, unless the original could not.
fn well_formed(messages: &[Message], history: History, runs: bool) -> anyhow::Result<()> {
    let [assistant, tool, done] = messages else {
        anyhow::bail!("expected three turns, got {messages:?}");
    };
    anyhow::ensure!(assistant.role == Role::Assistant && tool.role == Role::Tool);
    anyhow::ensure!(done.content == [text("done")]);
    let calls: Vec<RouterCall> = assistant.content.iter().filter_map(router_call).collect();
    anyhow::ensure!(
        !calls.is_empty() && calls.len() + 1 == assistant.content.len(),
        "{assistant:?}"
    );
    anyhow::ensure!(calls.len() == tool.content.len(), "{tool:?}");
    for (call, result) in calls.iter().zip(&tool.content) {
        let kind = CallKind::of(call).ok_or_else(|| anyhow::anyhow!("{call:?}"))?;
        anyhow::ensure!(class(kind) == history, "{call:?}");
        anyhow::ensure!(
            !runs || SandboxCall::parse(kind, &call.arguments).is_ok(),
            "{call:?}"
        );
        let Content::ToolResult {
            call_id,
            tool_name,
            output,
            provider_metadata,
            ..
        } = result
        else {
            anyhow::bail!("not a result: {result:?}");
        };
        anyhow::ensure!(call_id == &call.id && tool_name.as_deref() == Some(call.name.as_str()));
        if history == History::OpenAiNative {
            anyhow::ensure!(
                provider_metadata["openai"]["type"] == "shell_call_output"
                    && matches!(output, ToolResultOutput::Json { value } if value.is_array()),
                "{result:?}"
            );
        } else {
            anyhow::ensure!(
                provider_metadata.is_empty()
                    && matches!(
                        output,
                        ToolResultOutput::Text { .. } | ToolResultOutput::ErrorText { .. }
                    ),
                "{result:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn other_dialects_get_well_formed_converted_history() -> TestResult {
    for (label, cases) in cells() {
        for case in &cases {
            let original = class_of(case)?;
            for (history, protocol) in
                [History::OpenAiNative, History::FunctionShell, History::Bash]
                    .into_iter()
                    .flat_map(|history| PROTOCOLS.map(|protocol| (history, protocol)))
            {
                if history == original {
                    continue;
                }
                let mut prompt = replay(protocol, &[vec![case]])?;
                invert(&mut prompt, protocol, history)?;
                let context = format!(
                    "{label} {} as {history:?} for a {protocol:?} client",
                    case.call.id
                );
                let runs = case
                    .execution
                    .detail
                    .as_ref()
                    .is_none_or(|detail| detail["kind"] != "failed");
                well_formed(between(&prompt)?, history, runs)
                    .map_err(|error| anyhow::anyhow!("{context}: {error}"))?;
                // The target's codec renders the converted history. An error
                // result has no status slot on Chat Completions or Responses,
                // so their admission refuses it there, as it refuses the
                // loop's own error results; Messages carries it.
                prompt.tools.clear();
                let error = prompt
                    .messages
                    .iter()
                    .flat_map(|message| &message.content)
                    .any(|content| {
                        matches!(content, Content::ToolResult { output, .. } if output.is_error())
                    });
                let rendered = match history {
                    History::Bash => MessagesAdapter.render_request(&prompt).and_then(|body| {
                        if error {
                            Ok(body)
                        } else {
                            ChatCompletionsAdapter.render_request(&prompt)
                        }
                    }),
                    _ if error => Ok(Value::Null),
                    _ => ResponsesAdapter.render_request(&prompt),
                };
                rendered.map_err(|error| anyhow::anyhow!("{context}: {error}"))?;
            }
        }
    }
    Ok(())
}

/// The calls and results of the one upstream turn `prompt` replays.
fn turn(prompt: &Prompt) -> anyhow::Result<(Vec<Content>, Vec<Content>)> {
    let [assistant, tool, _] = between(prompt)? else {
        anyhow::bail!("expected one turn in {prompt:?}");
    };
    Ok((
        assistant.content.iter().skip(1).cloned().collect(),
        tool.content.clone(),
    ))
}

/// `case` converted to the dialect of `history`, which is the same whichever
/// client protocol it was rendered for.
fn converted(case: &Case, history: History) -> anyhow::Result<(Vec<Content>, Vec<Content>)> {
    let mut converted = Vec::new();
    for protocol in PROTOCOLS {
        let mut prompt = replay(protocol, &[vec![case]])?;
        invert(&mut prompt, protocol, history)?;
        converted.push(turn(&prompt)?);
    }
    let [messages, responses] = converted.as_slice() else {
        anyhow::bail!("expected one conversion per protocol");
    };
    anyhow::ensure!(
        messages == responses,
        "{}: the protocols convert differently: {messages:?} vs {responses:?}",
        case.call.id
    );
    Ok(messages.clone())
}

fn upstream_call(id: &str, name: &str, arguments: Value, metadata: ProviderMetadata) -> Content {
    Content::ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_string(),
        provider_executed: false,
        dynamic: false,
        provider_metadata: metadata,
    }
}

fn upstream_result(id: &str, name: &str, execution: ToolExecution) -> Content {
    Content::ToolResult {
        call_id: id.to_owned(),
        tool_name: Some(name.to_owned()),
        output: execution.output,
        dynamic: false,
        provider_metadata: execution.provider_metadata,
    }
}

#[test]
fn a_conversion_runs_the_same_commands_in_the_target_dialect() -> TestResult {
    let commands = [
        ExecOutcome::exited(0, "/mnt/data\n", ""),
        timed_out("tw", ""),
    ];
    // A `shell` call's commands become one `bash` call each.
    let shell = case(
        "call_s",
        "shell",
        json!({"commands": ["pwd", "echo two"], "timeout_ms": 1000, "max_output_length": null}),
        shell_call(),
        results::native_shell(&commands, None),
    );
    assert_eq!(
        converted(&shell, History::Bash)?,
        (
            vec![
                upstream_call(
                    "call_s_0",
                    "bash",
                    json!({"command": "pwd"}),
                    ProviderMetadata::new()
                ),
                upstream_call(
                    "call_s_1",
                    "bash",
                    json!({"command": "echo two"}),
                    ProviderMetadata::new()
                ),
            ],
            vec![
                upstream_result("call_s_0", "bash", results::bash(&commands[0])),
                upstream_result("call_s_1", "bash", results::bash(&commands[1])),
            ]
        )
    );
    // ... and keep their input as a function `shell` call.
    assert_eq!(
        converted(&shell, History::FunctionShell)?,
        (
            vec![upstream_call(
                "call_s",
                "shell",
                json!({"commands": ["pwd", "echo two"], "timeout_ms": 1000, "max_output_length": null}),
                ProviderMetadata::new()
            )],
            vec![upstream_result(
                "call_s",
                "shell",
                results::function_shell(&commands)
            )]
        )
    );

    // A `bash` call becomes a native `shell_call` with one command.
    let ran = ExecOutcome::exited(0, "hi\n", "");
    let bash = case(
        "toolu_1",
        "bash",
        json!({"command": "echo hi"}),
        direct(),
        results::bash(&ran),
    );
    assert_eq!(
        converted(&bash, History::OpenAiNative)?,
        (
            vec![upstream_call(
                "toolu_1",
                "shell",
                json!({"commands": ["echo hi"], "timeout_ms": null, "max_output_length": null}),
                metadata(
                    "openai",
                    json!({"type": "shell_call", "item": {"status": "completed"}})
                )
            )],
            vec![upstream_result(
                "toolu_1",
                "shell",
                results::native_shell(std::slice::from_ref(&ran), None)
            )]
        )
    );

    // A restart runs its marker.
    let restart = case(
        "toolu_2",
        "bash",
        json!({"restart": true}),
        ProviderMetadata::new(),
        results::bash_restart(),
    );
    assert_eq!(
        converted(&restart, History::FunctionShell)?,
        (
            vec![upstream_call(
                "toolu_2",
                "shell",
                json!({"commands": [RESTART_MARKER], "timeout_ms": null, "max_output_length": null}),
                ProviderMetadata::new()
            )],
            vec![upstream_result(
                "toolu_2",
                "shell",
                results::function_shell(&[ExecOutcome::exited(0, "", "")])
            )]
        )
    );

    // An editor call becomes the editor heredoc that printed its text.
    let input = json!({"command": "create", "path": "notes.txt", "file_text": "a\n"});
    let created = EditOutcome::Created {
        is_file_update: false,
    };
    let edit = case(
        "toolu_3",
        "str_replace_based_edit_tool",
        input.clone(),
        ProviderMetadata::new(),
        results::editor("/notes.txt", &created),
    );
    assert_eq!(
        converted(&edit, History::FunctionShell)?,
        (
            vec![upstream_call(
                "toolu_3",
                "shell",
                json!({
                    "commands": [format!("str_replace_based_edit_tool <<'EOF'\n{input}\nEOF")],
                    "timeout_ms": null,
                    "max_output_length": null
                }),
                ProviderMetadata::new()
            )],
            vec![upstream_result(
                "toolu_3",
                "shell",
                results::function_shell(&[ExecOutcome::exited(
                    0,
                    "File created successfully at: /notes.txt",
                    ""
                )])
            )]
        )
    );

    // The `apply_patch` heredoc stays a command.
    let outcome = patched(0, SUCCESS, "");
    let patch = case(
        "call_p",
        "apply_patch",
        json!({"operation": {"type": "create_file", "path": "notes.txt", "diff": "+alpha\n"}}),
        apply_patch_call(),
        results::native_apply_patch(&outcome),
    );
    assert_eq!(
        converted(&patch, History::Bash)?,
        (
            vec![upstream_call(
                "call_p",
                "bash",
                json!({"command": "apply_patch <<'EOF'\n*** Begin Patch\n*** Add File: notes.txt\n+alpha\n*** End Patch\nEOF"}),
                ProviderMetadata::new()
            )],
            vec![upstream_result(
                "call_p",
                "bash",
                results::bash(&ExecOutcome::exited(0, SUCCESS, ""))
            )]
        )
    );

    // A call the loop could not run fails in the target dialect too.
    let failed = case(
        "call_f",
        "shell",
        json!({"commands": ["a", "b"], "timeout_ms": null, "max_output_length": 64}),
        shell_call(),
        results::failed_native_shell("container gone", Some(64)),
    );
    let (_, answers) = converted(&failed, History::Bash)?;
    assert_eq!(
        answers,
        vec![
            upstream_result("call_f_0", "bash", results::failed("container gone")),
            upstream_result("call_f_1", "bash", results::failed("container gone")),
        ]
    );
    Ok(())
}

#[test]
fn thinking_and_text_stay_and_the_history_splits_after_each_run_of_results() -> TestResult {
    let cells = cells();
    let bash: Vec<&Case> = cells
        .iter()
        .find(|(label, _)| *label == "native bash")
        .map(|(_, cases)| cases.iter().take(2).collect())
        .unwrap_or_default();
    let [first, second] = bash.as_slice() else {
        anyhow::bail!("expected two bash cases");
    };
    let thinking = Content::Reasoning {
        text: "plan".to_owned(),
        provider_metadata: metadata("anthropic", json!({"signature": "sig"})),
        native: None,
    };
    for protocol in PROTOCOLS {
        let (first_calls, first_results) = rendered(protocol, first)?;
        let (second_calls, second_results) = rendered(protocol, second)?;
        let mut content = vec![thinking.clone(), text("one")];
        content.extend(first_calls);
        content.extend(first_results);
        content.push(text("two"));
        content.extend(second_calls);
        content.extend(second_results);
        content.push(text("three"));
        // Messages replays one assistant message; Responses one message per
        // item.
        let replayed = match protocol {
            ClientProtocol::Messages => vec![Message {
                role: Role::Assistant,
                content,
                prefix: None,
            }],
            ClientProtocol::Responses => content
                .into_iter()
                .map(|content| Message {
                    role: if is_result(&content) {
                        Role::Tool
                    } else {
                        Role::Assistant
                    },
                    content: vec![content],
                    prefix: None,
                })
                .collect(),
        };
        let mut prompt = Prompt {
            model: "m".to_owned(),
            system: None,
            system_provider_metadata: ProviderMetadata::new(),
            messages: std::iter::once(Message::text(Role::User, "go"))
                .chain(replayed)
                .collect(),
            tools: Vec::new(),
            params: GenerationParams::default(),
            response_format: None,
            tool_choice: None,
            stream: false,
        };
        invert(&mut prompt, protocol, History::Bash)?;
        let (first_call, first_result) = upstream(first);
        let (second_call, second_result) = upstream(second);
        let turn = |role, content| Message {
            role,
            content,
            prefix: None,
        };
        assert_eq!(
            prompt.messages.get(1..),
            Some(
                &[
                    turn(
                        Role::Assistant,
                        vec![thinking.clone(), text("one"), first_call]
                    ),
                    turn(Role::Tool, vec![first_result]),
                    turn(Role::Assistant, vec![text("two"), second_call]),
                    turn(Role::Tool, vec![second_result]),
                    turn(Role::Assistant, vec![text("three")]),
                ][..]
            ),
            "{protocol:?}"
        );
    }
    Ok(())
}

/// A replay by a client of `protocol` of one parallel round of two shell
/// commands and one bash call.
fn sample(protocol: ClientProtocol) -> anyhow::Result<Prompt> {
    let shell = case(
        "call_s",
        "shell",
        json!({"commands": ["a", "b"]}),
        ProviderMetadata::new(),
        results::function_shell(&[
            ExecOutcome::exited(0, "", ""),
            ExecOutcome::exited(0, "", ""),
        ]),
    );
    let bash = case(
        "toolu_1",
        "bash",
        json!({"command": "ls"}),
        ProviderMetadata::new(),
        results::bash(&ExecOutcome::exited(0, "", "")),
    );
    replay(protocol, &[vec![&shell, &bash]])
}

/// The replayed assistant message of `prompt`.
fn assistant(prompt: &mut Prompt) -> anyhow::Result<&mut Vec<Content>> {
    prompt
        .messages
        .get_mut(1)
        .map(|message| &mut message.content)
        .ok_or_else(|| anyhow::anyhow!("no assistant message"))
}

fn is_call(content: &Content) -> bool {
    matches!(content, Content::ToolCall { .. })
}

fn is_result(content: &Content) -> bool {
    matches!(content, Content::ToolResult { .. })
}

/// Apply `change` to every rendered id.
fn rewrite_ids(prompt: &mut Prompt, change: impl Fn(&str) -> String) -> anyhow::Result<()> {
    for content in assistant(prompt)? {
        match content {
            Content::ToolCall { id, .. } | Content::ToolResult { call_id: id, .. } => {
                *id = change(id)
            }
            _ => {}
        }
    }
    Ok(())
}

#[test]
fn history_that_cannot_be_inverted_is_refused() -> TestResult {
    type Mutation = fn(&mut Prompt) -> anyhow::Result<()>;
    let mutations: [(&str, Mutation); 9] = [
        ("an unknown rendering version", |prompt| {
            rewrite_ids(prompt, |id| {
                id.replacen("srvtoolu_br1_", "srvtoolu_br9_", 1)
            })
        }),
        ("an id that does not decode", |prompt| {
            rewrite_ids(prompt, |id| format!("{id}%"))
        }),
        ("a call without its result", |prompt| {
            let content = assistant(prompt)?;
            let last = content.iter().rposition(is_result);
            if let Some(index) = last {
                content.remove(index);
            }
            Ok(())
        }),
        ("a result without its call", |prompt| {
            let content = assistant(prompt)?;
            if let Some(index) = content.iter().position(is_call) {
                content.remove(index);
            }
            Ok(())
        }),
        ("a shell call missing a command", |prompt| {
            let content = assistant(prompt)?;
            // The second rendered call and the second result are the
            // second command of the `shell` call.
            let second_call = content
                .iter()
                .enumerate()
                .filter(|(_, c)| is_call(c))
                .nth(1);
            let second_result = content
                .iter()
                .enumerate()
                .filter(|(_, c)| is_result(c))
                .nth(1);
            if let (Some((call, _)), Some((result, _))) = (second_call, second_result) {
                content.remove(result);
                content.remove(call);
            }
            Ok(())
        }),
        ("a result of the wrong kind", |prompt| {
            for content in assistant(prompt)? {
                if let Content::ToolResult { output, .. } = content {
                    *output = ToolResultOutput::Json {
                        value: json!({"type": "text_editor_code_execution_create_result", "is_file_update": false}),
                    };
                }
            }
            Ok(())
        }),
        ("a client call with a rendered id", |prompt| {
            for content in assistant(prompt)? {
                if let Content::ToolCall {
                    provider_executed, ..
                } = content
                {
                    *provider_executed = false;
                }
            }
            Ok(())
        }),
        ("a rendered input that is not the rendering's", |prompt| {
            for content in assistant(prompt)? {
                if let Content::ToolCall { arguments, .. } = content {
                    *arguments = "{\"cmd\": \"ls\"}".to_owned();
                }
            }
            Ok(())
        }),
        ("a rendered item outside an assistant message", |prompt| {
            if let Some(message) = prompt.messages.get_mut(1) {
                message.role = Role::User;
            }
            Ok(())
        }),
    ];
    let messages = ClientProtocol::Messages;
    let mut intact = sample(messages)?;
    check(&intact, messages)?;
    invert(&mut intact, messages, History::Bash)?;
    for (label, mutate) in mutations {
        let mut prompt = sample(messages)?;
        mutate(&mut prompt)?;
        for result in [
            check(&prompt, messages),
            invert(&mut prompt.clone(), messages, History::Bash),
        ] {
            match result {
                Err(error @ BitrouterError::BadRequest { .. }) => {
                    assert_eq!(error.status(), 400, "{label}");
                    assert!(
                        error.to_string().contains("history cannot be inverted"),
                        "{label}: {error}"
                    );
                }
                other => anyhow::bail!("{label}: expected a 400, got {other:?}"),
            }
        }
    }
    Ok(())
}

#[test]
fn history_without_rendered_items_is_left_alone() -> TestResult {
    for protocol in PROTOCOLS {
        let mut prompt = sample(protocol)?;
        prompt.messages.retain(|message| message.role == Role::User);
        let before = prompt.clone();
        assert!(!replays_rendered(&prompt));
        invert(&mut prompt, protocol, History::OpenAiNative)?;
        assert_eq!(prompt, before);
    }
    Ok(())
}

/// The message at `index` of `prompt`, as a Responses client replays one
/// item: 1 is the round's text, 2 and 3 the `shell` and `bash` calls, 4 and
/// 5 their outputs (see [`sample`]).
fn item(prompt: &mut Prompt, index: usize) -> anyhow::Result<&mut Message> {
    prompt
        .messages
        .get_mut(index)
        .ok_or_else(|| anyhow::anyhow!("no item {index}"))
}

/// Apply `change` to every call and result id of `prompt`.
fn rewrite_every_id(prompt: &mut Prompt, change: impl Fn(&str) -> String) {
    for content in prompt
        .messages
        .iter_mut()
        .flat_map(|message| &mut message.content)
    {
        if let Content::ToolCall { id, .. } | Content::ToolResult { call_id: id, .. } = content {
            *id = change(id);
        }
    }
}

#[test]
fn responses_history_that_cannot_be_inverted_is_refused() -> TestResult {
    type Mutation = fn(&mut Prompt) -> anyhow::Result<()>;
    let mutations: [(&str, Mutation); 11] = [
        ("an unknown rendering version", |prompt| {
            rewrite_every_id(prompt, |id| id.replacen("call_br1_", "call_br9_", 1));
            Ok(())
        }),
        ("an id that does not decode", |prompt| {
            rewrite_every_id(prompt, |id| format!("{id}%"));
            Ok(())
        }),
        ("an id rendered for a Messages client", |prompt| {
            rewrite_every_id(prompt, |id| id.replacen("call_br1_", "srvtoolu_br1_", 1));
            Ok(())
        }),
        ("a call without its output", |prompt| {
            prompt.messages.remove(5);
            Ok(())
        }),
        ("an output without its call", |prompt| {
            prompt.messages.remove(2);
            Ok(())
        }),
        ("an output that is not a shell_call_output", |prompt| {
            for content in &mut item(prompt, 4)?.content {
                if let Content::ToolResult { output, .. } = content {
                    *output = ToolResultOutput::Text {
                        value: "a".to_owned(),
                    };
                }
            }
            Ok(())
        }),
        ("an output that does not fit its call", |prompt| {
            for content in &mut item(prompt, 4)?.content {
                if let Content::ToolResult { output, .. } = content {
                    *output = ToolResultOutput::Json {
                        value: json!([{"stdout": "", "stderr": "", "outcome": {"type": "exit", "exit_code": 0}}]),
                    };
                }
            }
            Ok(())
        }),
        ("a rendered call that is not a shell_call", |prompt| {
            for content in &mut item(prompt, 2)?.content {
                if let Content::ToolCall { name, .. } = content {
                    *name = "exec".to_owned();
                }
            }
            Ok(())
        }),
        ("an action that is not the rendering's", |prompt| {
            for content in &mut item(prompt, 3)?.content {
                if let Content::ToolCall { arguments, .. } = content {
                    *arguments = json!({"commands": ["a", "b"], "timeout_ms": null, "max_output_length": null})
                        .to_string();
                }
            }
            Ok(())
        }),
        (
            "a rendered id that names one command of several",
            |prompt| {
                let several = RenderedId {
                    c: "toolu_1".to_owned(),
                    k: CallKind::Bash,
                    i: 0,
                    n: 2,
                    a: None,
                    x: None,
                    e: None,
                    m: ProviderMetadata::new(),
                }
                .encode(ClientProtocol::Responses);
                for index in [3, 5] {
                    for content in &mut item(prompt, index)?.content {
                        if let Content::ToolCall { id, .. }
                        | Content::ToolResult { call_id: id, .. } = content
                        {
                            id.clone_from(&several);
                        }
                    }
                }
                Ok(())
            },
        ),
        (
            "a rendered item outside an assistant or tool message",
            |prompt| {
                item(prompt, 2)?.role = Role::User;
                Ok(())
            },
        ),
    ];
    let responses = ClientProtocol::Responses;
    let mut intact = sample(responses)?;
    check(&intact, responses)?;
    invert(&mut intact, responses, History::Bash)?;
    for (label, mutate) in mutations {
        let mut prompt = sample(responses)?;
        mutate(&mut prompt)?;
        for result in [
            check(&prompt, responses),
            invert(&mut prompt.clone(), responses, History::Bash),
        ] {
            match result {
                Err(error @ BitrouterError::BadRequest { .. }) => {
                    assert_eq!(error.status(), 400, "{label}");
                    assert!(
                        error.to_string().contains("history cannot be inverted"),
                        "{label}: {error}"
                    );
                }
                other => anyhow::bail!("{label}: expected a 400, got {other:?}"),
            }
        }
    }
    Ok(())
}

/// A call the loop could not run reads back as a failure, and a command that
/// exited 1 with only stderr as that command: the `[not run]`
/// line tells them apart.
#[test]
fn a_call_that_did_not_run_is_told_from_a_command_that_failed() -> TestResult {
    let failed = case(
        "toolu_1",
        "bash",
        json!({"command": "cat missing"}),
        ProviderMetadata::new(),
        results::failed("denied by approval policy"),
    );
    let exited_1 = case(
        "toolu_2",
        "bash",
        json!({"command": "cat missing"}),
        ProviderMetadata::new(),
        results::bash(&ExecOutcome::exited(1, "", "cat: missing: No such file\n")),
    );
    for case in [&failed, &exited_1] {
        let mut prompt = replay(ClientProtocol::Responses, &[vec![case]])?;
        invert(&mut prompt, ClientProtocol::Responses, History::Bash)?;
        let (_, results) = turn(&prompt)?;
        assert_eq!(results, [upstream(case).1], "{}", case.call.id);
    }
    let (_, shown) = rendered(ClientProtocol::Responses, &failed)?;
    let [
        Content::ToolResult {
            output: ToolResultOutput::Json { value },
            ..
        },
    ] = shown.as_slice()
    else {
        anyhow::bail!("not one output: {shown:?}");
    };
    assert_eq!(
        value,
        &json!([{
            "stdout": "",
            "stderr": "denied by approval policy\n[not run]",
            "outcome": {"type": "exit", "exit_code": 1}
        }])
    );
    Ok(())
}
