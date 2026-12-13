//! Provider authentication and protocol regressions through gateway HTTP.

use super::model_http::HttpGateway;
use crate::gateway::model::client::HttpTimeouts;
use crate::gateway::model::error::ModelError;
use crate::gateway::model::protocol::decisions::DecisionsCodec;
use crate::gateway::model::target::{AuthScheme, ModelTarget};
use bitrouter_ai::decisions::DecisionAnswer;
use bitrouter_ai::types::{ApiProtocol, UsageOrigin};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn request() -> Value {
    json!({
        "model": "public-selector",
        "input": [{"role":"user","type":"message","content":[
            {"type":"input_text","text":"evidence"},
            {"type":"input_image","image_url":"data:image/png;base64,AQID","detail":"original"}
        ]}],
        "safety_identifier":"opaque-user",
        "questions":[
            {"type":"predicate","name":"check","instructions":"A condition?"},
            {"type":"choice","instructions":"Select a value.","choices":[
                {"value":true,"description":"Boolean"},
                {"value":"true","description":"String"}
            ]},
            {"type":"score","name":"severity","instructions":"Rate the evidence.","levels":[
                {"label":"low"},{"label":"high","description":"Highest level"}
            ]}
        ]
    })
}

fn usage() -> Value {
    json!({"input_tokens":42,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},
        "output_tokens":0,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":42})
}

fn response() -> Value {
    json!({"model":"native-model","answers":[
        {"type":"predicate","name":"check","probability":0.75,"future_detail":{"v":1}},
        {"type":"choice","name":null,"choice":true,"probabilities":[
            {"value":true,"probability":0.8},{"value":"true","probability":0.2}
        ],"confidence":0.4},
        {"type":"score","name":"severity","score":0.7,"probabilities":[
            {"value":0,"label":"low","probability":0.3},
            {"value":1,"label":"high","probability":0.7}
        ],"confidence":0.2}
    ],"usage":usage(),"future_envelope":{"version":2}})
}

fn target(base: String) -> ModelTarget {
    ModelTarget {
        provider_name: "fixture".into(),
        service_id: "native-model".into(),
        api_protocol: ApiProtocol::Decisions,
        api_base: base,
        api_key: "private-key".into(),
        credential_priority: Default::default(),
        account_label: None,
        auth_scheme: AuthScheme::Bearer,
        compatibility: Default::default(),
    }
}

#[test]
fn native_round_trip_preserves_typed_values_and_extensions() -> TestResult {
    let request = DecisionsCodec::parse_request(request())?;
    assert_eq!(
        serde_json::from_str::<Value>(DecisionsCodec::render_request_json(&request)?.get())?,
        self::request()
    );
    let result = DecisionsCodec::parse_response(response(), &request)?;
    assert_eq!(result.usage.origin, UsageOrigin::ProviderReported);
    assert_eq!(result.usage.completion_tokens, 0);
    assert_eq!(
        DecisionsCodec::render_response(&result, &request)?,
        response()
    );
    Ok(())
}

#[test]
fn nullable_native_fields_retain_explicit_null() -> TestResult {
    let mut body = request();
    body["safety_identifier"] = Value::Null;
    body["input"][0]["content"][1]["detail"] = Value::Null;
    let request = DecisionsCodec::parse_request(body.clone())?;
    assert_eq!(
        serde_json::from_str::<Value>(DecisionsCodec::render_request_json(&request)?.get())?,
        body
    );
    Ok(())
}

#[test]
fn unsupported_inputs_are_refused_without_echoing_private_values() -> TestResult {
    let mut inputs = Vec::new();
    let mut value = request();
    value["stream"] = json!(true);
    inputs.push(value);
    let mut value = request();
    value["input"][0]["role"] = json!("private-role");
    inputs.push(value);
    let mut value = request();
    value["input"][0]["content"][1]["image_url"] = json!("file://private-image/a");
    inputs.push(value);
    let mut value = request();
    value["questions"][0]["private-field"] = json!("private-body");
    inputs.push(value);
    for input in inputs {
        let error = DecisionsCodec::parse_request(input)
            .err()
            .ok_or("input admitted")?;
        assert!(matches!(error, ModelError::InvalidRequest { .. }));
        let diagnostic = format!("{error:?} {error}");
        for private in [
            "private-role",
            "private-image",
            "private-field",
            "private-body",
        ] {
            assert!(!diagnostic.contains(private));
        }
    }
    Ok(())
}

#[test]
fn refusals_and_invalid_answers_keep_independent_usage_evidence() -> TestResult {
    let request = DecisionsCodec::parse_request(request())?;
    let mut refusal = response();
    refusal["answers"][1] = json!({"type":"refusal","name":null});
    let result = DecisionsCodec::parse_response(refusal, &request)?;
    assert!(matches!(result.answers[1], DecisionAnswer::Refusal { .. }));
    let mut malformed = response();
    malformed["answers"][1]["choice"] = json!("private-invalid-choice");
    malformed["usage"]["private-extension"] = json!("private-key");
    let error = DecisionsCodec::parse_response(malformed, &request)
        .err()
        .ok_or("answer admitted")?;
    assert_eq!(
        error.decision_usage().map(|usage| usage.prompt_tokens),
        Some(42)
    );
    assert!(error.is_completed_decision_failure());
    assert!(!format!("{error:?} {error}").contains("private-invalid-choice"));
    assert!(!format!("{error:?} {error}").contains("private-key"));
    Ok(())
}

#[test]
fn native_usage_extensions_are_bounded_and_failures_use_provider_counters() -> TestResult {
    let request = DecisionsCodec::parse_request(request())?;
    let mut within = response();
    within["usage"]["input_tokens_details"]["provider_extra"] = json!(true);
    let decoded = DecisionsCodec::parse_response(within.clone(), &request)?;
    assert_eq!(DecisionsCodec::render_response(&decoded, &request)?, within);
    for nested in [false, true] {
        let mut oversized = response();
        let usage = if nested {
            &mut oversized["usage"]["input_tokens_details"]
        } else {
            &mut oversized["usage"]
        };
        usage["private-extra"] = json!("private-payload".repeat(6000));
        let error = DecisionsCodec::parse_response(oversized, &request)
            .err()
            .ok_or("oversized usage admitted")?;
        let retained = error.decision_usage().ok_or("valid counters lost")?;
        assert_eq!(retained.prompt_tokens, 42);
        let raw = retained
            .raw
            .as_deref()
            .ok_or("required raw counters lost")?;
        assert!(serde_json::to_vec(raw)?.len() < 1024);
        assert!(!serde_json::to_string(raw)?.contains("private-extra"));
        assert!(!format!("{error:?}").contains("private-payload"));
    }
    let mut inconsistent = decoded;
    inconsistent.usage.prompt_tokens = 1_000_000;
    if let Some(DecisionAnswer::Predicate { probability, .. }) = inconsistent.answers.first_mut() {
        *probability = 2.0;
    }
    let error = DecisionsCodec::render_response(&inconsistent, &request)
        .err()
        .ok_or("inconsistent typed result admitted")?;
    assert_eq!(
        error.decision_usage().map(|usage| usage.prompt_tokens),
        Some(42)
    );
    inconsistent.usage.raw = None;
    let missing = DecisionsCodec::render_response(&inconsistent, &request)
        .err()
        .ok_or("missing usage proof admitted")?;
    assert!(missing.decision_usage().is_none());
    Ok(())
}

#[test]
fn native_only_large_choice_batches_do_not_consume_the_extension_budget() -> TestResult {
    let choices: Vec<Value> = (0..255)
        .map(|index| json!({"value":format!("v{index}")}))
        .collect();
    let probabilities: Vec<Value> = (0..255)
        .map(|index| {
            json!({
                "value":format!("v{index}"), "probability": if index == 0 {1.0} else {0.0}
            })
        })
        .collect();
    let questions: Vec<Value> = (0..129).map(|index| json!({
        "type":"choice", "name":format!("q{index}"), "instructions":"Choose.", "choices":choices
    })).collect();
    let request = DecisionsCodec::parse_request(
        json!({"model":"native-model","input":"evidence","questions":questions}),
    )?;
    let answers: Vec<Value> = (0..129)
        .map(|index| {
            json!({
                "type":"choice","name":format!("q{index}"),"choice":"v0",
                "confidence":1.0,"probabilities":probabilities
            })
        })
        .collect();
    let mut body = json!({"model":"native-model","answers":answers,"usage":usage()});
    let result = DecisionsCodec::parse_response(body.clone(), &request)?;
    assert_eq!(DecisionsCodec::render_response(&result, &request)?, body);
    body["answers"][0]["probabilities"][0]["future"] = json!("x".repeat(64 * 1024));
    let error = DecisionsCodec::parse_response(body, &request)
        .err()
        .ok_or("oversized extension admitted")?;
    assert!(error.is_completed_decision_failure());
    assert_eq!(
        error.decision_usage().map(|usage| usage.prompt_tokens),
        Some(42)
    );
    Ok(())
}

#[test]
fn native_usage_counter_boundaries_are_enforced_before_retaining_billing_evidence() -> TestResult {
    let request = DecisionsCodec::parse_request(request())?;
    for counter in [
        "input",
        "output",
        "cache_read",
        "cache_write",
        "reasoning",
        "total",
    ] {
        for limit in [i32::MAX as u64, i32::MAX as u64 + 1] {
            let mut counters = json!({
                "input_tokens":limit,"output_tokens":0,"total_tokens":limit,
                "input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},
                "output_tokens_details":{"reasoning_tokens":0}
            });
            match counter {
                "total" => {
                    counters["input_tokens"] = json!(limit - 1);
                    counters["output_tokens"] = json!(1);
                }
                "output" | "reasoning" => {
                    counters["input_tokens"] = json!(0);
                    counters["output_tokens"] = json!(limit);
                    if counter == "reasoning" {
                        counters["output_tokens_details"]["reasoning_tokens"] = json!(limit);
                    }
                }
                "cache_read" => counters["input_tokens_details"]["cached_tokens"] = json!(limit),
                "cache_write" => {
                    counters["input_tokens_details"]["cache_write_tokens"] = json!(limit)
                }
                _ => {}
            }
            let mut body = response();
            body["usage"] = counters;
            if limit <= i32::MAX as u64 {
                DecisionsCodec::parse_response(body.clone(), &request)?;
            } else {
                let error = DecisionsCodec::parse_response(body.clone(), &request)
                    .err()
                    .ok_or("oversized usage admitted")?;
                assert!(error.is_completed_decision_failure());
                assert!(error.decision_usage().is_none());
            }
            body["answers"] = json!([]);
            let error = DecisionsCodec::parse_response(body, &request)
                .err()
                .ok_or("malformed answers admitted")?;
            assert_eq!(error.decision_usage().is_some(), limit <= i32::MAX as u64);
        }
    }
    Ok(())
}

#[test]
fn image_budget_and_inconsistent_usage_are_refused() -> TestResult {
    let mut body = request();
    let image = body["input"][0]["content"][1].clone();
    body["input"][0]["content"] = Value::Array(vec![image.clone(); 128]);
    DecisionsCodec::parse_request(body.clone())?;
    body["input"][0]["content"] = Value::Array(vec![image; 129]);
    assert!(DecisionsCodec::parse_request(body).is_err());
    let request = DecisionsCodec::parse_request(self::request())?;
    let mut body = response();
    body["usage"]["input_tokens_details"]["cached_tokens"] = json!(43);
    let error = DecisionsCodec::parse_response(body, &request)
        .err()
        .ok_or("usage admitted")?;
    assert!(error.decision_usage().is_none());
    assert!(error.is_completed_decision_failure());
    let mut body = response();
    body["answers"] = json!([
        {"type":"refusal","name":"check"},
        {"type":"refusal","name":null},
        {"type":"refusal","name":"severity"}
    ]);
    assert_eq!(
        DecisionsCodec::parse_response(body, &request)?
            .usage
            .prompt_tokens,
        42
    );
    Ok(())
}

#[test]
fn current_decisions_contract_round_trips_history_json_images_and_cache_controls() -> TestResult {
    let body = json!({
        "model":"gpt-6-luna",
        "input":[
            {"role":"system","content":"Evaluate the conversation."},
            {"role":"developer","content":[{"type":"input_text","text":"Use the evidence.",
                "prompt_cache_breakpoint":{"mode":"explicit"}}]},
            {"role":"user","content":[
                {"type":"input_json","data":{"ticket":{"charges":[49,49]}}},
                {"type":"input_image","image_url":"https://example.com/reference.png",
                    "prompt_cache_breakpoint":null}
            ]},
            {"role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Checking."}]},
            {"type":"function_call","call_id":"lookup-1","name":"orders.lookup","arguments":"{}",
                "id":null,"namespace":"orders","status":"completed"},
            {"type":"function_call_output","call_id":"lookup-1","output":[
                {"type":"input_text","text":"Two charges."},
                {"type":"input_image","image_url":"http://example.com/receipt.png"}
            ]},
            {"type":"custom_tool_call","call_id":"audit-1","name":"audit","input":"check"},
            {"type":"custom_tool_call_output","call_id":"audit-1","output":"duplicate confirmed"},
            {"role":"assistant","phase":"final_answer","content":[{"type":"refusal","refusal":"No action taken."}]}
        ],
        "questions":[{"type":"predicate","name":"duplicate","instructions":[
            {"type":"input_text","text":"Is the charge duplicated?"},
            {"type":"input_image","image_url":"https://example.com/candidate.png"},
            {"type":"input_json","data":[{"expected_charges":1}]}
        ]}],
        "prompt_cache_key":"tenant-1",
        "prompt_cache_options":{"mode":"explicit","ttl":"30m"},
        "safety_identifier":null
    });
    let request = DecisionsCodec::parse_request(body.clone())?;
    assert_eq!(
        serde_json::from_str::<Value>(DecisionsCodec::render_request_json(&request)?.get())?,
        body
    );
    assert_eq!(request.image_count(), 3);
    let mut covered = Vec::new();
    request.visit_text(|_, _, text| covered.push(text.to_owned()));
    let covered = covered.join("\n");
    for evidence in [
        "charges",
        "Two charges.",
        "orders.lookup",
        "{}",
        "duplicate confirmed",
        "No action taken.",
        "expected_charges",
    ] {
        assert!(
            covered.contains(evidence),
            "missing model-visible evidence: {evidence}"
        );
    }
    assert!(!covered.contains("tenant-1"));
    Ok(())
}

#[test]
fn current_decisions_contract_rejects_invalid_roles_tools_json_and_bounds() -> TestResult {
    let base = json!({"model":"native","input":"evidence",
        "questions":[{"type":"predicate","instructions":"Check."}]});
    let mut invalid = Vec::new();
    for input in [
        json!([{"role":"developer","content":[{"type":"input_json","data":{}}]}]),
        json!([{"role":"assistant","content":[{"type":"input_text","text":"wrong"}]}]),
        json!([{"role":"user","content":[{"type":"output_text","text":"wrong"}]}]),
        json!([{"role":"user","content":[{"type":"input_json","data":[1]}]}]),
        json!([{"type":"function_call_output","call_id":"missing","output":"orphan"}]),
        json!([{"type":"function_call","call_id":"x","name":"lookup","arguments":"{}"},
               {"type":"custom_tool_call_output","call_id":"x","output":"wrong kind"}]),
    ] {
        let mut body = base.clone();
        body["input"] = input;
        invalid.push(body);
    }
    for patch in [
        json!({"prompt_cache_key":"x".repeat(65)}),
        json!({"prompt_cache_options":{"ttl":"1h"}}),
        json!({"questions":[]}),
        json!({"questions":vec![json!({"type":"predicate","instructions":"Check."});401]}),
        json!({"questions":[{"type":"choice","instructions":"Pick.","choices":[{"value":"only"}]}]}),
        json!({"questions":[{"type":"score","instructions":"Rate.","levels":[{"label":"only"}]}]}),
        json!({"questions":[{"type":"predicate","instructions":[]}]}),
        json!({"questions":[{"type":"predicate","instructions":[{"type":"input_text","text":"Check.",
            "prompt_cache_breakpoint":{"mode":"explicit"}}]}]}),
    ] {
        let mut body = base.clone();
        body.as_object_mut()
            .ok_or("object")?
            .extend(patch.as_object().ok_or("patch")?.clone());
        invalid.push(body);
    }
    for body in invalid {
        assert!(DecisionsCodec::parse_request(body).is_err());
    }
    let mut body = base;
    body["questions"] = json!(vec![
        json!({"type":"predicate","instructions":"Check."});
        400
    ]);
    DecisionsCodec::parse_request(body)?;
    Ok(())
}

#[test]
fn json_evidence_limits_and_nullable_cache_controls_are_enforced() -> TestResult {
    let mut body = json!({"model":"native","input":[{"role":"user","content":[
        {"type":"input_json","data":{}}
    ]}],"questions":[{"type":"predicate","instructions":"Check."}],
        "prompt_cache_key":null,"prompt_cache_options":{"mode":null,"ttl":"30m"}});
    let request = DecisionsCodec::parse_request(body.clone())?;
    assert_eq!(
        serde_json::from_str::<Value>(DecisionsCodec::render_request_json(&request)?.get())?,
        body
    );
    let mut nested = json!({"value":true});
    for _ in 0..31 {
        nested = json!({"nested":nested});
    }
    body["input"][0]["content"][0]["data"] = nested.clone();
    DecisionsCodec::parse_request(body.clone())?;
    body["input"][0]["content"][0]["data"] = json!({"nested":nested});
    assert!(DecisionsCodec::parse_request(body.clone()).is_err());
    body["input"][0]["content"][0]["data"] = json!({"values":vec![true;10_000]});
    assert!(DecisionsCodec::parse_request(body.clone()).is_err());
    body["input"][0]["content"][0]["data"] = json!({"text":"x".repeat(256*1024)});
    assert!(DecisionsCodec::parse_request(body.clone()).is_err());
    body["input"][0]["content"][0]["data"] = json!({});
    body["prompt_cache_options"]["ttl"] = Value::Null;
    assert!(DecisionsCodec::parse_request(body).is_err());
    assert!(
        DecisionsCodec::parse_request(json!({
            "model":"legacy","state":{},"questions":{"q":{"type":"noul","instructions":"Check."}}
        }))
        .is_err()
    );
    Ok(())
}

#[derive(Default)]
struct SelectedAuth {
    refreshes: AtomicUsize,
    preparations: AtomicUsize,
}

#[async_trait::async_trait]
impl crate::gateway::providers::auth::AuthApplier for SelectedAuth {
    async fn apply(
        &self,
        mut request: reqwest::Request,
        target: &ModelTarget,
    ) -> crate::gateway::model::error::Result<reqwest::Request> {
        assert_eq!(target.account_label.as_deref(), Some("selected"));
        let value = if self.refreshes.load(Ordering::SeqCst) == 0 {
            "Bearer first-private"
        } else {
            "Bearer replacement-private"
        };
        request.headers_mut().insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_static(value),
        );
        Ok(request)
    }

    async fn prepare_body(
        &self,
        _body: &mut Value,
        _target: &ModelTarget,
    ) -> crate::gateway::model::error::Result<()> {
        self.preparations.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn refresh_after_unauthorized(
        &self,
        target: &ModelTarget,
        _rejected: Option<&reqwest::header::HeaderValue>,
    ) -> crate::gateway::model::error::Result<bool> {
        assert_eq!(target.account_label.as_deref(), Some("selected"));
        self.refreshes.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }
}

#[tokio::test]
async fn authentication_refresh_rebuilds_once_for_the_same_selected_account() -> TestResult {
    let server = MockServer::start().await;
    Mock::given(path("/decisions"))
        .and(header("authorization", "Bearer first-private"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    Mock::given(path("/decisions"))
        .and(header("authorization", "Bearer replacement-private"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response()))
        .mount(&server)
        .await;
    let auth = Arc::new(SelectedAuth::default());
    let client = HttpGateway::new(HttpTimeouts::default())?.with_auth_appliers(
        crate::gateway::providers::auth::AuthAppliers::new().with("fixture", auth.clone()),
    );
    let mut target = target(server.uri());
    target.account_label = Some("selected".into());
    let request = DecisionsCodec::parse_request(request())?;
    client
        .decide(&target, &request, &CancellationToken::new())
        .await?;
    assert_eq!(auth.refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(auth.preparations.load(Ordering::SeqCst), 2);
    assert!(
        server
            .received_requests()
            .await
            .is_some_and(|requests| requests.len() == 2)
    );
    Ok(())
}

#[tokio::test]
async fn malformed_answers_fail_http_without_replaying_or_exposing_credentials() -> TestResult {
    let server = MockServer::start().await;
    let mut body = response();
    body["answers"] = json!([{ "type":"private-key", "name":null }]);
    body["usage"]["echo"] = json!("private-key");
    Mock::given(path("/decisions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&server)
        .await;
    let client = HttpGateway::new(HttpTimeouts::default())?;
    let request = DecisionsCodec::parse_request(request())?;
    let error = client
        .decide(&target(server.uri()), &request, &CancellationToken::new())
        .await
        .err()
        .ok_or("malformed response succeeded")?;
    assert!(matches!(
        &error,
        ModelError::HttpResponse { status: 502, .. }
    ));
    assert!(!format!("{error:?}").contains("private-key"));
    assert_eq!(client.wait_for_settlements(1).await?, vec![(42, 0)]);
    assert!(
        server
            .received_requests()
            .await
            .is_some_and(|requests| requests.len() == 1)
    );
    Ok(())
}

#[tokio::test]
async fn selected_call_projects_model_without_mutating_source() -> TestResult {
    let server = MockServer::start().await;
    let request = DecisionsCodec::parse_request(request())?;
    let before = request.clone();
    let mut expected = self::request();
    expected["model"] = json!("native-model");
    Mock::given(method("POST"))
        .and(path("/decisions"))
        .and(header("authorization", "Bearer private-key"))
        .and(body_json(expected))
        .respond_with(ResponseTemplate::new(200).set_body_json(response()))
        .mount(&server)
        .await;
    let client = HttpGateway::new(HttpTimeouts::default())?;
    let result = client
        .decide(&target(server.uri()), &request, &CancellationToken::new())
        .await?;
    assert_eq!(result.model, "native-model");
    assert_eq!(request, before);
    assert!(
        server
            .received_requests()
            .await
            .is_some_and(|requests| requests.len() == 1)
    );
    Ok(())
}

#[tokio::test]
async fn operation_mismatch_and_cancellation_stop_before_dispatch() -> TestResult {
    let server = MockServer::start().await;
    let request = DecisionsCodec::parse_request(request())?;
    let client = HttpGateway::new(HttpTimeouts::default())?;
    let mut wrong = target(server.uri());
    wrong.api_protocol = ApiProtocol::Responses;
    assert!(
        client
            .decide(&wrong, &request, &CancellationToken::new())
            .await
            .is_err()
    );
    for provider in ["google-ai", "vertex"] {
        let mut retired = target(server.uri());
        retired.provider_name = provider.into();
        assert!(matches!(
            client
                .decide(&retired, &request, &CancellationToken::new())
                .await,
            Err(ModelError::HttpResponse { status: 500, .. })
        ));
    }
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    assert!(matches!(
        client
            .decide(&target(server.uri()), &request, &cancellation)
            .await,
        Err(ModelError::Cancelled)
    ));
    let received = server
        .received_requests()
        .await
        .ok_or("requests unavailable")?;
    assert!(received.is_empty());
    Ok(())
}

#[tokio::test]
async fn admitted_native_io_cancels_and_times_out_without_replay() -> TestResult {
    use std::time::Duration;
    for cancel in [true, false] {
        let server = MockServer::start().await;
        let (sender, mut admitted) = tokio::sync::mpsc::unbounded_channel();
        Mock::given(path("/decisions"))
            .respond_with(move |_request: &wiremock::Request| {
                let _ = sender.send(());
                ResponseTemplate::new(200)
                    .set_body_json(response())
                    .set_delay(Duration::from_secs(2))
            })
            .mount(&server)
            .await;
        let timeouts = HttpTimeouts {
            read: if cancel {
                Duration::from_secs(10)
            } else {
                Duration::from_millis(300)
            },
            ..Default::default()
        };
        let client = HttpGateway::new(timeouts)?;
        let native = DecisionsCodec::parse_request(request())?;
        let selected = target(server.uri());
        let cancellation = CancellationToken::new();
        let call_cancel = cancellation.clone();
        let call =
            tokio::spawn(async move { client.decide(&selected, &native, &call_cancel).await });
        tokio::time::timeout(Duration::from_secs(2), admitted.recv())
            .await?
            .ok_or("upstream admission missing")?;
        if cancel {
            cancellation.cancel();
        }
        let error = tokio::time::timeout(Duration::from_secs(2), call)
            .await??
            .err()
            .ok_or("held request succeeded")?;
        if cancel {
            assert!(matches!(error, ModelError::Cancelled));
        } else {
            assert!(matches!(
                error,
                ModelError::HttpResponse { status: 504, .. }
            ));
        }
        assert!(
            server
                .received_requests()
                .await
                .is_some_and(|requests| requests.len() == 1)
        );
    }
    Ok(())
}
