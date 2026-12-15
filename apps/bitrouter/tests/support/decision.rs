//! Deterministic semantic provider fixtures. Labels are test inputs, never a
//! classifier quality claim or an alternative production routing algorithm.
use crate::config::Config;
use crate::config::decision::DecisionModelConfig;
use bitrouter_ai::policy::Document;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

/// Bind public route classes to the installed semantic classifier contract.
pub fn pin_classifier(source: &mut Document) {
    let digest = crate::gateway::routing::assessment::contract_digest();
    for policy in source.policies.values_mut() {
        policy.classifier_digest = (!policy.routes.is_empty()).then(|| digest.clone());
    }
}

pub fn response_body(body: &Value, labels: (&str, &str, &str)) -> Value {
    let (task, role, progress) = labels;
    let answers: Vec<Value> = body["questions"].as_array().into_iter().flatten().map(|question| {
        let label = match question["name"].as_str() {
            Some("routing_task_family") => task,
            Some("routing_next_role") => role,
            Some("routing_progress") => progress,
            _ => "unknown",
        };
        let probabilities: Vec<Value> = question["choices"].as_array().into_iter().flatten().map(|choice| {
            json!({"value":choice["value"],"probability":if choice["value"] == label {1.0} else {0.0}})
        }).collect();
        json!({"type":"choice","name":question["name"],"choice":label,"confidence":1.0,"probabilities":probabilities})
    }).collect();
    json!({"model":"fixture-v1","answers":answers,"usage":{
        "input_tokens":10,"output_tokens":0,"total_tokens":10,
        "input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},
        "output_tokens_details":{"reasoning_tokens":0}
    }})
}

pub async fn attach(
    config: &mut Config,
    labels: fn(&Value) -> (&str, &str, &str),
) -> anyhow::Result<MockServer> {
    let backend = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/decisions"))
        .respond_with(move |request: &Request| {
            let Ok(body) = serde_json::from_slice::<Value>(&request.body) else {
                return ResponseTemplate::new(400);
            };
            let labels = labels(&body["input"][0]["content"][0]["data"]["routing"]);
            ResponseTemplate::new(200).set_body_json(response_body(&body, labels))
        })
        .mount(&backend)
        .await;
    // The local fixture accepts the host account name as an opaque credential.
    let key_env = if std::env::var("USER").is_ok() {
        "USER"
    } else {
        "USERNAME"
    };
    anyhow::ensure!(
        std::env::var(key_env).is_ok(),
        "local fixture needs an account name"
    );
    config.decision_model = Some(serde_json::from_value::<DecisionModelConfig>(
        json!({"model":"fixture", "base_url":format!("{}/v1",backend.uri()), "api_key_env":key_env}),
    )?);
    Ok(backend)
}
