use super::*;
use crate::gateway::model::protocol::inbound_adapter_for;

fn processed(input: &[Value], output: &[Value]) -> Processed {
    Processed {
        response_id: "resp".into(),
        model: "model".into(),
        input: input.iter().map(digest).collect(),
        output: output.to_vec(),
        _memory: None,
    }
}

fn sent(processed: Processed, items: &[Value]) -> Option<usize> {
    processed.extend("model", items).map(|next| next.sent)
}

#[test]
fn continuation_requires_the_same_context() {
    let user = json!({"type": "message", "role": "user", "content": "hi"});
    let next = json!({"type": "message", "role": "user", "content": "next"});
    let answer = json!({"type": "message", "id": "msg", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": "yes", "annotations": []}]});
    let replay = json!({"type": "message", "role": "assistant",
        "content": [{"type": "output_text", "text": "yes"}]});
    let call = json!({"type": "function_call", "id": "fc", "call_id": "c", "name": "f",
        "arguments": "{\"a\": 1}"});
    let called = |arguments: &str| json!({"type": "function_call", "call_id": "c", "name": "f", "arguments": arguments});
    let input = [user.clone()];

    let last = || processed(&input, std::slice::from_ref(&answer));
    assert_eq!(
        sent(last(), &[user.clone(), replay.clone(), next.clone()]),
        Some(2)
    );
    assert_eq!(sent(last(), &[user.clone(), replay.clone()]), Some(2));
    assert_eq!(sent(last(), &[user.clone(), next.clone()]), None);
    assert_eq!(sent(last(), &[next.clone(), replay.clone()]), None);
    assert_eq!(sent(last(), &[]), None);
    assert!(last().extend("other", &[user.clone(), replay]).is_none());

    let last = || processed(&input, std::slice::from_ref(&call));
    assert_eq!(sent(last(), &[user.clone(), called("{\"a\":1}")]), Some(2));
    assert_eq!(sent(last(), &[user.clone(), called("{\"a\":2}")]), None);
    let mut extended = called("{\"a\":1}");
    extended["namespace"] = "n".into();
    assert_eq!(sent(last(), &[user, extended]), None);
}

#[test]
fn only_unreadable_reasoning_may_be_missing() {
    let next = json!({"type": "message", "role": "user", "content": "next"});
    let items = std::slice::from_ref(&next);
    let private = json!({"type": "reasoning", "id": "rs", "summary": []});
    assert_eq!(sent(processed(&[], &[private]), items), Some(0));
    let encrypted =
        json!({"type": "reasoning", "id": "rs", "summary": [], "encrypted_content": "x"});
    assert_eq!(
        sent(processed(&[], std::slice::from_ref(&encrypted)), items),
        None
    );
    assert_eq!(
        sent(
            processed(&[], std::slice::from_ref(&encrypted)),
            &[encrypted.clone(), next]
        ),
        Some(1)
    );
}

#[test]
fn connection_belongs_to_one_credential() -> anyhow::Result<()> {
    let client = reqwest::Client::new();
    let request = |id: &str, key: &str| {
        client
            .post("https://api.openai.com/v1/responses")
            .bearer_auth(key)
            .header("x-bitrouter-request-id", id)
            .build()
    };
    let key = connection_key(&request("a", "one")?, b"r1");
    assert_eq!(key, connection_key(&request("b", "one")?, b"r1"));
    assert_ne!(key, connection_key(&request("a", "two")?, b"r1"));
    assert_ne!(key, connection_key(&request("a", "one")?, b"r2"));
    Ok(())
}

/// Accepts one connection per script and answers its messages in order.
/// Returns what every connection received until it closed.
async fn provider(
    scripts: Vec<Vec<Vec<Value>>>,
) -> io::Result<(String, tokio::task::JoinHandle<io::Result<Vec<Vec<Value>>>>)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}/v1", listener.local_addr()?);
    let served = tokio::spawn(async move {
        let mut received = Vec::new();
        for script in scripts {
            let mut socket = tokio_tungstenite::accept_async(listener.accept().await?.0)
                .await
                .map_err(io::Error::other)?;
            let mut messages = Vec::new();
            let mut answers = script.into_iter();
            while let Some(Ok(message)) = socket.next().await {
                let Message::Text(text) = message else {
                    continue;
                };
                messages.push(serde_json::from_str(&text)?);
                for event in answers.next().unwrap_or_default() {
                    let message = Message::Text(event.to_string().into());
                    socket.send(message).await.map_err(io::Error::other)?;
                }
            }
            received.push(messages);
        }
        Ok(received)
    });
    Ok((base, served))
}

fn turn() -> Turn {
    Turn {
        upstream: Arc::default(),
        lane: None,
        generate: true,
        portable: true,
    }
}

fn answered(id: &str) -> Vec<Value> {
    let item = json!({"type": "message", "id": "msg", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": "yes", "annotations": []}]});
    vec![
        json!({"type": "response.created", "response": {"id": id, "status": "in_progress", "output": []}}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        json!({"type": "response.completed", "response": {"id": id, "status": "completed", "output": [item],
            "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}}),
    ]
}

#[tokio::test]
async fn opening_a_turn_sends_none_of_it() -> anyhow::Result<()> {
    let (base, served) = provider(vec![vec![], vec![answered("resp")]]).await?;
    let client = reqwest::Client::builder().http1_only().no_proxy().build()?;
    let body =
        json!({"model": "model", "input": [{"type": "message", "role": "user", "content": "hi"}]});
    let request = client
        .post(format!("{base}/responses"))
        .json(&body)
        .build()?;
    let turn = turn();
    let timeouts = HttpTimeouts::default();
    // A caller that is refused admission drops the opened turn.
    let refused = turn
        .open(&client, &timeouts, &request, &body, &[], None)
        .await?;
    anyhow::ensure!(matches!(refused, Opened::Ready(_)));
    drop(refused);
    let Opened::Ready(ready) = turn
        .open(&client, &timeouts, &request, &body, &[], None)
        .await?
    else {
        anyhow::bail!("the handshake was not accepted");
    };
    let Delivery::Response(response) = turn.send(*ready).await? else {
        anyhow::bail!("the provider did not answer");
    };
    assert_eq!(response.status(), StatusCode::OK);
    // The connection closes once the response and its session are gone.
    drop(response.bytes().await?);
    drop(turn);
    let received = served.await??;
    assert_eq!(received[0], Vec::<Value>::new());
    assert_eq!(received[1].len(), 1);
    assert_eq!(received[1][0]["input"], body["input"]);
    Ok(())
}

#[tokio::test]
async fn an_unaccepted_turn_is_resent_as_the_same_dispatch() -> anyhow::Result<()> {
    use crate::gateway::pipeline::context::PipelineContext;
    use crate::gateway::pipeline::executor::{Executor, HttpExecutor};
    use crate::gateway::pipeline::types::{PipelineInput, PipelineRequest};
    use crate::metering::tariff::RegistryPhysicalAttempts;

    let gone = json!({"type": "error", "status": 400, "error": {"type": "invalid_request_error",
        "code": "previous_response_not_found", "message": "gone"}});
    let (base, served) = provider(vec![
        vec![answered("one"), vec![gone]],
        vec![answered("two")],
    ])
    .await?;
    let mut target = RoutingTarget {
        executions: None,
        registry: None,
        provider_name: "native".into(),
        service_id: "model".into(),
        api_base: base,
        api_key: "key".into(),
        api_protocol: ApiProtocol::Responses,
        chat_token_limit_field: None,
        chat_supports_store: None,
        chat_supports_stream_options: None,
        chat_google_extensions: false,
        compatibility: Default::default(),
        reasoning_effort: None,
        model_constraints: Default::default(),
        account_label: None,
        api_key_override: None,
        api_base_override: None,
        auth_scheme: Default::default(),
        headers: Vec::new(),
    };
    target.compatibility.responses.websocket = Some(true);
    let executor = HttpExecutor::with_defaults()?;
    let turn = Arc::new(turn());
    let user = |text: &str| json!({"type": "message", "role": "user", "content": text});
    let answer = json!({"type": "message", "role": "assistant",
        "content": [{"type": "output_text", "text": "yes"}]});
    for input in [
        json!([user("one")]),
        json!([user("one"), answer, user("two")]),
    ] {
        let prompt = inbound_adapter_for(&ApiProtocol::Responses)
            .ok_or_else(|| anyhow::anyhow!("missing Responses adapter"))?
            .parse_request(json!({"model": "model", "input": input, "stream": true}))?;
        let mut extensions = http::Extensions::new();
        extensions.insert(turn.clone());
        let mut ctx = PipelineContext::new(PipelineRequest {
            extensions,
            request_id: "request".into(),
            original_model: "model".into(),
            model: "model".into(),
            caller: crate::gateway::caller::CallerContext::local(),
            headers: HeaderMap::new(),
            input: PipelineInput::Generation(Box::new(prompt.clone())),
            inbound_protocol: None,
        });
        ctx.emit(RegistryPhysicalAttempts::default());
        let mut parts = executor.execute_stream(&target, &prompt, &ctx).await?;
        while let Some(part) = parts.next().await {
            part?;
        }
        // More than one dispatch would make the request's price unknown.
        assert_eq!(
            ctx.get_event::<RegistryPhysicalAttempts>()
                .map(|attempts| attempts.count()),
            Some(1)
        );
    }
    drop(turn);
    let received = served.await??;
    assert_eq!(received[0].len(), 2);
    assert_eq!(received[0][1]["previous_response_id"], "one");
    assert_eq!(received[1].len(), 1);
    assert!(received[1][0].get("previous_response_id").is_none());
    assert_eq!(received[1][0]["input"].as_array().map(Vec::len), Some(3));
    Ok(())
}

#[tokio::test]
async fn a_resent_turn_keeps_its_original_deadline() -> anyhow::Result<()> {
    let gone = json!({"type": "error", "status": 400, "error": {"type": "invalid_request_error",
        "code": "websocket_connection_limit_reached", "message": "reconnect"}});
    let (base, _served) = provider(vec![
        vec![answered("one"), vec![gone]],
        vec![answered("two")],
    ])
    .await?;
    let client = reqwest::Client::builder().http1_only().no_proxy().build()?;
    let body =
        json!({"model": "model", "input": [{"type": "message", "role": "user", "content": "hi"}]});
    let request = client
        .post(format!("{base}/responses"))
        .timeout(Duration::from_secs(60))
        .json(&body)
        .build()?;
    let turn = turn();
    let timeouts = HttpTimeouts::default();
    let mut deadlines = Vec::new();
    let mut started = None;
    for _ in 0..3 {
        let resumed = started.take();
        let opened = turn
            .open(&client, &timeouts, &request, &body, &[], resumed)
            .await?;
        let Opened::Ready(ready) = opened else {
            anyhow::bail!("the handshake was not accepted");
        };
        deadlines.push(ready.wait.deadline);
        match turn.send(*ready).await? {
            // Reading the whole response returns its connection to the lane.
            Delivery::Response(response) => drop(response.bytes().await?),
            Delivery::Unaccepted { wait, .. } => started = Some(wait),
            Delivery::Rejected(_) => anyhow::bail!("the turn was refused"),
        }
    }
    assert!(deadlines[1] > deadlines[0]);
    assert_eq!(deadlines[2], deadlines[1]);
    Ok(())
}
