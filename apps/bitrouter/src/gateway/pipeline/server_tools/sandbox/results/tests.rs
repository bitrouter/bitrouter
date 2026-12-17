use serde_json::json;

use super::*;
use crate::gateway::pipeline::server_tools::sandbox::edit::{EditError, EditErrorCode};
use bitrouter_ai::conversion::protocol::OutboundAdapter;
use bitrouter_ai::conversion::protocol::responses::ResponsesAdapter;
use bitrouter_ai::types::{Content, GenerationParams, Message, Prompt, Role};

type TestResult = anyhow::Result<()>;

fn outcome(status: ExecStatus, stdout: &str, stderr: &str) -> ExecOutcome {
    ExecOutcome {
        status,
        stdout: stdout.to_owned(),
        stderr: stderr.to_owned(),
    }
}

fn text(execution: &ToolExecution) -> &str {
    match &execution.output {
        ToolResultOutput::Text { value } => value,
        _ => "<not text>",
    }
}

#[test]
fn a_command_reads_as_stdout_then_stderr_then_its_status() {
    for (outcome, expected) in [
        (outcome(ExecStatus::Exited(0), "a\n", ""), "a\n"),
        (outcome(ExecStatus::Exited(0), "", ""), "[no output]"),
        (
            outcome(ExecStatus::Exited(0), "a\n", "warn\n"),
            "a\n[stderr]\nwarn\n",
        ),
        (
            outcome(ExecStatus::Exited(2), "a", "no such file"),
            "a\n[stderr]\nno such file\n[exit code 2]",
        ),
        (outcome(ExecStatus::Exited(1), "", ""), "[exit code 1]"),
        (
            outcome(ExecStatus::TimedOut, "partial", ""),
            "partial\n[timed out]",
        ),
    ] {
        assert_eq!(text(&bash(&outcome)), expected, "{outcome:?}");
    }
}

#[test]
fn a_function_shell_call_labels_several_commands() {
    let one = [outcome(ExecStatus::Exited(0), "a\n", "")];
    assert_eq!(text(&function_shell(&one)), "a\n");
    let several = [
        outcome(ExecStatus::Exited(0), "a\n", ""),
        outcome(ExecStatus::Exited(3), "b", "err\n"),
        outcome(ExecStatus::TimedOut, "", ""),
    ];
    let execution = function_shell(&several);
    assert_eq!(
        text(&execution),
        "[command 1]\na\n[command 2]\nb\n[stderr]\nerr\n[exit code 3]\n[command 3]\n[timed out]"
    );
    assert!(execution.provider_metadata.is_empty());
    assert_eq!(
        execution.detail,
        Some(json!({"kind": "commands", "commands": [
            {"stdout": "a\n", "stderr": "", "outcome": {"type": "exit", "exit_code": 0}},
            {"stdout": "b", "stderr": "err\n", "outcome": {"type": "exit", "exit_code": 3}},
            {"stdout": "", "stderr": "", "outcome": {"type": "timeout"}},
        ]}))
    );
}

#[test]
fn a_native_shell_call_gets_a_completed_shell_call_output() {
    let outcomes = [
        outcome(ExecStatus::Exited(0), "a\n", ""),
        outcome(ExecStatus::TimedOut, "", "late\n"),
    ];
    let entries = json!([
        {"stdout": "a\n", "stderr": "", "outcome": {"type": "exit", "exit_code": 0}},
        {"stdout": "", "stderr": "late\n", "outcome": {"type": "timeout"}},
    ]);
    let execution = native_shell(&outcomes, None);
    assert_eq!(
        execution.output,
        ToolResultOutput::Json {
            value: entries.clone()
        }
    );
    assert_eq!(
        execution.provider_metadata,
        ProviderMetadata::from([(
            "openai".to_owned(),
            json!({"type": "shell_call_output", "item": {"status": "completed"}})
        )])
    );
    assert_eq!(
        execution.detail,
        Some(json!({"kind": "commands", "commands": entries}))
    );
    // A call's `max_output_length` is echoed.
    let capped = native_shell(&outcomes, Some(100));
    assert_eq!(
        capped.provider_metadata["openai"]["item"],
        json!({"status": "completed", "max_output_length": 100})
    );
}

fn patch(exit_code: i32, stdout: &str, stderr: &str) -> PatchOutcome {
    PatchOutcome {
        exit_code,
        stdout: stdout.to_owned(),
        stderr: stderr.to_owned(),
    }
}

#[test]
fn patches_report_their_summary_or_error() {
    let applied = patch(0, "Success. Updated the following files:\nA a.txt\n", "");
    let rejected = patch(1, "", "Failed to read file to update /x: missing\n");

    let native = native_apply_patch(&applied);
    assert_eq!(
        native.output,
        ToolResultOutput::Json {
            value: json!({
                "status": "completed",
                "output": "Success. Updated the following files:\nA a.txt\n"
            })
        }
    );
    assert_eq!(
        native.provider_metadata,
        ProviderMetadata::from([(
            "openai".to_owned(),
            json!({"type": "apply_patch_call_output"})
        )])
    );
    assert_eq!(
        native_apply_patch(&rejected).output,
        ToolResultOutput::Json {
            value: json!({
                "status": "failed",
                "output": "Failed to read file to update /x: missing\n"
            })
        }
    );

    assert_eq!(
        text(&function_apply_patch(&applied)),
        "Success. Updated the following files:\nA a.txt\n"
    );
    let function = function_apply_patch(&rejected);
    assert_eq!(
        text(&function),
        "[stderr]\nFailed to read file to update /x: missing\n[exit code 1]"
    );
    assert_eq!(
        function.detail,
        Some(json!({
            "kind": "patch",
            "exit_code": 1,
            "stdout": "",
            "stderr": "Failed to read file to update /x: missing\n"
        }))
    );
}

#[test]
fn a_restart_is_acknowledged() {
    let execution = bash_restart();
    assert_eq!(text(&execution), "[session restarted]");
    assert_eq!(execution.detail, Some(json!({"kind": "restart"})));
}

fn view(content: &str, start_line: u64, directory: bool) -> EditOutcome {
    let lines = content.split('\n').count() as u64;
    EditOutcome::View(View {
        content: content.to_owned(),
        num_lines: lines,
        start_line,
        total_lines: lines + start_line - 1,
        directory,
    })
}

#[test]
fn an_editor_view_numbers_lines_from_the_first_one_shown() {
    let execution = editor("/tmp/a.txt", &view("beta\ngamma\n", 2, false));
    assert_eq!(
        text(&execution),
        "Here's the result of running `cat -n` on /tmp/a.txt:\n     2\tbeta\n     3\tgamma\n     4\t"
    );
    assert_eq!(
        execution.detail,
        Some(json!({
            "kind": "view",
            "file_type": "text",
            "content": "beta\ngamma\n",
            "num_lines": 3,
            "start_line": 2,
            "total_lines": 4
        }))
    );
    let listing = editor("/tmp", &view("/tmp\n/tmp/a.txt\n", 1, true));
    assert_eq!(
        text(&listing),
        "Here's the files and directories up to 2 levels deep in /tmp, excluding hidden items:\n\
         /tmp\n/tmp/a.txt\n"
    );
    assert_eq!(
        listing.detail.as_ref().map(|detail| &detail["file_type"]),
        Some(&json!("directory"))
    );
}

#[test]
fn the_marker_of_a_capped_view_is_not_numbered() {
    let capped = EditOutcome::View(View {
        content: "alpha\nbeta\n[... 90 bytes omitted; use view_range to see more ...]".into(),
        num_lines: 2,
        start_line: 1,
        total_lines: 40,
        directory: false,
    });
    assert_eq!(
        text(&editor("/tmp/a.txt", &capped)),
        "Here's the result of running `cat -n` on /tmp/a.txt:\n     1\talpha\n     2\tbeta\n\
         [... 90 bytes omitted; use view_range to see more ...]"
    );
}

#[test]
fn editor_changes_confirm_in_one_line_with_their_hunk() {
    let created = editor(
        "/a",
        &EditOutcome::Created {
            is_file_update: false,
        },
    );
    assert_eq!(text(&created), "File created successfully at: /a");
    assert_eq!(
        created.detail,
        Some(json!({"kind": "create", "is_file_update": false}))
    );
    let overwritten = editor(
        "/a",
        &EditOutcome::Created {
            is_file_update: true,
        },
    );
    assert_eq!(text(&overwritten), "File overwritten successfully at: /a");

    let hunk = Hunk {
        old_start: 1,
        old_lines: 3,
        new_start: 1,
        new_lines: 3,
        lines: vec![
            " alpha".into(),
            "-beta".into(),
            "+BETA".into(),
            " gamma".into(),
        ],
    };
    let edited = editor("/a", &EditOutcome::Edited(hunk));
    assert_eq!(
        text(&edited),
        "The file /a has been edited:\n@@ -1,3 +1,3 @@\n alpha\n-beta\n+BETA\n gamma"
    );
    assert_eq!(
        edited.detail,
        Some(json!({
            "kind": "edit",
            "old_start": 1,
            "old_lines": 3,
            "new_start": 1,
            "new_lines": 3,
            "lines": [" alpha", "-beta", "+BETA", " gamma"]
        }))
    );
}

#[test]
fn an_editor_failure_is_an_error_result_with_its_code() {
    let error = EditError {
        code: EditErrorCode::FileNotFound,
        message: "The path /a does not exist.".to_owned(),
    };
    let execution = editor("/a", &EditOutcome::Failed(error.clone()));
    assert_eq!(execution, editor_error(&error));
    assert_eq!(
        execution.output,
        ToolResultOutput::ErrorText {
            value: "The path /a does not exist.".to_owned()
        }
    );
    assert_eq!(
        execution.detail,
        Some(json!({
            "kind": "edit_error",
            "error_code": "file_not_found",
            "error_message": "The path /a does not exist."
        }))
    );
}

#[test]
fn failures_keep_native_results_well_formed() {
    let shell = failed_native_shell("container not found", Some(50));
    assert_eq!(
        shell.output,
        ToolResultOutput::Json {
            value: json!([{
                "stdout": "",
                "stderr": "container not found",
                "outcome": {"type": "exit", "exit_code": 1}
            }])
        }
    );
    assert_eq!(
        shell.provider_metadata["openai"],
        json!({"type": "shell_call_output", "item": {"status": "completed", "max_output_length": 50}})
    );
    assert_eq!(
        shell.detail,
        Some(json!({"kind": "failed", "message": "container not found"}))
    );

    let patch = failed_native_apply_patch("timed out");
    assert_eq!(
        patch.output,
        ToolResultOutput::Json {
            value: json!({"status": "failed", "output": "timed out"})
        }
    );
    assert_eq!(
        patch.provider_metadata["openai"],
        json!({"type": "apply_patch_call_output"})
    );

    let other = failed("denied");
    assert_eq!(
        other.output,
        ToolResultOutput::ErrorText {
            value: "denied".to_owned()
        }
    );
    assert!(other.provider_metadata.is_empty());
}

/// Render a request whose last turn answers the native call `call` with
/// `execution`, and return the input item of the answer.
fn replayed_answer(call: Content, execution: ToolExecution) -> anyhow::Result<Value> {
    let Content::ToolCall { id, name, .. } = &call else {
        anyhow::bail!("not a call");
    };
    let answer = Content::ToolResult {
        call_id: id.clone(),
        tool_name: Some(name.clone()),
        output: execution.output,
        dynamic: false,
        provider_metadata: execution.provider_metadata,
    };
    let prompt = Prompt {
        model: "m".to_owned(),
        system: None,
        system_provider_metadata: ProviderMetadata::new(),
        messages: vec![
            Message::text(Role::User, "go"),
            Message {
                prefix: None,
                role: Role::Assistant,
                content: vec![call],
            },
            Message {
                prefix: None,
                role: Role::Tool,
                content: vec![answer],
            },
        ],
        tools: Vec::new(),
        params: GenerationParams::default(),
        response_format: None,
        tool_choice: None,
        stream: false,
    };
    let body = ResponsesAdapter.render_request(&prompt)?;
    body["input"]
        .as_array()
        .and_then(|items| items.last())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no input items in {body}"))
}

fn native_call(name: &str, kind: &str, arguments: Value) -> Content {
    Content::ToolCall {
        id: "call_1".to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_string(),
        provider_executed: false,
        dynamic: false,
        provider_metadata: ProviderMetadata::from([(
            "openai".to_owned(),
            json!({"type": kind, "item": {"status": "completed", "environment": null}}),
        )]),
    }
}

#[test]
fn native_outputs_replay_as_native_input_items() -> TestResult {
    let shell = native_call(
        "shell",
        "shell_call",
        json!({"commands": ["ls"], "timeout_ms": null, "max_output_length": 100}),
    );
    let outcomes = [outcome(ExecStatus::Exited(0), "a\n", "")];
    assert_eq!(
        replayed_answer(shell, native_shell(&outcomes, Some(100)))?,
        json!({
            "type": "shell_call_output",
            "call_id": "call_1",
            "status": "completed",
            "max_output_length": 100,
            "output": [{"stdout": "a\n", "stderr": "", "outcome": {"type": "exit", "exit_code": 0}}]
        })
    );

    let apply_patch = native_call(
        "apply_patch",
        "apply_patch_call",
        json!({"operation": {"type": "delete_file", "path": "a.txt"}}),
    );
    assert_eq!(
        replayed_answer(
            apply_patch,
            native_apply_patch(&patch(
                0,
                "Success. Updated the following files:\nD a.txt\n",
                ""
            ))
        )?,
        json!({
            "type": "apply_patch_call_output",
            "call_id": "call_1",
            "status": "completed",
            "output": "Success. Updated the following files:\nD a.txt\n"
        })
    );
    Ok(())
}
