use bitrouter_ai::tenancy::{
    execution::ExecutionReceipt,
    usage_evidence::{ExecutionUsageEvidence, UsageEvidenceCapabilities},
    validation::Validate,
};
use serde_json::{Value, json};
type TestResult = Result<(), Box<dyn std::error::Error>>;
fn document() -> Value {
    json!({"dispatch":{"mode":"strict"},"installation_id":"installation","tenant_id":"tenant","execution_id":"execution","capture":"captured","extractor_version":1,"estimation":"not_captured","estimate":null,"parent_execution_id":null,"child_execution_ids":[],"attempts":[{"attempt_id":"attempt","target":null,"outcome":"unknown","terminal_observed":false}],"frames":[{"sequence":0,"attempt_id":"attempt","protocol":"messages","source":"message_delta","semantics":"snapshot","quantities":[{"dimension":"output_tokens","value":0}],"unsupported":false,"invalid":false}],"truncated":false,"dropped_frames":0})
}
fn valid(value: Value) -> bool {
    serde_json::from_value::<ExecutionUsageEvidence>(value)
        .is_ok_and(|value| value.validate().is_ok())
}

#[test]
fn validated_json_preserves_the_wire_bytes_and_validation_errors() -> TestResult {
    let mut evidence: ExecutionUsageEvidence = serde_json::from_value(document())?;
    assert_eq!(
        evidence.to_validated_json()?,
        serde_json::to_string(&evidence)?
    );
    evidence.frames[0].sequence = 1;
    assert_eq!(
        evidence.to_validated_json().err(),
        evidence.validate().err()
    );
    assert!(evidence.to_validated_json().is_err());
    Ok(())
}

#[test]
fn validated_json_rejects_an_oversized_document_with_valid_frame_counts() -> TestResult {
    use bitrouter_ai::tenancy::usage_evidence::MAX_ATTEMPT_FRAMES;
    const MAX_FRAMES: usize = 512;
    const MAX_BYTES: usize = 256 * 1024;
    let mut input = document();
    let quantities = [
        "input_tokens",
        "output_tokens",
        "total_tokens",
        "cache_read_tokens",
        "cache_write_tokens",
        "reasoning_tokens",
        "input_audio_tokens",
        "output_audio_tokens",
    ]
    .map(|dimension| json!({"dimension": dimension, "value": 9007199254740991_u64}));
    input["frames"][0]["quantities"] = json!(quantities);
    let mut evidence: ExecutionUsageEvidence = serde_json::from_value(input)?;
    let attempt = evidence.attempts.remove(0);
    let frame = evidence.frames.remove(0);
    for i in 0..MAX_FRAMES / MAX_ATTEMPT_FRAMES {
        let mut attempt = attempt.clone();
        attempt.attempt_id = format!("attempt-{i}").try_into()?;
        for _ in 0..MAX_ATTEMPT_FRAMES {
            let mut frame = frame.clone();
            frame.sequence = evidence.frames.len().try_into()?;
            frame.attempt_id = attempt.attempt_id.clone();
            evidence.frames.push(frame);
        }
        evidence.attempts.push(attempt);
    }
    assert!(serde_json::to_vec(&evidence)?.len() > MAX_BYTES);
    let error = evidence
        .validate()
        .err()
        .ok_or("accepted oversized evidence")?;
    assert_eq!(
        error.to_string(),
        "invalid tenancy contract: serialized byte limit"
    );
    assert_eq!(evidence.to_validated_json().err(), Some(error));
    Ok(())
}
#[test]
fn required_fields_zero_absence_and_exact_numbers() -> TestResult {
    assert!(valid(document()));
    let value = document();
    let keys = value
        .as_object()
        .ok_or("object")?
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    for key in keys {
        let mut missing = value.clone();
        missing.as_object_mut().ok_or("object")?.remove(&key);
        assert!(!valid(missing), "missing {key}");
    }
    let mut missing = document();
    missing["frames"][0]["quantities"][0]
        .as_object_mut()
        .ok_or("quantity")?
        .remove("value");
    assert!(!valid(missing));
    for token in ["-1", "9007199254740992", "9007199254740990.9", "0.1"] {
        let raw = serde_json::to_string(&document())?
            .replace("\"value\":0", &format!("\"value\":{token}"));
        assert!(serde_json::from_str::<ExecutionUsageEvidence>(&raw).is_err());
    }
    let raw = serde_json::to_string(&document())?.replace("\"value\":0", "\"value\":0e0");
    serde_json::from_str::<ExecutionUsageEvidence>(&raw)?.validate()?;
    let mut absent = document();
    absent["frames"][0]["quantities"] = json!([]);
    assert!(valid(absent));
    let mut invalid = document();
    invalid["frames"][0]["quantities"][0]["value"] = Value::Null;
    assert!(!valid(invalid.clone()));
    invalid["frames"][0]["invalid"] = true.into();
    assert!(valid(invalid));
    Ok(())
}
#[test]
fn rejects_forged_order_duplicate_dimensions_unknown_fields_and_unsupported_versions() {
    for (pointer, replacement) in [
        ("/dispatch/mode", json!("unknown")),
        ("/capture", json!("unknown")),
        ("/extractor_version", json!(2)),
        ("/frames/0/sequence", json!(1)),
        ("/frames/0/attempt_id", json!("foreign")),
        ("/frames/0/source", json!("chat_chunk")),
        ("/frames/0/semantics", json!("delta")),
        ("/dropped_frames", json!(1)),
        ("/attempts/0/terminal_observed", json!(true)),
    ] {
        let mut v = document();
        if let Some(value) = v.pointer_mut(pointer) {
            *value = replacement;
        }
        assert!(!valid(v), "{pointer}");
    }
    let mut extra = document();
    extra["secret"] = json!("never accepted");
    assert!(!valid(extra));
    let mut duplicate = document();
    duplicate["frames"][0]["quantities"] =
        json!([{"dimension":"output_tokens","value":0},{"dimension":"output_tokens","value":1}]);
    assert!(!valid(duplicate));
}
#[test]
fn v1_receipt_rejects_evidence_fields_and_new_capabilities_are_separate() -> TestResult {
    let capabilities = UsageEvidenceCapabilities::new("installation".try_into()?);
    capabilities.validate()?;
    let receipt = json!({"dispatch":{"mode":"strict"},"installation_id":"installation","tenant_id":"tenant","principal_id":"principal","execution_id":"execution","correlation_id":"correlation","execution_revision":"revision","state":"unknown","outcome":"unknown","attempts":[],"usage":{"input_tokens":null,"output_tokens":null,"cache_read_tokens":null,"cache_write_tokens":null,"reasoning_tokens":null,"provenance":"unknown","complete":false},"recorded_at":"2026-10-25T00:00:00Z"});
    serde_json::from_value::<ExecutionReceipt>(receipt.clone())?.validate()?;
    let mut widened = receipt;
    widened["usage_evidence"] = document();
    assert!(serde_json::from_value::<ExecutionReceipt>(widened).is_err());
    assert!(
        serde_json::from_value::<bitrouter_ai::tenancy::operation::TenantCapabilities>(
            serde_json::to_value(capabilities)?
        )
        .is_err()
    );
    Ok(())
}
#[cfg(feature = "schema")]
#[test]
fn dedicated_packaged_schemas_are_the_exported_schemas() -> TestResult {
    for (exported, packaged) in [
        (
            serde_json::to_value(schemars::schema_for!(ExecutionUsageEvidence))?,
            include_str!("../src/tenancy/usage_evidence/execution.schema.json"),
        ),
        (
            serde_json::to_value(schemars::schema_for!(UsageEvidenceCapabilities))?,
            include_str!("../src/tenancy/usage_evidence/capabilities.schema.json"),
        ),
    ] {
        let packaged: Value = serde_json::from_str(packaged)?;
        assert_eq!(exported["properties"], packaged["properties"]);
        assert_eq!(exported["required"], packaged["required"]);
        assert_eq!(exported["additionalProperties"], json!(false));
    }
    Ok(())
}

#[test]
fn estimates_require_algorithm_version_coverage_and_exact_numeric_inputs() -> TestResult {
    let mut value = document();
    value["estimation"] = json!("captured");
    assert!(!valid(value.clone()));
    value["estimate"] = json!({"algorithm":"stream_character_ceiling","version":1,"characters_per_token":4,"coverage":"prompt_text_and_observed_text_reasoning","trigger":"disconnected","prompt_characters":5,"output_characters":9,"input_tokens":2,"output_tokens":3});
    assert!(valid(value.clone()));
    for (field, replacement) in [
        ("version", json!(2)),
        ("characters_per_token", json!(3)),
        ("input_tokens", json!(1)),
        ("output_tokens", json!(2)),
        ("coverage", json!("all_provider_work")),
    ] {
        let mut invalid = value.clone();
        invalid["estimate"][field] = replacement;
        assert!(!valid(invalid));
    }
    value["parent_execution_id"] = json!("execution");
    assert!(!valid(value));
    Ok(())
}

#[test]
fn unavailable_capture_is_distinct_and_cannot_claim_observations() -> TestResult {
    let mut value = document();
    value["capture"] = json!("unavailable");
    assert!(!valid(value.clone()));
    value["attempts"] = json!([]);
    value["frames"] = json!([]);
    assert!(valid(value.clone()));
    let decoded: ExecutionUsageEvidence = serde_json::from_value(value.clone())?;
    assert_eq!(
        decoded.capture,
        bitrouter_ai::tenancy::usage_evidence::Capture::Unavailable
    );
    for (field, replacement) in [
        ("parent_execution_id", json!("parent")),
        ("child_execution_ids", json!(["child"])),
        ("estimation", json!("not_used")),
    ] {
        let mut invalid = value.clone();
        invalid[field] = replacement;
        assert!(!valid(invalid), "{field}");
    }
    value["truncated"] = json!(true);
    value["dropped_frames"] = json!(1);
    assert!(!valid(value));
    #[cfg(feature = "schema")]
    {
        let schema: Value = serde_json::from_str(include_str!(
            "../src/tenancy/usage_evidence/execution.schema.json"
        ))?;
        assert_eq!(
            schema["properties"]["capture"]["enum"],
            json!(["captured", "unavailable"])
        );
        let condition = &schema["allOf"][0]["if"]["properties"]["capture"];
        assert!(
            condition["const"] == json!("unavailable")
                || condition["enum"] == json!(["unavailable"])
        );
    }
    Ok(())
}

fn with_finish(outcome: &str, terminal: bool, finish: &str) -> Value {
    let mut value = document();
    value["attempts"][0]["outcome"] = json!(outcome);
    value["attempts"][0]["terminal_observed"] = json!(terminal);
    value["attempts"][0]["finish"] = json!(finish);
    value
}

#[test]
fn documents_without_finish_keep_their_exact_bytes() -> TestResult {
    // Receipts captured before finish capture omit the field on every attempt.
    let legacy = serde_json::to_string(&document())?;
    let decoded: ExecutionUsageEvidence = serde_json::from_str(&legacy)?;
    assert!(
        decoded
            .attempts
            .iter()
            .all(|attempt| attempt.finish.is_none())
    );
    assert_eq!(decoded.to_validated_json()?, legacy);
    let mut completed = document();
    completed["attempts"][0]["outcome"] = json!("completed");
    completed["attempts"][0]["terminal_observed"] = json!(true);
    let legacy = serde_json::to_string(&completed)?;
    let decoded: ExecutionUsageEvidence = serde_json::from_str(&legacy)?;
    assert_eq!(decoded.to_validated_json()?, legacy);
    Ok(())
}

#[test]
fn finish_is_a_closed_wire_enum_that_round_trips() -> TestResult {
    use bitrouter_ai::tenancy::usage_evidence::Finish;
    for (wire, finish) in [
        ("stop", Finish::Stop),
        ("length", Finish::Length),
        ("tool_calls", Finish::ToolCalls),
        ("content_filter", Finish::ContentFilter),
        ("error", Finish::Error),
        ("other", Finish::Other),
        ("absent", Finish::Absent),
    ] {
        let raw = serde_json::to_string(&with_finish("completed", true, wire))?;
        let decoded: ExecutionUsageEvidence = serde_json::from_str(&raw)?;
        assert_eq!(decoded.attempts[0].finish, Some(finish), "{wire}");
        assert_eq!(decoded.to_validated_json()?, raw, "{wire}");
    }
    for invalid in ["end_turn", "STOP", "", "tool_use"] {
        let raw = serde_json::to_string(&with_finish("completed", true, invalid))?;
        assert!(serde_json::from_str::<ExecutionUsageEvidence>(&raw).is_err());
    }
    let mut non_string = with_finish("completed", true, "stop");
    non_string["attempts"][0]["finish"] = json!(null);
    assert!(serde_json::from_value::<ExecutionUsageEvidence>(non_string).is_err());
    Ok(())
}

#[test]
fn finish_is_bound_to_the_validated_terminal_and_outcome() {
    // Only a validated terminal commits a finish.
    assert!(valid(with_finish("unknown", false, "absent")));
    assert!(valid(with_finish("completed", false, "absent")));
    for finish in ["stop", "length", "error", "other"] {
        assert!(!valid(with_finish("unknown", false, finish)), "{finish}");
        assert!(!valid(with_finish("failed", false, finish)), "{finish}");
    }
    // Every validated failure is a provider error terminal.
    assert!(valid(with_finish("failed", true, "error")));
    for finish in [
        "stop",
        "length",
        "tool_calls",
        "content_filter",
        "other",
        "absent",
    ] {
        assert!(!valid(with_finish("failed", true, finish)), "{finish}");
    }
    // Completed terminals keep the reported finish, including none (Decisions).
    for finish in [
        "stop",
        "length",
        "tool_calls",
        "content_filter",
        "other",
        "absent",
    ] {
        assert!(valid(with_finish("completed", true, finish)), "{finish}");
    }
}

#[test]
fn finish_capture_cannot_be_mixed_within_a_document() {
    let mut mixed = with_finish("unknown", false, "absent");
    let mut legacy = document()["attempts"][0].clone();
    legacy["attempt_id"] = json!("legacy");
    if let Some(attempts) = mixed["attempts"].as_array_mut() {
        attempts.push(legacy.clone());
    }
    assert!(!valid(mixed));
    let mut both = with_finish("unknown", false, "absent");
    legacy["finish"] = json!("absent");
    if let Some(attempts) = both["attempts"].as_array_mut() {
        attempts.push(legacy);
    }
    assert!(valid(both));
}

#[test]
fn capabilities_advertise_finish_capture_as_schema_version_two() -> TestResult {
    let capabilities = UsageEvidenceCapabilities::new("installation".try_into()?);
    assert_eq!(capabilities.schema_version, 2);
    capabilities.validate()?;
    let mut previous = serde_json::to_value(&capabilities)?;
    previous["schema_version"] = json!(1);
    let previous: UsageEvidenceCapabilities = serde_json::from_value(previous)?;
    assert!(previous.validate().is_err());
    Ok(())
}
