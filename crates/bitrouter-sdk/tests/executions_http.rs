use axum::{
    Router,
    body::{Body, Bytes},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, put},
};
use bitrouter_ai::executions::{State, Submission};
use bitrouter_sdk::{
    error::Error as ClientError,
    gateway::{
        GatewayClient,
        executions::{Error, Event, Submitted},
    },
};
use futures_util::StreamExt;
use std::{
    error::Error as StdError,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::{
    net::TcpListener,
    sync::{Mutex, oneshot},
    task::JoinHandle,
};

const LOCATION: &str = "/v1beta/executions/ex_1";
const SENTINEL: &str = "event: output\r\ndata: {\"data\":\"[DONE]\",\"terminal\":true}\r\n\r\n";
const JSON: &str = "event: output\ndata: {\"data\":{\"choices\":[]},\"terminal\":true}\n\n";
const RECEIPT: &str = concat!(
    r#"{"spec_version":"executions/1.0.0-beta.1","execution_id":"ex_1","revision":1,"state":"succeeded","attempts":["#,
    r#"{"attempt_id":"a1","deployment":"dep","outcome":"succeeded","usage":{"source":"provider","uncached_input_tokens":null,"cached_input_tokens":0,"output_tokens":5}}]}"#,
);

type Test = Result<(), Box<dyn StdError>>;

async fn server(
    router: Router,
) -> Result<(GatewayClient, JoinHandle<std::io::Result<()>>), Box<dyn StdError>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let client = GatewayClient::new(&format!("http://{}", listener.local_addr()?), None)?;
    let task = tokio::spawn(async move { axum::serve(listener, router).await });
    Ok((client, task))
}

fn submission(stream: bool) -> Result<Submission, serde_json::Error> {
    serde_json::from_value(serde_json::json!({
        "spec_version": "executions/1.0.0-beta.1",
        "routing": {"targets": ["dep"]},
        "input": {"protocol": "chat_completions", "body": {"model": "m", "stream": stream}}
    }))
}

fn created(body: impl Into<Body>) -> Response {
    (
        StatusCode::CREATED,
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::LOCATION, LOCATION),
        ],
        body.into(),
    )
        .into_response()
}

#[tokio::test]
async fn native_terminal_arrives_while_receipt_is_blocked_in_both_modes() -> Test {
    for (streamed, native) in [(true, SENTINEL), (false, JSON)] {
        let (release, wait) = oneshot::channel();
        let wait = Arc::new(Mutex::new(Some(wait)));
        let (client, server) = server(Router::new().route(
            LOCATION,
            put(move || {
                let wait = wait.clone();
                async move {
                    let Some(wait) = wait.lock().await.take() else {
                        return StatusCode::CONFLICT.into_response();
                    };
                    created(Body::from_stream(async_stream::stream! {
                        yield Ok::<_, std::io::Error>(Bytes::from_static(b": keepalive\n\n"));
                        let (start, end) = native.split_at(17);
                        yield Ok(Bytes::copy_from_slice(start.as_bytes()));
                        yield Ok(Bytes::copy_from_slice(end.as_bytes()));
                        match wait.await {
                            Ok(()) => yield Ok(Bytes::from(format!("event: receipt\ndata: {RECEIPT}\n\n"))),
                            Err(error) => yield Err(std::io::Error::other(error)),
                        }
                    }))
                }
            }),
        ))
        .await?;
        let Submitted::Opened(mut events) = client
            .put_execution("ex_1", &submission(streamed)?, None)
            .await?
        else {
            return Err("expected first submission".into());
        };
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.next()).await?;
        assert!(matches!(event, Some(Ok(Event::Output(frame))) if frame.terminal.is_some()));
        release
            .send(())
            .map_err(|()| "test server exited before receipt")?;
        let Some(Ok(Event::Receipt(receipt))) = events.next().await else {
            return Err("expected receipt".into());
        };
        let usage = receipt.attempts[0].usage.as_ref().ok_or("missing usage")?;
        assert_eq!(usage.uncached_input_tokens, None);
        assert_eq!(usage.cached_input_tokens, Some(0));
        assert!(events.next().await.is_none());
        server.abort();
    }
    Ok(())
}

#[tokio::test]
async fn duplicates_never_follow_the_redirect_implicitly() -> Test {
    let gets = Arc::new(AtomicUsize::new(0));
    let observed = gets.clone();
    let router = Router::new()
        .route(
            LOCATION,
            put(|| async { (StatusCode::SEE_OTHER, [(header::LOCATION, LOCATION)]) }).get(
                move || {
                    let observed = observed.clone();
                    async move {
                        observed.fetch_add(1, Ordering::SeqCst);
                        axum::Json(serde_json::json!({
                            "spec_version": "executions/1.0.0-beta.1",
                            "execution_id": "ex_1", "state": "accepted", "receipt": null
                        }))
                    }
                },
            ),
        )
        .route(
            "/v1beta/executions/ex_1/fence",
            put(|| async {
                axum::Json(serde_json::json!({
                    "spec_version": "executions/1.0.0-beta.1",
                    "execution_id": "ex_1", "state": "accepted", "receipt": null
                }))
            }),
        )
        .route(
            "/v1beta/executions",
            get(|| async {
                (
                    StatusCode::NOT_IMPLEMENTED,
                    axum::Json(serde_json::json!({
                        "spec_version": "executions/1.0.0-beta.1",
                        "error": {"code": "feed_unavailable", "message": "Feed unavailable."}
                    })),
                )
            }),
        );
    let (client, server) = server(router).await?;
    assert!(matches!(
        client
            .put_execution("ex_1", &submission(true)?, None)
            .await?,
        Submitted::Existing
    ));
    assert_eq!(gets.load(Ordering::SeqCst), 0);
    assert_eq!(
        client
            .get_execution("ex_1", bitrouter_ai::executions::Version::Beta1)
            .await?
            .state,
        State::Accepted
    );
    assert_eq!(gets.load(Ordering::SeqCst), 1);
    assert_eq!(
        client
            .fence_execution("ex_1", bitrouter_ai::executions::Version::Beta1)
            .await?
            .state,
        State::Accepted
    );
    assert!(
        matches!(client.execution_feed(None, 100).await, Err(Error::Service(failure))
        if failure.body.as_ref().is_some_and(|body| body.error.code == "feed_unavailable"))
    );
    server.abort();
    Ok(())
}

#[tokio::test]
async fn missing_receipt_does_not_erase_native_terminal() -> Test {
    let (client, server) =
        server(Router::new().route(LOCATION, put(|| async { created(SENTINEL) }))).await?;
    let Submitted::Opened(mut events) = client
        .put_execution("ex_1", &submission(true)?, None)
        .await?
    else {
        return Err("expected first submission".into());
    };
    assert!(
        matches!(events.next().await, Some(Ok(Event::Output(frame))) if frame.terminal.is_some())
    );
    assert!(matches!(
        events.next().await,
        Some(Err(Error::Client(ClientError::Response(
            "execution stream ended before durable receipt"
        ))))
    ));
    server.abort();
    Ok(())
}

#[tokio::test]
async fn neither_a_finish_reason_nor_a_receipt_can_end_native_chat() -> Test {
    let (client, server) = server(Router::new().route(LOCATION, put(|| async {
        created(format!("event: output\ndata: {{\"data\":{{\"choices\":[{{\"finish_reason\":\"stop\"}}]}}}}\n\nevent: receipt\ndata: {RECEIPT}\n\n"))
    }))).await?;
    let Submitted::Opened(mut events) = client
        .put_execution("ex_1", &submission(true)?, None)
        .await?
    else {
        return Err("expected first submission".into());
    };
    assert!(
        matches!(events.next().await, Some(Ok(Event::Output(frame))) if frame.terminal.is_none())
    );
    assert!(matches!(
        events.next().await,
        Some(Err(Error::Client(ClientError::Response(
            "unexpected execution stream event"
        ))))
    ));
    server.abort();
    Ok(())
}

#[tokio::test]
async fn nonstreaming_native_body_and_receipt_have_separate_bounds() -> Test {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let router = Router::new().route(
        LOCATION,
        put(|| async { created(format!("{JSON}event: receipt\ndata: {RECEIPT}\n\n")) }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, router).await });
    let client = |max_response_bytes, max_event_bytes| {
        GatewayClient::with_options(
            &origin,
            None,
            bitrouter_sdk::gateway::TransportOptions {
                max_response_bytes,
                max_event_bytes,
                ..Default::default()
            },
        )
    };
    for (body, event, output_expected) in [(1024, 128, true), (10, 1024, false)] {
        let Submitted::Opened(mut events) = client(body, event)?
            .put_execution("ex_1", &submission(false)?, None)
            .await?
        else {
            return Err("expected a submission stream".into());
        };
        if output_expected {
            assert!(matches!(events.next().await, Some(Ok(Event::Output(_)))));
        }
        assert!(matches!(
            events.next().await,
            Some(Err(Error::Client(ClientError::Limit)))
        ));
    }
    task.abort();
    Ok(())
}

#[tokio::test]
async fn beta2_reads_select_their_version_and_reject_another() -> Test {
    use axum::extract::RawQuery;
    use bitrouter_ai::executions::Version;
    let view = |version: &str| {
        axum::Json(serde_json::json!({
            "spec_version": version,
            "execution_id": "ex_1", "state": "accepted", "receipt": null
        }))
    };
    let (client, task) = server(Router::new().route(
        LOCATION,
        get(move |RawQuery(query): RawQuery| async move {
            match query.as_deref() {
                None => view("executions/1.0.0-beta.1"),
                Some("spec_version=executions%2F1.0.0-beta.2") => view("executions/1.0.0-beta.2"),
                Some(_) => view("unexpected"),
            }
        }),
    ))
    .await?;
    assert_eq!(
        client
            .get_execution("ex_1", Version::Beta2)
            .await?
            .spec_version,
        Version::Beta2
    );
    assert_eq!(
        client
            .get_execution("ex_1", Version::Beta1)
            .await?
            .spec_version,
        Version::Beta1
    );
    task.abort();
    // A server that ignores the selection never passes for the requested version.
    let (client, task) = server(Router::new().route(
        LOCATION,
        get(move || async move { view("executions/1.0.0-beta.1") }),
    ))
    .await?;
    assert!(client.get_execution("ex_1", Version::Beta2).await.is_err());
    task.abort();
    // The inline receipt must use the submission's version.
    let (client, task) = server(Router::new().route(
        LOCATION,
        put(|| async { created(format!("{SENTINEL}event: receipt\ndata: {RECEIPT}\n\n")) }),
    ))
    .await?;
    let mut request = submission(true)?;
    request.spec_version = Version::Beta2;
    let Submitted::Opened(mut events) = client.put_execution("ex_1", &request, None).await? else {
        return Err("expected first submission".into());
    };
    assert!(matches!(events.next().await, Some(Ok(Event::Output(_)))));
    assert!(matches!(events.next().await, Some(Err(_))));
    task.abort();
    Ok(())
}
