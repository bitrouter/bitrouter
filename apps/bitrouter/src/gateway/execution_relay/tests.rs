use super::{Relay, router};
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{HeaderMap, Request, StatusCode, Uri, header},
    routing::put,
};
use bitrouter_sdk::gateway::GatewayClient;
use futures::StreamExt;
use std::{convert::Infallible, time::Duration};
use tokio::{net::TcpListener, sync::mpsc, time::timeout};
use tokio_stream::wrappers::ReceiverStream;
use tower::ServiceExt;

const WAIT: Duration = Duration::from_secs(5);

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
    let client = GatewayClient::new(&format!("http://{}", listener.local_addr()?), None)?;
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await });
    let app = router(Relay {
        client,
        routing: None,
    });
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
        let request = Request::post(path)
            .header("authorization", &token)
            .header("content-type", "application/json")
            .body(Body::from(format!(r#"{{"model":"m","stream":{stream}}}"#)))?;
        let native_task = tokio::spawn(app.clone().oneshot(request));
        let (id, headers, writer) = timeout(WAIT, admitted.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("upstream closed before PUT"))?;
        assert_eq!(
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some(token.as_str())
        );
        writer
            .send(Bytes::from(format!("event: output\ndata: {frame}\n\n")))
            .await?;
        let response = timeout(WAIT, native_task).await???;
        assert_eq!(response.status(), StatusCode::OK);
        let exposed = response
            .headers()
            .get("bitrouter-execution-id")
            .ok_or_else(|| anyhow::anyhow!("missing execution ID"))?
            .to_str()?;
        assert_eq!(id, format!("/v1beta/executions/{exposed}"));
        if native.is_empty() {
            drop(writer);
            assert!(
                timeout(WAIT, to_bytes(response.into_body(), 8192))
                    .await?
                    .is_err()
            );
        } else {
            let body = timeout(WAIT, to_bytes(response.into_body(), 8192)).await??;
            assert_eq!(body.as_ref(), native.as_bytes());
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
    upstream_task.abort();
    Ok(())
}
