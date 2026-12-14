use super::{Attachment, ReceiptLookup};
use axum::{
    Router,
    body::{Body, Bytes},
    http::{HeaderMap, StatusCode, Uri, header},
    routing::put,
};
use bitrouter_ai::executions::Protocol;
use futures::StreamExt;
use std::sync::Arc;
use std::{convert::Infallible, time::Duration};
use tokio::{net::TcpListener, sync::mpsc, time::timeout};
use tokio_stream::wrappers::ReceiverStream;

const WAIT: Duration = Duration::from_secs(5);

#[test]
fn only_a_verified_local_pre_send_422_clears_the_remote_id() {
    use bitrouter_ai::executions::conversion::{Diagnostic, Stage};
    let mut diagnostic = Diagnostic {
        stage: Stage::RequestConversion,
        code: "request_unrepresentable".into(),
        message: "Cannot represent the request.".into(),
        attempt_id: None,
        upstream_status: None,
    };
    assert!(super::refused_before_admission(422, &diagnostic));
    diagnostic.attempt_id = Some("a1".into());
    assert!(!super::refused_before_admission(422, &diagnostic));
    diagnostic.stage = Stage::Upstream;
    diagnostic.upstream_status = Some(422);
    diagnostic.code = "upstream_rejected".into();
    assert!(!super::refused_before_admission(422, &diagnostic));
}

#[tokio::test]
async fn accepted_remote_failure_is_presented_in_each_hop_protocol() -> anyhow::Result<()> {
    use bitrouter_ai::executions::SPEC_VERSION;
    use serde_json::json;
    for protocol in [
        Protocol::ChatCompletions,
        Protocol::Messages,
        Protocol::Responses,
    ] {
        for stream in [true, false] {
            let id = "ex_fault";
            let path = format!("/v1beta/executions/{id}");
            let diagnostic = json!({"stage":"response_conversion","code":"output_unrepresentable","attempt_id":"a1","upstream_status":null,"message":"private remote detail"});
            let terminal =
                json!({"terminal":true,"execution_id":id,"attempt_id":"a1","error":diagnostic});
            let receipt = json!({"spec_version":SPEC_VERSION,"execution_id":id,"revision":1,"state":"failed",
                "input_protocol":protocol,"presentation":{"protocol":protocol,"state":"failed","error":diagnostic},
                "accepted_at":"2026-12-01T01:00:00Z","first_output_at":null,"ended_at":"2026-12-01T01:00:01Z",
                "owner":{"installation_id":"inst","tenant_id":"tenant","principal_id":"owner"},
                "attempts":[{"attempt_id":"a1","deployment":"dep","outcome":"succeeded","usage":null,"finish_reason":"stop",
                    "target_protocol":"messages","upstream_error":null,"source_evidence":null}]});
            let wire = format!(
                "event: execution_error\ndata: {terminal}\n\nevent: receipt\ndata: {receipt}\n\n"
            );
            let upstream = Router::new().route(
                &path,
                put(move |uri: Uri| {
                    let wire = wire.clone();
                    async move {
                        (
                            StatusCode::CREATED,
                            [
                                (header::LOCATION, uri.path().to_owned()),
                                (header::CONTENT_TYPE, "text/event-stream".into()),
                            ],
                            wire,
                        )
                    }
                }),
            );
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let endpoint = format!("http://{}", listener.local_addr()?);
            let task = tokio::spawn(async move { axum::serve(listener, upstream).await });
            let response = reqwest::Client::new()
                .put(format!("{endpoint}{path}"))
                .send()
                .await?;
            let attachment = Attachment {
                lookup: Arc::new(ReceiptLookup {
                    endpoint,
                    id: id.into(),
                    credential: "owner".into(),
                }),
                recover_on_drop: true,
                remote_id: None,
                protocol,
                stream,
            };
            let response = attachment.open(response).await?;
            assert_eq!(
                response.status(),
                if stream {
                    StatusCode::OK
                } else {
                    StatusCode::BAD_GATEWAY
                }
            );
            let body = response.text().await?;
            assert!(body.contains("output_unrepresentable"), "{body}");
            assert!(
                !body.contains("private remote detail")
                    && !body.contains("execution_error")
                    && !body.contains("[DONE]")
            );
            if stream && protocol != Protocol::ChatCompletions {
                assert!(body.starts_with("event: error\n"));
            }
            task.abort();
        }
    }
    Ok(())
}

/// Hold the receipt open while reading the entire native response, then cut the
/// attachment. Recovery must use the original ID and caller, without another PUT.
#[tokio::test]
async fn native_eof_precedes_receipt_and_recovery_only_reads_original_id() -> anyhow::Result<()> {
    let (puts, mut admitted) = mpsc::unbounded_channel();
    let (gets, mut lookups) = mpsc::unbounded_channel();
    let upstream = Router::new().route(
        "/v1beta/executions/{id}",
        put(move |uri: Uri, headers: HeaderMap| {
            let puts = puts.clone();
            async move {
                let (frames, receiver) = mpsc::channel::<Bytes>(4);
                let _ = puts.send((uri.path().to_owned(), headers, frames));
                if uri.path().ends_with("/slow-headers") {
                    std::future::pending::<()>().await;
                }
                (
                    StatusCode::CREATED,
                    [
                        (header::LOCATION, uri.path().to_owned()),
                        (header::CONTENT_TYPE, "text/event-stream".into()),
                    ],
                    Body::from_stream(ReceiverStream::new(receiver).map(Ok::<_, Infallible>)),
                )
            }
        })
        .get(move |uri: Uri, headers: HeaderMap| {
            let gets = gets.clone();
            async move {
                let _ = gets.send((uri.path().to_owned(), headers));
                StatusCode::NOT_FOUND
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let client = reqwest::Client::builder().no_proxy().build()?;
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await });
    for (path, stream, frame, native) in [
        (
            "/v1/messages",
            true,
            r#"{"event":"message_stop","id":"provider-42","data":{"type":"message_stop"},"terminal":true}"#,
            "event: message_stop\nid: provider-42\ndata: {\"type\":\"message_stop\"}\n\n",
        ),
        (
            "/v1/responses",
            false,
            r#"{"data":{"id":"resp_1","status":"completed"},"terminal":true}"#,
            r#"{"id":"resp_1","status":"completed"}"#,
        ),
        (
            "/v1/chat/completions",
            true,
            r#"{"data":"[DONE]","terminal":true}"#,
            "data: [DONE]\n\n",
        ),
        (
            "/v1/messages",
            true,
            r#"{"event":"message_start","data":{"type":"message_start"}}"#,
            "",
        ),
    ] {
        let token = format!("Bearer {}", uuid::Uuid::new_v4());
        let id = uuid::Uuid::new_v4().to_string();
        let protocol = match path {
            "/v1/messages" => Protocol::Messages,
            "/v1/responses" => Protocol::Responses,
            _ => Protocol::ChatCompletions,
        };
        let attachment = Attachment {
            lookup: Arc::new(ReceiptLookup {
                endpoint: endpoint.clone(),
                id: id.clone(),
                credential: token.trim_start_matches("Bearer ").into(),
            }),
            recover_on_drop: true,
            remote_id: None,
            protocol,
            stream,
        };
        let expected_path = format!("/v1beta/executions/{id}");
        let request = client
            .put(format!("{endpoint}{expected_path}"))
            .header("authorization", &token);
        let native_task = tokio::spawn(async move {
            let response = request.send().await?;
            Ok::<_, anyhow::Error>(
                attachment
                    .extract(response, &tokio_util::sync::CancellationToken::new())
                    .await?,
            )
        });
        let (id, headers, writer) = timeout(WAIT, admitted.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("upstream closed before PUT"))?;
        assert_eq!(
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some(token.as_str())
        );
        let mut expected_native = String::new();
        if frame.contains("provider-42") {
            // Preserve field ordering, opaque native fields, SSE id, and JSON whitespace.
            let raw =
                r#"{"type":"content_block_delta", "delta":{"partial_json":"{}", "extension":3}}"#;
            let intermediate =
                format!(r#"{{"event":"content_block_delta","id":"delta-1","data":{raw}}}"#);
            writer
                .send(Bytes::from(format!(
                    "event: output\ndata: {intermediate}\n\n"
                )))
                .await?;
            expected_native.push_str(&format!(
                "event: content_block_delta\nid: delta-1\ndata: {raw}\n\n"
            ));
        }
        expected_native.push_str(native);
        writer
            .send(Bytes::from(format!("event: output\ndata: {frame}\n\n")))
            .await?;
        let response = timeout(WAIT, native_task).await???;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(id, expected_path);
        if native.is_empty() {
            drop(writer);
            assert!(timeout(WAIT, response.bytes()).await?.is_err());
        } else {
            let body = timeout(WAIT, response.bytes()).await??;
            assert_eq!(body.as_ref(), expected_native.as_bytes());
            drop(writer);
        }
        let (lookup, headers) = timeout(WAIT, lookups.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing receipt lookup"))?;
        assert_eq!(lookup, id);
        assert_eq!(
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some(token.as_str())
        );
        assert!(admitted.try_recv().is_err());
    }
    let id = "slow-headers";
    let attachment = Attachment {
        lookup: Arc::new(ReceiptLookup {
            endpoint: endpoint.clone(),
            id: id.into(),
            credential: "cancel-credential".into(),
        }),
        recover_on_drop: true,
        remote_id: None,
        protocol: Protocol::Responses,
        stream: true,
    };
    let request = client
        .put(format!("{endpoint}/v1beta/executions/{id}"))
        .bearer_auth("cancel-credential");
    let pending = tokio::spawn(async move {
        let response = request.send().await?;
        Ok::<_, anyhow::Error>(
            attachment
                .extract(response, &tokio_util::sync::CancellationToken::new())
                .await?,
        )
    });
    let (path, ..) = timeout(WAIT, admitted.recv())
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing delayed PUT"))?;
    pending.abort();
    assert!(pending.await.is_err());
    let (read, headers) = timeout(WAIT, lookups.recv())
        .await?
        .ok_or_else(|| anyhow::anyhow!("cancelled PUT lost recovery"))?;
    assert_eq!(read, path);
    assert_eq!(headers[header::AUTHORIZATION], "Bearer cancel-credential");
    assert!(admitted.try_recv().is_err());
    // Cancel an admitted non-streaming request after headers, before its native JSON.
    let id = "slow-json";
    let attachment = Attachment {
        lookup: Arc::new(ReceiptLookup {
            endpoint: endpoint.clone(),
            id: id.into(),
            credential: "json-owner".into(),
        }),
        recover_on_drop: true,
        remote_id: None,
        protocol: Protocol::Responses,
        stream: false,
    };
    let request = client
        .put(format!("{endpoint}/v1beta/executions/{id}"))
        .bearer_auth("json-owner");
    let response = request.send().await?;
    let token = tokio_util::sync::CancellationToken::new();
    let pending = tokio::spawn({
        let token = token.clone();
        async move { attachment.extract(response, &token).await }
    });
    let (path, _, _open) = timeout(WAIT, admitted.recv())
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing JSON PUT"))?;
    token.cancel();
    assert!(timeout(WAIT, pending).await??.is_err());
    let (read, headers) = timeout(WAIT, lookups.recv())
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing cancelled JSON lookup"))?;
    assert_eq!(read, path);
    assert_eq!(headers[header::AUTHORIZATION], "Bearer json-owner");
    upstream_task.abort();
    Ok(())
}
