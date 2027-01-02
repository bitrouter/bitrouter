use std::collections::BTreeMap;
use std::sync::Mutex;

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, header};
use axum::{Extension, Router};
use bitrouter_ai::types::{FinishReason, Prompt, StreamPart, Usage};
use sea_orm::DatabaseConnection;
use tower::ServiceExt;

use super::super::tests::{build_router, test_state_with_executor};
use super::*;
use crate::continuation::ContinuationKey;
use crate::gateway::error::Result as GatewayResult;
use crate::gateway::pipeline::context::PipelineContext;
use crate::gateway::pipeline::executor::{Executor, MockExecutor, MockResponse, StreamPartStream};
use crate::gateway::pipeline::types::{ExecutionResult, RoutingTarget};

const BETA_HEADER: &str = "anthropic-beta";

async fn database() -> Result<DatabaseConnection> {
    let db = crate::db::connect("sqlite::memory:").await?;
    crate::db::run_migrations(&db).await?;
    Ok(db)
}

fn service(db: &DatabaseConnection, local: bool) -> Result<Arc<Service>> {
    let key = ContinuationKey::from_bytes(rand::random())?;
    Ok(Service::new(
        db.clone(),
        ContinuationKeySource::fixed(key),
        local,
    ))
}

/// The error that a client gets for `body`.
async fn refusal(service: &Service, headers: &HeaderMap, body: Value) -> Result<(u16, Value)> {
    let refusal = service.prepare(headers, body).await.err();
    let response = refusal.context("accepted")?.into_response();
    let status = response.status().as_u16();
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 64 * 1024).await?)?;
    Ok((status, body["error"].clone()))
}

fn reply(id: &str, content: Value, stop_reason: &str) -> Value {
    json!({"id": id, "type": "message", "role": "assistant", "content": content, "stop_reason": stop_reason})
}

fn text(text: &str) -> Value {
    json!([{"type": "text", "text": text}])
}

fn turn(thread: Value, messages: Value) -> Value {
    json!({"model": "gpt-5.5", "max_tokens": 16, "thread": thread, "messages": messages})
}

fn after(id: &str) -> Value {
    json!({"type": "continue", "previous_message_id": id})
}

#[tokio::test]
async fn a_continued_request_becomes_the_whole_conversation() -> Result<()> {
    let db = database().await?;
    let service = service(&db, true)?;
    let headers = HeaderMap::new();
    let marker = json!({"type": "ephemeral"});
    let tool =
        json!({"name": "lookup", "input_schema": {"type": "object"}, "cache_control": marker});
    let mut first = turn(
        json!({"type": "create"}),
        json!([{"role": "user", "content": [{"type": "text", "text": "find it", "cache_control": marker}]}]),
    );
    first["system"] = json!("Be brief.");
    first["tools"] = json!([tool]);
    first["temperature"] = json!(0.5);

    let (sent, recorder) = service
        .prepare(&headers, first.clone())
        .await
        .map_err(|_| anyhow::anyhow!("create was refused"))?;
    let mut unthreaded = first.clone();
    unthreaded
        .as_object_mut()
        .context("object")?
        .remove("thread");
    ensure!(sent == unthreaded);
    // An input named like the marker is data of the tool, not a marker.
    let call = json!([{"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {"cache_control": "kept"}}]);
    recorder
        .save(&reply("msg_1", call.clone(), "tool_use"))
        .await;

    let result = |marked: bool| {
        let mut result = json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": [{"type": "text", "text": "found"}]},
        ]});
        if marked {
            result["content"][0]["cache_control"] = marker.clone();
            result["content"][0]["content"][0]["cache_control"] = marker.clone();
        }
        result
    };
    let (sent, recorder) = service
        .prepare(&headers, turn(after("msg_1"), json!([result(true)])))
        .await
        .map_err(|_| anyhow::anyhow!("continue was refused"))?;
    let question = json!({"role": "user", "content": text("find it")});
    let called = json!({"role": "assistant", "content": call});
    ensure!(
        sent == json!({
            "model": "gpt-5.5", "max_tokens": 16, "system": "Be brief.", "tools": [tool],
            "messages": [question, called, result(true)],
        }),
        "{sent}"
    );
    // A paused reply is resumed without new messages, and an empty one is not
    // repeated: the Messages API refuses an empty message.
    recorder
        .save(&reply("msg_2", text("wait"), "pause_turn"))
        .await;
    let (_, recorder) = service
        .prepare(&headers, turn(after("msg_2"), json!([])))
        .await
        .map_err(|_| anyhow::anyhow!("resume was refused"))?;
    recorder.save(&reply("msg_3", json!([]), "end_turn")).await;
    let thanks = json!({"role": "user", "content": "thanks"});
    let (sent, _) = service
        .prepare(&headers, turn(after("msg_3"), json!([thanks])))
        .await
        .map_err(|_| anyhow::anyhow!("third turn was refused"))?;
    let paused = json!({"role": "assistant", "content": text("wait")});
    ensure!(
        sent["messages"] == json!([question, called, result(false), paused, thanks]),
        "{sent}"
    );
    Ok(())
}

#[tokio::test]
async fn refusals_use_the_public_errors() -> Result<()> {
    let db = database().await?;
    let service = service(&db, true)?;
    let headers = HeaderMap::new();
    let hi = json!([{"role": "user", "content": "hi"}]);
    let (_, recorder) = service
        .prepare(&headers, turn(json!({"type": "create"}), hi.clone()))
        .await
        .map_err(|_| anyhow::anyhow!("create was refused"))?;
    recorder
        .save(&reply("msg_1", text("hello"), "end_turn"))
        .await;
    // Nothing can follow a refusal or a tool call that was cut off.
    recorder
        .save(&reply("msg_refused", text("no"), "refusal"))
        .await;
    let call = json!([{"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {}}]);
    recorder.save(&reply("msg_cut", call, "max_tokens")).await;

    for id in ["msg_unknown", "msg_refused", "msg_cut"] {
        let (status, error) = refusal(&service, &headers, turn(after(id), hi.clone())).await?;
        ensure!(
            status == 404 && error["type"] == "not_found_error",
            "{id}: {error}"
        );
        ensure!(
            error["details"] == json!({"error_code": "thread_not_found"}),
            "{id}: {error}"
        );
    }

    let mut with_system = turn(after("msg_1"), hi.clone());
    with_system["system"] = Value::Null;
    let mut with_tools = turn(after("msg_1"), hi.clone());
    with_tools["tools"] = json!([]);
    for body in [
        with_system,
        with_tools,
        turn(
            after("msg_1"),
            json!([{"role": "assistant", "content": "hello"}]),
        ),
        turn(after("msg_1"), json!("hi")),
        turn(json!("create"), hi.clone()),
        turn(json!({"type": "fork"}), hi.clone()),
        turn(json!({"type": "continue"}), hi.clone()),
    ] {
        let (status, error) = refusal(&service, &headers, body.clone()).await?;
        ensure!(
            status == 400 && error["type"] == "invalid_request_error",
            "{body}: {error}"
        );
        ensure!(error.get("details").is_none(), "{body}: {error}");
    }

    let mut resumed = turn(json!({"type": "create"}), hi);
    resumed["resumption"] = json!({"token": "opaque"});
    let (status, error) = refusal(&service, &headers, resumed).await?;
    ensure!(status == 400);
    ensure!(
        error["details"]
            == json!({"error_code": "thread_unsupported_request", "unsupported": ["resumption"]})
    );
    Ok(())
}

#[tokio::test]
async fn a_thread_belongs_to_the_user_of_the_key() -> Result<()> {
    use crate::auth::{db as users, keys};
    let db = database().await?;
    let service = service(&db, false)?;
    let mut credentials = BTreeMap::new();
    for (key_id, user) in [("a1", "alice"), ("a2", "alice"), ("b1", "bob")] {
        let key = keys::generate();
        users::upsert_user(&db, user).await?;
        users::insert_api_key(
            &db,
            &users::NewApiKey {
                id: key_id.into(),
                key_hash: key.hash,
                user_id: user.into(),
                spend_limit_micro_usd: None,
                rpm_limit: None,
                policy_id: None,
            },
        )
        .await?;
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", key.secret.parse()?);
        credentials.insert(key_id, headers);
    }
    let hi = json!([{"role": "user", "content": "hi"}]);
    let (_, recorder) = service
        .prepare(
            &credentials["a1"],
            turn(json!({"type": "create"}), hi.clone()),
        )
        .await
        .map_err(|_| anyhow::anyhow!("create was refused"))?;
    recorder
        .save(&reply("msg_1", text("hello"), "end_turn"))
        .await;

    let next = turn(after("msg_1"), hi);
    ensure!(
        service
            .prepare(&credentials["a2"], next.clone())
            .await
            .is_ok()
    );
    ensure!(refusal(&service, &credentials["b1"], next.clone()).await?.0 == 404);
    let (status, error) = refusal(&service, &HeaderMap::new(), next).await?;
    ensure!(
        status == 401 && error["type"] == "authentication_error",
        "{error}"
    );
    Ok(())
}

/// A prompt with its beta header values.
type Call = (Prompt, Vec<String>);

/// Records what reaches the upstream.
struct Upstream {
    seen: Arc<Mutex<Vec<Call>>>,
    replies: MockExecutor,
}

impl Upstream {
    fn record(&self, prompt: &Prompt, ctx: &PipelineContext) -> GatewayResult<()> {
        let betas = ctx
            .headers()
            .get_all(BETA_HEADER)
            .iter()
            .filter_map(|value| value.to_str().ok().map(ToOwned::to_owned))
            .collect();
        self.seen
            .lock()
            .map_err(|_| BitrouterError::internal("poisoned"))?
            .push((prompt.clone(), betas));
        Ok(())
    }
}

#[async_trait]
impl Executor for Upstream {
    async fn execute(
        &self,
        target: &RoutingTarget,
        prompt: &Prompt,
        ctx: &PipelineContext,
    ) -> GatewayResult<ExecutionResult> {
        self.record(prompt, ctx)?;
        self.replies.execute(target, prompt, ctx).await
    }

    async fn execute_stream(
        &self,
        target: &RoutingTarget,
        prompt: &Prompt,
        ctx: &PipelineContext,
    ) -> GatewayResult<StreamPartStream> {
        self.record(prompt, ctx)?;
        self.replies.execute_stream(target, prompt, ctx).await
    }
}

async fn post(app: &Router, body: &Value) -> Result<(u16, String)> {
    let request = Request::post("/v1/messages")
        .header(header::CONTENT_TYPE, "application/json")
        .header(BETA_HEADER, format!("{BETA}, other-beta"))
        .body(Body::from(body.to_string()))?;
    let response = app.clone().oneshot(request).await?;
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), 64 * 1024).await?;
    Ok((status, String::from_utf8(body.to_vec())?))
}

fn streamed(parts: &[&str], complete: bool) -> MockResponse {
    let mut stream: Vec<_> = parts
        .iter()
        .map(|part| StreamPart::TextDelta {
            text: (*part).into(),
        })
        .collect();
    if complete {
        stream.push(StreamPart::Usage {
            usage: Usage {
                prompt_tokens: 1,
                completion_tokens: 1,
                ..Default::default()
            },
        });
        stream.push(StreamPart::Finish {
            reason: FinishReason::Stop,
        });
    }
    MockResponse::Stream(stream)
}

fn message_id(events: &str) -> Result<String> {
    events
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .find_map(|event| event["message"]["id"].as_str().map(ToOwned::to_owned))
        .context("no message_start")
}

#[tokio::test]
async fn streamed_replies_continue_and_incomplete_ones_do_not() -> Result<()> {
    let db = database().await?;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let upstream = Upstream {
        seen: seen.clone(),
        replies: MockExecutor::new(vec![
            streamed(&["first ", "answer"], true),
            streamed(&["second answer"], true),
            streamed(&["cut"], false),
        ]),
    };
    let app = build_router(test_state_with_executor(Arc::new(upstream)))
        .layer(Extension(service(&db, true)?));
    let stream = |thread: Value, content: &str| {
        let mut body = turn(thread, json!([{"role": "user", "content": content}]));
        body["stream"] = json!(true);
        body
    };

    let (status, first) = post(&app, &stream(json!({"type": "create"}), "question one")).await?;
    ensure!(status == 200 && first.contains("message_stop"), "{first}");
    let (status, second) = post(&app, &stream(after(&message_id(&first)?), "question two")).await?;
    ensure!(status == 200 && second.contains("message_stop"), "{second}");
    let (_, cut) = post(
        &app,
        &stream(after(&message_id(&second)?), "question three"),
    )
    .await?;
    ensure!(!cut.contains("message_stop"), "{cut}");
    let (status, lost) = post(&app, &stream(after(&message_id(&cut)?), "question four")).await?;
    ensure!(status == 404 && lost.contains("thread_not_found"), "{lost}");

    let seen = seen.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
    ensure!(seen.len() == 3);
    let conversation = format!("{:?}", seen[2].0.messages);
    let mut rest = conversation.as_str();
    for part in [
        "question one",
        "first answer",
        "question two",
        "second answer",
        "question three",
    ] {
        rest = rest.split_once(part).context(part)?.1;
    }
    // Upstreams are not asked for the beta that the gateway implements itself.
    for (_, betas) in seen.iter() {
        ensure!(betas.as_slice() == ["other-beta"], "{betas:?}");
    }
    Ok(())
}

#[test]
fn a_stream_is_assembled_like_the_official_sdk_does() -> Result<()> {
    let delta = |index: u64, delta: Value| json!({"type": "content_block_delta", "index": index, "delta": delta});
    let start = |index: u64, block: Value| json!({"type": "content_block_start", "index": index, "content_block": block});
    let stop = |index: u64| json!({"type": "content_block_stop", "index": index});
    let events = [
        json!({"type": "message_start", "message": {"id": "msg_1", "role": "assistant", "content": [], "stop_reason": null}}),
        json!({"type": "ping"}),
        start(
            0,
            json!({"type": "thinking", "thinking": "", "signature": ""}),
        ),
        delta(0, json!({"type": "thinking_delta", "thinking": "let me "})),
        delta(0, json!({"type": "thinking_delta", "thinking": "see"})),
        delta(0, json!({"type": "signature_delta", "signature": "signed"})),
        stop(0),
        start(1, json!({"type": "text", "text": "", "citations": null})),
        delta(1, json!({"type": "text_delta", "text": "cited"})),
        delta(
            1,
            json!({"type": "citations_delta", "citation": {"cited_text": "a"}}),
        ),
        delta(
            1,
            json!({"type": "citations_delta", "citation": {"cited_text": "b"}}),
        ),
        stop(1),
        start(2, json!({"type": "compaction", "content": null})),
        delta(
            2,
            json!({"type": "compaction_delta", "content": "summary", "encrypted_content": "sealed"}),
        ),
        stop(2),
        start(
            3,
            json!({"type": "tool_use", "id": "toolu_1", "name": "now", "input": {}}),
        ),
        stop(3),
        start(
            4,
            json!({"type": "tool_use", "id": "toolu_2", "name": "lookup", "input": {}}),
        ),
        delta(
            4,
            json!({"type": "input_json_delta", "partial_json": "{\"name\":"}),
        ),
        delta(
            4,
            json!({"type": "input_json_delta", "partial_json": "\"marker\"}"}),
        ),
        stop(4),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 1}}),
    ];
    let mut reply = StreamedReply::default();
    for event in &events {
        ensure!(reply.apply(&event.to_string()) == Some(false), "{event}");
    }
    ensure!(reply.apply(r#"{"type":"message_stop"}"#) == Some(true));
    ensure!(
        reply.message
            == json!({"id": "msg_1", "role": "assistant", "stop_reason": "tool_use", "content": [
                {"type": "thinking", "thinking": "let me see", "signature": "signed"},
                {"type": "text", "text": "cited", "citations": [{"cited_text": "a"}, {"cited_text": "b"}]},
                {"type": "compaction", "content": "summary", "encrypted_content": "sealed"},
                {"type": "tool_use", "id": "toolu_1", "name": "now", "input": {}},
                {"type": "tool_use", "id": "toolu_2", "name": "lookup", "input": {"name": "marker"}},
            ]}),
        "{}",
        reply.message
    );
    // Storing part of a reply would change the conversation without a sign.
    for unknown in [
        delta(4, json!({"type": "future_delta"})),
        delta(9, json!({"type": "text_delta", "text": "x"})),
        delta(3, json!({"type": "input_json_delta"})),
    ] {
        ensure!(reply.apply(&unknown.to_string()).is_none(), "{unknown}");
    }
    Ok(())
}
