use super::*;

#[test]
fn deepseek_original_counters_select_v3_without_rewriting_v1_v2() -> Result<()> {
    let id = "attempt".try_into()?;
    let mut capture = Snapshot::default();
    let ordinary = json!({"prompt_tokens":10,"completion_tokens":4});
    capture.observe(&id, Protocol::ChatCompletions, Source::Json, &ordinary);
    let old_bytes = serde_json::to_vec(&capture.frames)?;
    ensure!(
        ExecutionUsageEvidence::extractor_version_for(
            &bitrouter_ai::tenancy::execution::Dispatch::Strict,
            &capture.frames
        ) == 1
    );
    let mut raw = ordinary;
    raw["prompt_cache_hit_tokens"] = 8.into();
    raw["prompt_cache_miss_tokens"] = 2.into();
    raw["prompt_tokens_details"] = json!({"cached_tokens":8});
    capture.observe(&id, Protocol::ChatCompletions, Source::ChatChunk, &raw);
    let frame = &capture.frames[1];
    ensure!(!frame.invalid && !frame.unsupported);
    for (dimension, value) in [
        (Dimension::CacheReadTokens, 8),
        (Dimension::PromptCacheHitTokens, 8),
        (Dimension::PromptCacheMissTokens, 2),
    ] {
        ensure!(
            frame
                .quantities
                .iter()
                .any(|quantity| quantity.dimension == dimension && quantity.value == Some(value))
        );
    }
    ensure!(
        !frame
            .quantities
            .iter()
            .any(|quantity| quantity.dimension == Dimension::CacheWriteTokens)
    );
    ensure!(
        ExecutionUsageEvidence::extractor_version_for(
            &bitrouter_ai::tenancy::execution::Dispatch::Strict,
            &capture.frames
        ) == 3
    );
    ensure!(serde_json::to_vec(&capture.frames[..1])? == old_bytes);
    let mut old = capture.clone();
    old.frames.truncate(1);
    old.frames[0].protocol = Protocol::GenerateContent;
    ensure!(
        ExecutionUsageEvidence::extractor_version_for(
            &bitrouter_ai::tenancy::execution::Dispatch::Strict,
            &old.frames
        ) == 2
    );
    Ok(())
}

#[test]
fn complement_does_not_synthesize_original_hit_or_cache_read_quantity() -> Result<()> {
    let mut capture = Snapshot::default();
    capture.observe(
        &"attempt".try_into()?,
        Protocol::ChatCompletions,
        Source::Json,
        &json!({"prompt_tokens":10,"completion_tokens":5,"prompt_cache_miss_tokens":0}),
    );
    let frame = &capture.frames[0];
    ensure!(!frame.invalid && !frame.unsupported);
    ensure!(
        frame
            .quantities
            .iter()
            .any(|q| q.dimension == Dimension::PromptCacheMissTokens && q.value == Some(0))
    );
    ensure!(!frame.quantities.iter().any(|q| matches!(
        q.dimension,
        Dimension::PromptCacheHitTokens | Dimension::CacheReadTokens | Dimension::CacheWriteTokens
    )));
    Ok(())
}

#[test]
fn same_frame_invalid_flags_are_complete_but_not_cross_frame_judgements() -> Result<()> {
    let id = "attempt".try_into()?;
    for raw in [
        json!({"prompt_tokens":10,"total_tokens":1,"prompt_cache_miss_tokens":2}),
        json!({"prompt_tokens":10,"completion_tokens":5,"completion_tokens_details":{"reasoning_tokens":6}}),
    ] {
        let mut capture = Snapshot::default();
        capture.observe(&id, Protocol::ChatCompletions, Source::ChatChunk, &raw);
        ensure!(capture.frames[0].invalid);
        ensure!(
            capture.frames[0]
                .quantities
                .iter()
                .any(|q| q.dimension == Dimension::InputTokens && q.value == Some(10))
        );
    }
    let mut capture = Snapshot::default();
    for output in [5, 4] {
        capture.observe(
            &id,
            Protocol::ChatCompletions,
            Source::ChatChunk,
            &json!({"prompt_tokens":10,"completion_tokens":output}),
        );
    }
    ensure!(capture.frames.len() == 2 && capture.frames.iter().all(|frame| !frame.invalid));
    Ok(())
}

#[test]
fn deepseek_capture_retains_zero_absence_conflicts_and_no_unrelated_payload() -> Result<()> {
    let id = "attempt".try_into()?;
    for (raw, invalid, unsupported) in [
        (
            json!({"prompt_tokens":10,"prompt_cache_hit_tokens":0,"prompt_cache_miss_tokens":10}),
            false,
            false,
        ),
        (
            json!({"prompt_tokens":10,"prompt_cache_hit_tokens":8,"prompt_tokens_details":{"cached_tokens":7}}),
            true,
            false,
        ),
        (
            json!({"prompt_tokens":10,"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":4}),
            true,
            false,
        ),
        (
            json!({"prompt_tokens":10,"prompt_cache_hit_tokens":9007199254740992_u64}),
            true,
            false,
        ),
        (
            json!({"prompt_tokens":10,"prompt_cache_miss_tokens":null}),
            true,
            false,
        ),
        (
            json!({"prompt_tokens":10,"prompt_cache_hit_tokens":8,"secret":"canary-never-retained"}),
            false,
            true,
        ),
    ] {
        let mut capture = Snapshot::default();
        capture.observe(&id, Protocol::ChatCompletions, Source::Json, &raw);
        let frame = &capture.frames[0];
        ensure!(frame.invalid == invalid && frame.unsupported == unsupported);
        ensure!(!serde_json::to_string(frame)?.contains("canary"));
        ensure!(
            !frame
                .quantities
                .iter()
                .any(|quantity| quantity.dimension == Dimension::CacheWriteTokens)
        );
        if raw["prompt_cache_hit_tokens"] == 0 {
            ensure!(
                frame
                    .quantities
                    .iter()
                    .any(|q| q.dimension == Dimension::PromptCacheHitTokens && q.value == Some(0))
            );
        }
    }
    Ok(())
}
