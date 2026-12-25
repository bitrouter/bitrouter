//! Native HTTP scripts used by public gateway compatibility tests.
//!
//! JSON scripts are synthetic test data, not a gateway raw-JSON escape hatch.
//! The real gateway still decodes, routes and encodes every request and reply.

use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

struct Script {
    steps: Vec<Value>,
    sequence: AtomicUsize,
}

impl Respond for Script {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let index = self.sequence.fetch_add(1, Ordering::SeqCst);
        let body: Value = match serde_json::from_slice(&request.body) {
            Ok(body) => body,
            Err(error) => return invalid(format!("request is not JSON: {error}")),
        };
        println!(
            "REQUEST {}",
            json!({
                "sequence": index + 1,
                "method": request.method.to_string(),
                "path": request.url.path(),
                "body": body,
            })
        );
        let Some(step) = self.steps.get(index) else {
            return invalid(format!("unexpected request {}", index + 1));
        };
        if request.method.as_str() != "POST" || step["path"].as_str() != Some(request.url.path()) {
            return invalid(format!(
                "step {} expected POST {}, got {} {}",
                index + 1,
                step["path"],
                request.method,
                request.url.path()
            ));
        }
        let status = step["status"]
            .as_u64()
            .and_then(|status| u16::try_from(status).ok())
            .unwrap_or(200);
        let mut response = ResponseTemplate::new(status);
        if let Some(delay) = step["delay_ms"].as_u64() {
            response = response.set_delay(std::time::Duration::from_millis(delay));
        }
        if let Some(sse) = step["sse"].as_str() {
            response = response
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse);
        } else {
            response = response.set_body_json(&step["json"]);
        }
        response
    }
}

fn invalid(message: String) -> ResponseTemplate {
    println!("ERROR {}", json!({ "message": message }));
    ResponseTemplate::new(400).set_body_json(json!({
        "error": { "type": "invalid_request_error", "message": message }
    }))
}

fn parse_script(value: Value) -> Result<Vec<Value>> {
    let steps = value.as_array().context("script must be an array")?;
    for step in steps {
        ensure!(step["path"].is_string(), "script step requires path");
        if let Some(delay) = step.get("delay_ms") {
            ensure!(
                delay.as_u64().is_some_and(|n| n <= 5000),
                "script delay exceeds bound"
            );
        }
        if let Some(status) = step.get("status") {
            ensure!(
                status
                    .as_u64()
                    .is_some_and(|status| (100..=599).contains(&status)),
                "script status must be an HTTP status"
            );
        }
        ensure!(
            step.get("json").is_some() != step["sse"].is_string(),
            "script step requires exactly one of json or sse"
        );
    }
    Ok(steps.clone())
}

pub async fn run(path: &str) -> Result<()> {
    let bytes = std::fs::read(path).context("reading native HTTP script")?;
    let steps = parse_script(serde_json::from_slice(&bytes)?)?;
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(Script {
            steps,
            sequence: AtomicUsize::new(0),
        })
        .mount(&server)
        .await;
    println!("READY {}", json!({ "uri": server.uri() }));
    tokio::signal::ctrl_c()
        .await
        .context("waiting for shutdown signal")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_requires_one_response_representation() -> Result<()> {
        assert!(parse_script(json!([{ "path": "/responses" }])).is_err());
        assert!(parse_script(json!([{ "path": "/responses", "json": {}, "sse": "" }])).is_err());
        assert!(parse_script(json!([{ "json": {} }])).is_err());
        assert_eq!(
            parse_script(json!([{ "path": "/responses", "json": {} }]))?.len(),
            1
        );
        assert_eq!(
            parse_script(json!([{ "path": "/messages", "sse": "" }]))?.len(),
            1
        );
        Ok(())
    }
}
