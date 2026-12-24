//! Exercise the installed tenant Executions route through real HTTP sockets.
use super::*;
use bitrouter_ai::executions::{State, Submission};
use bitrouter_sdk::gateway::{
    GatewayClient,
    executions::{Error as ExecutionError, Event, MessagesHeaders, Submitted},
};
use futures::StreamExt;

// These integration fixtures use the Unix-owned SQLite Control publication path.
#[cfg(unix)]
mod admission;
mod attribution;
mod cancel;
mod client_video;
#[cfg(unix)]
mod continuation;
#[cfg(unix)]
mod conversion;
mod delegated;
mod reasoning;
mod timing;
mod tools;
mod usage;

const TEST_ID: &str = "ex_named_receipt";
const PROTOCOL: &str = "chat_completions";
#[cfg(unix)]
const CRASH_DATABASE: &str = "BITROUTER_TEST_NAMED_CRASH_DATABASE";
#[cfg(unix)]
const CRASH_READY: &str = "bitrouter-named-crash-ready:";

struct ReleaseCommit(crate::tenancy::Service);
impl Drop for ReleaseCommit {
    fn drop(&mut self) {
        self.0.cleanup.release_gate();
    }
}

#[tokio::test]
async fn post_to_preflight_is_an_unsupported_method_on_an_ordinary_id() -> Result<()> {
    let h = Harness::new(PROTOCOL, StatusCode::OK, json!({})).await?;
    let bearer = h.credential.secret.as_deref().context("test bearer")?;
    let response = reqwest::Client::new()
        .post(format!("{}/v1beta/executions/preflight", h.base))
        .bearer_auth(bearer)
        .json(&json!({"spec_version":"executions/1.0.0-beta.5"}))
        .send()
        .await?;
    ensure!(response.status() == StatusCode::METHOD_NOT_ALLOWED);
    let client = GatewayClient::new(&h.base, Some(bearer))?;
    ensure!(
        matches!(client.get_execution("preflight").await, Err(ExecutionError::Service(e)) if e.status == 404)
    );
    ensure!(client.fence_execution("preflight").await?.state == State::Fenced);
    ensure!(h.calls.load(Ordering::SeqCst) == 0);
    h.fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn named_chat_writes_original_terminal_before_committed_receipt() -> Result<()> {
    for streamed in [false, true] {
        let content = if streamed {
            concat!(
                "event: message\nid: part-1\ndata: {\"id\":\"chatcmpl-native\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"model-a\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello\"},\"finish_reason\":null}],\"original_extension\":9007199254740993.0}\n\n",
                "data: {\"id\":\"chatcmpl-native\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"model-a\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "id:\ndata: {\"id\":\"chatcmpl-native\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"model-a\",\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"total_tokens\":18,\"prompt_tokens_details\":{\"cached_tokens\":3}}}\n\n",
                "id: terminal-1\ndata: [DONE]\n\n",
            ).to_owned()
        } else {
            let mut value = json_response(PROTOCOL, full_usage(PROTOCOL))?;
            value["original_extension"] = json!("native");
            serde_json::to_string(&value)?
        };
        let provider_gate = Arc::new(Semaphore::new(0));
        let mut h = Harness::with_reply(
            PROTOCOL,
            StatusCode::OK,
            content,
            streamed,
            Some(provider_gate.clone()),
        )
        .await?;
        let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
        let request: Submission = serde_json::from_value(json!({
            "spec_version": "executions/1.0.0-beta.5",
            "routing": {"policy":h.revision.revision_id},
            "input":{"protocol":PROTOCOL,"body":h.request}
        }))?;
        let Submitted::Opened(mut stream) = client.put_execution(TEST_ID, &request, None).await?
        else {
            anyhow::bail!("expected first named execution");
        };
        tokio::time::timeout(TIMEOUT, h.received.recv())
            .await?
            .context("provider request")?;
        let receipt_gate = h
            .fixture
            .service
            .cleanup
            .hold(crate::tenancy::transaction::Phase::Committing);
        let commit = ReleaseCommit(h.fixture.service.clone());
        provider_gate.add_permits(1);
        let mut exact = false;
        let mut metadata = Vec::new();
        loop {
            let Some(Ok(Event::Output(frame))) =
                tokio::time::timeout(TIMEOUT, stream.next()).await?
            else {
                anyhow::bail!("missing original output");
            };
            if let bitrouter_ai::executions::OutputData::Json(body) = &frame.data {
                exact |= body.as_json().contains(if streamed {
                    "9007199254740993.0"
                } else {
                    "original_extension"
                });
            }
            metadata.push((frame.event, frame.id));
            if frame.terminal.is_some() {
                break;
            }
        }
        ensure!(exact);
        if streamed {
            ensure!(
                metadata
                    == [
                        (Some("message".into()), Some("part-1".into())),
                        (None, None),
                        (None, Some(String::new())),
                        (None, Some("terminal-1".into())),
                    ]
            );
        }
        tokio::time::timeout(TIMEOUT, receipt_gate.entered.notified()).await?;
        drop(commit);
        let Some(Ok(Event::Receipt(receipt))) =
            tokio::time::timeout(TIMEOUT, stream.next()).await?
        else {
            anyhow::bail!("missing durable receipt");
        };
        let [attempt] = receipt.attempts.as_slice() else {
            anyhow::bail!("expected one actual attempt");
        };
        let deployment =
            bitrouter_ai::executions::deployment::Deployment::decode(&attempt.deployment)?;
        ensure!(deployment.route == h.route && deployment.configuration == h.revision.revision_id);
        ensure!(
            deployment.protocol
                == bitrouter_ai::tenancy::ordered::GenerationProtocol::ChatCompletions
                && deployment.ordinal == 0
        );
        let usage = receipt.attempts[0]
            .usage
            .as_ref()
            .context("provider usage")?;
        ensure!(usage.uncached_input_tokens == Some(8) && usage.cached_input_tokens == Some(3));
        ensure!(stream.next().await.is_none());
        ensure!(matches!(
            client.put_execution(TEST_ID, &request, None).await?,
            Submitted::Existing
        ));
        let queried = client.get_execution(TEST_ID).await?;
        ensure!(
            queried.state == State::Succeeded && queried.receipt.as_ref() == Some(receipt.as_ref())
        );
        let time = |value: Option<&str>| -> Result<_> {
            Ok(chrono::DateTime::parse_from_rfc3339(
                value.context("lifecycle timestamp")?,
            )?)
        };
        let first_output = time(queried.first_output_at.as_deref())?;
        ensure!(time(queried.accepted_at.as_deref())? <= first_output);
        ensure!(first_output <= time(queried.ended_at.as_deref())?);
        ensure!(client.fence_execution(TEST_ID).await? == queried);
        ensure!(client.fence_execution("preempted").await?.state == State::Fenced);
        let refused = client.put_execution("preempted", &request, None).await;
        ensure!(matches!(refused, Err(ExecutionError::Service(error)) if error.status == 409));
        ensure!(h.calls.load(Ordering::SeqCst) == 1);
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn named_responses_and_messages_preserve_native_output_and_receipts() -> Result<()> {
    for (protocol, terminator, uncached) in [
        ("responses", "response.completed", 8),
        ("messages", "message_stop", 13),
    ] {
        for (streaming, failed) in [(false, false), (true, false), (true, true), (false, true)] {
            if protocol == "messages" && failed && !streaming {
                continue;
            }
            let (body, terminator) = if failed {
                let (event, native) = if protocol == "messages" {
                    (
                        "error",
                        json!({"type":"error","error":{"type":"overloaded_error","message":"fixture error"}}),
                    )
                } else {
                    let mut native = json_response(protocol, Value::Null)?;
                    native["status"] = json!("failed");
                    native["output"] = json!([]);
                    native["error"] = json!({"code":"server_error","message":"fixture error"});
                    if streaming {
                        (
                            "response.failed",
                            json!({"type":"response.failed","response":native}),
                        )
                    } else {
                        ("response.failed", native)
                    }
                };
                let body = if streaming {
                    format!("event: {event}\nid: native-end\ndata: {native}\n\n")
                } else {
                    native.to_string()
                };
                (body, event)
            } else if streaming {
                let stream = provider_stream(protocol, full_usage(protocol))?;
                (
                    stream.replace(
                        &format!("event: {terminator}\n"),
                        &format!("event: {terminator}\nid: native-end\n"),
                    ),
                    terminator,
                )
            } else {
                (
                    serde_json::to_string(&json_response(protocol, full_usage(protocol))?)?,
                    terminator,
                )
            };
            let expected = if streaming {
                body.trim_end()
                    .split("\n\n")
                    .map(|frame| {
                        let field =
                            |prefix| frame.lines().find_map(|line| line.strip_prefix(prefix));
                        let data = field("data: ").context("fixture native frame data")?;
                        Ok((
                            field("event: ").map(str::to_owned),
                            field("id: ").map(str::to_owned),
                            serde_json::from_str::<Value>(data)?,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?
            } else {
                vec![(None, None, serde_json::from_str(&body)?)]
            };
            let h = Harness::with_reply(protocol, StatusCode::OK, body, streaming, None).await?;
            let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
            let submission: Submission = serde_json::from_value(json!({
                "spec_version": "executions/1.0.0-beta.5",
                "routing": {"policy":h.revision.revision_id},
                "input":{"protocol":protocol,"body":h.request}
            }))?;
            let headers = (protocol == "messages").then(|| MessagesHeaders {
                version: Some("2023-06-01".into()),
                beta: vec![
                    "interleaved-thinking-2025-05-14".into(),
                    "token-efficient-tools-2025-02-19".into(),
                ],
            });
            if let Some(headers) = &headers {
                let mut invalid = headers.clone();
                invalid.version = Some("2020-01-01".into());
                let result = client
                    .put_execution(TEST_ID, &submission, Some(&invalid))
                    .await;
                ensure!(
                    matches!(result, Err(ExecutionError::Service(error)) if error.status == 422)
                );
                ensure!(h.calls.load(Ordering::SeqCst) == 0);
            }
            let Submitted::Opened(mut stream) = client
                .put_execution(TEST_ID, &submission, headers.as_ref())
                .await?
            else {
                anyhow::bail!("expected first named {protocol} execution");
            };
            if failed {
                let Some(Ok(Event::ExecutionError(reason))) =
                    tokio::time::timeout(TIMEOUT, stream.next()).await?
                else {
                    anyhow::bail!("missing classified upstream failure on {protocol}");
                };
                ensure!(
                    reason.error.stage == bitrouter_ai::executions::conversion::Stage::Upstream
                );
                ensure!(reason.error.upstream_status == Some(200));
            }
            for (index, (event, id, expected_data)) in
                expected.iter().enumerate().filter(|_| !failed)
            {
                let Some(Ok(Event::Output(frame))) =
                    tokio::time::timeout(TIMEOUT, stream.next()).await?
                else {
                    anyhow::bail!("missing native {protocol} output {index}, failed={failed}");
                };
                let bitrouter_ai::executions::OutputData::Json(body) = frame.data else {
                    anyhow::bail!("expected native {protocol} JSON");
                };
                let data: Value = serde_json::from_str(body.as_json())?;
                let mut expected_data = expected_data.clone();
                if protocol == "responses" {
                    let response = if expected_data.get("response").is_some_and(Value::is_object) {
                        &mut expected_data["response"]
                    } else {
                        &mut expected_data
                    };
                    if response.get("id").is_some() {
                        response["id"] = bitrouter_ai::conversion::protocol::responses::encode_gateway_continuation_id(TEST_ID)?.into();
                    }
                }
                ensure!(&frame.event == event && &frame.id == id && data == expected_data);
                ensure!(frame.terminal.is_some() == (index + 1 == expected.len()));
                if streaming && frame.terminal.is_some() {
                    ensure!(frame.event.as_deref() == Some(terminator));
                }
            }
            let Some(Ok(Event::Receipt(receipt))) =
                tokio::time::timeout(TIMEOUT, stream.next()).await?
            else {
                anyhow::bail!("missing durable {protocol} receipt");
            };
            let view = client.get_execution(TEST_ID).await?;
            ensure!(view.receipt.as_ref() == Some(receipt.as_ref()));
            ensure!(receipt.attempts.len() == 1);
            if failed {
                ensure!(view.state == State::Failed);
            } else {
                ensure!(view.state == State::Succeeded);
                let usage = receipt.attempts[0]
                    .usage
                    .as_ref()
                    .context("provider usage")?;
                ensure!(usage.uncached_input_tokens == Some(uncached));
                ensure!(usage.cached_input_tokens == Some(3) && usage.output_tokens == Some(7));
            }
            ensure!(
                tokio::time::timeout(TIMEOUT, stream.next())
                    .await?
                    .is_none()
            );
            if let Some(mut changed) = headers {
                {
                    let received = h.received_messages_headers.lock().await;
                    let beta = received
                        .get_all("anthropic-beta")
                        .iter()
                        .map(|header| header.to_str())
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    ensure!(
                        received
                            .get("anthropic-version")
                            .is_some_and(|header| header == "2023-06-01")
                    );
                    ensure!(
                        beta == [
                            "interleaved-thinking-2025-05-14",
                            "token-efficient-tools-2025-02-19"
                        ]
                    );
                }
                changed.beta.reverse();
                let result = client
                    .put_execution(TEST_ID, &submission, Some(&changed))
                    .await;
                ensure!(matches!(result, Err(ExecutionError::Service(error))
                    if error.status == 409 && error.body.as_ref().is_some_and(|body| body.error.code == "id_conflict")));
            }
            ensure!(h.calls.load(Ordering::SeqCst) == 1);
            h.fixture.service.shutdown().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn named_retired_id_refuses_late_submission_and_all_reads() -> Result<()> {
    use sea_orm::{ConnectionTrait as _, DatabaseBackend, Statement};

    let h = Harness::new(PROTOCOL, StatusCode::OK, json!({})).await?;
    // Model the persisted tombstone left by a retention policy. No receipt or
    // request payload remains for this ID.
    let fixture = &h.fixture;
    let inserted = fixture.db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "INSERT INTO tenancy_named_executions (installation_id, tenant_id, principal_id, caller_id, state) VALUES (?, ?, ?, ?, 2)",
        [
            fixture.installation.as_str().into(),
            fixture.tenant.as_str().into(),
            fixture.principal.as_str().into(),
            TEST_ID.into(),
        ],
    )).await?;
    ensure!(inserted.rows_affected() == 1);
    let client = Harness::client(false)?;
    let bearer = h.credential.secret.as_deref().context("test bearer")?;
    let resource = format!("{}/v1beta/executions/{TEST_ID}", h.base);
    let submit = json!({
        "spec_version": "executions/1.0.0-beta.5",
        "routing": {"policy": h.revision.revision_id},
        "input": {"protocol": PROTOCOL, "body": h.request}
    });
    let fence = json!({"spec_version": "executions/1.0.0-beta.5"});
    let removed = client
        .get(format!("{resource}/lifecycle"))
        .bearer_auth(bearer)
        .send()
        .await?;
    ensure!(removed.status() == StatusCode::NOT_FOUND);
    let selector = client
        .get(&resource)
        .query(&[("spec_version", "executions/1.0.0-beta.1")])
        .bearer_auth(bearer)
        .send()
        .await?;
    ensure!(selector.status() == StatusCode::BAD_REQUEST);
    for request in [
        client
            .put(&resource)
            .header("accept", "text/event-stream")
            .json(&submit),
        client.get(&resource),
        client.put(format!("{resource}/fence")).json(&fence),
        client.put(format!("{resource}/cancel")).json(&fence),
    ] {
        let response = request.bearer_auth(bearer).send().await?;
        ensure!(response.status() == StatusCode::GONE);
        let error: bitrouter_ai::executions::ApiError = response.json().await?;
        ensure!(error.error.code == "execution_retired");
    }
    ensure!(h.calls.load(Ordering::SeqCst) == 0);
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn named_lost_admission_response_keeps_a_queryable_cancellation() -> Result<()> {
    use tower::ServiceExt as _;

    let h = Harness::new(PROTOCOL, StatusCode::OK, json!({})).await?;
    let service = &h.fixture.service;
    let route = crate::tenancy::http::inference_router(Router::new(), service.clone());
    let secret = h.credential.secret.as_deref().context("test bearer")?;
    let request = axum::http::Request::put(format!("/v1beta/executions/{TEST_ID}"))
        .header("authorization", format!("Bearer {secret}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(serde_json::to_vec(&json!({
            "spec_version": "executions/1.0.0-beta.5",
            "routing": {"policy":h.revision.revision_id},
            "input":{"protocol":PROTOCOL,"body":h.request}
        }))?))?;
    let gate = service
        .cleanup
        .hold(crate::tenancy::transaction::Phase::Committing);
    let commit = ReleaseCommit(service.clone());
    let response = tokio::spawn(route.oneshot(request));
    tokio::time::timeout(TIMEOUT, gate.entered.notified()).await?;
    response.abort();
    ensure!(response.await.is_err_and(|error| error.is_cancelled()));
    drop(commit);

    let client = GatewayClient::new(&h.base, Some(secret))?;
    let lifecycle = tokio::time::timeout(TIMEOUT, async {
        loop {
            match client.get_execution(TEST_ID).await {
                Ok(facts) if facts.state != State::Accepted => return Ok(facts),
                Ok(_) => {}
                Err(ExecutionError::Service(error)) if error.status == 404 => {}
                Err(error) => return Err(error),
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await??;
    ensure!(lifecycle.state == State::Cancelled);
    let receipt = lifecycle.receipt.as_ref().context("durable receipt")?;
    ensure!(receipt.attempts.is_empty() && lifecycle.first_output_at.is_none());
    let accepted = lifecycle
        .accepted_at
        .as_deref()
        .context("acceptance time")?;
    let ended = lifecycle.ended_at.as_deref().context("terminal time")?;
    ensure!(
        chrono::DateTime::parse_from_rfc3339(accepted)?
            <= chrono::DateTime::parse_from_rfc3339(ended)?
    );
    ensure!(client.fence_execution(TEST_ID).await? == lifecycle);
    ensure!(h.calls.load(Ordering::SeqCst) == 0);
    service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn named_receipt_write_failure_closes_sse_with_native_output_already_delivered() -> Result<()>
{
    use sea_orm::ConnectionTrait as _;

    let h = Harness::new(
        PROTOCOL,
        StatusCode::OK,
        json_response(PROTOCOL, full_usage(PROTOCOL))?,
    )
    .await?;
    h.fixture
        .db
        .execute_unprepared(
            "CREATE TRIGGER named_receipt_refusal BEFORE INSERT ON tenancy_execution_receipts \
         BEGIN SELECT RAISE(ABORT, 'named receipt fixture refusal'); END",
        )
        .await?;
    let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
    let request = serde_json::from_value(json!({
        "spec_version": "executions/1.0.0-beta.5",
        "routing": {"policy":h.revision.revision_id},
        "input":{"protocol":PROTOCOL,"body":h.request}
    }))?;
    let Submitted::Opened(mut stream) = client.put_execution(TEST_ID, &request, None).await? else {
        anyhow::bail!("expected first named execution");
    };
    ensure!(matches!(
        tokio::time::timeout(TIMEOUT, stream.next()).await.context("waiting for native output")?,
        Some(Ok(Event::Output(output))) if output.terminal.is_some()
    ));
    ensure!(matches!(
        tokio::time::timeout(TIMEOUT, stream.next())
            .await
            .context("waiting for premature EOF")?,
        Some(Err(_))
    ));
    ensure!(
        tokio::time::timeout(TIMEOUT, stream.next())
            .await
            .context("waiting for the closed stream")?
            .is_none()
    );
    h.fixture
        .db
        .execute_unprepared("DROP TRIGGER named_receipt_refusal")
        .await?;
    h.fixture.service.shutdown().await?;
    ensure!(h.calls.load(Ordering::SeqCst) == 1);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "invoked only by the named execution crash test"]
async fn named_crash_child() -> Result<()> {
    use std::io::Write as _;

    let path = std::env::var_os(CRASH_DATABASE).context("isolated named database")?;
    let gate = Arc::new(Semaphore::new(0));
    let mut h = Harness::with_observed_storage(
        PROTOCOL,
        StatusCode::OK,
        serde_json::to_string(&json_response(PROTOCOL, full_usage(PROTOCOL))?)?,
        false,
        Some(gate.clone()),
        false,
        (Default::default(), Some(std::path::Path::new(&path))),
    )
    .await?;
    let request = json!({
        "spec_version":"executions/1.0.0-beta.5",
        "routing":{"policy":h.revision.revision_id},
        "input":{"protocol":PROTOCOL,"body":h.request}
    });
    let secret = h.credential.secret.as_deref().context("test bearer")?;
    let client = GatewayClient::new(&h.base, Some(secret))?;
    let Submitted::Opened(stream) = client
        .put_execution(TEST_ID, &serde_json::from_value(request.clone())?, None)
        .await?
    else {
        anyhow::bail!("missing original execution");
    };
    tokio::time::timeout(TIMEOUT, h.received.recv())
        .await?
        .context("original upstream send")?;
    ensure!(h.calls.load(Ordering::SeqCst) == 1);
    println!(
        "\n{CRASH_READY}{}",
        json!({
            "installation":h.fixture.installation,
            "wrapping_key":h.fixture.wrapping_key,
            "bearer":secret,
            "request":request,
        })
    );
    std::io::stdout().flush()?;
    // Keep the provider request blocked until the parent terminates the process.
    let _held = (h, stream, gate);
    std::future::pending::<Result<()>>().await
}

#[cfg(unix)]
#[tokio::test]
async fn named_execution_recovers_unknown_after_an_upstream_send_and_process_exit() -> Result<()> {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    let directory = tempfile::tempdir()?;
    let file = directory.path().join("named.sqlite");
    let mut child = tokio::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "tenancy::tests::execution::receipts::named::named_crash_child",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CRASH_DATABASE, &file)
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let stdout = child.stdout.take().context("child stdout")?;
    let mut lines = BufReader::new(stdout.take(16_384)).lines();
    let proof: Value = tokio::time::timeout(TIMEOUT, async {
        while let Some(line) = lines.next_line().await? {
            if let Some(proof) = line.strip_prefix(CRASH_READY) {
                return Ok::<_, anyhow::Error>(serde_json::from_str(proof)?);
            }
        }
        anyhow::bail!("original process exited before sending to the provider")
    })
    .await??;
    child.kill().await?;
    let url = format!("sqlite://{}", file.display());
    let (db, lease, claim) = crate::db::connect_owned_tenancy(&url).await?.claim()?;
    let initial = crate::tenancy::store::load(&db, chrono::Utc::now()).await?;
    let resources = crate::tenancy::resources::Resources::with_key(
        serde_json::from_value(proof["installation"].clone())?,
        serde_json::from_value(proof["wrapping_key"].clone())?,
    )?;
    let service = crate::tenancy::Service::start_resources_with_continuations(
        db,
        Some(lease),
        initial,
        Arc::new(resources),
        crate::tenancy::Provisioning {
            import: None,
            continuations: &crate::config::ContinuationConfig::default(),
            claim: Some(claim),
            receipt_observer: Default::default(),
            config: &crate::config::tenancy::TenancyConfig::default(),
        },
        None,
    )
    .await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let router = crate::tenancy::http::inference_router(Router::new(), service.clone());
    let server =
        AbortOnDropHandle::new(tokio::spawn(
            async move { axum::serve(listener, router).await },
        ));
    let bearer = proof["bearer"].as_str().context("test bearer")?;
    let client = GatewayClient::new(&base, Some(bearer))?;
    let request: Submission = serde_json::from_value(proof["request"].clone())?;
    let original = client.get_execution(TEST_ID).await?;
    ensure!(original.state == State::Unknown);
    let receipt = original.receipt.as_ref().context("persisted uncertainty")?;
    ensure!(receipt.revision == 1 && receipt.attempts.len() == 1);
    let [attempt] = receipt.attempts.as_slice() else {
        anyhow::bail!("original possible send missing");
    };
    ensure!(
        attempt.outcome == bitrouter_ai::executions::Outcome::Unknown && attempt.usage.is_none()
    );
    let deployment = bitrouter_ai::executions::deployment::Deployment::decode(&attempt.deployment)?;
    ensure!(
        deployment.configuration.as_str()
            == proof["request"]["routing"]["policy"]
                .as_str()
                .context("submitted revision")?
    );
    ensure!(
        deployment.protocol == bitrouter_ai::tenancy::ordered::GenerationProtocol::ChatCompletions
            && deployment.ordinal == 0
    );
    ensure!(client.fence_execution(TEST_ID).await? == original);
    ensure!(matches!(
        client.put_execution(TEST_ID, &request, None).await?,
        Submitted::Existing
    ));
    ensure!(client.get_execution(TEST_ID).await? == original);
    drop(server);
    service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn named_responses_replay_commits_only_opted_in_original_data() -> Result<()> {
    use sha2::{Digest, Sha256};
    let body = provider_stream("responses", full_usage("responses"))?.replace("\":", "\": ");
    let expected = body
        .lines()
        .filter_map(|s| s.strip_prefix("data: "))
        .map(|line| format!("{line}\n"))
        .collect::<String>();
    let h = Harness::with_reply("responses", StatusCode::OK, body, true, None).await?;
    let bearer = h.credential.secret.as_deref().context("test bearer")?;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let submission = json!({
        "spec_version":"executions/1.0.0-beta.5",
        "routing":{"policy":h.revision.revision_id},
        "input":{"protocol":"responses","body":h.request}
    });
    for (id, retain) in [("ex_log", true), ("ex_default", false)] {
        let url = format!("{}/v1beta/executions/{id}", h.base);
        let put = || {
            http.put(&url)
                .header("accept", "text/event-stream")
                .bearer_auth(bearer)
                .json(&submission)
        };
        let retained = || put().header("bitrouter-retain-output", "responses-ndjson-v1");
        let response = if retain { retained() } else { put() }.send().await?;
        ensure!(
            response.status() == StatusCode::CREATED,
            "submission failed: {}",
            response.status()
        );
        response.bytes().await?;
        let result = format!("{url}/output");
        let get = http.get(&result).bearer_auth(bearer).send().await?;
        if !retain {
            ensure!(get.status() == StatusCode::NOT_FOUND);
            continue;
        }
        let hash = hex::encode(Sha256::digest(expected.as_bytes()));
        ensure!(
            get.status() == StatusCode::OK
                && get
                    .headers()
                    .get("bitrouter-output-sha256")
                    .is_some_and(|v| v == hash.as_str())
        );
        ensure!(get.bytes().await? == expected.as_bytes());
        ensure!(
            http.head(&result)
                .bearer_auth(bearer)
                .send()
                .await?
                .headers()
                .get("bitrouter-output-sha256")
                .is_some_and(|v| v == hash.as_str())
        );
        ensure!(!http.get(&result).send().await?.status().is_success());
        ensure!(put().send().await?.status() == StatusCode::CONFLICT);
        ensure!(retained().send().await?.status() == StatusCode::SEE_OTHER);
        // Corruption must never return a body. Expiry leaves only the hash readable.
        use sea_orm::ConnectionTrait;
        h.fixture
            .db
            .execute_unprepared("UPDATE tenancy_execution_outputs SET events='corrupt'")
            .await?;
        ensure!(
            http.get(&result).bearer_auth(bearer).send().await?.status()
                == StatusCode::SERVICE_UNAVAILABLE
        );
        h.fixture
            .db
            .execute_unprepared("UPDATE tenancy_execution_outputs SET expires_ms=0")
            .await?;
        ensure!(http.get(&result).bearer_auth(bearer).send().await?.status() == StatusCode::GONE);
        ensure!(
            http.head(&result)
                .bearer_auth(bearer)
                .send()
                .await?
                .headers()
                .get("bitrouter-output-sha256")
                .is_some_and(|v| v == hash.as_str())
        );
    }
    ensure!(h.calls.load(Ordering::SeqCst) == 2);
    h.fixture.service.shutdown().await?;
    Ok(())
}
