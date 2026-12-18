use serde_json::{Value, json};

use super::*;
use crate::gateway::pipeline::server_tools::sandbox::edit::{EditOutcome, Hunk, View};
use crate::gateway::pipeline::server_tools::sandbox::results;
use bitrouter_ai::conversion::protocol::InboundAdapter;
use bitrouter_ai::conversion::protocol::messages::MessagesAdapter;
use bitrouter_ai::conversion::stream::SseFrame;
use bitrouter_ai::types::{
    FinishReason, GenerateResult, GenerationParams, Message, Prompt, Role, StreamPart, Usage,
};

type TestResult = anyhow::Result<()>;

fn full_id() -> RenderedId {
    RenderedId {
        c: "call_abc".to_owned(),
        k: CallKind::NativeShell,
        i: 1,
        n: 3,
        a: Some("{\"commands\": 1}".to_owned()),
        x: Some(json!({"commands": null, "timeout_ms": 500})),
        e: Some(String::new()),
        m: ProviderMetadata::from([(
            "openai".to_owned(),
            json!({"type": "shell_call", "item": {"status": "completed"}}),
        )]),
    }
}

fn minimal_id() -> RenderedId {
    RenderedId {
        c: "toolu_01".to_owned(),
        k: CallKind::Bash,
        i: 0,
        n: 1,
        a: None,
        x: None,
        e: None,
        m: ProviderMetadata::new(),
    }
}

/// The marker and version of an id rendered for a client of `protocol`.
fn prefix(protocol: ClientProtocol) -> &'static str {
    match protocol {
        ClientProtocol::Messages => "srvtoolu_br1_",
        ClientProtocol::Responses => "call_br1_",
    }
}

/// The JSON a rendered Messages id carries.
fn payload(id: &str) -> anyhow::Result<Value> {
    let encoded = id
        .strip_prefix("srvtoolu_br1_")
        .ok_or_else(|| anyhow::anyhow!("{id} has no version"))?;
    Ok(serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded)?)?)
}

#[test]
fn ids_are_self_contained_and_round_trip() -> TestResult {
    for protocol in [ClientProtocol::Messages, ClientProtocol::Responses] {
        for id in [full_id(), minimal_id()] {
            let encoded = id.encode(protocol);
            assert!(
                encoded.starts_with(prefix(protocol))
                    && encoded
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'),
                "{encoded}"
            );
            assert_eq!(rendered_for(&encoded), Some(protocol));
            assert_eq!(RenderedId::decode(&encoded, protocol), Ok(id.clone()));
            // An id is decoded only for the protocol it was rendered for.
            let other = match protocol {
                ClientProtocol::Messages => ClientProtocol::Responses,
                ClientProtocol::Responses => ClientProtocol::Messages,
            };
            assert!(RenderedId::decode(&encoded, other).is_err());
        }
    }
    // Defaults are left out.
    assert_eq!(
        payload(&minimal_id().encode(ClientProtocol::Messages))?,
        json!({"c": "toolu_01", "k": "bash"})
    );
    assert_eq!(
        payload(&full_id().encode(ClientProtocol::Messages))?,
        json!({
            "c": "call_abc",
            "k": "native_shell",
            "i": 1,
            "n": 3,
            "a": "{\"commands\": 1}",
            "x": {"commands": null, "timeout_ms": 500},
            "e": "",
            "m": {"openai": {"type": "shell_call", "item": {"status": "completed"}}}
        })
    );
    Ok(())
}

#[test]
fn vendor_ids_are_not_rendered_ids() {
    for id in [
        "srvtoolu_01ABCdef",
        "toolu_01ABC",
        "call_brXyZ123abc",
        "call_br_",
        "call_br1",
        "call_abc_def",
        "fc_br1_x",
    ] {
        assert_eq!(rendered_for(id), None, "{id}");
    }
    // Any version of a rendered shape is recognized, so an unknown one is
    // refused rather than passed upstream.
    assert_eq!(
        rendered_for("call_br9_e30"),
        Some(ClientProtocol::Responses)
    );
    assert_eq!(
        rendered_for("srvtoolu_br9_e30"),
        Some(ClientProtocol::Messages)
    );
}

#[test]
fn an_unknown_version_or_a_corrupt_id_does_not_decode() {
    for protocol in [ClientProtocol::Messages, ClientProtocol::Responses] {
        let marker = prefix(protocol);
        let encoded = minimal_id().encode(protocol);
        let unknown = encoded.replacen(marker, &marker.replace('1', "2"), 1);
        assert!(
            RenderedId::decode(&unknown, protocol)
                .is_err_and(|error| error.contains("unknown rendering version"))
        );
        let encode = |json: Value| format!("{marker}{}", URL_SAFE_NO_PAD.encode(json.to_string()));
        for corrupt in [
            marker.trim_end_matches('_').to_owned(),
            format!("{marker}!!"),
            format!("{encoded}="),
            format!("{marker}{}", URL_SAFE_NO_PAD.encode("not json")),
            encode(json!({"c": "a", "k": "bash", "z": 1})),
            encode(json!({"c": "a", "k": "telnet"})),
            encode(json!({"c": "", "k": "bash"})),
            encode(json!({"c": "a", "k": "bash", "i": 2, "n": 2})),
            encode(json!({"c": "a", "k": "bash", "n": 0})),
            "srvtoolu_01abc".to_owned(),
            "call_abc".to_owned(),
        ] {
            assert!(RenderedId::decode(&corrupt, protocol).is_err(), "{corrupt}");
        }
    }
}

#[test]
fn a_timeout_renders_as_exit_124_with_a_note_and_reads_back() -> TestResult {
    let outcome = |status, stdout: &str, stderr: &str| ExecOutcome {
        status,
        stdout: stdout.to_owned(),
        stderr: stderr.to_owned(),
    };
    for original in [
        outcome(ExecStatus::TimedOut, "partial\n", ""),
        outcome(ExecStatus::TimedOut, "", "err"),
        outcome(ExecStatus::TimedOut, "", "err\n"),
        outcome(ExecStatus::TimedOut, "", "\n"),
        outcome(
            ExecStatus::TimedOut,
            "",
            "[never started: the call ran out of time waiting for a command slot]",
        ),
        outcome(ExecStatus::Exited(124), "", "plain"),
        outcome(ExecStatus::Exited(124), "", "\n[timed out]"),
        outcome(ExecStatus::Exited(0), "ok\n", ""),
        outcome(ExecStatus::Exited(-1), "", "signal"),
    ] {
        let ResultContent::Command {
            stdout,
            stderr,
            return_code,
            ..
        } = command_content(&original)
        else {
            anyhow::bail!("not a command result");
        };
        if original.status == ExecStatus::TimedOut {
            assert_eq!(return_code, 124);
            assert!(stderr.ends_with("[timed out]"), "{stderr:?}");
        }
        assert_eq!(
            command_outcome(&stdout, &stderr, return_code),
            Some(original)
        );
    }
    Ok(())
}

fn router_call(id: &str, name: &str, arguments: Value) -> RouterCall {
    RouterCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_string(),
        provider_metadata: ProviderMetadata::new(),
    }
}

fn exited(code: i32, stdout: &str, stderr: &str) -> ExecOutcome {
    ExecOutcome {
        status: ExecStatus::Exited(code),
        stdout: stdout.to_owned(),
        stderr: stderr.to_owned(),
    }
}

/// The calls and executions of the measured `t4_editor` and `t5_exit_and_big`
/// responses, with the measured result content of each call.
fn measured() -> Vec<(RouterCall, ToolExecution, Value)> {
    let editor = "str_replace_based_edit_tool";
    vec![
        (
            router_call(
                "toolu_1",
                editor,
                json!({"command": "create", "path": "/tmp/ed.txt", "file_text": "alpha\nbeta\ngamma\n"}),
            ),
            results::editor(
                "/tmp/ed.txt",
                &EditOutcome::Created {
                    is_file_update: false,
                },
            ),
            json!({"type": "text_editor_code_execution_create_result", "is_file_update": false}),
        ),
        (
            router_call(
                "toolu_2",
                editor,
                json!({"command": "view", "path": "/tmp/ed.txt"}),
            ),
            results::editor(
                "/tmp/ed.txt",
                &EditOutcome::View(View {
                    content: "alpha\nbeta\ngamma\n".to_owned(),
                    num_lines: 4,
                    start_line: 1,
                    total_lines: 4,
                    directory: false,
                }),
            ),
            json!({
                "type": "text_editor_code_execution_view_result",
                "file_type": "text",
                "content": "alpha\nbeta\ngamma\n",
                "num_lines": 4,
                "start_line": 1,
                "total_lines": 4
            }),
        ),
        (
            router_call(
                "toolu_3",
                editor,
                json!({"command": "str_replace", "path": "/tmp/ed.txt", "old_str": "beta", "new_str": "BETA"}),
            ),
            results::editor(
                "/tmp/ed.txt",
                &EditOutcome::Edited(Hunk {
                    old_start: 1,
                    old_lines: 3,
                    new_start: 1,
                    new_lines: 3,
                    lines: [" alpha", "-beta", "+BETA", " gamma"]
                        .map(str::to_owned)
                        .to_vec(),
                }),
            ),
            json!({
                "type": "text_editor_code_execution_str_replace_result",
                "old_start": 1,
                "old_lines": 3,
                "new_start": 1,
                "new_lines": 3,
                "lines": [" alpha", "-beta", "+BETA", " gamma"]
            }),
        ),
        (
            router_call(
                "toolu_4",
                editor,
                json!({"command": "view", "path": "/tmp/gone.txt"}),
            ),
            results::failed("Tool response parsing error"),
            json!({
                "type": "text_editor_code_execution_tool_result_error",
                "error_code": "unavailable",
                "error_message": "Tool response parsing error"
            }),
        ),
        (
            router_call(
                "toolu_5",
                "bash",
                json!({"command": "echo to-stdout; echo to-stderr 1>&2; exit 7"}),
            ),
            results::bash(&exited(7, "to-stdout\n", "to-stderr\n")),
            json!({
                "type": "bash_code_execution_result",
                "stdout": "to-stdout\n",
                "stderr": "to-stderr\n",
                "return_code": 7,
                "content": []
            }),
        ),
    ]
}

fn request_prompt() -> Prompt {
    Prompt {
        model: "claude-haiku-5-5".to_owned(),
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

fn container() -> ProviderMetadata {
    anthropic(
        json!({"container": {"id": "container_br00ff", "expires_at": "2026-12-16T06:21:40Z"}}),
    )
}

fn usage() -> Usage {
    Usage {
        prompt_tokens: 10,
        completion_tokens: 5,
        ..Default::default()
    }
}

#[test]
fn a_response_has_the_measured_blocks_and_container() -> TestResult {
    let cases = measured();
    let mut content = Vec::new();
    let mut expected = Vec::new();
    let mut results_expected = Vec::new();
    for (call, execution, measured) in &cases {
        let calls = messages_calls(call).ok_or_else(|| anyhow::anyhow!("no rendering"))?;
        let items = messages_results(call, execution);
        for item in &calls {
            let RenderedItem::Call {
                id,
                name,
                arguments,
                ..
            } = item
            else {
                anyhow::bail!("not a call: {item:?}");
            };
            let input: Value = serde_json::from_str(arguments)?;
            expected.push(json!({
                "type": "server_tool_use",
                "id": id,
                "name": name,
                "input": input,
                "caller": {"type": "direct"}
            }));
            results_expected.push(json!({
                "type": format!("{name}_tool_result"),
                "tool_use_id": id,
                "content": measured
            }));
        }
        content.extend(calls.into_iter().map(RenderedItem::into_content));
        content.extend(items.into_iter().map(RenderedItem::into_content));
    }
    let result = GenerateResult {
        content,
        usage: Some(usage()),
        finish_reason: Some(FinishReason::Stop),
        response_id: None,
        stop_details: None,
        provider_metadata: container(),
    };
    let body = MessagesAdapter.render_response(&result, &request_prompt(), "msg_1")?;
    let blocks = body["content"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("no content"))?;
    // Each call is followed by its result here, as the cases interleave them.
    let paired: Vec<Value> = expected
        .into_iter()
        .zip(results_expected)
        .flat_map(|(call, result)| [call, result])
        .collect();
    assert_eq!(blocks, &paired);
    // The measured key order.
    assert_eq!(
        blocks.first().map(|block| {
            block
                .as_object()
                .map(|fields| fields.keys().cloned().collect::<Vec<_>>())
        }),
        Some(Some(
            ["type", "id", "name", "input", "caller"]
                .map(str::to_owned)
                .to_vec()
        ))
    );
    assert_eq!(
        body["container"],
        json!({"id": "container_br00ff", "expires_at": "2026-12-16T06:21:40Z"})
    );
    Ok(())
}

/// The `data` of every frame, parsed.
fn events(frames: &[SseFrame]) -> anyhow::Result<Vec<Value>> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            SseFrame::Event { data, .. } => Some(serde_json::from_str(data).map_err(Into::into)),
            SseFrame::Comment(_) => None,
        })
        .collect()
}

#[test]
fn a_stream_has_whole_blocks_and_the_container_in_the_terminal_delta() -> TestResult {
    let call = router_call("toolu_1", "bash", json!({"command": "echo streamed-ok"}));
    let execution = results::bash(&exited(0, "streamed-ok\n", ""));
    let mut parts: Vec<StreamPart> = messages_calls(&call)
        .ok_or_else(|| anyhow::anyhow!("no rendering"))?
        .into_iter()
        .chain(messages_results(&call, &execution))
        .map(RenderedItem::into_part)
        .collect();
    let id = match parts.first() {
        Some(StreamPart::ServerToolCall { id, .. }) => id.clone(),
        other => anyhow::bail!("not a call: {other:?}"),
    };
    parts.extend([
        StreamPart::TextDelta {
            text: "done".to_owned(),
        },
        StreamPart::ResponseMetadata {
            provider_metadata: container(),
        },
        StreamPart::Usage { usage: usage() },
        StreamPart::Finish {
            reason: FinishReason::Stop,
        },
    ]);
    let mut encoder = MessagesAdapter.stream_encoder("msg_1", "claude-haiku-5-5");
    let mut frames = Vec::new();
    for part in &parts {
        frames.extend(encoder.encode(part)?);
    }
    frames.extend(encoder.finish()?);
    let events = events(&frames)?;
    let starts: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "content_block_start")
        .map(|event| &event["content_block"])
        .collect();
    assert_eq!(
        starts.get(..2),
        Some(
            &[
                &json!({
                    "type": "server_tool_use",
                    "id": id,
                    "name": "bash_code_execution",
                    "input": {},
                    "caller": {"type": "direct"}
                }),
                &json!({
                    "type": "bash_code_execution_tool_result",
                    "tool_use_id": id,
                    "content": {
                        "type": "bash_code_execution_result",
                        "stdout": "streamed-ok\n",
                        "stderr": "",
                        "return_code": 0,
                        "content": []
                    }
                }),
            ][..]
        )
    );
    let input: Vec<&Value> = events
        .iter()
        .filter(|event| event["delta"]["type"] == "input_json_delta")
        .map(|event| &event["delta"]["partial_json"])
        .collect();
    assert_eq!(input, [&json!("{\"command\":\"echo streamed-ok\"}")]);
    let terminal = events
        .iter()
        .find(|event| event["type"] == "message_delta")
        .ok_or_else(|| anyhow::anyhow!("no message_delta"))?;
    assert_eq!(terminal["delta"]["stop_reason"], "end_turn");
    assert_eq!(
        terminal["delta"]["container"],
        json!({"id": "container_br00ff", "expires_at": "2026-12-16T06:21:40Z"})
    );
    Ok(())
}

#[test]
fn calls_that_are_not_sandbox_calls_do_not_render() {
    let call = router_call("c", "lookup", json!({}));
    assert!(messages_calls(&call).is_none());
    assert!(messages_results(&call, &results::failed("x")).is_empty());
}

#[test]
fn a_restart_and_an_unrunnable_input_show_the_marker_or_nothing() -> TestResult {
    let shown = |call: RouterCall| -> anyhow::Result<Vec<(String, Value, Value)>> {
        let calls = messages_calls(&call).ok_or_else(|| anyhow::anyhow!("no rendering"))?;
        calls
            .into_iter()
            .map(|item| match item {
                RenderedItem::Call {
                    id,
                    name,
                    arguments,
                    ..
                } => Ok((name, serde_json::from_str(&arguments)?, payload(&id)?)),
                other => anyhow::bail!("not a call: {other:?}"),
            })
            .collect()
    };
    assert_eq!(
        shown(router_call("t", "bash", json!({"restart": true})))?,
        [(
            "bash_code_execution".to_owned(),
            json!({"command": RESTART_MARKER}),
            json!({"c": "t", "k": "bash", "a": "{\"restart\":true}"})
        )]
    );
    assert_eq!(
        shown(router_call("t", "shell", json!({"commands": []})))?,
        [(
            "bash_code_execution".to_owned(),
            json!({"command": ""}),
            json!({"c": "t", "k": "function_shell", "a": "{\"commands\":[]}"})
        )]
    );
    let mut raw = router_call("t", "str_replace_based_edit_tool", json!({}));
    raw.arguments = "not json".to_owned();
    assert_eq!(
        shown(raw)?,
        [(
            "text_editor_code_execution".to_owned(),
            json!({}),
            json!({"c": "t", "k": "editor", "a": "not json"})
        )]
    );
    Ok(())
}
