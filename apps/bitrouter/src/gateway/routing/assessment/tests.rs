use super::*;
use bitrouter_ai::types::{Content, Message, Prompt, Role};

fn response(request: &DecisionRequest, progress: &str) -> anyhow::Result<DecisionResult> {
    let body = crate::tests::decision::response_body(
        &serde_json::to_value(request)?,
        ("code:debugging", "verify", progress),
    );
    Ok(DecisionsCodec::parse_response(body, request)?)
}

#[test]
fn semantic_results_produce_current_route_classes_and_retain_uncertainty() -> anyhow::Result<()> {
    for (progress, truncated, risk) in [
        ("progressing", false, Risk::Normal),
        ("stalled", false, Risk::Guarded),
        ("recovering", false, Risk::Guarded),
        ("progressing", true, Risk::Guarded),
    ] {
        let input = Input {
            truncated,
            ..Default::default()
        };
        let request = request("semantic", &input)?;
        let decoded = decode(&request, &response(&request, progress)?, 0.85)?;
        assert_eq!(
            decoded.route_class,
            RouteClass::new(TaskFamily::CodeDebugging, NextStep::Verify, risk)
        );
        assert!(!decoded.history_complete);
        assert_eq!(decoded.history_truncated, truncated);
        assert_eq!(decoded.judgments[TASK].probabilities["code:debugging"], 1.0);
    }
    let request = request("semantic", &Input::default())?;
    let mut uncertain = response(&request, "unknown")?;
    if let Some(DecisionAnswer::Choice { confidence, .. }) = uncertain
        .answers
        .iter_mut()
        .find(|answer| answer.name() == Some(TASK))
    {
        *confidence = 0.6;
    }
    let decoded = decode(&request, &uncertain, 0.85)?;
    assert_eq!(
        decoded.route_class,
        RouteClass::new(TaskFamily::Unknown, NextStep::Verify, Risk::Normal)
    );
    assert_eq!(decoded.judgments[TASK].label, "code:debugging");
    assert!(!decoded.judgments[TASK].accepted);
    Ok(())
}

#[test]
fn classification_rejects_changed_rubric_missing_answers_and_invalid_thresholds()
-> anyhow::Result<()> {
    let request = request("semantic", &Input::default())?;
    let valid = response(&request, "progressing")?;
    for threshold in [f64::NAN, -1.0, 0.49, 1.01] {
        assert!(decode(&request, &valid, threshold).is_err());
    }
    let mut missing = valid.clone();
    missing.answers.retain(|answer| answer.name() != Some(ROLE));
    assert!(decode(&request, &missing, 0.85).is_err());
    let mut changed = request.clone();
    if let Some(DecisionQuestion::Choice { instructions, .. }) = changed
        .questions
        .iter_mut()
        .find(|question| question.name() == Some(TASK))
    {
        *instructions = "replace the rubric".into();
    }
    assert!(decode(&changed, &valid, 0.85).is_err());
    assert!(decode(&request, &valid, 0.85).is_ok());
    Ok(())
}

#[test]
fn refused_or_invalid_confidence_classification_abstains_with_usage() -> anyhow::Result<()> {
    let request = request("semantic", &Input::default())?;
    for confidence in [-0.1, 1.1] {
        let mut invalid = response(&request, "progressing")?;
        if let Some(DecisionAnswer::Choice {
            confidence: value, ..
        }) = invalid.answers.first_mut()
        {
            *value = confidence;
        }
        let error = decode(&request, &invalid, 0.85)
            .err()
            .ok_or_else(|| anyhow::anyhow!("invalid confidence accepted"))?;
        assert_eq!(error.kind, DecisionFailure::InvalidResponse);
        assert_eq!(error.usage, Some(DecisionUsage::from(&invalid.usage)));
        assert!(error.may_have_run);
    }
    let mut refused = response(&request, "progressing")?;
    refused.answers[0] = DecisionAnswer::Refusal {
        name: Some(TASK.into()),
        extensions: Default::default(),
    };
    let error = decode(&request, &refused, 0.85)
        .err()
        .ok_or_else(|| anyhow::anyhow!("refusal classified"))?;
    assert!(error.may_have_run);
    assert_eq!(error.usage, Some(DecisionUsage::from(&refused.usage)));
    Ok(())
}

#[test]
fn public_input_is_bounded_without_exposing_private_reasoning_or_metadata() -> anyhow::Result<()> {
    let mut prompt: Prompt =
        serde_json::from_value(json!({"model":"bitrouter/auto","messages":[],"stream":false}))?;
    prompt.system = Some("public instruction".into());
    prompt.messages = vec![
        Message::text(Role::User, "old history".repeat(100)),
        Message::text(Role::User, "检查此错误"),
    ];
    prompt.messages[1].content.push(Content::Reasoning {
        text: "private-reasoning-marker".into(),
        native: None,
        provider_metadata: Default::default(),
    });
    prompt.params.extra.insert(
        "previous_response_id".into(),
        json!("private-continuation-marker"),
    );
    prompt
        .system_provider_metadata
        .insert("private-metadata-marker".into(), json!("secret"));
    let before = serde_json::to_value(&prompt)?;
    let input = Input::from_prompt(&prompt, 64);
    assert!(input.truncated);
    assert!(!input.complete);
    assert!(
        input
            .signals
            .iter()
            .map(|signal| signal.text.len())
            .sum::<usize>()
            <= 64
    );
    let serialized = serde_json::to_string(&input)?;
    assert!(serialized.contains("检查此错误"));
    for marker in [
        "private-reasoning-marker",
        "private-continuation-marker",
        "private-metadata-marker",
    ] {
        assert!(!serialized.contains(marker));
    }
    assert_eq!(serde_json::to_value(&prompt)?, before);
    Ok(())
}
