//! Client-side tools are forwarded to the provider and never executed by Core.
use super::*;
use bitrouter_ai::executions::{FinishReason, OutputData};

/// Native tool definitions and a forced tool choice for one protocol.
pub(super) fn tools(protocol: &str) -> (Value, Value) {
    let schema = json!({"type":"object","properties":{"q":{"type":"string"}},"required":["q"]});
    match protocol {
        "messages" => (
            json!([{"name":"lookup","description":"Look up a fact","input_schema":schema}]),
            json!({"type":"tool","name":"lookup"}),
        ),
        "responses" => (
            json!([{"type":"function","name":"lookup","description":"Look up a fact","parameters":schema}]),
            json!({"type":"function","name":"lookup"}),
        ),
        _ => (
            json!([{"type":"function","function":{"name":"lookup","description":"Look up a fact","parameters":schema}}]),
            json!({"type":"function","function":{"name":"lookup"}}),
        ),
    }
}

pub(super) fn sse(events: &[Value], named: bool) -> Result<String> {
    Ok(events
        .iter()
        .map(|event| {
            let data = serde_json::to_string(event)?;
            Ok(match event["type"].as_str().filter(|_| named) {
                Some(kind) => format!("event: {kind}\ndata: {data}\n\n"),
                None => format!("data: {data}\n\n"),
            })
        })
        .collect::<Result<Vec<_>>>()?
        .concat())
}

/// A provider reply whose only output is a call of the `lookup` tool.
pub(super) fn tool_call_reply(protocol: &str, streamed: bool) -> Result<String> {
    let usage = full_usage(protocol);
    let arguments = r#"{"q":"capital"}"#;
    Ok(match (protocol, streamed) {
        ("messages", false) => serde_json::to_string(&json!({
            "id":"msg_tools","type":"message","role":"assistant","model":"model-a",
            "content":[{"type":"tool_use","id":"toolu_1","name":"lookup","input":{"q":"capital"}}],
            "stop_reason":"tool_use","stop_sequence":null,"usage":usage
        }))?,
        ("messages", true) => sse(
            &[
                json!({"type":"message_start","message":{"id":"msg_tools","type":"message","role":"assistant","model":"model-a","content":[],"stop_reason":null,"stop_sequence":null,"usage":usage}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"lookup","input":{}}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":arguments}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":7}}),
                json!({"type":"message_stop"}),
            ],
            true,
        )?,
        ("responses", _) => {
            let item = json!({"id":"fc_1","type":"function_call","status":"completed",
                "call_id":"call_1","name":"lookup","arguments":arguments});
            let response = json!({"id":"resp_tools","object":"response","created_at":0,
                "status":"completed","model":"model-a","output":[item],"usage":usage});
            if streamed {
                sse(
                    &[
                        json!({"type":"response.created","response":{"id":"resp_tools","status":"in_progress"}}),
                        json!({"type":"response.output_item.added","output_index":0,
                            "item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"lookup","arguments":""}}),
                        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":arguments}),
                        json!({"type":"response.completed","response":response}),
                    ],
                    true,
                )?
            } else {
                serde_json::to_string(&response)?
            }
        }
        (_, false) => serde_json::to_string(&json!({
            "id":"chatcmpl-tools","object":"chat.completion","created":0,"model":"model-a",
            "choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[
                {"id":"call_1","type":"function","function":{"name":"lookup","arguments":arguments}}
            ]},"finish_reason":"tool_calls"}],
            "usage":usage
        }))?,
        (_, true) => {
            let chunk = |choices: Value, usage: Value| {
                json!({"id":"chatcmpl-tools","object":"chat.completion.chunk","created":0,
                    "model":"model-a","choices":choices,"usage":usage})
            };
            let mut body = sse(
                &[
                    chunk(
                        json!([{"index":0,"delta":{"role":"assistant","content":null,"tool_calls":[
                            {"index":0,"id":"call_1","type":"function","function":{"name":"lookup","arguments":""}}
                        ]},"finish_reason":null}]),
                        Value::Null,
                    ),
                    chunk(
                        json!([{"index":0,"delta":{"tool_calls":[
                            {"index":0,"function":{"arguments":arguments}}
                        ]},"finish_reason":null}]),
                        Value::Null,
                    ),
                    chunk(
                        json!([{"index":0,"delta":{},"finish_reason":"tool_calls"}]),
                        Value::Null,
                    ),
                    chunk(json!([]), usage),
                ],
                false,
            )?;
            body.push_str("data: [DONE]\n\n");
            body
        }
    })
}

/// The tool definition names `lookup` in the protocol's native shape.
fn names_lookup(protocol: &str, tools: &Value) -> bool {
    tools.as_array().is_some_and(|tools| {
        tools.iter().any(|tool| {
            let name = if protocol == "chat_completions" {
                &tool["function"]["name"]
            } else {
                &tool["name"]
            };
            name == "lookup"
        })
    })
}

#[tokio::test]
async fn named_tools_are_forwarded_once_and_tool_calls_settle_the_receipt() -> Result<()> {
    for protocol in ["chat_completions", "messages", "responses"] {
        for streamed in [false, true] {
            let mut h = Harness::with_reply(
                protocol,
                StatusCode::OK,
                tool_call_reply(protocol, streamed)?,
                streamed,
                None,
            )
            .await?;
            let (definitions, choice) = tools(protocol);
            h.request["tools"] = definitions;
            h.request["tool_choice"] = choice.clone();
            let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
            let submission: Submission = serde_json::from_value(json!({
                "spec_version": bitrouter_ai::executions::SPEC_VERSION,
                "routing": {"policy": h.revision.revision_id},
                "input": {"protocol": protocol, "body": h.request}
            }))?;
            let headers = (protocol == "messages").then(|| MessagesHeaders {
                version: Some("2023-06-01".into()),
                beta: Vec::new(),
            });
            let Submitted::Opened(mut stream) = client
                .put_execution("ex_tools", &submission, headers.as_ref())
                .await?
            else {
                anyhow::bail!("expected first {protocol} submission");
            };
            let sent = tokio::time::timeout(TIMEOUT, h.received.recv())
                .await?
                .context("provider request")?;
            ensure!(
                names_lookup(protocol, &sent["tools"]),
                "{protocol} stream={streamed}: tools not forwarded: {sent}"
            );
            ensure!(
                sent["tool_choice"] == choice,
                "{protocol} stream={streamed}: tool choice not forwarded as sent: {sent}"
            );
            let mut called = false;
            let mut inline = None;
            while let Some(Ok(event)) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
                match event {
                    Event::Output(frame) => {
                        if let OutputData::Json(body) = &frame.data {
                            called |= body.as_json().contains("lookup");
                        }
                    }
                    Event::Receipt(receipt) => inline = Some(receipt),
                    Event::ExecutionError(error) => anyhow::bail!("tool output failed: {error:?}"),
                    Event::SourceEvidence(_) => {
                        anyhow::bail!("unrequested private source evidence")
                    }
                }
            }
            ensure!(
                called,
                "{protocol} stream={streamed}: no native tool call output"
            );
            let receipt = inline.context("inline receipt")?;
            ensure!(
                receipt.state == bitrouter_ai::executions::Outcome::Succeeded
                    && receipt.attempts.len() == 1
                    && receipt.attempts[0].finish_reason == Some(FinishReason::ToolCalls),
                "{protocol} stream={streamed}: {receipt:?}"
            );
            let view = client.get_execution("ex_tools").await?;
            ensure!(
                view.state == State::Succeeded && view.receipt.as_ref() == Some(receipt.as_ref())
            );
            // Core runs no tool loop: the tool call ends the execution.
            ensure!(h.calls.load(Ordering::SeqCst) == 1);
            h.fixture.service.shutdown().await?;
        }
    }
    Ok(())
}

/// Submit `body` and return the provider's first request body.
async fn forwarded(h: &mut Harness, protocol: &str, beta: &[&str]) -> Result<Value> {
    let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
    let submission: Submission = serde_json::from_value(json!({
        "spec_version": bitrouter_ai::executions::SPEC_VERSION,
        "routing": {"policy": h.revision.revision_id},
        "input": {"protocol": protocol, "body": h.request}
    }))?;
    let headers = (protocol == "messages").then(|| MessagesHeaders {
        version: Some("2023-06-01".into()),
        beta: beta.iter().map(|beta| (*beta).to_owned()).collect(),
    });
    let Submitted::Opened(mut stream) = client
        .put_execution("ex_history", &submission, headers.as_ref())
        .await?
    else {
        anyhow::bail!("expected first {protocol} submission");
    };
    let sent = tokio::time::timeout(TIMEOUT, h.received.recv())
        .await?
        .context("provider request")?;
    while tokio::time::timeout(TIMEOUT, stream.next())
        .await?
        .is_some()
    {}
    Ok(sent)
}

#[tokio::test]
async fn named_tool_results_in_history_reach_the_provider() -> Result<()> {
    for protocol in ["messages", "responses"] {
        let reply = serde_json::to_string(&json_response(protocol, full_usage(protocol))?)?;
        let mut h = Harness::with_reply(protocol, StatusCode::OK, reply, false, None).await?;
        let (definitions, _) = tools(protocol);
        h.request["tools"] = definitions;
        if protocol == "messages" {
            h.request["messages"] = json!([
                {"role":"user","content":"What is the capital?"},
                {"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"lookup","input":{"q":"capital"}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"Paris"}]}
            ]);
        } else {
            h.request["input"] = json!([
                {"role":"user","content":"What is the capital?"},
                {"type":"function_call","call_id":"call_1","name":"lookup","arguments":"{\"q\":\"capital\"}"},
                {"type":"function_call_output","call_id":"call_1","output":"Paris"}
            ]);
        }
        let sent = forwarded(&mut h, protocol, &[]).await?;
        let history = if protocol == "messages" {
            &sent["messages"]
        } else {
            &sent["input"]
        };
        let text = history.to_string();
        ensure!(
            text.contains("Paris") && (text.contains("toolu_1") || text.contains("call_1")),
            "{protocol}: tool result not forwarded: {sent}"
        );
        ensure!(h.calls.load(Ordering::SeqCst) == 1);
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn named_persistent_settings_without_clock_are_refused_before_dispatch() -> Result<()> {
    for background in [None, Some(json!(false)), Some(json!(null))] {
        let mut h = Harness::with_reply(
            "responses",
            StatusCode::OK,
            tool_call_reply("responses", false)?,
            false,
            None,
        )
        .await?;
        h.request["input"] = json!("work");
        h.request["tools"] = json!([]);
        h.request["reasoning"] = json!({"experimental":{"persistent":{"deadline":"24h"}}});
        if let Some(background) = background {
            h.request["background"] = background;
        }
        let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
        let submission: Submission = serde_json::from_value(json!({
            "spec_version":bitrouter_ai::executions::SPEC_VERSION,
            "routing":{"policy":h.revision.revision_id},
            "input":{"protocol":"responses","body":h.request}
        }))?;
        let result = client
            .put_execution("ex_persistent", &submission, None)
            .await;
        ensure!(matches!(&result,Err(ExecutionError::Service(error))
            if error.status==422 && error.body.as_ref().is_some_and(|body|body.error.code=="unsupported_input")));
        ensure!(h.calls.load(Ordering::SeqCst) == 0);
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn named_provider_executed_tools_and_background_are_refused_before_dispatch() -> Result<()> {
    let cases = [
        ("responses", "background", json!(true)),
        ("responses", "background", json!("yes")),
        (
            "responses",
            "reasoning",
            json!({"experimental":{"persistent":{"deadline":"24h"}}}),
        ),
        ("responses", "tools", json!([{"type":"web_search"}])),
        // A hosted tool cannot hide inside a namespace, at any depth.
        (
            "responses",
            "tools",
            json!([{"type":"namespace","name":"ws","tools":[{"type":"web_search"}]}]),
        ),
        (
            "responses",
            "tools",
            json!([{"type":"namespace","name":"outer","tools":[{"type":"namespace","name":"inner","tools":[
                {"type":"mcp","server_label":"x","server_url":"https://mcp.invalid"}
            ]}]}]),
        ),
        ("responses", "tools", json!([{"type":"tool_search"}])),
        // A stored reasoning ID without its encrypted content is hydrated
        // from the upstream account.
        (
            "responses",
            "input",
            json!([{"type":"reasoning","id":"rs_other","summary":[]}]),
        ),
        (
            "responses",
            "input",
            json!([{"type":"reasoning","id":"rs_other","summary":[],"encrypted_content":null}]),
        ),
        (
            "responses",
            "input",
            json!([{"type":"reasoning","id":"rs_other","summary":[],"encrypted_content":""}]),
        ),
        // A shell without an explicit local environment may run in an
        // OpenAI-hosted container.
        ("responses", "tools", json!([{"type":"clock"}])),
        (
            "responses",
            "input",
            json!([{"type":"configuration_update","reasoning":{
                "experimental":{"persistent":{"deadline":"24h"}}
            }}]),
        ),
        (
            "responses",
            "input",
            json!([{"type":"reasoning_deadline","id":"rd_1",
                "deadline":"2026-12-08T14:00:00Z","reason":"activated"}]),
        ),
        ("responses", "tools", json!([{"type":"shell"}])),
        (
            "responses",
            "tools",
            json!([{"type":"shell","environment":{"type":"container_auto"}}]),
        ),
        (
            "responses",
            "tools",
            json!([{"type":"shell","environment":{"type":"container_reference","container_id":"cntr_other"}}]),
        ),
        (
            "responses",
            "tools",
            json!([{"type":"code_interpreter","container":{"type":"auto"}}]),
        ),
        (
            "responses",
            "tools",
            json!([{"type":"file_search","vector_store_ids":["vs_other"]}]),
        ),
        (
            "responses",
            "tools",
            json!([{"type":"mcp","server_label":"x","server_url":"https://mcp.invalid"}]),
        ),
        (
            "messages",
            "tools",
            json!([{"type":"web_search_20250305","name":"web_search"}]),
        ),
        (
            "messages",
            "tools",
            json!([{"type":"code_execution_20250825","name":"code_execution"}]),
        ),
        // Caller-run families match only with a dated version.
        (
            "messages",
            "tools",
            json!([{"type":"computer_use_server","name":"computer"}]),
        ),
        (
            "messages",
            "tools",
            json!([{"type":"bash_latest","name":"bash"}]),
        ),
        (
            "messages",
            "tools",
            json!([{"type":"mcp_toolset","mcp_server_name":"x"}]),
        ),
        (
            "messages",
            "mcp_servers",
            json!([{"type":"url","url":"https://mcp.invalid","name":"x"}]),
        ),
        ("chat_completions", "web_search_options", json!({})),
        // Non-standard members a provider would act on are refused.
        ("chat_completions", "plugins", json!([{"id":"web"}])),
        ("chat_completions", "enable_search", json!(true)),
        ("chat_completions", "service_tier", json!("priority")),
        ("responses", "prompt", json!({"id":"pmpt_other"})),
        ("messages", "container", json!("container_other")),
        ("messages", "service_tier", json!("auto")),
        // Provider file references resolve in the shared upstream account.
        (
            "responses",
            "input",
            json!([{"role":"user","content":[{"type":"input_file","file_id":"file_other"}]}]),
        ),
        (
            "messages",
            "messages",
            json!([{"role":"user","content":[{"type":"document","source":{"type":"file","file_id":"file_other"}}]}]),
        ),
        (
            "chat_completions",
            "messages",
            json!([{"role":"user","content":[{"type":"file","file":{"file_id":"file_other"}}]}]),
        ),
    ];
    for (protocol, member, value) in cases {
        let mut h = Harness::with_reply(
            protocol,
            StatusCode::OK,
            tool_call_reply(protocol, false)?,
            false,
            None,
        )
        .await?;
        h.request[member] = value.clone();
        let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
        let submission: Submission = serde_json::from_value(json!({
            "spec_version": bitrouter_ai::executions::SPEC_VERSION,
            "routing": {"policy": h.revision.revision_id},
            "input": {"protocol": protocol, "body": h.request}
        }))?;
        let headers = (protocol == "messages").then(|| MessagesHeaders {
            version: Some("2023-06-01".into()),
            beta: Vec::new(),
        });
        let result = client
            .put_execution("ex_refused", &submission, headers.as_ref())
            .await;
        // Everything but `background` is refused because it would run or
        // bill inside the upstream account; the error names the remedy.
        ensure!(
            matches!(&result, Err(ExecutionError::Service(error))
                if error.status == 422
                    && error.body.as_ref().is_some_and(|body| body.error.code == "unsupported_input"
                        && (member == "background"
                            || body.error.message.contains("tenant-owned (BYOK)")))),
            "{protocol} {member}={value}: not refused"
        );
        ensure!(h.calls.load(Ordering::SeqCst) == 0);
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn named_messages_betas_outside_the_allowlist_are_dropped() -> Result<()> {
    let reply = serde_json::to_string(&json_response("messages", full_usage("messages"))?)?;
    let mut h = Harness::with_reply("messages", StatusCode::OK, reply, false, None).await?;
    forwarded(
        &mut h,
        "messages",
        &[
            "claude-code-20250219,files-api-2025-04-14",
            "mcp-client-2025-04-04, interleaved-thinking-2025-05-14",
        ],
    )
    .await?;
    let received = h.received_messages_headers.lock().await;
    let beta = received
        .get_all("anthropic-beta")
        .iter()
        .map(|header| header.to_str())
        .collect::<std::result::Result<Vec<_>, _>>()?;
    ensure!(
        beta == ["interleaved-thinking-2025-05-14"],
        "unexpected betas: {beta:?}"
    );
    ensure!(h.calls.load(Ordering::SeqCst) == 1);
    drop(received);
    h.fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn named_caller_run_provider_tools_are_forwarded() -> Result<()> {
    for (protocol, definitions) in [
        (
            "responses",
            json!([
                {"type":"custom","name":"patch","description":"Apply a patch"},
                {"type":"local_shell"},
                {"type":"shell","environment":{"type":"local"}},
                {"type":"apply_patch"},
                {"type":"computer"},
                {"type":"namespace","name":"workspace","description":"Workspace tools","tools":[
                    {"type":"function","name":"read","parameters":{"type":"object"}},
                    {"type":"custom","name":"edit"}
                ]},
                {"type":"namespace","name":"empty","tools":[]}
            ]),
        ),
        (
            "messages",
            json!([
                {"type":"bash_20250124","name":"bash"},
                {"type":"text_editor_20250124","name":"str_replace_editor"},
                {"type":"computer_20250124","name":"computer","display_width_px":1024,"display_height_px":768},
                {"type":"memory_20250818","name":"memory"},
                {"type":"browser_toolset_20260801","name":"browser"},
                {"type":"computer_toolset_20260801","name":"desktop"}
            ]),
        ),
    ] {
        let reply = serde_json::to_string(&json_response(protocol, full_usage(protocol))?)?;
        let mut h = Harness::with_reply(protocol, StatusCode::OK, reply, false, None).await?;
        h.request["tools"] = definitions.clone();
        let sent = forwarded(&mut h, protocol, &[]).await?;
        let kinds = |tools: &Value| -> Vec<String> {
            tools
                .as_array()
                .map(|tools| {
                    tools
                        .iter()
                        .filter_map(|tool| tool["type"].as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        ensure!(
            kinds(&sent["tools"]) == kinds(&definitions),
            "{protocol}: caller-run tools not forwarded: {sent}"
        );
        let nested = sent["tools"].to_string();
        ensure!(
            protocol != "responses" || (nested.contains("\"read\"") && nested.contains("\"edit\"")),
            "namespace tools not forwarded: {sent}"
        );
        ensure!(h.calls.load(Ordering::SeqCst) == 1);
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}

/// A Claude Code turn: its usual betas, a cached system prompt, function
/// tools, context management and a tool result in the history.
#[tokio::test]
async fn named_claude_code_request_is_admitted_and_forwarded() -> Result<()> {
    let reply = serde_json::to_string(&json_response("messages", full_usage("messages"))?)?;
    let mut h = Harness::with_reply("messages", StatusCode::OK, reply, false, None).await?;
    let schema = json!({"type":"object","properties":{"command":{"type":"string"}},"required":["command"],"additionalProperties":false,"$schema":"http://json-schema.org/draft-07/schema#"});
    h.request["system"] = json!([
        {"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude."},
        {"type":"text","text":"Follow the repository rules.","cache_control":{"type":"ephemeral"}}
    ]);
    h.request["messages"] = json!([
        {"role":"user","content":[{"type":"text","text":"List the files."}]},
        {"role":"assistant","content":[{"type":"tool_use","id":"toolu_01","name":"Bash","input":{"command":"ls"}}]},
        {"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_01","content":"Cargo.toml\nsrc","is_error":false},
            {"type":"text","text":"Now read Cargo.toml.","cache_control":{"type":"ephemeral"}}
        ]}
    ]);
    h.request["tools"] = json!([
        {"name":"Bash","description":"Run a shell command.","input_schema":schema},
        {"name":"Read","description":"Read a file.","input_schema":{"type":"object","properties":{"file_path":{"type":"string"}},"required":["file_path"]},"cache_control":{"type":"ephemeral"}}
    ]);
    h.request["tool_choice"] = json!({"type":"auto"});
    h.request["metadata"] = json!({"user_id":"user_0123_account__session_4567"});
    h.request["max_tokens"] = json!(32000);
    h.request["thinking"] = json!({"type":"enabled","budget_tokens":31999});
    h.request["context_management"] =
        json!({"edits":[{"type":"clear_thinking_20251015","keep":"all"}]});
    h.request["temperature"] = json!(1);
    let sent = forwarded(
        &mut h,
        "messages",
        &["claude-code-20250219,context-management-2025-06-27,interleaved-thinking-2025-05-14"],
    )
    .await?;
    ensure!(
        sent["context_management"] == h.request["context_management"],
        "context management not forwarded: {sent}"
    );
    ensure!(
        names(&sent["tools"]) == ["Bash", "Read"],
        "tools not forwarded: {sent}"
    );
    ensure!(
        sent["messages"].to_string().contains("toolu_01"),
        "tool result not forwarded: {sent}"
    );
    let received = h.received_messages_headers.lock().await;
    let beta = received
        .get_all("anthropic-beta")
        .iter()
        .map(|header| header.to_str())
        .collect::<std::result::Result<Vec<_>, _>>()?;
    ensure!(
        beta == ["context-management-2025-06-27,interleaved-thinking-2025-05-14"],
        "unexpected betas: {beta:?}"
    );
    drop(received);
    ensure!(h.calls.load(Ordering::SeqCst) == 1);
    h.fixture.service.shutdown().await?;
    Ok(())
}

fn names(tools: &Value) -> Vec<&str> {
    tools
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["name"].as_str())
                .collect()
        })
        .unwrap_or_default()
}

/// A reasoning item that carries its encrypted content names no stored
/// upstream object, so the provider-side gate admits it. No credential of this
/// tenant recorded producing it, so dispatch drops it instead of failing.
#[tokio::test]
async fn named_encrypted_reasoning_items_pass_the_provider_side_gate() -> Result<()> {
    let reply = serde_json::to_string(&json_response("responses", full_usage("responses"))?)?;
    let mut h = Harness::with_reply("responses", StatusCode::OK, reply, false, None).await?;
    h.request["store"] = json!(false);
    h.request["input"] = json!([
        {"role":"user","content":"What is the capital?"},
        {"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque-1"},
        {"role":"user","content":"And of Italy?"}
    ]);
    let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
    let submission: Submission = serde_json::from_value(json!({
        "spec_version": bitrouter_ai::executions::SPEC_VERSION,
        "routing": {"policy": h.revision.revision_id},
        "input": {"protocol": "responses", "body": h.request}
    }))?;
    let Submitted::Opened(mut stream) = client
        .put_execution("ex_reasoning", &submission, None)
        .await?
    else {
        anyhow::bail!("expected an admitted submission");
    };
    let sent = tokio::time::timeout(TIMEOUT, h.received.recv())
        .await?
        .context("provider request")?;
    ensure!(!sent.to_string().contains("opaque-1"), "{sent}");
    while tokio::time::timeout(TIMEOUT, stream.next())
        .await?
        .is_some_and(|event| event.is_ok())
    {}
    ensure!(h.calls.load(Ordering::SeqCst) == 1);
    h.fixture.service.shutdown().await?;
    Ok(())
}

/// `background: false` or `null` is the synchronous default on every protocol.
/// Only Responses defines the member, so it is not forwarded elsewhere.
/// `prompt_cache_retention` is a documented, non-provider-side member.
#[tokio::test]
async fn named_synchronous_background_and_cache_retention_are_admitted() -> Result<()> {
    for protocol in ["chat_completions", "messages", "responses"] {
        for background in [json!(false), Value::Null] {
            let reply = serde_json::to_string(&json_response(protocol, full_usage(protocol))?)?;
            let mut h = Harness::with_reply(protocol, StatusCode::OK, reply, false, None).await?;
            h.request["background"] = background.clone();
            if protocol != "messages" {
                h.request["prompt_cache_retention"] = json!("24h");
            }
            let sent = forwarded(&mut h, protocol, &[]).await?;
            ensure!(
                (protocol == "responses") || sent.get("background").is_none(),
                "{protocol}: background forwarded: {sent}"
            );
            ensure!(
                protocol == "messages" || sent["prompt_cache_retention"] == "24h",
                "{protocol}: cache retention not forwarded: {sent}"
            );
            ensure!(h.calls.load(Ordering::SeqCst) == 1);
            h.fixture.service.shutdown().await?;
        }
    }
    Ok(())
}
