//! A deployment published without generation defaults forwards the caller's
//! native body: an omitted output limit or temperature stays omitted.
use super::pinned_attribution::{run, with_published_target};
use super::*;
use bitrouter_ai::executions::Outcome;
use bitrouter_ai::tenancy::configuration::GenerationDefaults;
use serde_json::{Value, json};

const TOKEN_FIELDS: [&str; 3] = ["max_tokens", "max_completion_tokens", "max_output_tokens"];

/// A Chat provider that records each request body it receives.
fn recording(bodies: tokio::sync::mpsc::Sender<Value>) -> axum::Router {
    axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let bodies = bodies.clone();
            async move {
                let recorded = bodies.try_send(body).is_ok();
                axum::Json(json!({
                    "id": "chatcmpl-defaults", "object": "chat.completion", "created": 0,
                    "model": if recorded { "model-a" } else { "unrecorded" },
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"},
                        "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 4, "completion_tokens": 1, "total_tokens": 5}
                }))
            }
        }),
    )
}

#[tokio::test]
async fn deployment_without_generation_defaults_forwards_omitted_fields_as_omitted() -> Result<()> {
    let configured = GenerationDefaults {
        max_output_tokens: 77,
        temperature: 0.25,
    };
    for defaults in [None, Some(configured)] {
        let (bodies, mut received) = tokio::sync::mpsc::channel(4);
        let expected = defaults.clone();
        with_published_target(
            crate::config::tenancy::TenancyConfig::default(),
            recording(bodies),
            false,
            move |configuration| configuration.document.generation_defaults = defaults,
            async |client, submission, _| {
                let receipt = run(client, "ex-defaults", submission).await?;
                ensure!(receipt.state == Outcome::Succeeded, "{receipt:?}");
                let body = received.recv().await.context("provider request")?;
                let limit = TOKEN_FIELDS.iter().find_map(|field| body.get(*field));
                match &expected {
                    None => ensure!(
                        limit.is_none() && body.get("temperature").is_none(),
                        "Core injected generation defaults: {body}"
                    ),
                    Some(defaults) => ensure!(
                        limit == Some(&json!(defaults.max_output_tokens))
                            && body["temperature"] == json!(defaults.temperature),
                        "configured defaults missing: {body}"
                    ),
                }
                Ok(())
            },
        )
        .await?;
    }
    Ok(())
}
