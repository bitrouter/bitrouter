//! Turns with the hosted tool and client tools through the real codecs: a
//! forced choice of the hosted tool, and mixed turns, streamed and as JSON,
//! and replayed.

use std::collections::VecDeque;
use std::sync::Mutex;

use futures::StreamExt;

use super::super::super::fake::Commands;
use super::*;
use crate::gateway::pipeline::executor::StreamPartStream;
use crate::gateway::pipeline::server_tools::loop_controller::UpstreamTurn;
use crate::gateway::pipeline::server_tools::stream::UpstreamStream;
use crate::gateway::pipeline::types::ExecutionResult;
use bitrouter_ai::conversion::protocol::SseEvent;
use bitrouter_ai::conversion::protocol::chat_completions::ChatCompletionsAdapter;
use bitrouter_ai::conversion::stream::SseFrame;
use bitrouter_ai::types::{GenerateResult, StreamPart};

/// The outbound adapter of `protocol`.
fn outbound(protocol: &ApiProtocol) -> &'static dyn OutboundAdapter {
    match protocol {
        ApiProtocol::Responses => &ResponsesAdapter,
        ApiProtocol::Messages => &MessagesAdapter,
        _ => &ChatCompletionsAdapter,
    }
}

/// The `tool_choice` the upstream of `target` receives for `prompt`.
fn wire_choice(prompt: &Prompt, target: &RoutingTarget) -> anyhow::Result<Value> {
    let body = outbound(&target.api_protocol).render_request(prompt)?;
    Ok(body.get("tool_choice").cloned().unwrap_or(Value::Null))
}

/// A Messages client forcing `code_execution`.
fn forcing_code_execution() -> Prompt {
    let mut request = messages_request();
    request.tool_choice = Some(ToolChoice::Tool {
        name: "code_execution".to_owned(),
    });
    request
}

/// A Responses client forcing a hosted tool with `selector`.
fn forcing_responses(selector: Value) -> Prompt {
    let mut request = responses_request();
    request.params.extra_protocol = Some(ApiProtocol::Responses);
    request
        .params
        .extra
        .insert("tool_choice".to_owned(), selector);
    request
}

/// A forced choice of the hosted tool names the tool of each target's
/// dialect that serves it, in that target's wire form.
#[tokio::test]
async fn a_forced_hosted_tool_choice_names_each_targets_tool() -> TestResult {
    let command = [
        json!({"type": "shell"}),
        json!({"type": "function", "name": "shell"}),
        json!({"type": "tool", "name": "bash"}),
        json!({"type": "tool", "name": "bash"}),
        json!({"type": "function", "function": {"name": "bash"}}),
    ];
    let patch = [
        json!({"type": "apply_patch"}),
        json!({"type": "function", "name": "shell"}),
        json!({"type": "tool", "name": "str_replace_based_edit_tool"}),
        json!({"type": "tool", "name": "str_replace_based_edit_tool"}),
        json!({"type": "function", "function": {"name": "str_replace_based_edit_tool"}}),
    ];
    let mut required = messages_request();
    required.tool_choice = Some(ToolChoice::Required);
    let required_wire = [
        json!("required"),
        json!("required"),
        json!({"type": "any"}),
        json!({"type": "any"}),
        json!("required"),
    ];
    for (label, protocol, request, expected) in [
        (
            "code_execution",
            ClientProtocol::Messages,
            forcing_code_execution(),
            command.clone(),
        ),
        (
            "shell",
            ClientProtocol::Responses,
            forcing_responses(json!({"type": "shell"})),
            command,
        ),
        (
            "apply_patch",
            ClientProtocol::Responses,
            forcing_responses(json!({"type": "apply_patch"})),
            patch,
        ),
        ("any", ClientProtocol::Messages, required, required_wire),
    ] {
        let ctx = ctx(plan(protocol))?;
        let working = working(&request, &ctx).await?;
        for ((target_label, target), expected) in targets().into_iter().zip(expected) {
            let adapted = adapted(&working, &target, &ctx)?;
            assert_eq!(
                wire_choice(&adapted, &target)?,
                expected,
                "{label} for {target_label}"
            );
        }
    }
    Ok(())
}

/// Once a sandbox call of the request has run, a forced choice of the
/// hosted tool is met and the model may answer.
#[tokio::test]
async fn a_forced_hosted_tool_choice_becomes_auto_after_a_sandbox_round() -> TestResult {
    use super::super::super::exec::{ExecOutcome, ExecStatus};

    let outcome = ExecOutcome {
        status: ExecStatus::Exited(0),
        stdout: "ok\n".to_owned(),
        stderr: String::new(),
    };
    let shell_action = json!({"commands": ["ls"], "timeout_ms": null, "max_output_length": null});
    // A round this request ran: the upstream call and its result.
    let ran =
        |name: &str, arguments: &Value, metadata: ProviderMetadata, execution: ToolExecution| {
            [
                Message {
                    prefix: None,
                    role: Role::Assistant,
                    content: vec![Content::ToolCall {
                        id: "call_9".to_owned(),
                        name: name.to_owned(),
                        arguments: arguments.to_string(),
                        provider_executed: false,
                        dynamic: false,
                        provider_metadata: metadata,
                    }],
                },
                Message {
                    prefix: None,
                    role: Role::Tool,
                    content: vec![Content::ToolResult {
                        call_id: "call_9".to_owned(),
                        tool_name: Some(name.to_owned()),
                        output: execution.output,
                        dynamic: false,
                        provider_metadata: execution.provider_metadata,
                    }],
                },
            ]
        };
    for (label, protocol, request, round, target, expected) in [
        (
            "code_execution",
            ClientProtocol::Messages,
            forcing_code_execution(),
            ran(
                "bash",
                &json!({"command": "ls"}),
                ProviderMetadata::new(),
                results::bash(&outcome),
            ),
            target(ApiProtocol::Messages, false, true),
            json!({"type": "auto"}),
        ),
        (
            "shell",
            ClientProtocol::Responses,
            forcing_responses(json!({"type": "shell"})),
            ran(
                "shell",
                &shell_action,
                ProviderMetadata::new(),
                results::function_shell(std::slice::from_ref(&outcome)),
            ),
            target(ApiProtocol::Responses, false, false),
            json!("auto"),
        ),
        (
            "apply_patch",
            ClientProtocol::Responses,
            forcing_responses(json!({"type": "apply_patch"})),
            ran(
                "shell",
                &shell_action,
                openai(json!({"type": "shell_call", "item": {"status": "completed"}})),
                results::native_shell(std::slice::from_ref(&outcome), None),
            ),
            target(ApiProtocol::Responses, true, false),
            json!("auto"),
        ),
    ] {
        let ctx = ctx(plan(protocol))?;
        let mut working = working(&request, &ctx).await?;
        working.messages.extend(round);
        let adapted = adapted(&working, &target, &ctx)?;
        assert_eq!(wire_choice(&adapted, &target)?, expected, "{label}");
    }
    Ok(())
}

/// Answers each non-streaming turn from a script and keeps its prompts.
struct JsonUpstream {
    turns: Mutex<VecDeque<GenerateResult>>,
    prompts: Mutex<Vec<Prompt>>,
}

impl JsonUpstream {
    fn new(turns: Vec<GenerateResult>) -> Self {
        Self {
            turns: Mutex::new(turns.into()),
            prompts: Mutex::new(Vec::new()),
        }
    }

    fn prompts(&self) -> Vec<Prompt> {
        self.prompts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

#[async_trait]
impl UpstreamTurn for JsonUpstream {
    async fn run(
        &self,
        prompt: &Prompt,
        _: &std::collections::BTreeSet<String>,
    ) -> Result<ExecutionResult> {
        self.prompts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(prompt.clone());
        let generation = self
            .turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
            .ok_or_else(|| BitrouterError::internal("no scripted turn left"))?;
        Ok(ExecutionResult {
            provider_id: "p".to_owned(),
            model_id: "m".to_owned(),
            account_label: None,
            result: generation.into(),
            request_duration_ms: 0,
            upstream_duration_ms: None,
            server_tool_calls: Vec::new(),
        })
    }
}

/// Streams each turn from a script of decoded parts.
struct StreamUpstream(Mutex<VecDeque<Vec<StreamPart>>>);

#[async_trait]
impl UpstreamStream for StreamUpstream {
    async fn run(
        &self,
        _prompt: &Prompt,
        _: &std::collections::BTreeSet<String>,
    ) -> Result<StreamPartStream> {
        let parts = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
            .ok_or_else(|| BitrouterError::internal("no scripted turn left"))?;
        Ok(Box::pin(futures::stream::iter(parts.into_iter().map(Ok))))
    }
}

/// Executes the client's `lookup` itself, as if it were a router tool, so a
/// mixed turn's twin continues the loop.
struct StandIn;

#[async_trait]
impl RouterToolset for StandIn {
    async fn list_tools(&self, _ctx: &ToolContext) -> Result<Vec<Tool>> {
        Ok(vec![client_function("lookup")])
    }
    async fn call_tool(&self, _: &str, _: &str, _: &ToolContext) -> Result<ToolResultOutput> {
        Ok(ToolResultOutput::Text {
            value: "sunny".to_owned(),
        })
    }
    fn owns(&self, name: &str) -> bool {
        name == "lookup"
    }
}

/// A loop over a quick fake sandbox, with `others` beside it.
async fn sandbox_loop(others: Vec<Arc<dyn RouterToolset>>) -> anyhow::Result<ServerToolLoop> {
    let toolset = executing_over(
        Arc::new(FakeDriver::with_commands(Commands::Quick)),
        Audit::default(),
    )
    .await?;
    let mut sets: Vec<Arc<dyn RouterToolset>> = vec![Arc::new(toolset)];
    sets.extend(others);
    Ok(ServerToolLoop::new(
        ToolsetRegistry::new(sets),
        ServerToolLoopConfig::default(),
        Arc::new(AllowAll),
    ))
}

fn sse(name: &str, mut body: Value) -> SseEvent {
    body["type"] = json!(name);
    SseEvent {
        event: Some(name.to_owned()),
        data: body.to_string(),
    }
}

/// Decode `events` as an upstream of `adapter` streams them.
fn decode(adapter: &dyn OutboundAdapter, events: &[SseEvent]) -> anyhow::Result<Vec<StreamPart>> {
    let mut decoder = adapter.stream_decoder();
    let mut parts = Vec::new();
    for event in events {
        parts.extend(decoder.decode(event)?);
    }
    parts.extend(decoder.finish()?);
    Ok(parts)
}

/// A Messages upstream turn of `blocks`, as JSON and as a stream.
fn messages_turn(
    blocks: &[Value],
    stop: &str,
) -> anyhow::Result<(GenerateResult, Vec<StreamPart>)> {
    let usage = json!({"input_tokens": 3, "output_tokens": 2});
    let message = json!({
        "id": "msg_up", "type": "message", "role": "assistant", "model": "m",
        "content": blocks, "stop_reason": stop, "stop_sequence": null, "usage": usage,
    });
    let mut events = vec![sse(
        "message_start",
        json!({"message": {"id": "msg_up", "type": "message", "role": "assistant", "model": "m",
            "content": [], "stop_reason": null, "usage": {"input_tokens": 3, "output_tokens": 0}}}),
    )];
    for (index, block) in blocks.iter().enumerate() {
        let (opened, delta) = if block["type"] == "text" {
            (
                json!({"type": "text", "text": ""}),
                json!({"type": "text_delta", "text": block["text"]}),
            )
        } else {
            let mut opened = block.clone();
            opened["input"] = json!({});
            (
                opened,
                json!({"type": "input_json_delta", "partial_json": block["input"].to_string()}),
            )
        };
        events.extend([
            sse(
                "content_block_start",
                json!({"index": index, "content_block": opened}),
            ),
            sse(
                "content_block_delta",
                json!({"index": index, "delta": delta}),
            ),
            sse("content_block_stop", json!({"index": index})),
        ]);
    }
    events.extend([
        sse(
            "message_delta",
            json!({"delta": {"stop_reason": stop, "stop_sequence": null}, "usage": {"output_tokens": 2}}),
        ),
        sse("message_stop", json!({})),
    ]);
    Ok((
        MessagesAdapter.parse_response(message)?,
        decode(&MessagesAdapter, &events)?,
    ))
}

/// A Responses upstream turn of `output`, as JSON and, for messages and
/// function calls, as a stream.
fn responses_turn(output: &[Value]) -> anyhow::Result<(GenerateResult, Vec<StreamPart>)> {
    let response = |status: &str, output: Value| {
        json!({"id": "resp_up", "object": "response", "created_at": 1_700_000_000, "model": "m",
            "status": status, "output": output,
            "usage": {"input_tokens": 3, "output_tokens": 2, "total_tokens": 5}})
    };
    let mut events = vec![sse(
        "response.created",
        json!({"response": response("in_progress", json!([]))}),
    )];
    for (index, item) in output.iter().enumerate() {
        let at = json!({"output_index": index, "item_id": item["id"]});
        let mut opened = item.clone();
        opened["status"] = json!("in_progress");
        let deltas = if item["type"] == "message" {
            let text = &item["content"][0]["text"];
            opened["content"] = json!([]);
            let part = |name: &str, extra: Value| {
                let mut body = at.clone();
                body["content_index"] = json!(0);
                for (key, value) in extra.as_object().into_iter().flatten() {
                    body[key] = value.clone();
                }
                sse(name, body)
            };
            vec![
                part(
                    "response.content_part.added",
                    json!({"part": {"type": "output_text", "text": ""}}),
                ),
                part("response.output_text.delta", json!({"delta": text})),
                part("response.output_text.done", json!({"text": text})),
                part(
                    "response.content_part.done",
                    json!({"part": item["content"][0]}),
                ),
            ]
        } else {
            opened["arguments"] = json!("");
            let mut delta = at.clone();
            delta["delta"] = item["arguments"].clone();
            let mut done = at.clone();
            done["arguments"] = item["arguments"].clone();
            done["name"] = item["name"].clone();
            vec![
                sse("response.function_call_arguments.delta", delta),
                sse("response.function_call_arguments.done", done),
            ]
        };
        events.push(sse(
            "response.output_item.added",
            json!({"output_index": index, "item": opened}),
        ));
        events.extend(deltas);
        events.push(sse(
            "response.output_item.done",
            json!({"output_index": index, "item": item}),
        ));
    }
    events.push(sse(
        "response.completed",
        json!({"response": response("completed", json!(output))}),
    ));
    let parts = if output
        .iter()
        .all(|item| matches!(item["type"].as_str(), Some("message" | "function_call")))
    {
        decode(&ResponsesAdapter, &events)?
    } else {
        Vec::new()
    };
    Ok((
        ResponsesAdapter.parse_response(response("completed", json!(output)))?,
        parts,
    ))
}

fn message_item(id: &str, text: &str) -> Value {
    json!({"id": id, "type": "message", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": text, "annotations": []}]})
}

fn function_item(id: &str, call_id: &str, name: &str, arguments: Value) -> Value {
    json!({"id": id, "type": "function_call", "call_id": call_id, "name": name,
        "arguments": arguments.to_string(), "status": "completed"})
}

/// The SSE events of `frames`.
fn events(frames: Vec<SseFrame>) -> anyhow::Result<Vec<Value>> {
    Ok(frames
        .into_iter()
        .filter_map(|frame| match frame {
            SseFrame::Event { data, .. } => Some(serde_json::from_str(&data)),
            _ => None,
        })
        .collect::<std::result::Result<_, _>>()?)
}

/// Run `turn` through the loop as JSON and as a stream, then render both for
/// a client of `protocol`: the JSON body and the stream's events.
async fn serve(
    protocol: &ApiProtocol,
    request: &Prompt,
    ctx: &ToolContext,
    turn: (GenerateResult, Vec<StreamPart>),
) -> anyhow::Result<(Value, Vec<Value>)> {
    let (generation, parts) = turn;
    let inbound: &dyn InboundAdapter = match protocol {
        ApiProtocol::Responses => &ResponsesAdapter,
        _ => &MessagesAdapter,
    };
    let upstream = JsonUpstream::new(vec![generation]);
    let outcome = sandbox_loop(Vec::new())
        .await?
        .run_with_provenance(request, ctx, &upstream)
        .await?;
    let result = outcome
        .result
        .result
        .generation()
        .ok_or_else(|| anyhow::anyhow!("no generation"))?;
    let body = inbound.render_response(result, request, "resp_gateway")?;

    let mut streaming = request.clone();
    streaming.stream = true;
    let stream = Arc::new(sandbox_loop(Vec::new()).await?)
        .run_stream(
            &streaming,
            ctx,
            Arc::new(StreamUpstream(Mutex::new(VecDeque::from([parts])))),
        )
        .await?;
    let parts = stream
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>>>()?;
    let mut encoder = inbound.stream_encoder("resp_gateway", "m");
    let mut frames = Vec::new();
    for part in &parts {
        frames.extend(encoder.encode(part)?);
    }
    frames.extend(encoder.finish()?);
    Ok((body, events(frames)?))
}

fn lookup_input() -> Value {
    json!({"city": "Paris"})
}

/// A Messages client's request with `code_execution` and its `lookup` tool.
fn messages_client() -> anyhow::Result<Prompt> {
    Ok(MessagesAdapter.parse_request(json!({
        "model": "m", "max_tokens": 100,
        "tools": [
            {"type": "code_execution_20260120", "name": "code_execution"},
            {"name": "lookup", "input_schema": {"type": "object"}}
        ],
        "messages": [{"role": "user", "content": "go"}]
    }))?)
}

/// A Responses client's request with a container `shell` and its `lookup`
/// tool.
fn responses_client() -> anyhow::Result<Prompt> {
    Ok(ResponsesAdapter.parse_request(json!({
        "model": "m", "store": false,
        "tools": [
            {"type": "shell", "environment": {"type": "container_auto"}},
            {"type": "function", "name": "lookup", "parameters": {"type": "object"}}
        ],
        "input": [{"role": "user", "content": "go"}]
    }))?)
}

/// The mixed Messages turn: text, the sandbox's `bash` and the client's
/// `lookup`, in `order`.
fn mixed_messages_blocks(sandbox_first: bool) -> Vec<Value> {
    let bash =
        json!({"type": "tool_use", "id": "toolu_1", "name": "bash", "input": {"command": "ls"}});
    let lookup =
        json!({"type": "tool_use", "id": "toolu_2", "name": "lookup", "input": lookup_input()});
    let calls = if sandbox_first {
        [bash, lookup]
    } else {
        [lookup, bash]
    };
    std::iter::once(json!({"type": "text", "text": "running"}))
        .chain(calls)
        .collect()
}

/// The Messages message a stream's events build.
fn streamed_message(events: &[Value]) -> anyhow::Result<Value> {
    let mut message = events
        .iter()
        .find(|event| event["type"] == "message_start")
        .map(|event| event["message"].clone())
        .ok_or_else(|| anyhow::anyhow!("no message_start"))?;
    let mut content: Vec<Value> = Vec::new();
    let mut partial: Vec<String> = Vec::new();
    for event in events {
        let index = event["index"].as_u64().unwrap_or_default() as usize;
        match event["type"].as_str() {
            Some("content_block_start") => {
                anyhow::ensure!(index == content.len(), "block {index} is out of order");
                content.push(event["content_block"].clone());
                partial.push(String::new());
            }
            Some("content_block_delta") => match event["delta"]["type"].as_str() {
                Some("text_delta") => {
                    let text = format!(
                        "{}{}",
                        content[index]["text"].as_str().unwrap_or_default(),
                        event["delta"]["text"].as_str().unwrap_or_default()
                    );
                    content[index]["text"] = json!(text);
                }
                Some("input_json_delta") => partial[index]
                    .push_str(event["delta"]["partial_json"].as_str().unwrap_or_default()),
                _ => {}
            },
            Some("message_delta") => {
                for (key, value) in event["delta"].as_object().into_iter().flatten() {
                    message[key] = value.clone();
                }
            }
            _ => {}
        }
    }
    for (block, json) in content.iter_mut().zip(partial) {
        if !json.is_empty() {
            block["input"] = serde_json::from_str(&json)?;
        }
    }
    message["content"] = Value::Array(content);
    Ok(message)
}

fn types(blocks: &Value) -> Vec<String> {
    blocks
        .as_array()
        .into_iter()
        .flatten()
        .map(|block| block["type"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// A Messages client of a mixed turn sees the hosted call and its result,
/// and its own call as the turn's only `tool_use`, streamed and as JSON
/// alike.
#[tokio::test]
async fn a_mixed_messages_turn_streams_as_it_renders() -> TestResult {
    let ctx = ctx(plan(ClientProtocol::Messages))?;
    let request = messages_client()?;
    for (sandbox_first, expected) in [
        (
            true,
            [
                "text",
                "server_tool_use",
                "tool_use",
                "bash_code_execution_tool_result",
            ],
        ),
        (
            false,
            [
                "text",
                "tool_use",
                "server_tool_use",
                "bash_code_execution_tool_result",
            ],
        ),
    ] {
        let turn = messages_turn(&mixed_messages_blocks(sandbox_first), "tool_use")?;
        let (body, events) = serve(&ApiProtocol::Messages, &request, &ctx, turn).await?;
        let streamed = streamed_message(&events)?;
        assert_eq!(types(&body["content"]), expected, "{body}");
        assert_eq!(body["content"], streamed["content"]);
        assert_eq!(body["stop_reason"], "tool_use");
        assert_eq!(streamed["stop_reason"], "tool_use");
        let client = body["content"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|block| block["type"] == "tool_use")
            .cloned()
            .unwrap_or_default();
        assert_eq!(client["id"], "toolu_2");
        assert_eq!(client["input"], lookup_input());
    }
    Ok(())
}

/// A Responses client of a mixed turn sees the hosted `shell_call` and its
/// output, and its own `function_call`, streamed and as JSON alike, with one
/// dense numbering.
#[tokio::test]
async fn a_mixed_responses_turn_streams_as_it_renders() -> TestResult {
    let ctx = ctx(plan(ClientProtocol::Responses))?;
    let request = responses_client()?;
    let shell = function_item(
        "fc_1",
        "call_1",
        "shell",
        json!({"commands": ["ls"], "timeout_ms": null, "max_output_length": null}),
    );
    let lookup = function_item("fc_2", "call_2", "lookup", lookup_input());
    for (calls, expected) in [
        (
            [shell.clone(), lookup.clone()],
            [
                "message",
                "shell_call",
                "function_call",
                "shell_call_output",
            ],
        ),
        (
            [lookup, shell],
            [
                "message",
                "function_call",
                "shell_call",
                "shell_call_output",
            ],
        ),
    ] {
        let output: Vec<Value> = std::iter::once(message_item("msg_1", "running"))
            .chain(calls)
            .collect();
        let turn = responses_turn(&output)?;
        let (body, events) = serve(&ApiProtocol::Responses, &request, &ctx, turn).await?;
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .map(|event| event["response"].clone())
            .ok_or_else(|| anyhow::anyhow!("the stream did not complete"))?;
        let summary = |output: &Value| -> Vec<(String, String)> {
            output
                .as_array()
                .into_iter()
                .flatten()
                .map(|item| {
                    (
                        item["type"].as_str().unwrap_or_default().to_owned(),
                        item["call_id"].as_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect()
        };
        assert_eq!(types(&body["output"]), expected, "{body}");
        assert_eq!(summary(&body["output"]), summary(&completed["output"]));
        let added: Vec<Value> = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.added")
            .map(|event| event["output_index"].clone())
            .collect();
        assert_eq!(added, [json!(0), json!(1), json!(2), json!(3)]);
        let client = body["output"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|item| item["type"] == "function_call")
            .cloned()
            .unwrap_or_default();
        assert_eq!(client["call_id"], "call_2");
        let output = body["output"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|item| item["type"] == "shell_call_output")
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            output["output"],
            json!([{"stdout": "", "stderr": "", "outcome": {"type": "exit", "exit_code": 0}}])
        );
    }
    Ok(())
}

/// The upstream request `prompt` makes for `target`.
fn wire(prompt: &Prompt, target: &RoutingTarget) -> anyhow::Result<Value> {
    Ok(outbound(&target.api_protocol).render_request(prompt)?)
}

/// The calls and results of `prompt`'s history from `from` on, as
/// `(role, kind, id)`.
fn tool_history(prompt: &Prompt, from: usize) -> Vec<(Role, &'static str, String)> {
    prompt
        .messages
        .iter()
        .skip(from)
        .flat_map(|message| {
            message
                .content
                .iter()
                .filter_map(move |content| match content {
                    Content::ToolCall { id, .. } => Some((message.role, "call", id.clone())),
                    Content::ToolResult { call_id, .. } => {
                        Some((message.role, "result", call_id.clone()))
                    }
                    _ => None,
                })
        })
        .collect()
}

/// What the loop sends upstream after `turn` when it runs the client's
/// `lookup` itself, with every result in call order.
async fn continued(
    request: &Prompt,
    ctx: &ToolContext,
    turn: GenerateResult,
) -> anyhow::Result<Prompt> {
    let mut twin = request.clone();
    twin.tools.retain(|tool| tool.name() != "lookup");
    let (answer, _) = messages_turn(&[json!({"type": "text", "text": "done"})], "end_turn")?;
    let upstream = JsonUpstream::new(vec![turn, answer]);
    sandbox_loop(vec![Arc::new(StandIn)])
        .await?
        .run_with_provenance(&twin, ctx, &upstream)
        .await?;
    upstream
        .prompts()
        .get(1)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("the loop did not continue"))
}

/// The JSON body a client of `protocol` gets for `turn`.
async fn respond(
    protocol: &ApiProtocol,
    request: &Prompt,
    ctx: &ToolContext,
    turn: GenerateResult,
) -> anyhow::Result<Value> {
    let inbound: &dyn InboundAdapter = match protocol {
        ApiProtocol::Responses => &ResponsesAdapter,
        _ => &MessagesAdapter,
    };
    let upstream = JsonUpstream::new(vec![turn]);
    let outcome = sandbox_loop(Vec::new())
        .await?
        .run_with_provenance(request, ctx, &upstream)
        .await?;
    let result = outcome
        .result
        .result
        .generation()
        .ok_or_else(|| anyhow::anyhow!("no generation"))?;
    Ok(inbound.render_response(result, request, "resp_gateway")?)
}

/// Check one replayed mixed turn against every target: the target of the
/// upstream's dialect gets exactly the turn the gateway would have built
/// (`built`, the loop's own continuation, with the client's results last),
/// and every target gets the turn's calls in order, then the sandbox's
/// results, then the client's.
fn check_replay(
    replayed: &Prompt,
    built: &Prompt,
    ctx: &ToolContext,
    original: &[&str],
    calls: &[(&str, &str)],
) -> TestResult {
    for (label, target) in targets() {
        let replay = adapted(replayed, &target, ctx)?;
        // After the first user message: one assistant turn and its results.
        let roles: Vec<Role> = replay
            .messages
            .iter()
            .skip(1)
            .map(|message| message.role)
            .collect();
        assert_eq!(roles, [Role::Assistant, Role::Tool], "{label}");
        let ids = tool_history(&replay, 1);
        let mut expected: Vec<(Role, &str, String)> = calls
            .iter()
            .map(|(id, _)| (Role::Assistant, "call", (*id).to_owned()))
            .collect();
        expected.extend(
            calls
                .iter()
                .filter(|(_, owner)| *owner == "sandbox")
                .chain(calls.iter().filter(|(_, owner)| *owner == "client"))
                .map(|(id, _)| (Role::Tool, "result", (*id).to_owned())),
        );
        if original.contains(&label) {
            assert_eq!(ids, expected, "{label}");
            // The gateway runs the sandbox calls and adds their results;
            // the client's results follow, as the client sends them.
            let mut built = adapted(built, &target, ctx)?;
            if let Some(results) = built.messages.last_mut() {
                results.content.sort_by_key(|content| {
                    matches!(content, Content::ToolResult { call_id, .. }
                        if calls.iter().any(|(id, owner)| id == call_id && *owner == "client"))
                });
            }
            let (replayed_wire, built_wire) = (wire(&replay, &target)?, wire(&built, &target)?);
            let history = if target.api_protocol == ApiProtocol::Responses {
                "input"
            } else {
                "messages"
            };
            assert_eq!(replayed_wire[history], built_wire[history], "{label}");
        } else {
            // Another dialect gets the same calls under their ids, the
            // client's unchanged.
            let client: Vec<&(Role, &str, String)> = ids
                .iter()
                .filter(|(_, _, id)| {
                    calls
                        .iter()
                        .any(|(call, owner)| call == id && *owner == "client")
                })
                .collect();
            assert_eq!(client.len(), 2, "{label}: {ids:?}");
            assert_eq!(ids.len(), expected.len(), "{label}: {ids:?}");
            let sandbox_results_first = ids
                .iter()
                .filter(|(role, _, _)| *role == Role::Tool)
                .map(|(_, _, id)| {
                    calls
                        .iter()
                        .any(|(call, owner)| call == id && *owner == "client")
                })
                .collect::<Vec<_>>();
            assert!(
                sandbox_results_first
                    .windows(2)
                    .all(|pair| pair[0] <= pair[1]),
                "{label}: {ids:?}"
            );
        }
    }
    Ok(())
}

/// A Messages client replays a mixed turn with its own result. Each target
/// gets the upstream turn back: both calls in one assistant turn, in their
/// order, and one tool turn with the sandbox's result, then the client's.
#[tokio::test]
async fn a_replayed_mixed_messages_turn_rebuilds_the_upstream_turn() -> TestResult {
    let ctx = ctx(plan(ClientProtocol::Messages))?;
    let request = messages_client()?;
    for sandbox_first in [true, false] {
        let blocks = mixed_messages_blocks(sandbox_first);
        let (turn, _) = messages_turn(&blocks, "tool_use")?;
        let body = respond(&ApiProtocol::Messages, &request, &ctx, turn.clone()).await?;
        let mut replay = json!({
            "model": "m", "max_tokens": 100,
            "tools": [
                {"type": "code_execution_20260120", "name": "code_execution"},
                {"name": "lookup", "input_schema": {"type": "object"}}
            ],
            "messages": [
                {"role": "user", "content": "go"},
                {"role": "assistant", "content": body["content"]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_2", "content": "sunny"}
                ]}
            ]
        });
        if let Some(container) = body["container"]["id"].as_str() {
            replay["container"] = json!(container);
        }
        let replayed = working(&MessagesAdapter.parse_request(replay)?, &ctx).await?;
        let built = continued(&request, &ctx, turn).await?;
        let calls = if sandbox_first {
            [("toolu_1", "sandbox"), ("toolu_2", "client")]
        } else {
            [("toolu_2", "client"), ("toolu_1", "sandbox")]
        };
        check_replay(
            &replayed,
            &built,
            &ctx,
            &["messages+client_bash_editor", "messages", "chat"],
            &calls,
        )?;
    }
    Ok(())
}

/// A Responses client replays a mixed turn with its own output, for an
/// upstream with the function and with the native `shell`.
#[tokio::test]
async fn a_replayed_mixed_responses_turn_rebuilds_the_upstream_turn() -> TestResult {
    let ctx = ctx(plan(ClientProtocol::Responses))?;
    let request = responses_client()?;
    let action = json!({"commands": ["ls"], "timeout_ms": null, "max_output_length": null});
    let lookup = function_item("fc_2", "call_2", "lookup", lookup_input());
    for (shell, original) in [
        (
            function_item("fc_1", "call_1", "shell", action.clone()),
            "responses",
        ),
        (
            json!({"id": "sh_1", "type": "shell_call", "call_id": "call_1", "action": action,
                "status": "completed"}),
            "responses+client_shell",
        ),
    ] {
        for sandbox_first in [true, false] {
            let calls_items = if sandbox_first {
                [shell.clone(), lookup.clone()]
            } else {
                [lookup.clone(), shell.clone()]
            };
            let output: Vec<Value> = std::iter::once(message_item("msg_1", "running"))
                .chain(calls_items)
                .collect();
            let (turn, _) = responses_turn(&output)?;
            let body = respond(&ApiProtocol::Responses, &request, &ctx, turn.clone()).await?;
            let mut input = vec![json!({"role": "user", "content": "go"})];
            input.extend(body["output"].as_array().cloned().unwrap_or_default());
            input.push(
                json!({"type": "function_call_output", "call_id": "call_2", "output": "sunny"}),
            );
            let container = body["output"]
                .as_array()
                .into_iter()
                .flatten()
                .find_map(|item| item["environment"]["container_id"].as_str())
                .unwrap_or_default()
                .to_owned();
            let replay = json!({
                "model": "m", "store": false,
                "tools": [
                    {"type": "shell", "environment": {"type": "container_reference", "container_id": container}},
                    {"type": "function", "name": "lookup", "parameters": {"type": "object"}}
                ],
                "input": input
            });
            let replayed = working(&ResponsesAdapter.parse_request(replay)?, &ctx).await?;
            let built = continued(&request, &ctx, turn).await?;
            let calls = if sandbox_first {
                [("call_1", "sandbox"), ("call_2", "client")]
            } else {
                [("call_2", "client"), ("call_1", "sandbox")]
            };
            check_replay(&replayed, &built, &ctx, &[original], &calls)?;
        }
    }
    Ok(())
}

/// A loop over a quick fake sandbox whose registry lets a user have one
/// container, that registry and its database.
async fn one_container_loop()
-> anyhow::Result<(ServerToolLoop, Arc<ContainerRegistry>, DatabaseConnection)> {
    let db = crate::db::connect("sqlite::memory:").await?;
    crate::db::run_migrations(&db).await?;
    let settings: SandboxSettings = serde_saphyr::from_str(
        "driver: {kind: docker, image: unused}\nnetwork: none\nmax_containers_per_user: 1\n",
    )?;
    let registry = Arc::new(ContainerRegistry::new(
        db.clone(),
        Arc::new(FakeDriver::with_commands(Commands::Quick)),
        "fake",
        keys()?,
        &settings,
    ));
    let toolset = SandboxToolset::new(registry.clone(), &settings, Audit::default());
    Ok((
        ServerToolLoop::new(
            ToolsetRegistry::new(vec![Arc::new(toolset)]),
            ServerToolLoopConfig::default(),
            Arc::new(AllowAll),
        ),
        registry,
        db,
    ))
}

/// Whether the limit refuses another container of the requests' user, as
/// another request of that user would need. A container it does create is
/// released at once.
async fn another_is_refused(registry: &Arc<ContainerRegistry>) -> anyhow::Result<bool> {
    let created = registry
        .acquire_or_create(
            &ClientProtocol::Responses.mint_id(),
            &CallerContext::local(),
            ClientProtocol::Responses,
            unix_now(),
        )
        .await;
    match created {
        Ok(lease) => {
            lease.release(unix_now()).await?;
            Ok(false)
        }
        Err(RegistryError::Limit(_)) => Ok(true),
        Err(error) => Err(error.into()),
    }
}

/// A `shell` call of the upstream, as a Responses turn.
fn shell_turn() -> anyhow::Result<(GenerateResult, Vec<StreamPart>)> {
    responses_turn(&[function_item(
        "fc_1",
        "call_1",
        "shell",
        json!({"commands": ["ls"], "timeout_ms": null, "max_output_length": null}),
    )])
}

/// Answers each non-streaming turn from a script, and before every turn
/// after the first checks whether another container is refused.
struct Probing {
    turns: JsonUpstream,
    registry: Arc<ContainerRegistry>,
    refused: Mutex<Vec<bool>>,
}

#[async_trait]
impl UpstreamTurn for Probing {
    async fn run(
        &self,
        prompt: &Prompt,
        owned: &std::collections::BTreeSet<String>,
    ) -> Result<ExecutionResult> {
        if !self.turns.prompts().is_empty() {
            let refused = another_is_refused(&self.registry)
                .await
                .map_err(BitrouterError::internal)?;
            self.refused
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(refused);
        }
        self.turns.run(prompt, owned).await
    }
}

/// The review's case: a request's container is in use between its rounds,
/// while the model works and no call leases it, so another request at the
/// limit cannot evict it. Once the non-streaming loop has returned and the
/// request's context is gone, the container is idle and makes room.
#[tokio::test]
async fn a_request_holds_its_container_between_rounds_until_it_ends() -> TestResult {
    let (loop_, registry, db) = one_container_loop().await?;
    let plan = plan(ClientProtocol::Responses);
    let id = plan
        .as_ref()
        .map(|plan| plan.container_id.clone())
        .unwrap_or_default();
    let ctx = ctx(plan)?;
    let upstream = Probing {
        turns: JsonUpstream::new(vec![
            shell_turn()?.0,
            responses_turn(&[message_item("msg_1", "done")])?.0,
        ]),
        registry: registry.clone(),
        refused: Mutex::new(Vec::new()),
    };
    loop_
        .run_with_provenance(&responses_request(), &ctx, &upstream)
        .await?;
    let refused = upstream
        .refused
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert_eq!(refused, [true]);

    drop(ctx);
    ensure!(!another_is_refused(&registry).await?);
    assert_eq!(state(&db, &id).await?, "destroyed");
    Ok(())
}

/// Streams the scripted turns, then a turn that never answers.
struct Stalling(Mutex<VecDeque<Vec<StreamPart>>>);

#[async_trait]
impl UpstreamStream for Stalling {
    async fn run(
        &self,
        _prompt: &Prompt,
        _: &std::collections::BTreeSet<String>,
    ) -> Result<StreamPartStream> {
        let turn = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front();
        Ok(match turn {
            Some(parts) => Box::pin(futures::stream::iter(parts.into_iter().map(Ok))),
            None => Box::pin(futures::stream::pending()),
        })
    }
}

/// A streaming request holds its container while its stream lives, between
/// rounds too. A stream that ends, or that is dropped mid-request as when
/// its client disconnects, ends the hold.
#[tokio::test]
async fn a_stream_holds_its_container_until_it_ends_or_is_dropped() -> TestResult {
    for finished in [true, false] {
        let (loop_, registry, _db) = one_container_loop().await?;
        let ctx = ctx(plan(ClientProtocol::Responses))?;
        let mut turns = VecDeque::from([shell_turn()?.1]);
        if finished {
            turns.push_back(responses_turn(&[message_item("msg_1", "done")])?.1);
        }
        let mut request = responses_request();
        request.stream = true;
        let mut stream = Arc::new(loop_)
            .run_stream(&request, &ctx, Arc::new(Stalling(Mutex::new(turns))))
            .await?;
        drop(ctx);
        // The first round runs and shows its result.
        while let Some(part) = stream.next().await {
            if matches!(part?, StreamPart::ServerToolResult { .. }) {
                break;
            }
        }
        ensure!(another_is_refused(&registry).await?, "finished: {finished}");
        if finished {
            while let Some(part) = stream.next().await {
                part?;
            }
        } else {
            // The stream waits for the model's next turn.
            ensure!(
                tokio::time::timeout(Duration::from_millis(100), stream.next())
                    .await
                    .is_err()
            );
            ensure!(another_is_refused(&registry).await?);
            drop(stream);
        }
        ensure!(
            !another_is_refused(&registry).await?,
            "finished: {finished}"
        );
    }
    Ok(())
}
