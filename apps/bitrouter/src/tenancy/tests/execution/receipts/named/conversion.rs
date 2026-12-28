//! Count real sends through published immutable bindings in all nine directions.
use super::*;
use crate::tenancy::tests::resources::pinned_attribution::{
    with_published_provider, with_published_target,
};
use bitrouter_ai::executions::{
    Outcome, OutputData, Protocol,
    conversion::{PresentationState, ProtocolPolicy},
};
use bitrouter_ai::tenancy::ordered::GenerationProtocol;

const WIRES: [(Protocol, GenerationProtocol, &str, &str); 3] = [
    (
        Protocol::ChatCompletions,
        GenerationProtocol::ChatCompletions,
        "chat_completions",
        "/v1/chat/completions",
    ),
    (
        Protocol::Responses,
        GenerationProtocol::Responses,
        "responses",
        "/v1/responses",
    ),
    (
        Protocol::Messages,
        GenerationProtocol::Messages,
        "messages",
        "/v1/messages",
    ),
];

fn body(protocol: Protocol, streaming: bool) -> Value {
    let mut value = match protocol {
        Protocol::Responses => json!({"input":"hello","max_output_tokens":32}),
        Protocol::Messages => {
            json!({"messages":[{"role":"user","content":"hello"}],"max_tokens":32})
        }
        Protocol::ChatCompletions => {
            json!({"messages":[{"role":"user","content":"hello"}],"max_completion_tokens":32})
        }
    };
    value["model"] = json!("pinned-route");
    value["stream"] = json!(streaming);
    value
}

#[tokio::test]
async fn publisher_limits_and_cross_protocol_tool_calls_share_the_pinned_target() -> Result<()> {
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    let complete = tools::tool_call_reply("messages", false)?;
    let streamed = tools::tool_call_reply("messages", true)?;
    let router = Router::new().route(
        "/v1/messages",
        post(move |Json(v): Json<Value>| {
            calls.fetch_add(1, Ordering::SeqCst);
            let response =
                if v["tools"][0]["name"] != "lookup" || v["tool_choice"]["name"] != "lookup" {
                    (StatusCode::BAD_REQUEST, "lost selected tool").into_response()
                } else if v["stream"] == true {
                    ([("content-type", "text/event-stream")], streamed.clone()).into_response()
                } else {
                    ([("content-type", "application/json")], complete.clone()).into_response()
                };
            async move { response }
        }),
    );
    let policy =
        serde_json::from_value(json!({"mode":"allowlist","routes":{"responses":["messages"]}}))?;
    with_published_target(
        Default::default(),
        router,
        GenerationProtocol::Messages,
        false,
        |configuration| configuration.document.protocol_policy = policy,
        async |client, template, _| {
            let mut request = template.clone();
            // A caller's default policy cannot add a diagonal to the publisher's allowlist.
            request.input.protocol = Protocol::Messages;
            request.input.body = serde_json::from_value(body(Protocol::Messages, false))?;
            let rejected = client.put_execution("denied", &request, None).await;
            ensure!(matches!(rejected, Err(ExecutionError::Service(e)) if e.status == 422));
            ensure!(count.load(Ordering::SeqCst) == 0);

            for streaming in [false, true] {
                let id = format!("tool-{streaming}");
                request.input.protocol = Protocol::Responses;
                let mut input = body(Protocol::Responses, streaming);
                let (definitions, choice) = tools::tools("responses");
                input["tools"] = definitions;
                input["tool_choice"] = choice;
                request.input.body = serde_json::from_value(input)?;
                let Submitted::Opened(mut stream) =
                    client.put_execution(&id, &request, None).await?
                else {
                    anyhow::bail!("expected a new tool call");
                };
                let mut output = String::new();
                let mut receipt = None;
                while let Some(event) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
                    match event? {
                        Event::Output(frame) => {
                            if let OutputData::Json(v) = frame.data {
                                output.push_str(v.as_json());
                            }
                        }
                        Event::Receipt(facts) => receipt = Some(facts),
                        e => anyhow::bail!("unexpected tool event {e:?}"),
                    }
                }
                ensure!(
                    output.contains("toolu_1")
                        && output.contains("lookup")
                        && output.contains("capital"),
                    "missing tool identity or arguments"
                );
                let facts = receipt.context("missing tool receipt")?;
                ensure!(
                    facts.attempts.len() == 1
                        && facts.attempts[0].finish_reason
                            == Some(bitrouter_ai::executions::FinishReason::ToolCalls)
                );
            }
            ensure!(count.load(Ordering::SeqCst) == 2);
            Ok(())
        },
    )
    .await
}

#[tokio::test]
async fn published_bindings_convert_all_pairs_and_recover_the_original_attempt() -> Result<()> {
    for (target, generation, native, path) in WIRES {
        let count = Arc::new(AtomicUsize::new(0));
        let router = counted_provider(target, native, path, count.clone(), true)?;
        with_published_target(
            Default::default(),
            router,
            generation,
            false,
            |_| {},
            async |client, template, targets| {
                for (input, _, _, _) in WIRES {
                    for streaming in [false, true] {
                        check_pair(
                            client,
                            template,
                            &targets[0],
                            &count,
                            input,
                            target,
                            streaming,
                        )
                        .await
                        .with_context(|| {
                            format!("{input:?} to {target:?}, streaming={streaming}")
                        })?;
                    }
                }
                Ok(())
            },
        )
        .await?;
    }
    Ok(())
}

/// A provider's answer that reasons, keeps opaque state for the next turn and
/// calls `lookup` without argument text. The stream names every reasoning
/// event DeepSeek sends.
fn reasoned_call(native: &str, streamed: bool) -> Result<String> {
    let usage = full_usage(native);
    let thinking = json!({"type":"thinking","thinking":"weigh it","signature":"opaque-state"});
    let call = json!({"type":"tool_use","id":"toolu_1","name":"lookup","input":{}});
    let reasoning = json!({"type":"reasoning","id":"rs_1","status":"completed","summary":[],
        "content":[{"type":"reasoning_text","text":"weigh it"}],"encrypted_content":"opaque-state"});
    let function = json!({"id":"fc_1","type":"function_call","status":"completed",
        "call_id":"call_1","name":"lookup","arguments":""});
    let events = match (native, streamed) {
        ("messages", false) => {
            return Ok(
                json!({"id":"msg_1","type":"message","role":"assistant","model":"model-a",
                "content":[thinking,call],"stop_reason":"tool_use","stop_sequence":null,
                "usage":usage})
                .to_string(),
            );
        }
        ("messages", true) => vec![
            json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"model-a","content":[],"stop_reason":null,"stop_sequence":null,"usage":usage}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"weigh it"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"opaque-state"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":call}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":7}}),
            json!({"type":"message_stop"}),
        ],
        ("responses", streamed) => {
            let response = json!({"id":"resp_1","object":"response","created_at":0,
                "status":"completed","model":"model-a","output":[reasoning,function],"usage":usage});
            if !streamed {
                return Ok(response.to_string());
            }
            vec![
                json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}),
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1","status":"in_progress","content":[],"summary":[],"encrypted_content":"opaque-state"}}),
                json!({"type":"response.content_part.added","item_id":"rs_1","output_index":0,"content_index":0,"part":{"type":"reasoning_text","text":""}}),
                json!({"type":"response.reasoning_text.delta","item_id":"rs_1","output_index":0,"content_index":0,"delta":"weigh it"}),
                json!({"type":"response.reasoning_text.done","item_id":"rs_1","output_index":0,"content_index":0,"text":"weigh it"}),
                json!({"type":"response.content_part.done","item_id":"rs_1","output_index":0,"content_index":0,"part":{"type":"reasoning_text","text":"weigh it"}}),
                json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
                json!({"type":"response.output_item.added","output_index":1,"item":{"id":"fc_1","type":"function_call","status":"in_progress","call_id":"call_1","name":"lookup","arguments":""}}),
                json!({"type":"response.function_call_arguments.done","item_id":"fc_1","output_index":1,"arguments":""}),
                json!({"type":"response.output_item.done","output_index":1,"item":function}),
                json!({"type":"response.completed","response":response}),
            ]
        }
        (_, false) => {
            return Ok(
                json!({"id":"chatcmpl-1","object":"chat.completion","created":0,"model":"model-a",
                    "choices":[{"index":0,"message":{"role":"assistant","content":null,
                        "reasoning_content":"weigh it","tool_calls":[{"id":"call_1","type":"function",
                            "function":{"name":"lookup","arguments":""}}]},
                        "finish_reason":"tool_calls"}],
                    "usage":usage})
                .to_string(),
            );
        }
        (_, true) => {
            let chunk = |choices: Value, usage: Value| {
                json!({"id":"chatcmpl-1","object":"chat.completion.chunk","created":0,
                    "model":"model-a","choices":choices,"usage":usage})
            };
            vec![
                chunk(
                    json!([{"index":0,"delta":{"role":"assistant","content":null,"reasoning_content":"weigh it"},"finish_reason":null}]),
                    Value::Null,
                ),
                chunk(
                    json!([{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"lookup","arguments":""}}]},"finish_reason":null}]),
                    Value::Null,
                ),
                chunk(
                    json!([{"index":0,"delta":{},"finish_reason":"tool_calls"}]),
                    Value::Null,
                ),
                chunk(json!([]), usage),
            ]
        }
    };
    let mut body = tools::sse(&events, native != "chat_completions")?;
    if native == "chat_completions" {
        body.push_str("data: [DONE]\n\n");
    }
    Ok(body)
}

/// The arguments of the one tool call a caller read, in its own protocol.
fn call_arguments(input: Protocol, streaming: bool, output: &[Value]) -> Result<String> {
    let last = output.last().context("no output")?;
    Ok(match (input, streaming) {
        (Protocol::ChatCompletions, false) => {
            last["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .context("Chat arguments")?
                .into()
        }
        (Protocol::ChatCompletions, true) => output
            .iter()
            .filter_map(|v| {
                v["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"].as_str()
            })
            .collect(),
        (Protocol::Messages, false) => last["content"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|block| block["type"] == "tool_use")
            .context("Messages tool call")?["input"]
            .to_string(),
        (Protocol::Messages, true) => output
            .iter()
            .filter_map(|v| v["delta"]["partial_json"].as_str())
            .collect(),
        (Protocol::Responses, _) => {
            let response = last.get("response").unwrap_or(last);
            response["output"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|item| item["type"] == "function_call")
                .context("Responses tool call")?["arguments"]
                .as_str()
                .context("Responses arguments")?
                .into()
        }
    })
}

/// Every caller gets the call, finished and with an input object. A caller of
/// another protocol gets the visible reasoning its protocol has a place for
/// and never the provider's opaque state.
#[tokio::test]
async fn a_reasoned_call_without_arguments_reaches_every_caller_protocol() -> Result<()> {
    for (target, generation, native, path) in WIRES {
        let complete = reasoned_call(native, false)?;
        let streamed = reasoned_call(native, true)?;
        let router = Router::new().route(
            path,
            post(move |Json(request): Json<Value>| {
                let (kind, reply) = if request["stream"] == true {
                    ("text/event-stream", streamed.clone())
                } else {
                    ("application/json", complete.clone())
                };
                async move { ([("content-type", kind)], reply) }
            }),
        );
        with_published_target(
            Default::default(),
            router,
            generation,
            false,
            |_| {},
            async |client, template, _| {
                for (input, _, wire, _) in WIRES {
                    for streaming in [false, true] {
                        let pair = format!("{input:?} from {target:?}, streaming={streaming}");
                        let mut native_body = body(input, streaming);
                        native_body["tools"] = tools::tools(wire).0;
                        let mut request = template.clone();
                        request.input.protocol = input;
                        request.input.body = serde_json::from_value(native_body)?;
                        let id = format!("reasoned-{input:?}-{streaming}");
                        let Submitted::Opened(mut events) =
                            client.put_execution(&id, &request, None).await?
                        else {
                            anyhow::bail!("expected {pair} to open");
                        };
                        let mut output: Vec<Value> = Vec::new();
                        let mut receipt = None;
                        while let Some(event) = tokio::time::timeout(TIMEOUT, events.next()).await?
                        {
                            match event? {
                                Event::Output(frame) => {
                                    if let OutputData::Json(data) = frame.data {
                                        output.push(serde_json::from_str(data.as_json())?);
                                    }
                                }
                                Event::Receipt(facts) => receipt = Some(facts),
                                other => anyhow::bail!("{pair}: unexpected event {other:?}"),
                            }
                        }
                        let facts = receipt.with_context(|| format!("{pair}: no receipt"))?;
                        ensure!(facts.state == Outcome::Succeeded, "{pair}: {facts:?}");
                        ensure!(
                            facts.attempts[0].finish_reason
                                == Some(bitrouter_ai::executions::FinishReason::ToolCalls),
                            "{pair}"
                        );
                        if input == target {
                            continue;
                        }
                        ensure!(call_arguments(input, streaming, &output)? == "{}", "{pair}");
                        let text = serde_json::to_string(&output)?;
                        ensure!(!text.contains("opaque-state"), "{pair}: {text}");
                        ensure!(
                            text.contains("weigh it") == (input != Protocol::Messages),
                            "{pair}: {text}"
                        );
                    }
                }
                Ok(())
            },
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn discovered_and_policy_routes_preserve_published_deployment_identity() -> Result<()> {
    for (target, generation, native, path) in WIRES {
        let count = Arc::new(AtomicUsize::new(0));
        let router = counted_provider(target, native, path, count.clone(), false)?;
        with_published_target(
            Default::default(),
            router,
            generation,
            false,
            |_| {},
            async |client, template, targets| {
                // The same active and explicitly pinned policy must discover a native
                // protocol root even when the caller speaks a different protocol.
                let deployment =
                    bitrouter_ai::executions::deployment::Deployment::decode(&targets[0])?;
                let input = if target == Protocol::Messages {
                    Protocol::Responses
                } else {
                    Protocol::Messages
                };
                for (id, routing) in [
                    ("discovered", None),
                    (
                        "policy",
                        Some(serde_json::from_value(
                            json!({"policy":deployment.configuration}),
                        )?),
                    ),
                ] {
                    let before = count.load(Ordering::SeqCst);
                    let mut request = template.clone();
                    request.routing = routing;
                    request.input.protocol = input;
                    request.input.body = serde_json::from_value(body(input, false))?;
                    let Submitted::Opened(mut stream) =
                        client.put_execution(id, &request, None).await?
                    else {
                        anyhow::bail!("expected {id} to open");
                    };
                    let mut observed = false;
                    while let Some(event) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
                        if let Event::Receipt(receipt) = event? {
                            let [attempt] = receipt.attempts.as_slice() else {
                                anyhow::bail!("incorrect attempt count");
                            };
                            ensure!(
                                attempt.deployment == targets[0]
                                    && attempt.target_protocol == Some(target)
                            );
                            ensure!(receipt.state == Outcome::Succeeded);
                            observed = true;
                        }
                    }
                    ensure!(observed && count.load(Ordering::SeqCst) == before + 1);
                }
                Ok(())
            },
        )
        .await?;
    }
    Ok(())
}

fn counted_provider(
    target: Protocol,
    native: &str,
    path: &str,
    counter: Arc<AtomicUsize>,
    require_correlation: bool,
) -> Result<Router> {
    let complete = json_response(native, full_usage(native))?.to_string();
    let streamed = provider_stream(native, full_usage(native))?;
    Ok(Router::new().route(
        path,
        post(move |Json(request): Json<Value>| {
            counter.fetch_add(1, Ordering::SeqCst);
            let correlation = request
                .get("metadata")
                .and_then(|m| m.get("bitrouter_reservation_id"));
            let ok = (!require_correlation || correlation == Some(&json!("reservation-1")))
                && correlation.is_none_or(|v| v == "reservation-1")
                && request["model"] == "model-a"
                && match target {
                    Protocol::Responses => {
                        request.get("input").is_some() && request.get("messages").is_none()
                    }
                    Protocol::Messages => {
                        request["max_tokens"].is_number() && request["messages"].is_array()
                    }
                    Protocol::ChatCompletions => request["messages"].is_array(),
                };
            let ok = ok
                && (request["metadata"]["bitrouter_execution_id"]
                    .as_str()
                    .is_none_or(|id| {
                        !id.starts_with("pair-")
                            || request["metadata"]["bitrouter_reservation_id"] == "reservation-1"
                    }));
            let reply = if !ok {
                (StatusCode::BAD_REQUEST, "incorrect native model or body").into_response()
            } else if request["stream"] == true {
                ([("content-type", "text/event-stream")], streamed.clone()).into_response()
            } else {
                ([("content-type", "application/json")], complete.clone()).into_response()
            };
            async move { reply }
        }),
    ))
}

async fn check_pair(
    client: &GatewayClient,
    template: &Submission,
    deployment: &str,
    count: &AtomicUsize,
    input: Protocol,
    target: Protocol,
    streaming: bool,
) -> Result<()> {
    let before = count.load(Ordering::SeqCst);
    let mut submission = template.clone();
    submission.input.protocol = input;
    submission.input.body = serde_json::from_value(body(input, streaming))?;
    submission.protocol_policy = ProtocolPolicy::SameProtocol {};
    if input != target {
        let result = client.put_execution("rejected", &submission, None).await;
        let Err(ExecutionError::Service(rejection)) = result else {
            anyhow::bail!("same-protocol request accepted or returned an unexpected error");
        };
        ensure!(rejection.status == 422);
        ensure!(
            rejection
                .body
                .is_some_and(|body| body.error.code == "protocol_not_allowed")
        );
    }
    submission.protocol_policy = ProtocolPolicy::default();
    ensure!(count.load(Ordering::SeqCst) == before);
    let id = format!("pair-{input:?}-{streaming}");
    let mut native = body(input, streaming);
    native["metadata"] =
        json!({"bitrouter_reservation_id":"reservation-1","bitrouter_execution_id":id});
    submission.input.body = serde_json::from_value(native)?;
    let Submitted::Opened(mut stream) = client
        .put_execution_retained(&id, &submission, None)
        .await?
    else {
        anyhow::bail!("expected first admission");
    };
    let mut original = Vec::new();
    let mut terminals = 0;
    let mut model_output = String::new();
    let mut saw_caller_model = false;
    let mut done = None;
    while let Some(event) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
        match event? {
            Event::Output(output) => {
                original.push(serde_json::to_value(&output)?);
                ensure!(terminals == 0 && output.valid_for(input, streaming));
                terminals += usize::from(output.terminal.is_some());
                if let OutputData::Json(object) = &output.data {
                    model_output.push_str(object.as_json());
                    let value: Value = serde_json::from_str(object.as_json())?;
                    if input != target
                        && let Some(model) = value
                            .get("model")
                            .or_else(|| value.get("response").and_then(|v| v.get("model")))
                            .or_else(|| value.get("message").and_then(|v| v.get("model")))
                    {
                        ensure!(
                            model == "pinned-route",
                            "conversion exposed an internal model"
                        );
                        saw_caller_model = true;
                    }
                    if !streaming {
                        let value: Value = serde_json::from_str(object.as_json())?;
                        if input == Protocol::Responses && input != target {
                            let items = value["output"]
                                .as_array()
                                .context("converted Responses output")?;
                            let mut ids = std::collections::BTreeSet::new();
                            for item in items {
                                let id = item["id"]
                                    .as_str()
                                    .filter(|id| !id.is_empty())
                                    .context("converted item identity")?;
                                ensure!(ids.insert(id), "duplicate converted item identity");
                                if item["type"] == "message" {
                                    ensure!(item["status"] == "completed");
                                    for part in
                                        item["content"].as_array().context("message content")?
                                    {
                                        ensure!(
                                            part["type"] != "output_text"
                                                || part["annotations"].is_array()
                                        );
                                    }
                                }
                            }
                        }
                        ensure!(match input {
                            Protocol::ChatCompletions => value["choices"].is_array(),
                            Protocol::Messages =>
                                value["type"] == "message" && value["content"].is_array(),
                            Protocol::Responses =>
                                value["object"] == "response" && value["output"].is_array(),
                        });
                    }
                }
            }
            Event::Receipt(receipt) => {
                ensure!(terminals == 1);
                done = Some(receipt);
            }
            unexpected => anyhow::bail!("unexpected {input:?}->{target:?} event: {unexpected:?}"),
        }
    }
    ensure!(terminals == 1 && !model_output.is_empty());
    ensure!(input == target || saw_caller_model);
    let recovered = client.execution_output(&id).await?;
    let recovered = recovered
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    ensure!(
        original == recovered,
        "recovered output differs from original caller presentation"
    );
    let receipt = done.context("missing receipt")?;
    ensure!(receipt.state == Outcome::Succeeded && receipt.input_protocol == Some(input));
    ensure!(
        receipt
            .presentation
            .as_ref()
            .is_some_and(|p| p.protocol == input && p.state == PresentationState::Completed)
    );
    let [attempt] = receipt.attempts.as_slice() else {
        anyhow::bail!("expected one upstream attempt");
    };
    ensure!(attempt.deployment == deployment && attempt.target_protocol == Some(target));
    ensure!(
        attempt.outcome == Outcome::Succeeded
            && attempt.usage.as_ref().and_then(|u| u.output_tokens) == Some(7)
    );
    ensure!(client.get_execution(&id).await?.receipt.as_ref() == Some(receipt.as_ref()));
    ensure!(matches!(
        client
            .put_execution_retained(&id, &submission, None)
            .await?,
        Submitted::Existing
    ));
    ensure!(count.load(Ordering::SeqCst) == before + 1);
    if input == target && !streaming {
        let mut native = body(input, streaming);
        native["metadata"] = json!({"bitrouter_reservation_id":"reservation-1","bitrouter_execution_id":"same-native"});
        submission.input.body = serde_json::from_value(native)?;
        submission.protocol_policy = ProtocolPolicy::SameProtocol {};
        let Submitted::Opened(mut events) = client
            .put_execution("same-native", &submission, None)
            .await?
        else {
            anyhow::bail!("same-protocol route did not open");
        };
        let mut receipt = None;
        while let Some(event) = tokio::time::timeout(TIMEOUT, events.next()).await? {
            if let Event::Receipt(facts) = event? {
                receipt = Some(facts);
            }
        }
        ensure!(receipt.is_some_and(|r| r.state == Outcome::Succeeded));
        ensure!(count.load(Ordering::SeqCst) == before + 2);
    }
    Ok(())
}

/// A vLLM-style Chat provider. It reports usage on every chunk only when asked
/// and names the cached prompt only on the first and final chunk. `finish`
/// completes the stream; otherwise the provider stalls until it is dropped.
fn continuous_provider(tokens: u64, finish: bool, dropped: Arc<tokio::sync::Notify>) -> Router {
    struct Dropped(Arc<tokio::sync::Notify>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }
    Router::new().route(
        "/v1/chat/completions",
        post(move |Json(request): Json<Value>| {
            let guard = Dropped(dropped.clone());
            async move {
                let options = &request["stream_options"];
                let interim = options["include_usage"] == true
                    && options["continuous_usage_stats"] == true;
                let usage = |output: u64, cached: bool| {
                    let mut usage = json!({"prompt_tokens":10,"completion_tokens":output,
                        "total_tokens":10 + output});
                    if cached {
                        usage["prompt_tokens_details"] = json!({"cached_tokens":4});
                    }
                    usage
                };
                let chunk = |choices: Value, usage: Option<Value>| {
                    let mut chunk = json!({"id":"chatcmpl-continuous","created":0,
                        "object":"chat.completion.chunk","model":"model-a","choices":choices});
                    if let Some(usage) = usage {
                        chunk["usage"] = usage;
                    }
                    format!("data: {chunk}\n\n")
                };
                let mut body = chunk(
                    json!([{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]),
                    interim.then(|| usage(0, true)),
                );
                for output in 1..=tokens {
                    let last = finish && output == tokens;
                    body.push_str(&chunk(
                        json!([{"index":0,"delta":{"content":"x"},
                            "finish_reason":last.then_some("stop")}]),
                        interim.then(|| usage(output, false)),
                    ));
                }
                if finish {
                    body.push_str(&chunk(json!([]), Some(usage(tokens, true))));
                    body.push_str("data: [DONE]\n\n");
                }
                let sent = futures::stream::iter([Ok::<_, std::io::Error>(
                    axum::body::Bytes::from(body),
                )]);
                let rest = async_stream::stream! {
                    let _guard = guard;
                    if !finish {
                        std::future::pending::<()>().await;
                    }
                    yield Ok(axum::body::Bytes::new());
                };
                (
                    [("content-type", "text/event-stream")],
                    axum::body::Body::from_stream(sent.chain(rest)),
                )
            }
        }),
    )
}

#[tokio::test]
async fn continuous_chat_usage_settles_a_long_stream_cancelled_or_finished() -> Result<()> {
    // Longer than every bound on retained usage observations.
    const TOKENS: u64 = 3_000;
    for (continuous, finish) in [(true, false), (false, false), (true, true)] {
        let dropped = Arc::new(tokio::sync::Notify::new());
        with_published_provider(
            Default::default(),
            continuous_provider(TOKENS, finish, dropped.clone()),
            GenerationProtocol::ChatCompletions,
            true,
            (
                "mock",
                json!({"chat_completions":{"continuous_usage_stats":continuous}}),
            ),
            |_| {},
            async |client, template, _| {
                let mut request = template.clone();
                request.input.protocol = Protocol::Responses;
                request.input.body = serde_json::from_value(body(Protocol::Responses, true))?;
                let Submitted::Opened(mut stream) =
                    client.put_execution("continuous", &request, None).await?
                else {
                    anyhow::bail!("expected a new execution");
                };
                let mut deltas = 0;
                let mut receipt = None;
                while let Some(event) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
                    match event {
                        Ok(Event::Output(frame)) => {
                            if let OutputData::Json(value) = frame.data
                                && value.as_json().contains("response.output_text.delta")
                            {
                                deltas += 1;
                            }
                        }
                        Ok(Event::Receipt(facts)) => receipt = Some(*facts),
                        Ok(Event::ExecutionError(error)) => {
                            ensure!(error.error.code == "execution_cancelled", "{error:?}");
                        }
                        other => anyhow::bail!("unexpected continuous event {other:?}"),
                    }
                    if deltas == TOKENS && !finish && receipt.is_none() {
                        deltas += 1;
                        client.cancel_execution("continuous").await?;
                        // The provider connection closes, so generation stops.
                        tokio::time::timeout(TIMEOUT, dropped.notified()).await?;
                    }
                }
                let receipt = receipt.context("missing continuous receipt")?;
                let [attempt] = receipt.attempts.as_slice() else {
                    anyhow::bail!("expected one attempt");
                };
                let outcome = if finish {
                    Outcome::Succeeded
                } else {
                    Outcome::Cancelled
                };
                ensure!(attempt.outcome == outcome, "{receipt:?}");
                let counts = attempt.usage.as_ref().map(|usage| {
                    (
                        usage.uncached_input_tokens,
                        usage.cached_input_tokens,
                        usage.output_tokens,
                    )
                });
                ensure!(
                    counts == continuous.then_some((Some(6), Some(4), Some(TOKENS))),
                    "{counts:?}"
                );
                Ok(())
            },
        )
        .await?;
    }
    Ok(())
}
