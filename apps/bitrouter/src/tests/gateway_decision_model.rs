//! Native Decisions wire and failure contract; no live provider quality claims.

use std::time::Duration;

use crate::gateway::model::decision::DecisionExecutor;
use crate::gateway::model::decision::openai::OpenAiExecutor;
use crate::gateway::model::decision::types::DecisionFailure;
use crate::gateway::model::protocol::decisions::DecisionsCodec;
use bitrouter_ai::decisions::DecisionRequest;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn request() -> Result<DecisionRequest, serde_json::Error> {
    serde_json::from_value(json!({
        "model": "gpt-6-luna",
        "input": [{"role":"user","content":[{"type":"input_json","data":{
            "task": "Repair auth", "block": "Login rejects expired sessions"}}]}],
        "questions": [
            {"name":"relevance","type": "predicate", "instructions": "Does block help task?"},
            {"name":"representation","type": "choice", "instructions": "Select a representation for block in task",
                "choices": [{"value":"full","description":"Exact details matter"},{"value":"hide","description":"Unrelated to task"}]},
            {"name":"sufficiency","type": "score", "instructions": "Rate block's coverage of task",
                "levels": [{"label":"Insufficient"},{"label":"Partial"},{"label":"Complete"}]}
        ]
    }))
}

fn response() -> Value {
    json!({
        "model": "gpt-6-luna-resolved",
        "answers": [
            {"name":"relevance","type": "predicate", "probability": 0.95},
            {"name":"representation","type": "choice", "choice": "full", "confidence": 0.9,
                "probabilities": [{"value":"full","probability":0.95},{"value":"hide","probability":0.05}]},
            {"name":"sufficiency","type": "score", "score": 1.7, "confidence": 0.8,
                "probabilities": [{"value":0,"label":"Insufficient","probability":0.1},
                    {"value":1,"label":"Partial","probability":0.1},{"value":2,"label":"Complete","probability":0.8}]}
        ],
        "usage": {"input_tokens": 120, "output_tokens": 0,"total_tokens":120,
            "input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},
            "output_tokens_details":{"reasoning_tokens":0}}
    })
}

fn executor(
    server: &MockServer,
    timeout: Duration,
    bytes: usize,
) -> Result<OpenAiExecutor, Box<dyn std::error::Error>> {
    Ok(OpenAiExecutor::new(
        &format!("{}/v1", server.uri()),
        "fixture-token",
        timeout,
        bytes,
    )?)
}

#[tokio::test]
async fn mixed_primitives_use_decisions_and_accept_resolved_model()
-> Result<(), Box<dyn std::error::Error>> {
    let server = MockServer::start().await;
    let request = request()?;
    Mock::given(method("POST"))
        .and(path("/v1/decisions"))
        .and(header("authorization", "Bearer fixture-token"))
        .and(body_json(serde_json::to_value(&request)?))
        .respond_with(ResponseTemplate::new(200).set_body_json(response()))
        .expect(1)
        .mount(&server)
        .await;
    let result = executor(&server, Duration::from_secs(10), 8192)?
        .execute(&request, &CancellationToken::new())
        .await?;
    assert_eq!(result.model, "gpt-6-luna-resolved");
    assert_eq!(result.usage.prompt_tokens, 120);
    Ok(())
}

#[test]
fn rejects_malformed_answers_and_retains_usage() -> Result<(), Box<dyn std::error::Error>> {
    let request = request()?;
    let mut invalid = Vec::new();
    let mut value = response();
    value["answers"][0]["probability"] = json!(1.01);
    invalid.push(value);
    let mut value = response();
    value["answers"][1]["choice"] = json!("absent");
    invalid.push(value);
    let mut value = response();
    value["answers"][1]["probabilities"][0]["value"] = json!("injected");
    invalid.push(value);
    let mut value = response();
    value["answers"][2]["score"] = json!(2.0);
    invalid.push(value);
    let mut value = response();
    value["answers"][2]["probabilities"][1]["label"] = json!("Changed rubric");
    invalid.push(value);
    let mut value = response();
    value["answers"]
        .as_array_mut()
        .ok_or("answers")?
        .push(json!({"name":"extra","type": "predicate", "probability": 1.0}));
    invalid.push(value);
    let mut value = response();
    value["answers"][0] = json!({"name":"relevance","type": "choice", "choice": "yes", "confidence": 1.0,
        "probabilities": [{"value":"yes","probability":1.0}]});
    invalid.push(value);
    for value in invalid {
        let Err(error) = DecisionsCodec::parse_response(value, &request) else {
            return Err("invalid response was accepted".into());
        };
        assert_eq!(
            error.decision_usage().map(|usage| usage.prompt_tokens),
            Some(120)
        );
        assert!(error.is_completed_decision_failure());
    }
    Ok(())
}

#[tokio::test]
async fn malformed_response_and_http_failure_do_not_retry() -> Result<(), Box<dyn std::error::Error>>
{
    for status in [200, 429] {
        let server = MockServer::start().await;
        let mut body = response();
        body["answers"] = json!({"malformed": {"secret": "never log this"}});
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
        let result = executor(&server, Duration::from_secs(10), 8192)?
            .execute(&request()?, &CancellationToken::new())
            .await;
        let Err(error) = result else {
            return Err("malformed response was accepted".into());
        };
        assert_eq!(error.usage.map(|usage| usage.input_tokens), Some(120));
        assert!(!error.to_string().contains("never log"));
        assert_eq!(
            error.kind,
            if status == 200 {
                DecisionFailure::InvalidResponse
            } else {
                DecisionFailure::Http
            }
        );
    }
    Ok(())
}

#[tokio::test]
async fn cancellation_timeout_and_response_limits_preserve_unknown_usage()
-> Result<(), Box<dyn std::error::Error>> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(1))
                .set_body_json(response()),
        )
        .expect(1)
        .mount(&server)
        .await;
    let client = executor(&server, Duration::from_millis(100), 8192)?;
    let token = CancellationToken::new();
    token.cancel();
    let Err(cancelled) = client.execute(&request()?, &token).await else {
        return Err("cancelled request succeeded".into());
    };
    assert_eq!(cancelled.kind, DecisionFailure::Cancelled);
    assert!(!cancelled.may_have_run);
    let Err(timeout) = client.execute(&request()?, &CancellationToken::new()).await else {
        return Err("slow request succeeded".into());
    };
    assert_eq!(timeout.kind, DecisionFailure::Timeout);
    assert!(timeout.may_have_run);
    assert!(timeout.usage.is_none());

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response()))
        .expect(1)
        .mount(&server)
        .await;
    let Err(large) = executor(&server, Duration::from_secs(10), 16)?
        .execute(&request()?, &CancellationToken::new())
        .await
    else {
        return Err("oversized response accepted".into());
    };
    assert_eq!(large.kind, DecisionFailure::ResponseTooLarge);
    assert!(large.may_have_run);
    Ok(())
}

#[tokio::test]
async fn partial_decision_connection_is_rejected_at_startup_before_dispatch()
-> Result<(), Box<dyn std::error::Error>> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    for connection in [
        json!({"model":"fixture","base_url":server.uri()}),
        json!({"model":"fixture","api_key_env":"USER"}),
    ] {
        // Bypass parsed-config validation deliberately: host assembly must also
        // reject a partially bound programmatic config before reading any key.
        let mut config = crate::config::parse_with(
            "inherit_defaults: false\nserver:\n  skip_auth: true\ndatabase:\n  url: 'sqlite::memory:'\n",
            |_| None,
        )?;
        config.decision_model = Some(serde_json::from_value(connection)?);
        let error = crate::assemble::build_app_with_path(&config, None)
            .await
            .err()
            .ok_or("partial connection started")?;
        assert!(format!("{error:#}").contains("must be set together"));
    }
    assert!(
        server
            .received_requests()
            .await
            .is_some_and(|requests| requests.is_empty())
    );
    Ok(())
}

#[tokio::test]
async fn invalid_request_never_dispatches() -> Result<(), Box<dyn std::error::Error>> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let mut request = request()?;
    request.questions.clear();
    let Err(error) = executor(&server, Duration::from_secs(10), 8192)?
        .execute(&request, &CancellationToken::new())
        .await
    else {
        return Err("empty questions accepted".into());
    };
    assert_eq!(error.kind, DecisionFailure::InvalidRequest);
    assert!(!error.may_have_run);
    Ok(())
}
