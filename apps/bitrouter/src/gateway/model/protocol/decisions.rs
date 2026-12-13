//! Native Decisions JSON codec and transport, separate from generation/SSE.

use std::collections::{BTreeMap, HashSet};

use serde_json::{Map, Value};

use crate::gateway::model::error::{ModelError, Result};
use crate::gateway::model::protocol::Transport;
use crate::gateway::model::target::ModelTarget;
use bitrouter_ai::decisions::{
    DecisionAnswer, DecisionChoiceValue, DecisionQuestion, DecisionRequest,
    DecisionResponseFailure, DecisionResult,
};
use bitrouter_ai::types::{ApiProtocol, Usage, UsageOrigin};

/// Rounding tolerance for native probability totals and weighted scores.
const DISTRIBUTION_TOLERANCE: f64 = 0.0001;
/// Combined additive response-field budget; oversized extensions fail delivery.
const EXTENSION_BYTES: usize = 64 * 1024;

mod request;
use request::validate_request;

/// Bidirectional native JSON conversion with no synthetic generation payload.
pub struct DecisionsCodec;

impl DecisionsCodec {
    /// Decode strict original JSON before an ordinary Value can round evidence.
    pub fn parse_request_json(body: &str) -> Result<DecisionRequest> {
        let request: DecisionRequest =
            serde_json::from_str(body).map_err(|_| request_error("request structure"))?;
        validate_request(&request)?;
        Ok(request)
    }

    /// Produce the exact native request document, including opaque JSON data.
    pub fn render_request_json(
        request: &DecisionRequest,
    ) -> Result<Box<serde_json::value::RawValue>> {
        validate_request(request)?;
        serde_json::value::to_raw_value(request).map_err(|_| request_error("request structure"))
    }

    /// Parse native evidence/questions, refusing unknown fields without echoing them.
    pub fn parse_request(body: Value) -> Result<DecisionRequest> {
        let request: DecisionRequest =
            serde_json::from_value(body).map_err(|_| request_error("request structure"))?;
        validate_request(&request)?;
        Ok(request)
    }

    /// Decode a complete response, retaining usable usage before validating answers.
    pub fn parse_response(body: Value, request: &DecisionRequest) -> Result<DecisionResult> {
        let usage = body.get("usage").and_then(|raw| decode_usage(raw).ok());
        let fail = |location: &str| completed_error(location, usage.clone());
        let object = body.as_object().ok_or_else(|| fail("response structure"))?;
        let model = object
            .get("model")
            .and_then(Value::as_str)
            .ok_or_else(|| fail("model"))?
            .to_owned();
        let raw_answers = object
            .get("answers")
            .and_then(Value::as_array)
            .ok_or_else(|| fail("answers"))?;
        if raw_answers
            .iter()
            .any(|answer| answer.get("name").is_none())
        {
            return Err(fail("answers.name"));
        }
        let answers: Vec<DecisionAnswer> =
            serde_json::from_value(Value::Array(raw_answers.clone()))
                .map_err(|_| fail("answers structure"))?;
        validate_answers(&answers, request).map_err(|location| fail(&location))?;
        let extensions = object
            .iter()
            .filter(|(key, _)| !matches!(key.as_str(), "model" | "answers" | "usage"))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let result = DecisionResult {
            model,
            answers,
            usage: usage.clone().ok_or_else(|| fail("usage"))?,
            extensions,
        };
        validate_extensions(&result).map_err(fail)?;
        Ok(result)
    }

    /// Render native results, preserving additive fields and original usage.
    pub fn render_response(result: &DecisionResult, request: &DecisionRequest) -> Result<Value> {
        validate_answers(&result.answers, request)
            .map_err(|location| completed_error(&location, Some(result.usage.clone())))?;
        validate_extensions(result)
            .map_err(|location| completed_error(location, Some(result.usage.clone())))?;
        let mut object: Map<String, Value> = result.extensions.clone().into_iter().collect();
        object.insert("model".into(), Value::String(result.model.clone()));
        object.insert(
            "answers".into(),
            serde_json::to_value(&result.answers)
                .map_err(|_| completed_error("answers structure", Some(result.usage.clone())))?,
        );
        let raw = result
            .usage
            .raw
            .as_deref()
            .ok_or_else(|| completed_error("usage", None))?;
        let decoded_usage = decode_usage(raw).map_err(|_| completed_error("usage", None))?;
        if decoded_usage != result.usage {
            return Err(completed_error("usage consistency", Some(decoded_usage)));
        }
        object.insert("usage".into(), raw.clone());
        Ok(Value::Object(object))
    }
}

/// Native JSON POST transport; it is not registered as a generative adapter.
pub struct DecisionsTransport;

#[async_trait::async_trait]
impl Transport for DecisionsTransport {
    fn protocol(&self) -> ApiProtocol {
        ApiProtocol::Decisions
    }

    fn endpoint_url(&self, target: &ModelTarget, _stream: bool) -> String {
        format!("{}/decisions", target.api_base.trim_end_matches('/'))
    }

    async fn authorise(
        &self,
        mut request: reqwest::Request,
        target: &ModelTarget,
    ) -> Result<reqwest::Request> {
        let mut value =
            reqwest::header::HeaderValue::from_str(&format!("Bearer {}", target.api_key)).map_err(
                |_| ModelError::invalid_credential("invalid Decisions authorization header"),
            )?;
        value.set_sensitive(true);
        request
            .headers_mut()
            .insert(reqwest::header::AUTHORIZATION, value);
        Ok(request)
    }
}

fn request_error(location: &str) -> ModelError {
    ModelError::invalid_request(format!(
        "unsupported or invalid Decisions field at {location}"
    ))
}

fn completed_error(location: &str, usage: Option<Usage>) -> ModelError {
    // Canonical fields supplied by a custom executor are not independent
    // accounting proof. Re-decode valid provider usage before retaining it.
    let usage = usage.and_then(|usage| {
        let raw = usage.raw.as_deref()?;
        let mut decoded = decode_usage(raw).ok()?;
        if usage_extension_bytes(raw).ok()? > EXTENSION_BYTES {
            decoded.raw = Some(Box::new(known_usage_fields(raw)));
        }
        Some(decoded)
    });
    ModelError::DecisionResponse {
        failure: DecisionResponseFailure {
            message: format!("invalid Decisions field at {location}"),
            usage: usage.map(Box::new),
        },
    }
}

fn probability(value: f64) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}

fn validate_answers(
    answers: &[DecisionAnswer],
    request: &DecisionRequest,
) -> std::result::Result<(), String> {
    if answers.len() != request.questions.len() {
        return Err("answers cardinality".into());
    }
    for (index, (answer, question)) in answers.iter().zip(&request.questions).enumerate() {
        let location = format!("answers[{index}]");
        if answer.name() != question.name() {
            return Err(format!("{location}.name"));
        }
        match (answer, question) {
            (DecisionAnswer::Refusal { .. }, _) => {}
            (
                DecisionAnswer::Predicate {
                    probability: value, ..
                },
                DecisionQuestion::Predicate { .. },
            ) if probability(*value) => {}
            (
                DecisionAnswer::Choice {
                    choice,
                    probabilities,
                    confidence,
                    ..
                },
                DecisionQuestion::Choice { choices, .. },
            ) => {
                let mut seen: HashSet<&DecisionChoiceValue> = HashSet::new();
                if !confidence.is_finite()
                    || !choices.iter().any(|option| &option.value == choice)
                    || probabilities.len() != choices.len()
                    || probabilities.iter().any(|entry| {
                        !probability(entry.probability)
                            || !seen.insert(&entry.value)
                            || !choices.iter().any(|option| option.value == entry.value)
                    })
                    || (probabilities
                        .iter()
                        .map(|entry| entry.probability)
                        .sum::<f64>()
                        - 1.0)
                        .abs()
                        > DISTRIBUTION_TOLERANCE
                {
                    return Err(location);
                }
            }
            (
                DecisionAnswer::Score {
                    score,
                    probabilities,
                    confidence,
                    ..
                },
                DecisionQuestion::Score { levels, .. },
            ) => {
                let mut seen = HashSet::new();
                if !score.is_finite()
                    || *score < 0.0
                    || *score > levels.len().saturating_sub(1) as f64
                    || !confidence.is_finite()
                    || probabilities.len() != levels.len()
                    || probabilities.iter().any(|entry| {
                        !probability(entry.probability)
                            || !seen.insert(entry.value)
                            || levels
                                .get(entry.value as usize)
                                .is_none_or(|level| level.label != entry.label)
                    })
                    || (probabilities
                        .iter()
                        .map(|entry| entry.probability)
                        .sum::<f64>()
                        - 1.0)
                        .abs()
                        > DISTRIBUTION_TOLERANCE
                    || (probabilities
                        .iter()
                        .map(|entry| entry.probability * f64::from(entry.value))
                        .sum::<f64>()
                        - score)
                        .abs()
                        > DISTRIBUTION_TOLERANCE
                {
                    return Err(location);
                }
            }
            _ => return Err(location),
        }
    }
    Ok(())
}

fn usage_counter(object: &Value, field: &str) -> std::result::Result<u64, ()> {
    object
        .get(field)
        .and_then(Value::as_u64)
        .filter(|value| *value <= i32::MAX as u64)
        .ok_or(())
}

fn decode_usage(raw: &Value) -> std::result::Result<Usage, ()> {
    let input = usage_counter(raw, "input_tokens")?;
    let output = usage_counter(raw, "output_tokens")?;
    let total = usage_counter(raw, "total_tokens")?;
    if input.checked_add(output) != Some(total) {
        return Err(());
    }
    let input_details = raw.get("input_tokens_details").ok_or(())?;
    let output_details = raw.get("output_tokens_details").ok_or(())?;
    let usage = Usage {
        prompt_tokens: input,
        completion_tokens: output,
        cache_read_tokens: usage_counter(input_details, "cached_tokens")?,
        cache_write_tokens: usage_counter(input_details, "cache_write_tokens")?,
        reasoning_tokens: usage_counter(output_details, "reasoning_tokens")?,
        origin: UsageOrigin::ProviderReported,
        raw: Some(Box::new(raw.clone())),
        ..Default::default()
    };
    usage.normalized_buckets().map_err(|_| ())?;
    Ok(usage)
}

fn extension_bytes<K: serde::Serialize, V: serde::Serialize>(
    extensions: &BTreeMap<K, V>,
) -> std::result::Result<usize, &'static str> {
    // Empty projection containers are native codec bookkeeping, not additions
    // from the provider. Native batch size must not consume this budget.
    if extensions.is_empty() {
        return Ok(0);
    }
    serde_json::to_vec(extensions)
        .map(|bytes| bytes.len())
        .map_err(|_| "extensions")
}

fn validate_extensions(result: &DecisionResult) -> std::result::Result<(), &'static str> {
    let mut size = extension_bytes(&result.extensions)?;
    if let Some(raw) = result.usage.raw.as_deref() {
        size = size.saturating_add(usage_extension_bytes(raw)?);
    }
    if result
        .extensions
        .keys()
        .any(|key| matches!(key.as_str(), "model" | "answers" | "usage"))
    {
        return Err("extensions");
    }
    for answer in &result.answers {
        let (extensions, reserved): (&BTreeMap<String, Value>, &[&str]) = match answer {
            DecisionAnswer::Predicate { extensions, .. } => {
                (extensions, &["type", "name", "probability"])
            }
            DecisionAnswer::Choice {
                extensions,
                probabilities,
                ..
            } => {
                for entry in probabilities {
                    if entry
                        .extensions
                        .keys()
                        .any(|key| matches!(key.as_str(), "value" | "probability"))
                    {
                        return Err("extensions");
                    }
                    size = size.saturating_add(extension_bytes(&entry.extensions)?);
                }
                (
                    extensions,
                    &["type", "name", "choice", "probabilities", "confidence"],
                )
            }
            DecisionAnswer::Score {
                extensions,
                probabilities,
                ..
            } => {
                for entry in probabilities {
                    if entry
                        .extensions
                        .keys()
                        .any(|key| matches!(key.as_str(), "value" | "label" | "probability"))
                    {
                        return Err("extensions");
                    }
                    size = size.saturating_add(extension_bytes(&entry.extensions)?);
                }
                (
                    extensions,
                    &["type", "name", "score", "probabilities", "confidence"],
                )
            }
            DecisionAnswer::Refusal { extensions, .. } => (extensions, &["type", "name"]),
        };
        if extensions
            .keys()
            .any(|key| reserved.contains(&key.as_str()))
        {
            return Err("extensions");
        }
        size = size.saturating_add(extension_bytes(extensions)?);
    }
    if size > EXTENSION_BYTES {
        return Err("extensions size");
    }
    Ok(())
}

fn usage_extension_bytes(raw: &Value) -> std::result::Result<usize, &'static str> {
    fn extra_bytes(value: &Value, known: &[&str]) -> std::result::Result<usize, &'static str> {
        let fields = value.as_object().ok_or("usage extensions")?;
        let extras = fields
            .iter()
            .filter(|(key, _)| !known.contains(&key.as_str()))
            .collect::<BTreeMap<_, _>>();
        extension_bytes(&extras)
    }
    let mut bytes = extra_bytes(
        raw,
        &[
            "input_tokens",
            "output_tokens",
            "total_tokens",
            "input_tokens_details",
            "output_tokens_details",
        ],
    )?;
    for (field, known) in [
        (
            "input_tokens_details",
            &["cached_tokens", "cache_write_tokens"][..],
        ),
        ("output_tokens_details", &["reasoning_tokens"][..]),
    ] {
        bytes = bytes.saturating_add(extra_bytes(
            raw.get(field).ok_or("usage extensions")?,
            known,
        )?);
    }
    Ok(bytes)
}

/// Invalid oversized additive metadata is not retained as unbounded evidence;
/// the original required counters remain available on the completed failure.
fn known_usage_fields(raw: &Value) -> Value {
    let mut fields = Map::new();
    for key in ["input_tokens", "output_tokens", "total_tokens"] {
        if let Some(value) = raw.get(key) {
            fields.insert(key.into(), value.clone());
        }
    }
    for (field, known) in [
        (
            "input_tokens_details",
            &["cached_tokens", "cache_write_tokens"][..],
        ),
        ("output_tokens_details", &["reasoning_tokens"][..]),
    ] {
        let mut details = Map::new();
        for key in known {
            if let Some(value) = raw.get(field).and_then(|details| details.get(*key)) {
                details.insert((*key).into(), value.clone());
            }
        }
        fields.insert(field.into(), Value::Object(details));
    }
    Value::Object(fields)
}
