//! Prefix semantics under ordinary gateway selection and fallback.
//! Local fixtures do not establish live DeepSeek Beta acceptance.

use super::*;
use crate::gateway::model::client::{HttpTimeouts, ModelClient};
use crate::gateway::model::protocol::InboundAdapter;
use crate::gateway::model::protocol::chat_completions::ChatCompletionsAdapter;
use bitrouter_ai::conversion::conversion_report::{ConversionLocation, ConversionReason};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn prefix_prompt(stream: bool) -> crate::gateway::model::error::Result<Prompt> {
    ChatCompletionsAdapter.parse_request(json!({
        "model":"test-model","stream":stream,
        "messages":[
            {"role":"user","content":"Write code"},
            {"role":"assistant","content":"```rust\n","prefix":true}
        ],
        "stop":["```"],"temperature":0.25,"max_tokens":64
    }))
}

fn supporting_target(provider: &str, base: String) -> RoutingTarget {
    let mut selected = target(provider);
    selected.api_base = base;
    selected
        .compatibility
        .chat_completions
        .supports_prefix_completion = true;
    selected
}

fn success_template(stream: bool) -> ResponseTemplate {
    if stream {
        let body = [
            json!({"id":"prefix-suffix","model":"test-model","choices":[{"index":0,"delta":{"role":"assistant","content":"fn main() {}"},"finish_reason":null}]}),
            json!({"id":"prefix-suffix","model":"test-model","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}),
        ].iter().map(|event| format!("data: {event}\n\n")).collect::<String>()
            + "data: [DONE]\n\n";
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(body)
    } else {
        ResponseTemplate::new(200).set_body_json(json!({
            "id":"prefix-suffix","model":"test-model",
            "choices":[{"index":0,"message":{"role":"assistant","content":"fn main() {}"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}
        }))
    }
}

#[tokio::test]
async fn unsupported_explicit_prefix_target_is_refused_before_dispatch() -> Result<()> {
    let server = MockServer::start().await;
    let client = ModelClient::with_http_client(
        HttpTimeouts::default(),
        Arc::new(crate::gateway::model::protocol::OutboundDispatch::builtin()),
        reqwest::Client::builder()
            .build()
            .map_err(BitrouterError::internal)?,
    );
    let mut selected = target("deepseek");
    selected.api_base = format!("{}/beta", server.uri());
    // Neither provider name nor a Beta-looking base proves capability.
    for stream in [false, true] {
        let prompt = prefix_prompt(stream)?;
        let error = client
            .render_request_with_report(&selected.model_target(), &prompt, stream)
            .err()
            .ok_or_else(|| BitrouterError::internal("unsupported prefix admitted"))?;
        let ModelError::Incompatible { report } = error else {
            return Err(BitrouterError::internal("missing prefix conversion report"));
        };
        assert!(report.issues.iter().any(|issue| issue.reason
            == ConversionReason::PrefixCompletionUnsupported
            && issue.location == ConversionLocation::MessagePrefix { message: 1 }));
    }
    assert!(
        server
            .received_requests()
            .await
            .ok_or_else(|| BitrouterError::internal("missing HTTP inventory"))?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn prefix_candidate_filtering_and_fallback_preserve_native_semantics() -> Result<()> {
    for stream in [false, true] {
        for retry_first in [false, true] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/beta/chat/completions"))
                .respond_with(success_template(stream))
                .expect(1)
                .mount(&server)
                .await;
            if retry_first {
                Mock::given(method("POST"))
                    .and(path("/retry/chat/completions"))
                    .respond_with(
                        ResponseTemplate::new(503)
                            .set_body_json(json!({"error":{"message":"temporarily unavailable"}})),
                    )
                    .expect(1)
                    .mount(&server)
                    .await;
            }
            let mut unsupported = target("b-unsupported");
            unsupported.api_base = format!("{}/never", server.uri());
            let accepted = supporting_target("z-supported", format!("{}/beta", server.uri()));
            let mut chain = vec![unsupported, accepted];
            if retry_first {
                chain.insert(
                    0,
                    supporting_target("a-retry", format!("{}/retry", server.uri())),
                );
            }
            let table = Arc::new(StaticRoutingTable::new());
            table.insert("test-model", chain);
            let observer = Arc::new(AdmissionObserver::default());
            let mut builder = PipelineBuilder::new();
            builder
                .routing_table(table)
                .executor(Arc::new(HttpExecutor::with_defaults()?))
                .observe_hook(observer.clone());
            let pipeline = Arc::new(builder.build()?);
            let original = prefix_prompt(stream)?;
            let mut request = request();
            request.input =
                super::super::types::PipelineInput::Generation(Box::new(original.clone()));
            if stream {
                let mut suffix = String::new();
                for part in collect_stream(pipeline.execute_stream(request).await?).await {
                    if let StreamPart::TextDelta { text, .. } = part? {
                        suffix.push_str(&text);
                    }
                }
                assert_eq!(suffix, "fn main() {}");
            } else {
                let result = pipeline.execute(request).await?;
                assert!(result.result.generation().is_some_and(|result| {
                    result.content.iter().any(
                        |part| matches!(part, Content::Text { text, .. } if text == "fn main() {}"),
                    )
                }));
            }
            assert_eq!(observer.excluded.load(Ordering::SeqCst), 1);
            assert_eq!(
                observer.starts.load(Ordering::SeqCst),
                1 + usize::from(retry_first)
            );
            assert_eq!(
                observer.failures.load(Ordering::SeqCst),
                usize::from(retry_first)
            );
            let sent = server
                .received_requests()
                .await
                .ok_or_else(|| BitrouterError::internal("missing HTTP inventory"))?;
            assert_eq!(sent.len(), 1 + usize::from(retry_first));
            for request in sent {
                let body: Value = request.body_json().map_err(BitrouterError::internal)?;
                assert_eq!(body["messages"][1]["prefix"], true);
                assert_eq!(body["messages"][1]["content"], "```rust\n");
                assert_eq!(body["stop"], json!(["```"]));
                assert_eq!(body["temperature"], 0.25);
                assert_eq!(body["max_tokens"], 64);
                assert_eq!(
                    ChatCompletionsAdapter.parse_request(body)?.messages,
                    original.messages
                );
            }
        }
    }
    Ok(())
}
