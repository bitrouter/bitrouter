use std::{convert::Infallible, sync::Arc};

use axum::{body::Body, response::Response};
use bitrouter_ai::protocol::{
    chat_completions::ChatRequest, messages::MessagesRequest, responses::ResponsesRequest,
};
use bitrouter_sdk::{error::Error, stream::EventStream};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::Barrier;

use super::*;

fn chat_request(stream: bool) -> TestResult<ChatRequest> {
    Ok(serde_json::from_value(json!({
        "model":"route", "stream":stream,
        "messages":[{"role":"user","content":"hello","extra_content":{"native":"retain"}}]
    }))?)
}

fn messages_request(stream: bool) -> TestResult<MessagesRequest> {
    Ok(serde_json::from_value(json!({
        "model":"route", "stream":stream, "messages":[{"role":"user","content":"hello"}]
    }))?)
}

fn responses_request(stream: bool) -> TestResult<ResponsesRequest> {
    Ok(serde_json::from_value(
        json!({"model":"route", "stream":stream, "input":"hello"}),
    )?)
}

fn chat_response() -> Value {
    json!({"id":"chat", "object":"chat.completion", "model":"route", "choices":[{
        "index":0, "message":{"role":"assistant","content":"hello"}, "finish_reason":"stop"
    }]})
}

fn gateway(server: &server::Server) -> TestResult<GatewayClient> {
    Ok(GatewayClient::with_options(
        &format!("{}/prefix/v1", server.endpoint),
        Some(TOKEN),
        transport_options(HttpVersion::Http2PriorKnowledge),
    )?)
}

fn gated_sse(first: String, last: &'static str, gate: Arc<Barrier>) -> TestResult<Response> {
    let body = async_stream::stream! {
        // Fragment UTF-8 and SSE delimiters independently of HTTP/2 framing.
        for byte in first.into_bytes() {
            yield Ok::<_, Infallible>(vec![byte]);
        }
        gate.wait().await;
        yield Ok::<_, Infallible>(last.as_bytes().to_vec());
    };
    Ok(Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(body))?)
}

async fn drain<T>(mut stream: EventStream<T>) -> TestResult<usize> {
    let mut count = 0;
    while let Some(event) = stream.next().await {
        event?;
        count += 1;
    }
    Ok(count)
}

#[tokio::test]
async fn h2c_multiplexes_incremental_streams_and_a_read_on_one_connection() -> TestResult {
    let gate = Arc::new(Barrier::new(4));
    let server = server::serve(Version::HTTP_2, vec![
        Some(gated_sse(format!("id: first\ndata: {}\n\n", json!({"id":"chat", "object":"chat.completion.chunk",
            "model":"route", "choices":[{"index":0,"delta":{"content":"你好"},"finish_reason":null}]})),
            "data: [DONE]\n\n", gate.clone())?),
        Some(gated_sse("event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n".into(),
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n", gate.clone())?),
        Some(gated_sse("event: response.created\ndata: {\"type\":\"response.created\",\"sequence_number\":0}\n\n".into(),
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"sequence_number\":1,\"response\":{\"id\":\"response\",\"object\":\"response\",\"model\":\"route\",\"status\":\"completed\",\"output\":[]}}\n\n", gate.clone())?),
        Some(server::json(json!({"status":"ok"}))?),
    ]).await?;
    let client = gateway(&server)?;
    let mut chat = client.stream_chat_completions(&chat_request(true)?).await?;
    let mut messages = client
        .clone()
        .stream_messages(&messages_request(true)?)
        .await?;
    let mut responses = client
        .clone()
        .stream_responses(&responses_request(true)?)
        .await?;
    let first = chat.next().await.ok_or("missing chat delta")??;
    assert_eq!(first.id, "first");
    assert_eq!(
        first.data.choices[0].delta.content,
        Some(Some(json!("你好")))
    );
    assert_eq!(
        messages
            .next()
            .await
            .ok_or("missing messages delta")??
            .event,
        "content_block_delta"
    );
    assert_eq!(
        responses
            .next()
            .await
            .ok_or("missing response event")??
            .event,
        "response.created"
    );
    // All three bodies are still open. A fourth request must make progress.
    assert_eq!(client.health().await?.status, "ok");
    tokio::time::timeout(BUDGET, gate.wait()).await?;
    let counts = tokio::try_join!(drain(chat), drain(messages), drain(responses))?;
    assert_eq!(counts, (0, 1, 1));
    let records = server.records.lock().await;
    assert_eq!(records.len(), 4);
    assert!(
        records
            .iter()
            .all(|r| r.version == Version::HTTP_2 && r.connection == records[0].connection)
    );
    Ok(())
}

#[tokio::test]
async fn h2c_keeps_error_metadata_and_stream_limits() -> TestResult {
    let mut failure = server::json(json!({"error":{"message":"busy","type":"rate_limit_error"}}))?;
    *failure.status_mut() = axum::http::StatusCode::TOO_MANY_REQUESTS;
    failure.headers_mut().insert("retry-after", "7".parse()?);
    let server = server::serve(
        Version::HTTP_2,
        vec![
            Some(failure),
            Some(
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from(format!("data: {}", "x".repeat(300))))?,
            ),
            Some(
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from(": heartbeat\n\n"))?,
            ),
            Some(server::json(
                json!({"status":"ok","extra":"x".repeat(300)}),
            )?),
        ],
    )
    .await?;
    let client = GatewayClient::with_options(
        &server.endpoint,
        None,
        TransportOptions {
            max_response_bytes: 128,
            max_event_bytes: 64,
            ..transport_options(HttpVersion::Http2PriorKnowledge)
        },
    )?;
    let Err(Error::Service(failure)) = client.health().await else {
        return Err("missing typed HTTP/2 service error".into());
    };
    assert_eq!(failure.status, 429);
    assert_eq!(failure.headers["retry-after"], "7");
    assert!(failure.body.is_some());
    let mut stream = client.stream_chat_completions(&chat_request(true)?).await?;
    assert!(matches!(stream.next().await, Some(Err(Error::Limit))));
    assert!(stream.next().await.is_none());
    let mut stream = client.stream_chat_completions(&chat_request(true)?).await?;
    assert!(matches!(
        stream.next().await,
        Some(Err(Error::IncompleteStream))
    ));
    assert!(stream.next().await.is_none());
    assert!(matches!(client.health().await, Err(Error::Limit)));
    assert_eq!(server.records.lock().await.len(), 4);
    Ok(())
}

#[tokio::test]
async fn prior_knowledge_does_not_fall_back_to_http1() -> TestResult {
    let server =
        server::serve(Version::HTTP_11, vec![Some(server::json(chat_response())?)]).await?;
    assert!(matches!(
        gateway(&server)?
            .chat_completions(&chat_request(false)?)
            .await,
        Err(Error::Transport(_))
    ));
    assert!(
        server.records.lock().await.is_empty(),
        "must not send an HTTP/1 mutation"
    );
    Ok(())
}
