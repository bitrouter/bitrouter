//! Exercise the real Messages codec, stream settlement and persisted billing evidence.
use crate::gateway::http::{AppState, tests::build_router};
use crate::metering::entities::requests;
use anyhow::Context;
use sea_orm::EntityTrait;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn messages_reply(request: &wiremock::Request) -> ResponseTemplate {
    // https://platform.claude.com/docs/en/build-with-claude/prompt-caching
    let mut usage = json!({
        "input_tokens":2048, "output_tokens":0,
        "cache_read_input_tokens":1800, "cache_creation_input_tokens":248,
        "cache_creation":{"ephemeral_5m_input_tokens":148,"ephemeral_1h_input_tokens":100}
    });
    if request
        .body_json::<Value>()
        .is_ok_and(|body| body["stream"] == true)
    {
        let events = [
            json!({"type":"message_start","message":{"id":"msg_test","model":"fixture","type":"message","role":"assistant","content":[],"usage":usage}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"OK"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
            json!({"type":"message_stop"}),
        ];
        let body = events
            .iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap_or_default()
                )
            })
            .collect::<String>();
        ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
    } else {
        usage["output_tokens"] = json!(2);
        ResponseTemplate::new(200).set_body_json(json!({
            "id":"msg_test","model":"fixture","type":"message","role":"assistant",
            "content":[{"type":"text","text":"OK"}],"stop_reason":"end_turn","usage":usage
        }))
    }
}

#[tokio::test]
async fn messages_json_and_sse_settle_the_same_mixed_cache_writes() -> anyhow::Result<()> {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(messages_reply)
        .expect(2)
        .mount(&upstream)
        .await;
    let config = crate::config::parse(&format!(
        r#"
inherit_defaults: false
server:
  skip_auth: true
database:
  url: 'sqlite::memory:'
providers:
  test:
    api_base: {}
    api_key: test-key
    api_protocol:
      - "*": messages
    models:
      - id: fixture
        pricing:
          input_micro_usd_per_token: 1
          cache_read_micro_usd_per_token: 0.1
          cache_write_micro_usd_per_token: 1.25
          cache_write_1h_micro_usd_per_token: 2
          output_micro_usd_per_token: 5
"#,
        upstream.uri()
    ))?;
    let app = crate::assemble::build_app(&config).await?;
    let pipeline = app.app.language_model().context("missing pipeline")?;
    let server = axum_test::TestServer::new(build_router(AppState {
        language_model: pipeline.clone(),
        mcp: None,
        skip_auth: true,
        metrics_renderer: None,
        prompt_transforms: Vec::new(),
    }));
    for stream in [false, true] {
        let response = server
            .post("/v1/messages")
            .json(&json!({
                "model":"fixture","max_tokens":12,"stream":stream,
                "messages":[{"role":"user","content":"hi"}]
            }))
            .await;
        response.assert_status_ok();
        assert!(response.text().contains("OK"));
    }
    pipeline.drain_required_pending_settlements().await?;
    let rows = requests::Entity::find().all(&app.db).await?;
    assert_eq!(rows.len(), 2);
    assert_ne!(rows[0].streamed, rows[1].streamed);
    for row in rows {
        assert_eq!(row.uncached_input_tokens, 2048);
        assert_eq!(row.cache_read_tokens, 1800);
        assert_eq!(row.cache_write_tokens, 248);
        assert_eq!(row.output_tokens, 2);
        assert_eq!(row.charge_status, "computed");
        // 2048 + 1800 × 0.1 + 148 × 1.25 + 100 × 2 + 2 × 5.
        assert_eq!(row.estimated_charge_micro_usd, 2623);
        let evidence: Value = serde_json::from_str(
            &row.charge_evidence_json
                .context("missing charge evidence")?,
        )?;
        assert_eq!(
            evidence["normalized_usage"]["cache_creation"],
            json!({
                "ephemeral_5m_input_tokens":148,"ephemeral_1h_input_tokens":100
            })
        );
    }
    Ok(())
}
