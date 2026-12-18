use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

use super::*;
use crate::gateway::pipeline::server_tools::sandbox::edit::{
    EditError, EditErrorCode, EditOutcome, View,
};
use crate::gateway::pipeline::server_tools::sandbox::patch::PatchOutcome;
use crate::gateway::pipeline::server_tools::sandbox::rendering::RESTART_MARKER;
use bitrouter_ai::conversion::protocol::InboundAdapter;
use bitrouter_ai::conversion::protocol::responses::ResponsesAdapter;
use bitrouter_ai::conversion::stream::SseFrame;
use bitrouter_ai::types::{
    Content, FinishReason, GenerateResult, GenerationParams, Message, Prompt, Role, StreamPart,
    Usage,
};

type TestResult = anyhow::Result<()>;

const CONTAINER: &str = "cntr_br00ff";
const REQUEST: &str = "req-1";

fn router_call(id: &str, name: &str, arguments: Value, metadata: ProviderMetadata) -> RouterCall {
    RouterCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_string(),
        provider_metadata: metadata,
    }
}

fn native_shell_call() -> ProviderMetadata {
    openai(json!({
        "type": "shell_call",
        "item": {"id": "sh_up", "status": "completed", "environment": {"type": "local"}}
    }))
}

fn entry(code: i32, stdout: &str, stderr: &str) -> Value {
    json!({"stdout": stdout, "stderr": stderr, "outcome": {"type": "exit", "exit_code": code}})
}

/// An upstream call, how it ran, and the `shell` action and output entries a
/// Responses client sees.
struct Case {
    call: RouterCall,
    execution: ToolExecution,
    action: Value,
    output: Vec<Value>,
}

fn cases() -> Vec<Case> {
    let editor = "str_replace_based_edit_tool";
    let view = json!({"command": "view", "path": "notes.txt"});
    let none = ProviderMetadata::new;
    vec![
        // A GPT native `shell_call` keeps its commands and limits.
        Case {
            call: router_call(
                "call_up1",
                "shell",
                json!({"commands": ["ls", "sleep 9"], "timeout_ms": 5000, "max_output_length": 4096}),
                native_shell_call(),
            ),
            execution: results::native_shell(
                &[
                    ExecOutcome::exited(0, "a\n", ""),
                    ExecOutcome {
                        status: ExecStatus::TimedOut,
                        stdout: String::new(),
                        stderr: String::new(),
                    },
                ],
                Some(4096),
            ),
            action: json!({"commands": ["ls", "sleep 9"], "timeout_ms": 5000, "max_output_length": 4096}),
            output: vec![
                entry(0, "a\n", ""),
                json!({"stdout": "", "stderr": "", "outcome": {"type": "timeout"}}),
            ],
        },
        // A function `shell` call without limits shows them as null.
        Case {
            call: router_call("call_up2", "shell", json!({"commands": ["pwd"]}), none()),
            execution: results::function_shell(&[ExecOutcome::exited(0, "/mnt/data\n", "")]),
            action: json!({"commands": ["pwd"], "timeout_ms": null, "max_output_length": null}),
            output: vec![entry(0, "/mnt/data\n", "")],
        },
        // A native patch shows as the `apply_patch` heredoc.
        Case {
            call: router_call(
                "call_up3",
                "apply_patch",
                json!({"operation": {"type": "create_file", "path": "notes.txt", "diff": "+alpha\n"}}),
                openai(json!({"type": "apply_patch_call", "item": {"status": "completed"}})),
            ),
            execution: results::native_apply_patch(&PatchOutcome {
                exit_code: 0,
                stdout: "Success. Updated the following files:\nA notes.txt\n".to_owned(),
                stderr: String::new(),
            }),
            action: json!({
                "commands": ["apply_patch <<'EOF'\n*** Begin Patch\n*** Add File: notes.txt\n+alpha\n*** End Patch\nEOF"],
                "timeout_ms": null,
                "max_output_length": null
            }),
            output: vec![entry(
                0,
                "Success. Updated the following files:\nA notes.txt\n",
                "",
            )],
        },
        // A function patch that fails exits 1.
        Case {
            call: router_call(
                "call_up4",
                "apply_patch",
                json!({"input": "*** Begin Patch\n*** Update File: x\n@@\n-a\n+b\n*** End Patch\n"}),
                none(),
            ),
            execution: results::function_apply_patch(&PatchOutcome {
                exit_code: 1,
                stdout: String::new(),
                stderr: "Failed to find context\n".to_owned(),
            }),
            action: json!({
                "commands": ["apply_patch <<'EOF'\n*** Begin Patch\n*** Update File: x\n@@\n-a\n+b\n*** End Patch\nEOF"],
                "timeout_ms": null,
                "max_output_length": null
            }),
            output: vec![entry(1, "", "Failed to find context\n")],
        },
        // A Claude `bash` command.
        Case {
            call: router_call(
                "toolu_5",
                "bash",
                json!({"command": "echo hi; echo oops >&2; exit 3"}),
                none(),
            ),
            execution: results::bash(&ExecOutcome::exited(3, "hi\n", "oops\n")),
            action: json!({"commands": ["echo hi; echo oops >&2; exit 3"], "timeout_ms": null, "max_output_length": null}),
            output: vec![entry(3, "hi\n", "oops\n")],
        },
        // A restart runs the marker and prints nothing.
        Case {
            call: router_call("toolu_6", "bash", json!({"restart": true}), none()),
            execution: results::bash_restart(),
            action: json!({"commands": [RESTART_MARKER], "timeout_ms": null, "max_output_length": null}),
            output: vec![entry(0, "", "")],
        },
        // An editor command prints the editor text.
        Case {
            call: router_call("toolu_7", editor, view.clone(), none()),
            execution: results::editor(
                "/mnt/data/notes.txt",
                &EditOutcome::View(View {
                    content: "alpha".to_owned(),
                    num_lines: 1,
                    start_line: 1,
                    total_lines: 1,
                    directory: false,
                }),
            ),
            action: json!({
                "commands": [format!("str_replace_based_edit_tool <<'EOF'\n{view}\nEOF")],
                "timeout_ms": null,
                "max_output_length": null
            }),
            output: vec![entry(
                0,
                "Here's the result of running `cat -n` on /mnt/data/notes.txt:\n     1\talpha",
                "",
            )],
        },
        // An editor failure exits 1 with its message.
        Case {
            call: router_call("toolu_8", editor, view.clone(), none()),
            execution: results::editor_error(&EditError {
                code: EditErrorCode::FileNotFound,
                message: "The path notes.txt does not exist.".to_owned(),
            }),
            action: json!({
                "commands": [format!("str_replace_based_edit_tool <<'EOF'\n{view}\nEOF")],
                "timeout_ms": null,
                "max_output_length": null
            }),
            output: vec![entry(1, "", "The path notes.txt does not exist.")],
        },
        // A call the loop could not run exits 1 with its reason and the
        // not-run line, once for all its commands.
        Case {
            call: router_call(
                "call_up9",
                "shell",
                json!({"commands": ["a", "b"], "timeout_ms": null, "max_output_length": 64}),
                native_shell_call(),
            ),
            execution: results::failed_native_shell("denied by approval policy", Some(64)),
            action: json!({"commands": ["a", "b"], "timeout_ms": null, "max_output_length": 64}),
            output: vec![entry(1, "", "denied by approval policy\n[not run]")],
        },
    ]
}

/// The calls, then the results, of `cases` as content.
fn rendered(cases: &[Case]) -> anyhow::Result<Vec<Content>> {
    let mut content = Vec::new();
    for case in cases {
        let calls = calls(&case.call, CONTAINER, REQUEST)
            .ok_or_else(|| anyhow::anyhow!("{} has no rendering", case.call.id))?;
        content.extend(calls.into_iter().map(RenderedItem::into_content));
    }
    for case in cases {
        content.extend(
            results(&case.call, &case.execution, REQUEST)
                .into_iter()
                .map(RenderedItem::into_content),
        );
    }
    Ok(content)
}

/// The `shell_call` and `shell_call_output` a Responses client sees of
/// `case`, given the rendered call id.
fn expected(case: &Case, call_id: &str) -> (Value, Value) {
    let mut output = json!({
        "id": item_id("sho_br", REQUEST, call_id),
        "status": "completed",
        "type": "shell_call_output",
        "call_id": call_id,
        "output": case.output,
    });
    if case.call.name == "shell"
        && let Some(length) = case.action["max_output_length"].as_u64()
    {
        output["max_output_length"] = json!(length);
    }
    (
        json!({
            "id": item_id("sh_br", REQUEST, call_id),
            "status": "completed",
            "environment": {"type": "container_reference", "container_id": CONTAINER},
            "type": "shell_call",
            "call_id": call_id,
            "action": case.action,
        }),
        output,
    )
}

fn request_prompt() -> Prompt {
    Prompt {
        model: "gpt-5.4-mini".to_owned(),
        system: None,
        system_provider_metadata: ProviderMetadata::new(),
        messages: vec![Message::text(Role::User, "go")],
        tools: Vec::new(),
        params: GenerationParams::default(),
        response_format: None,
        tool_choice: None,
        stream: false,
    }
}

/// The rendered call ids of `content`, in order.
fn call_ids(content: &[Content]) -> Vec<String> {
    content
        .iter()
        .filter_map(|content| match content {
            Content::ToolCall { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_response_has_one_hosted_shell_call_and_output_per_upstream_call() -> TestResult {
    let cases = cases();
    let mut content = rendered(&cases)?;
    let ids = call_ids(&content);
    content.push(Content::Text {
        text: "done".to_owned(),
        provider_metadata: ProviderMetadata::new(),
    });
    let result = GenerateResult {
        content,
        usage: Some(Usage {
            prompt_tokens: 10,
            completion_tokens: 5,
            ..Default::default()
        }),
        finish_reason: Some(FinishReason::Stop),
        response_id: None,
        stop_details: None,
        provider_metadata: ProviderMetadata::new(),
    };
    let body = ResponsesAdapter.render_response(&result, &request_prompt(), "gateway")?;
    let output = body["output"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("no output in {body}"))?;
    let (calls, outputs): (Vec<Value>, Vec<Value>) = cases
        .iter()
        .zip(&ids)
        .map(|(case, id)| expected(case, id))
        .unzip();
    let mut items = calls;
    items.extend(outputs);
    assert_eq!(output.get(..items.len()), Some(&items[..]));
    assert_eq!(
        output.get(items.len()).map(|item| &item["type"]),
        Some(&json!("message"))
    );
    assert_eq!(body["status"], "completed");
    // Each id carries its upstream call, and no item is pending.
    for (case, id) in cases.iter().zip(&ids) {
        let payload: Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD.decode(
                id.strip_prefix("call_br1_")
                    .ok_or_else(|| anyhow::anyhow!("{id} is not rendered"))?,
            )?,
        )?;
        assert_eq!(payload["c"], json!(case.call.id), "{id}");
    }
    assert!(
        output.iter().all(|item| item["status"] != "in_progress"),
        "{output:?}"
    );
    Ok(())
}

#[test]
fn a_stream_emits_whole_completed_items() -> TestResult {
    let cases = cases();
    let content = rendered(&cases)?;
    let ids = call_ids(&content);
    let mut parts: Vec<StreamPart> = Vec::new();
    for case in &cases {
        parts.extend(
            calls(&case.call, CONTAINER, REQUEST)
                .unwrap_or_default()
                .into_iter()
                .map(RenderedItem::into_part),
        );
    }
    for case in &cases {
        parts.extend(
            results(&case.call, &case.execution, REQUEST)
                .into_iter()
                .map(RenderedItem::into_part),
        );
    }
    parts.extend([
        StreamPart::TextDelta {
            text: "done".to_owned(),
        },
        StreamPart::Usage {
            usage: Usage {
                prompt_tokens: 10,
                completion_tokens: 5,
                ..Default::default()
            },
        },
        StreamPart::Finish {
            reason: FinishReason::Stop,
        },
    ]);
    let mut encoder = ResponsesAdapter.stream_encoder("gateway", "gpt-5.4-mini");
    let mut frames = Vec::new();
    for part in &parts {
        frames.extend(encoder.encode(part)?);
    }
    frames.extend(encoder.finish()?);
    let events: Vec<Value> = frames
        .iter()
        .filter_map(|frame| match frame {
            SseFrame::Event { data, .. } => serde_json::from_str(data).ok(),
            SseFrame::Comment(_) => None,
        })
        .collect();
    let done: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "response.output_item.done")
        .map(|event| &event["item"])
        .collect();
    let (calls, outputs): (Vec<Value>, Vec<Value>) = cases
        .iter()
        .zip(&ids)
        .map(|(case, id)| expected(case, id))
        .unzip();
    let items: Vec<Value> = calls.into_iter().chain(outputs).collect();
    assert_eq!(
        done.get(..items.len()),
        Some(&items.iter().collect::<Vec<_>>()[..])
    );
    // Each item opens as the vendor's stream does, then completes whole.
    let added: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "response.output_item.added")
        .map(|event| &event["item"])
        .collect();
    for (opened, item) in added.iter().zip(&items) {
        let mut opening = item.clone();
        opening["status"] = json!("in_progress");
        assert_eq!(*opened, &opening);
    }
    let terminal = events
        .iter()
        .find(|event| event["type"] == "response.completed")
        .ok_or_else(|| anyhow::anyhow!("no response.completed"))?;
    let output = terminal["response"]["output"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("no terminal output"))?;
    assert_eq!(output.get(..items.len()), Some(&items[..]));
    assert!(
        output
            .iter()
            .chain(done.iter().copied())
            .all(|item| item["status"] != "in_progress"),
        "{output:?}"
    );
    Ok(())
}

#[test]
fn item_ids_carry_the_marker_and_differ_between_items_and_requests() -> TestResult {
    let call = router_call(
        "toolu_1",
        "bash",
        json!({"command": "ls"}),
        ProviderMetadata::new(),
    );
    let execution = results::bash(&ExecOutcome::exited(0, "", ""));
    let item = |request: &str| -> anyhow::Result<(String, String)> {
        let call_id = match calls(&call, CONTAINER, request).as_deref() {
            Some(
                [
                    RenderedItem::Call {
                        provider_metadata, ..
                    },
                ],
            ) => provider_metadata["openai"]["item"]["id"].clone(),
            other => anyhow::bail!("not one call: {other:?}"),
        };
        let output_id = match results(&call, &execution, request).as_slice() {
            [
                RenderedItem::Result {
                    provider_metadata, ..
                },
            ] => provider_metadata["openai"]["item"]["id"].clone(),
            other => anyhow::bail!("not one output: {other:?}"),
        };
        Ok((
            call_id.as_str().unwrap_or_default().to_owned(),
            output_id.as_str().unwrap_or_default().to_owned(),
        ))
    };
    let (call_id, output_id) = item(REQUEST)?;
    for (id, prefix) in [(&call_id, "sh_br"), (&output_id, "sho_br")] {
        let digest = id.strip_prefix(prefix).unwrap_or_default();
        assert_eq!(digest.len(), 32, "{id}");
        assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()), "{id}");
    }
    assert_eq!(item(REQUEST)?, (call_id.clone(), output_id));
    assert_ne!(item("req-2")?.0, call_id);
    Ok(())
}

#[test]
fn a_not_run_line_reads_back_only_from_a_failure() {
    for message in ["", "denied", "two\nlines", "ends\n"] {
        assert_eq!(
            not_run_message(&not_run(message)),
            Some(message),
            "{message:?}"
        );
    }
    for outcome in [
        ExecOutcome::exited(1, "", "plain"),
        ExecOutcome::exited(1, "out", "x\n[not run]"),
        ExecOutcome::exited(2, "", "x\n[not run]"),
        ExecOutcome::exited(1, "", "x[not run]"),
        ExecOutcome {
            status: ExecStatus::TimedOut,
            stdout: String::new(),
            stderr: "[not run]".to_owned(),
        },
    ] {
        assert_eq!(not_run_message(&outcome), None, "{outcome:?}");
    }
}

#[test]
fn calls_that_are_not_sandbox_calls_do_not_render() {
    let call = router_call("c", "lookup", json!({}), ProviderMetadata::new());
    assert!(calls(&call, CONTAINER, REQUEST).is_none());
    assert!(results(&call, &results::failed("x"), REQUEST).is_empty());
}
