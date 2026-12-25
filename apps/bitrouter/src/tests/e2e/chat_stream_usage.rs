//! Exercise the HTTP renderer and real metering recorder with a deterministic upstream.
use super::{
    AppState, Mock, MockServer, ResponseTemplate, TestServer, Value, build_router, config, json,
    method, mock_streaming_chat_completions_upstream, path, requests,
};
use anyhow::Context;
use sea_orm::EntityTrait;

async fn gateway(
    upstream: &MockServer,
    policy: &str,
    protocol: &str,
    supports_options: bool,
    continuous: bool,
) -> anyhow::Result<(TestServer, crate::assemble::Assembled)> {
    let cfg = config::parse(&format!(
        r#"
inherit_defaults: false
server:
  skip_auth: true
  chat_stream_usage: {{{policy}}}
database:
  url: "sqlite::memory:"
providers:
  mock:
    api_base: {}
    api_key: test-key
    api_protocol:
      - "*": {protocol}
    models:
      - id: test-model
        compatibility:
          chat_completions:
            supports_stream_options: {supports_options}
            continuous_usage_stats: {continuous}
        pricing:
          input_micro_usd_per_token: 2.0
          output_micro_usd_per_token: 10.0
"#,
        upstream.uri()
    ))?;
    let assembled = crate::assemble::build_app(&cfg).await?;
    let server = TestServer::new(build_router(AppState {
        language_model: assembled
            .app
            .language_model()
            .context("missing pipeline")?
            .clone(),
        mcp: assembled.app.mcp().cloned(),
        skip_auth: assembled.app.skip_auth(),
        metrics_renderer: assembled.app.metrics_renderer().cloned(),
        prompt_transforms: assembled.app.prompt_transforms().to_vec(),
    }));
    Ok((server, assembled))
}

async fn chat(server: &TestServer, options: Option<Value>) -> anyhow::Result<Vec<Value>> {
    let mut body = json!({
        "model": "test-model", "stream": true,
        "messages": [{"role": "user", "content": "hello"}]
    });
    if let Some(options) = options {
        body["stream_options"] = options;
    }
    let response = server.post("/v1/chat/completions").json(&body).await;
    response.assert_status_ok();
    let text = response.text();
    let mut data = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:").map(str::trim))
        .collect::<Vec<_>>();
    assert_eq!(data.pop(), Some("[DONE]"), "{text}");
    Ok(data
        .into_iter()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?)
}

async fn rows(assembled: &crate::assemble::Assembled) -> anyhow::Result<Vec<requests::Model>> {
    assembled
        .app
        .language_model()
        .context("missing pipeline")?
        .drain_required_pending_settlements()
        .await?;
    Ok(requests::Entity::find().all(&assembled.db).await?)
}

#[tokio::test]
async fn capture_and_delivery_are_independent_of_metering() -> anyhow::Result<()> {
    for capture in ["force", "passthrough"] {
        for exposure in ["always", "respect_client", "suppress"] {
            let upstream = mock_streaming_chat_completions_upstream("test-model").await;
            let policy = format!("capture: {capture}, exposure: {exposure}");
            let (server, assembled) =
                gateway(&upstream, &policy, "chat_completions", true, false).await?;
            let inputs = [
                Some(json!({"include_usage":true, "include_obfuscation":false})),
                Some(json!({"include_usage":false, "vendor":42})),
                Some(json!({"include_obfuscation":true})),
                None,
            ];
            for options in &inputs {
                let requested = options.as_ref().is_some_and(|v| v["include_usage"] == true);
                let show = exposure == "always" || (exposure == "respect_client" && requested);
                let chunks = chat(&server, options.clone()).await?;
                assert_eq!(
                    chunks.len(),
                    if show { 3 } else { 2 },
                    "{policy} {options:?} {chunks:?}"
                );
                assert_eq!(chunks[0]["choices"][0]["delta"]["content"], "ok");
                assert_eq!(chunks[1]["choices"][0]["finish_reason"], "stop");
                assert!(chunks[..2].iter().all(|c| c.get("usage").is_none()));
                if show {
                    assert_eq!(chunks[2]["choices"], json!([]));
                    assert_eq!(chunks[2]["usage"]["total_tokens"], 18);
                }
            }
            let sent = upstream
                .received_requests()
                .await
                .context("missing capture")?;
            assert_eq!(sent.len(), inputs.len());
            let charges = rows(&assembled).await?;
            assert_eq!(charges.len(), inputs.len());
            for (request, original) in sent.iter().zip(inputs) {
                let rendered: Value = serde_json::from_slice(&request.body)?;
                let mut expected = original;
                if capture == "force" {
                    expected.get_or_insert_with(|| json!({}))["include_usage"] = true.into();
                }
                assert_eq!(rendered.get("stream_options"), expected.as_ref());
            }
            for row in charges {
                assert_eq!((row.prompt_tokens, row.completion_tokens), (11, 7));
                assert_eq!(row.usage_origin, "provider_reported");
                assert_eq!(row.estimated_charge_micro_usd, 92);
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn incompatible_target_omits_options_without_losing_caller_preference() -> anyhow::Result<()>
{
    for capture in ["force", "passthrough"] {
        let upstream = mock_streaming_chat_completions_upstream("test-model").await;
        let (server, assembled) = gateway(
            &upstream,
            &format!("capture: {capture}, exposure: respect_client"),
            "chat_completions",
            false,
            false,
        )
        .await?;
        let chunks = chat(&server, Some(json!({"include_usage":true}))).await?;
        assert_eq!(chunks[2]["usage"]["total_tokens"], 18);
        let sent = upstream
            .received_requests()
            .await
            .context("missing capture")?;
        let rendered: Value = serde_json::from_slice(&sent[0].body)?;
        assert!(rendered.get("stream_options").is_none());
        assert_eq!(rows(&assembled).await?.len(), 1);
    }
    Ok(())
}

async fn scripted(pathname: &str, events: &[Value]) -> MockServer {
    let upstream = MockServer::start().await;
    let body = events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect::<String>();
    Mock::given(method("POST"))
        .and(path(pathname))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&upstream)
        .await;
    upstream
}

#[tokio::test]
async fn converted_responses_terminal_obeys_chat_exposure() -> anyhow::Result<()> {
    let upstream = scripted("/responses", &[
        json!({"type":"response.created","response":{"id":"resp_fixture","status":"in_progress"}}),
        json!({"type":"response.output_text.delta","delta":"hello","item_id":"msg_fixture","output_index":0,"content_index":0}),
        json!({"type":"response.completed","response":{"id":"resp_fixture","status":"completed","output":[{"type":"message","id":"msg_fixture","role":"assistant","content":[{"type":"output_text","text":"hello"}]}],"usage":{"input_tokens":3,"output_tokens":2}}})
    ]).await;
    let (server, assembled) = gateway(
        &upstream,
        "exposure: respect_client",
        "responses",
        true,
        false,
    )
    .await?;
    for requested in [true, false] {
        let chunks = chat(&server, Some(json!({"include_usage":requested}))).await?;
        assert_eq!(
            chunks.iter().any(|c| c["usage"]["total_tokens"] == 5),
            requested,
            "{chunks:?}"
        );
        assert!(
            chunks
                .iter()
                .any(|c| c["choices"][0]["finish_reason"] == "stop")
        );
    }
    for request in upstream
        .received_requests()
        .await
        .context("missing capture")?
    {
        let rendered: Value = serde_json::from_slice(&request.body)?;
        assert!(rendered.get("stream_options").is_none());
    }
    assert_eq!(rows(&assembled).await?.len(), 2);
    Ok(())
}

#[tokio::test]
async fn chat_provider_policy_does_not_suppress_messages_usage() -> anyhow::Result<()> {
    let upstream = mock_streaming_chat_completions_upstream("test-model").await;
    let (server, assembled) = gateway(
        &upstream,
        "capture: passthrough, exposure: suppress",
        "chat_completions",
        true,
        false,
    )
    .await?;
    let response = server
        .post("/v1/messages")
        .json(&json!({
            "model": "test-model", "messages": [{"role": "user", "content": "hello"}],
            "stream": true, "max_tokens": 64
        }))
        .await;
    response.assert_status_ok();
    let text = response.text();
    assert!(
        text.contains("message_stop") && text.contains("\"output_tokens\":7"),
        "{text}"
    );
    let sent = upstream
        .received_requests()
        .await
        .context("missing capture")?;
    let rendered: Value = serde_json::from_slice(&sent[0].body)?;
    assert!(rendered.get("stream_options").is_none());
    assert_eq!(rows(&assembled).await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn interrupted_chat_never_reports_zero_usage() -> anyhow::Result<()> {
    let upstream = scripted("/chat/completions", &[
        json!({"id":"incomplete","choices":[{"index":0,"delta":{"content":"hello"},"finish_reason":null}]})
    ]).await;
    let (server, assembled) = gateway(&upstream, "", "chat_completions", true, false).await?;
    let chunks = chat(&server, Some(json!({"include_usage":true}))).await?;
    assert!(chunks.iter().all(|chunk| chunk.get("usage").is_none()));
    assert!(
        chunks.iter().any(|chunk| chunk.get("error").is_some()),
        "{chunks:?}"
    );
    let charges = rows(&assembled).await?;
    assert_eq!(charges.len(), 1);
    assert_eq!(charges[0].usage_origin, "unknown");
    assert!(charges[0].raw_usage_json.is_none());
    assert_ne!(charges[0].charge_status, "computed");
    Ok(())
}

#[tokio::test]
async fn continuous_usage_extends_an_upstream_usage_request() -> anyhow::Result<()> {
    for (capture, supported) in [("force", true), ("passthrough", true), ("force", false)] {
        let upstream = mock_streaming_chat_completions_upstream("test-model").await;
        let policy = format!("capture: {capture}, exposure: always");
        let (server, _assembled) =
            gateway(&upstream, &policy, "chat_completions", supported, true).await?;
        let own = json!({"include_usage":false, "continuous_usage_stats":false});
        for options in [
            None,
            Some(json!({"include_usage":false})),
            Some(json!({"include_usage":true})),
            Some(own.clone()),
        ] {
            chat(&server, options).await?;
        }
        let both = json!({"include_usage":true, "continuous_usage_stats":true});
        let expected = match (capture, supported) {
            (_, false) => [None, None, None, None],
            ("force", _) => {
                [Some(&both), Some(&both), Some(&both), Some(&both)].map(|options| options.cloned())
            }
            _ => [
                None,
                Some(json!({"include_usage":false})),
                Some(both),
                Some(own),
            ],
        };
        let sent = upstream
            .received_requests()
            .await
            .context("missing capture")?;
        assert_eq!(sent.len(), expected.len());
        for (request, expected) in sent.iter().zip(expected) {
            let rendered: Value = serde_json::from_slice(&request.body)?;
            assert_eq!(rendered.get("stream_options"), expected.as_ref());
        }
    }
    Ok(())
}
