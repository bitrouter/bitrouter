//! Stored Responses resume through the same public Executions transport.
use super::*;
use crate::tenancy::tests::resources::pinned_attribution::with_published_target;
use bitrouter_ai::executions::{Outcome, OutputData, Protocol, Routing};
use bitrouter_ai::tenancy::ordered::GenerationProtocol;
use std::sync::Mutex;

async fn response(client: &GatewayClient, id: &str, submission: &Submission) -> Result<Value> {
    let Submitted::Opened(mut events) = client.put_execution(id, submission, None).await? else {
        anyhow::bail!("expected new execution");
    };
    let mut result = None;
    let mut receipt = None;
    while let Some(event) = tokio::time::timeout(TIMEOUT, events.next()).await? {
        match event? {
            Event::Output(output) => {
                if let OutputData::Json(body) = output.data {
                    let value: Value = serde_json::from_str(body.as_json())?;
                    if value["type"] == "response.output_text.delta" {
                        ensure!(value["id"] == "vendor-delta-id");
                    }
                    let value = value.get("response").unwrap_or(&value);
                    if value["status"] == "completed" {
                        ensure!(
                            body.as_json().contains("9007199254740993.0"),
                            "native extension number changed"
                        );
                        result = Some(value.clone());
                    }
                }
            }
            Event::Receipt(value) => receipt = Some(value),
            Event::ExecutionError(error) => anyhow::bail!("execution error: {error:?}"),
            Event::SourceEvidence(_) => anyhow::bail!("unexpected source evidence"),
        }
    }
    ensure!(receipt.is_some_and(|receipt| receipt.state == Outcome::Succeeded));
    result.context("completed response")
}

#[tokio::test]
async fn responses_continuation_keeps_original_target_after_reordering() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    for streaming in [false, true] {
        let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
        let calls = seen.clone();
        let provider = Router::new().route("/v1/responses", post(move |Json(body): Json<Value>| {
            let calls = calls.clone();
            async move {
                let number = match calls.lock() {
                    Ok(mut calls) => {
                        calls.push(body.clone());
                        calls.len()
                    }
                    Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                };
                let response = json!({"id":format!("resp-private-{number}"),
                    "object":"response","created_at":0,"status":"completed",
                    "store":body["store"] != false,"model":body["model"],
                    "output":[{"type":"message","id":"msg-private","role":"assistant",
                        "status":"completed","content":[{"type":"output_text","text":"remembered","annotations":[]}]}],
                    "usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6}});
                let mut encoded = response.to_string();
                encoded.pop();
                encoded.push_str(",\"vendor_exact\":9007199254740993.0}");
                if streaming {
                    ([("content-type", "text/event-stream")], format!("data: {}\n\ndata: {}\n\ndata: {{\"type\":\"response.completed\",\"response\":{encoded}}}\n\n",
                        json!({"type":"response.created","response":{"id":response["id"],"status":"in_progress"}}),
                        json!({"type":"response.output_text.delta","id":"vendor-delta-id","delta":"remembered"}))).into_response()
                } else {
                    ([("content-type", "application/json")], encoded).into_response()
                }
            }
        }));
        with_published_target(
            Default::default(),
            provider,
            GenerationProtocol::Responses,
            streaming,
            |_| {},
            async |client, template, targets| {
                let mut request = template.clone();
                request.input.protocol = Protocol::Responses;
                request.input.body = serde_json::from_value(json!({
                    "model":"pinned-route","input":"remember this","store":true,"stream":streaming
                }))?;
                request.routing = Some(Routing::Targets {
                    targets: vec![targets[1].clone()],
                });
                let first = response(client, "parent", &request).await?;
                let parent = first["id"].as_str().context("public response id")?;
                ensure!(
                    parent.starts_with("brc_"),
                    "provider response id escaped: {parent}"
                );
                request.routing = Some(Routing::Targets {
                    targets: targets.to_vec(),
                });
                request.input.body = serde_json::from_value(json!({
                    "model":"pinned-route","input":"what did I say?",
                    "previous_response_id":parent,"store":true,"stream":streaming
                }))?;
                let second = response(client, "child", &request).await?;
                ensure!(second["id"] != first["id"]);
                ensure!(second["previous_response_id"] == parent);
                let receipt = client
                    .get_execution("child")
                    .await?
                    .receipt
                    .context("resumed execution receipt")?;
                ensure!(receipt.attempts.len() == 1);
                ensure!(receipt.attempts[0].deployment == targets[1]);
                let calls = seen
                    .lock()
                    .map_err(|_| anyhow::anyhow!("provider log poisoned"))?
                    .clone();
                ensure!(calls.len() == 2);
                ensure!(calls[0]["model"] == "model-b" && calls[1]["model"] == "model-b");
                ensure!(calls[1]["previous_response_id"] == "resp-private-1");

                request.routing = Some(Routing::Targets {
                    targets: vec![targets[0].clone()],
                });
                ensure!(response(client, "missing-origin", &request).await.is_err());
                request.routing = Some(Routing::Targets {
                    targets: targets.to_vec(),
                });
                request.input.body = serde_json::from_value(json!({
                    "model":"pinned-route","input":"untrusted id",
                    "previous_response_id":"resp-private-1","stream":streaming
                }))?;
                ensure!(response(client, "native-parent", &request).await.is_err());
                ensure!(
                    seen.lock()
                        .map_err(|_| anyhow::anyhow!("provider log poisoned"))?
                        .len()
                        == 2
                );

                request.input.body = serde_json::from_value(json!({
                    "model":"pinned-route","input":"not stored","store":false,"stream":streaming
                }))?;
                let unstored = response(client, "unstored", &request).await?;
                request.input.body = serde_json::from_value(json!({
                    "model":"pinned-route","input":"no provider state",
                    "previous_response_id":unstored["id"],"stream":streaming
                }))?;
                ensure!(response(client, "unstored-parent", &request).await.is_err());
                ensure!(
                    seen.lock()
                        .map_err(|_| anyhow::anyhow!("provider log poisoned"))?
                        .len()
                        == 3
                );
                Ok(())
            },
        )
        .await?;
    }
    Ok(())
}
