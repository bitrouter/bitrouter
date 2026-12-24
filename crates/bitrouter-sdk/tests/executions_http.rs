use axum::{
    Router,
    body::{Body, Bytes},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, put},
};
use bitrouter_ai::executions::{
    State, Submission,
    conversion::{PresentationState, Stage},
};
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
    r#"{"spec_version":"executions/1.0.0-beta.5","input_protocol":"chat_completions","presentation":{"protocol":"chat_completions","state":"completed","error":null},"execution_id":"ex_1","owner":{"installation_id":"installation","tenant_id":"tenant","principal_id":"principal"},"accepted_at":"2026-01-01T00:00:00Z","first_output_at":"2026-01-01T00:00:00Z","ended_at":"2026-01-01T00:00:00Z","revision":1,"state":"succeeded","attempts":["#,
    r#"{"attempt_id":"a1","deployment":"dep","target_protocol":"messages","upstream_error":null,"source_evidence":null,"outcome":"succeeded","usage":{"source":"provider","input_tokens":9,"uncached_input_tokens":null,"cached_input_tokens":null,"cache_write_tokens":1,"output_tokens":5,"reasoning_tokens":2,"web_search_requests":null,"media_input_tokens":null,"media_output_tokens":0}}]}"#,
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
        "spec_version": "executions/1.0.0-beta.5",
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
async fn retained_output_checks_identity_integrity_and_size_before_returning_bytes() -> Test {
    use sha2::{Digest, Sha256};
    let body = "{}\n";
    let checksum = hex::encode(Sha256::digest(body.as_bytes()));
    for case in [
        "ok",
        "foreign",
        "duplicate",
        "checksum",
        "media",
        "oversized",
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            if case == "media" {
                "application/json"
            } else {
                "application/x-ndjson"
            }
            .parse()?,
        );
        headers.insert(
            "bitrouter-execution-id",
            if case == "foreign" { "other" } else { "ex_1" }.parse()?,
        );
        headers.insert(
            "bitrouter-output-sha256",
            if case == "checksum" {
                "0".repeat(64)
            } else {
                checksum.clone()
            }
            .parse()?,
        );
        if case == "duplicate" {
            headers.append("bitrouter-execution-id", "ex_1".parse()?);
        }
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let client = GatewayClient::with_options(
            &format!("http://{}", listener.local_addr()?),
            None,
            bitrouter_sdk::gateway::TransportOptions {
                max_response_bytes: if case == "oversized" { 2 } else { 1024 },
                ..Default::default()
            },
        )?;
        let app = Router::new().route(
            &format!("{LOCATION}/output"),
            get(move || {
                count.fetch_add(1, Ordering::SeqCst);
                let headers = headers.clone();
                async move { (headers, body) }
            }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, app).await });
        assert!(client.execution_output("../bad").await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let result = client.execution_output("ex_1").await;
        assert_eq!(result.is_ok(), case == "ok", "{case}: {result:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        task.abort();
    }
    Ok(())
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
        // The total stays known when the cache split does not.
        assert_eq!(usage.input_tokens, Some(9));
        assert_eq!(usage.uncached_input_tokens, None);
        assert_eq!(usage.cached_input_tokens, None);
        assert_eq!(usage.cache_write_tokens, Some(1));
        assert_eq!(usage.reasoning_tokens, Some(2));
        assert_eq!(usage.web_search_requests, None);
        assert_eq!(usage.media_output_tokens, Some(0));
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
                            "spec_version": "executions/1.0.0-beta.5",
                            "execution_id": "ex_1", "state": "accepted", "receipt": null, "fenced_at": null, "owner": {"installation_id": "installation", "tenant_id": "tenant", "principal_id": "principal"}, "accepted_at": "2026-01-01T00:00:00Z", "first_output_at": null, "ended_at": null
                        }))
                    }
                },
            ),
        )
        .route(
            "/v1beta/executions/ex_1/fence",
            put(|| async {
                axum::Json(serde_json::json!({
                    "spec_version": "executions/1.0.0-beta.5",
                    "execution_id": "ex_1", "state": "accepted", "receipt": null, "fenced_at": null, "owner": {"installation_id": "installation", "tenant_id": "tenant", "principal_id": "principal"}, "accepted_at": "2026-01-01T00:00:00Z", "first_output_at": null, "ended_at": null
                }))
            }),
        )
        .route(
            "/v1beta/executions",
            get(|| async {
                (
                    StatusCode::NOT_IMPLEMENTED,
                    axum::Json(serde_json::json!({
                        "spec_version": "executions/1.0.0-beta.5",
                        "error": {"stage":"execution","code":"feed_unavailable","message":"Feed unavailable.","attempt_id":null,"upstream_status":null}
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
    assert_eq!(client.get_execution("ex_1").await?.state, State::Accepted);
    assert_eq!(gets.load(Ordering::SeqCst), 1);
    assert_eq!(client.fence_execution("ex_1").await?.state, State::Accepted);
    assert!(
        matches!(client.execution_feed(None, 100).await, Err(Error::Service(failure))
        if failure.body.as_ref().is_some_and(|body| body.error.code == "feed_unavailable"))
    );
    server.abort();
    Ok(())
}

#[tokio::test]
async fn cancel_sends_the_version_and_returns_the_view() -> Test {
    let router = Router::new().route(
        "/v1beta/executions/ex_1/cancel",
        put(|axum::Json(body): axum::Json<serde_json::Value>| async move {
            assert_eq!(
                body,
                serde_json::json!({"spec_version": "executions/1.0.0-beta.5"})
            );
            axum::Json(serde_json::json!({
                "spec_version": "executions/1.0.0-beta.5",
                "execution_id": "ex_1", "state": "accepted", "receipt": null, "fenced_at": null, "owner": {"installation_id": "installation", "tenant_id": "tenant", "principal_id": "principal"}, "accepted_at": "2026-01-01T00:00:00Z", "first_output_at": null, "ended_at": null
            }))
        }),
    );
    let (client, server) = server(router).await?;
    assert_eq!(
        client.cancel_execution("ex_1").await?.state,
        State::Accepted
    );
    assert!(client.cancel_execution("..").await.is_err());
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
async fn caller_owned_transport_rejects_a_different_execution_before_exposing_output() -> Test {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}{LOCATION}", listener.local_addr()?);
    let app = Router::new().route(LOCATION, put(|| async { created(JSON) }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let response = reqwest::Client::new().put(url).send().await?;
    let result = Submitted::from_response(
        response,
        "wrong_id",
        bitrouter_ai::executions::Protocol::ChatCompletions,
        false,
        &Default::default(),
    )
    .await;
    assert!(matches!(
        result,
        Err(Error::Client(ClientError::Response(_)))
    ));
    server.abort();
    Ok(())
}

fn wire_event(name: &str, value: &serde_json::Value) -> String {
    format!("event: {name}\ndata: {value}\n\n")
}

#[tokio::test]
async fn put_submits_the_exact_target_policy_and_headers_and_surfaces_admission_errors() -> Test {
    use axum::{Json, http::HeaderMap};
    use bitrouter_sdk::gateway::executions::MessagesHeaders;
    use serde_json::{Value, json};

    let request: Submission = serde_json::from_value(json!({
        "spec_version":"executions/1.0.0-beta.5",
        "routing":{"targets":["dep"]},
        "input":{"protocol":"messages","body":{"model":"m","messages":[],"max_tokens":10}},
        "protocol_policy":{"mode":"allowlist","routes":{"messages":["messages"]}},
        "source_evidence":true
    }))?;
    let expected = serde_json::to_value(&request)?;
    let app = Router::new().route(LOCATION, put(move |headers: HeaderMap, Json(body): Json<Value>| async move {
        assert_eq!(body, expected);
        assert_eq!(headers["anthropic-version"], "2023-06-01");
        assert_eq!(headers["anthropic-beta"], "test-beta");
        (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({
            "spec_version":"executions/1.0.0-beta.5",
            "error":{"stage":"admission","code":"protocol_not_allowed","message":"Pair disallowed.",
                     "attempt_id":null,"upstream_status":null}
        })))
    }));
    let (client, server) = server(app).await?;
    let headers = MessagesHeaders {
        version: Some("2023-06-01".into()),
        beta: vec!["test-beta".into()],
    };
    let result = client.put_execution("ex_1", &request, Some(&headers)).await;
    assert!(
        matches!(result, Err(Error::Service(failure)) if failure.status == 422
        && failure.body.as_ref().is_some_and(|body| body.error.stage == Stage::Admission && body.error.code == "protocol_not_allowed"))
    );
    server.abort();
    Ok(())
}

#[tokio::test]
async fn put_preserves_the_status_of_an_older_gateway_refusal() -> Test {
    let (client, server) = server(Router::new().route(
        LOCATION,
        put(|| async {
            (
                StatusCode::BAD_REQUEST,
                axum::Json(serde_json::json!({
                    "spec_version":"executions/1.0.0-beta.3",
                    "error":{"code":"invalid_request","message":"Unsupported version."}
                })),
            )
        }),
    ))
    .await?;
    let result = client
        .put_execution("ex_1", &submission(false)?, None)
        .await;
    assert!(
        matches!(result, Err(Error::Service(failure)) if failure.status == 400 && failure.body.is_none())
    );
    server.abort();
    Ok(())
}

#[tokio::test]
async fn partial_output_conversion_failure_preserves_upstream_success_and_private_bytes() -> Test {
    use serde_json::{Value, json};
    let diagnostic = json!({"stage":"response_conversion","code":"output_unrepresentable","message":"Unsupported output.","upstream_status":null,"attempt_id":"a1"});
    let partial = wire_event(
        "output",
        &json!({"data":{"choices":[{"delta":{"content":"partial"}}]}}),
    );
    let terminal = wire_event(
        "execution_error",
        &json!({"execution_id":"ex_1","terminal":true,"attempt_id":"a1","error":diagnostic}),
    );
    // SHA-256 of the original provider entity "abc". Its bytes can follow a failed presentation.
    let chunk = wire_event(
        "source_evidence",
        &json!({"execution_id":"ex_1","attempt_id":"a1","seq":0,"data_b64":"YWJj"}),
    );
    let mut receipt: Value = serde_json::from_str(RECEIPT)?;
    receipt["state"] = json!("failed");
    receipt["presentation"]["state"] = json!("failed");
    receipt["presentation"]["error"] = diagnostic;
    receipt["attempts"][0]["source_evidence"] = json!({"byte_count":3,"sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad","complete":true});
    let body = format!(
        "{partial}{terminal}{chunk}{}",
        wire_event("receipt", &receipt)
    );
    let (client, server) =
        server(Router::new().route(LOCATION, put(move || async move { created(body) }))).await?;
    let mut request = submission(true)?;
    request.source_evidence = true;
    let Submitted::Opened(mut events) = client.put_execution("ex_1", &request, None).await? else {
        return Err("expected created".into());
    };
    assert!(
        matches!(events.next().await,Some(Ok(Event::Output(partial))) if partial.terminal.is_none())
    );
    assert!(
        matches!(events.next().await,Some(Ok(Event::ExecutionError(error))) if error.error.stage==Stage::ResponseConversion)
    );
    assert!(matches!(events.next().await,Some(Ok(Event::SourceEvidence(c))) if c.seq==0));
    assert!(
        matches!(events.next().await,Some(Ok(Event::Receipt(facts))) if facts.presentation.as_ref().is_some_and(|p|p.state==PresentationState::Failed) && facts.attempts[0].outcome==bitrouter_ai::executions::Outcome::Succeeded)
    );
    assert!(events.next().await.is_none());
    server.abort();
    Ok(())
}

#[tokio::test]
async fn rejects_unsolicited_reordered_or_unbound_private_evidence() -> Test {
    use serde_json::{Value, json};
    let source = json!({"execution_id":"ex_1","attempt_id":"a1","seq":0,"data_b64":"YQ=="});
    for (opted_in, seq, id, attempt, digest) in [
        (false, 0, "ex_1", "a1", false),
        (true, 1, "ex_1", "a1", false),
        (true, 0, "another", "a1", false),
        (true, 0, "ex_1", "another", false),
        (true, 0, "ex_1", "a1", false),
        (true, 0, "ex_1", "a1", true),
    ] {
        let mut source = source.clone();
        source["seq"] = json!(seq);
        source["execution_id"] = json!(id);
        source["attempt_id"] = json!(attempt);
        let mut receipt: Value = serde_json::from_str(RECEIPT)?;
        if digest {
            receipt["attempts"][0]["source_evidence"] =
                json!({"byte_count":1,"sha256":"0".repeat(64),"complete":false});
        }
        let body = format!(
            "{}{SENTINEL}{}",
            wire_event("source_evidence", &source),
            wire_event("receipt", &receipt)
        );
        let (client, server) =
            server(Router::new().route(LOCATION, put(move || async move { created(body) })))
                .await?;
        let mut request = submission(true)?;
        request.source_evidence = opted_in;
        let Submitted::Opened(mut events) = client.put_execution("ex_1", &request, None).await?
        else {
            return Err("expected created".into());
        };
        let mut failed = false;
        while let Some(event) = events.next().await {
            if matches!(event, Err(Error::Client(_))) {
                failed = true;
                break;
            }
            assert!(
                !matches!(event, Ok(Event::Receipt(_))),
                "unverified receipt"
            );
            if !opted_in {
                assert!(!matches!(event, Ok(Event::SourceEvidence(_))));
            }
        }
        assert!(
            failed,
            "opted_in={opted_in}, seq={seq}, id={id}, attempt={attempt}, digest={digest}"
        );
        server.abort();
    }
    Ok(())
}

#[tokio::test]
async fn opted_in_attempt_requires_a_digest_even_for_an_empty_prefix() -> Test {
    use serde_json::{Value, json};
    let empty = json!({
        "byte_count": 0,
        "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        "complete": false
    });
    for digest in [Value::Null, empty] {
        let present = !digest.is_null();
        let mut receipt: Value = serde_json::from_str(RECEIPT)?;
        receipt["attempts"][0]["source_evidence"] = digest;
        let body = format!("{SENTINEL}{}", wire_event("receipt", &receipt));
        let (client, server) =
            server(Router::new().route(LOCATION, put(move || async move { created(body) })))
                .await?;
        let mut request = submission(true)?;
        request.source_evidence = true;
        let Submitted::Opened(mut events) = client.put_execution("ex_1", &request, None).await?
        else {
            return Err("expected created".into());
        };
        assert!(matches!(events.next().await, Some(Ok(Event::Output(_)))));
        let final_event = events.next().await;
        if present {
            assert!(matches!(final_event, Some(Ok(Event::Receipt(_)))));
        } else {
            assert!(matches!(final_event, Some(Err(Error::Client(_)))));
        }
        assert!(events.next().await.is_none());
        server.abort();
    }
    Ok(())
}

#[tokio::test]
async fn upstream_422_is_a_terminal_on_an_accepted_put_in_both_modes() -> Test {
    use serde_json::{Value, json};
    let diagnostic = json!({"stage":"upstream","code":"upstream_rejected","message":"Upstream rejected the request.","attempt_id":"a1","upstream_status":422});
    let failure = wire_event(
        "execution_error",
        &json!({"terminal":true,"execution_id":"ex_1","attempt_id":"a1","error":diagnostic}),
    );
    let mut receipt: Value = serde_json::from_str(RECEIPT)?;
    receipt["state"] = json!("failed");
    receipt["first_output_at"] = Value::Null;
    receipt["presentation"]["state"] = json!("failed");
    receipt["attempts"][0]["outcome"] = json!("failed");
    receipt["attempts"][0]["usage"] = Value::Null;
    receipt["attempts"][0]["upstream_error"] = diagnostic;
    let body = format!("{failure}{}", wire_event("receipt", &receipt));
    let (client, server) = server(Router::new().route(
        LOCATION,
        put(move || {
            let body = body.clone();
            async move { created(body) }
        }),
    ))
    .await?;
    for stream in [true, false] {
        let Submitted::Opened(mut events) = client
            .put_execution("ex_1", &submission(stream)?, None)
            .await?
        else {
            return Err("expected created".into());
        };
        assert!(
            matches!(events.next().await, Some(Ok(Event::ExecutionError(error))) if error.error.stage==Stage::Upstream && error.error.upstream_status==Some(422))
        );
        assert!(
            matches!(events.next().await, Some(Ok(Event::Receipt(facts))) if facts.state==bitrouter_ai::executions::Outcome::Failed)
        );
        assert!(events.next().await.is_none());
    }
    server.abort();
    Ok(())
}

#[tokio::test]
async fn mismatched_target_and_second_terminal_invalidate_the_stream() -> Test {
    use serde_json::{Value, json};
    let mut mismatched: Value = serde_json::from_str(RECEIPT)?;
    mismatched["attempts"][0]["deployment"] = json!("different");
    let other_id = wire_event(
        "execution_error",
        &json!({"terminal":true, "execution_id":"another", "attempt_id":null,
        "error":{"stage":"execution","code":"cancelled","message":"Cancelled.","attempt_id":null,"upstream_status":null}}),
    );
    for body in [
        format!("{SENTINEL}{}", wire_event("receipt", &mismatched)),
        format!("{SENTINEL}{SENTINEL}"),
        other_id,
    ] {
        let (client, server) =
            server(Router::new().route(LOCATION, put(move || async move { created(body) })))
                .await?;
        let Submitted::Opened(mut events) = client
            .put_execution("ex_1", &submission(true)?, None)
            .await?
        else {
            return Err("expected created".into());
        };
        let mut rejected = false;
        while let Some(event) = events.next().await {
            match event {
                Ok(Event::Output(_)) => {}
                Err(Error::Client(_)) => {
                    rejected = true;
                    break;
                }
                other => return Err(format!("unexpected event {other:?}").into()),
            }
        }
        assert!(rejected);
        server.abort();
    }
    Ok(())
}
