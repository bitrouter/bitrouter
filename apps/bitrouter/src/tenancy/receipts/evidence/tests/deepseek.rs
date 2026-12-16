use super::*;
use crate::gateway::pipeline::stream::{UsageAccumulator, UsagePricing, UsagePricingBracket};
use bitrouter_ai::types::StreamPart;

#[test]
fn deepseek_presence_aliases_and_misses_project_without_invented_writes() -> Result<()> {
    for hit in [0, 8] {
        let raw = json!({"prompt_tokens":10,"completion_tokens":4,"prompt_cache_hit_tokens":hit,
            "prompt_cache_miss_tokens":10-hit,"prompt_tokens_details":{"cached_tokens":hit},
            "completion_tokens_details":{"reasoning_tokens":0}});
        let mut evidence = Evidence::default();
        evidence.observe(Protocol::ChatCompletions, &raw);
        evidence.observe(Protocol::ChatCompletions, &raw);
        let projection = evidence.project();
        ensure!(projection.usage.input_tokens == Some(10));
        ensure!(projection.usage.cache_read_tokens == Some(hit));
        ensure!(projection.usage.cache_write_tokens.is_none() && !projection.usage.complete);
        ensure!(
            projection
                .native_usage
                .iter()
                .filter(|q| q.name == UsageDimension::CacheReadTokens)
                .count()
                == 1
        );
    }
    let mut evidence = Evidence::default();
    evidence.observe(
        Protocol::ChatCompletions,
        &json!({"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":2,"completion_tokens":4}),
    );
    let projection = evidence.project();
    ensure!(projection.usage.input_tokens == Some(10));
    ensure!(
        !projection
            .native_usage
            .iter()
            .any(|q| q.name == UsageDimension::InputTokens),
        "derived input total is not an original source field"
    );
    let mut missing = Evidence::default();
    missing.observe(
        Protocol::ChatCompletions,
        &json!({"prompt_tokens":10,"completion_tokens":4}),
    );
    ensure!(missing.project().usage.cache_read_tokens.is_none());
    Ok(())
}

#[test]
fn total_and_miss_complement_is_normalized_not_an_original_hit_observation() -> Result<()> {
    for miss in [0, 2, 10] {
        let mut evidence = Evidence::default();
        evidence.observe(
            Protocol::ChatCompletions,
            &json!({"prompt_tokens":10,"completion_tokens":5,"prompt_cache_miss_tokens":miss}),
        );
        let projection = evidence.project();
        ensure!(
            projection.usage.input_tokens == Some(10)
                && projection.usage.cache_read_tokens == Some(10 - miss)
        );
        ensure!(projection.usage.cache_write_tokens.is_none());
        ensure!(
            !projection
                .native_usage
                .iter()
                .any(|q| q.name == UsageDimension::CacheReadTokens)
        );
    }
    let mut missing = Evidence::default();
    missing.observe(
        Protocol::ChatCompletions,
        &json!({"completion_tokens":5,"prompt_cache_miss_tokens":0}),
    );
    ensure!(
        missing.project().usage.input_tokens.is_none()
            && missing.project().usage.cache_read_tokens.is_none()
    );
    Ok(())
}

#[test]
fn deepseek_contradictions_and_integer_bounds_fail_closed() -> Result<()> {
    for raw in [
        json!({"prompt_tokens":10,"prompt_cache_hit_tokens":8,"prompt_tokens_details":{"cached_tokens":7}}),
        json!({"prompt_tokens":10,"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":3}),
        json!({"prompt_tokens":10,"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":null}),
        json!({"prompt_tokens":10,"prompt_cache_hit_tokens":9007199254740992_u64}),
    ] {
        let mut evidence = Evidence::default();
        evidence.observe(Protocol::ChatCompletions, &raw);
        evidence.observe(
            Protocol::ChatCompletions,
            &json!({"prompt_tokens":10,"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":2}),
        );
        let usage = evidence.project().usage;
        ensure!(
            usage.input_tokens.is_none() && usage.cache_read_tokens.is_none() && !usage.complete
        );
        usage.validate()?;
    }
    Ok(())
}

#[test]
fn deepseek_stream_snapshots_and_fixture_rates_charge_cache_reads_not_misses() -> Result<()> {
    // Deliberately synthetic rates test arithmetic, not a provider price claim.
    let pricing = UsagePricing {
        base: UsagePricingBracket {
            input_micro_usd_per_token: Some(10.0),
            output_micro_usd_per_token: Some(20.0),
            cache_read_micro_usd_per_token: Some(1.0),
            cache_write_micro_usd_per_token: Some(1000.0),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut accumulator = UsageAccumulator::with_prompt_chars(0);
    accumulator.set_pricing(Some(pricing.clone()));
    let mut evidence = Evidence::default();
    for output in [1, 4, 4] {
        let raw = json!({"prompt_tokens":10,"completion_tokens":output,"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":2});
        evidence.observe_frame(
            Protocol::ChatCompletions,
            bitrouter_ai::tenancy::usage_evidence::Source::ChatChunk,
            &raw,
        );
        let usage = bitrouter_ai::conversion::protocol::chat_completions::parse_usage(&raw)
            .ok_or_else(|| anyhow::anyhow!("usage"))?;
        accumulator.observe(&StreamPart::Usage { usage });
    }
    let usage = accumulator
        .finalized()
        .ok_or_else(|| anyhow::anyhow!("final usage"))?;
    ensure!(
        usage.prompt_tokens == 10
            && usage.completion_tokens == 4
            && usage.cache_read_tokens == 8
            && usage.cache_write_tokens == 0
    );
    let cost = pricing
        .nominal_cost(&usage)
        .ok_or_else(|| anyhow::anyhow!("cost"))?;
    ensure!(cost == num_rational::BigRational::from_integer(108.into()));
    let projected = evidence.project();
    ensure!(projected.usage.input_tokens == Some(10) && projected.usage.output_tokens == Some(4));
    ensure!(
        projected.usage.cache_read_tokens == Some(8)
            && projected.usage.cache_write_tokens.is_none()
    );
    Ok(())
}

#[test]
fn chat_chunk_totals_are_cumulative_bounds_not_cross_snapshot_equalities() -> Result<()> {
    use bitrouter_ai::tenancy::usage_evidence::Source;
    let mut evidence = Evidence::default();
    for raw in [
        json!({"total_tokens":12}),
        json!({"prompt_tokens":10,"completion_tokens":3}),
        json!({"total_tokens":14}),
        json!({"prompt_tokens":10,"completion_tokens":4}),
    ] {
        evidence.observe_frame(Protocol::ChatCompletions, Source::ChatChunk, &raw);
    }
    ensure!(
        evidence.project().usage.input_tokens == Some(10)
            && evidence.project().usage.output_tokens == Some(4)
    );
    evidence.observe_frame(
        Protocol::ChatCompletions,
        Source::ChatChunk,
        &json!({"total_tokens":13}),
    );
    ensure!(
        evidence.project().usage.input_tokens.is_none()
            && evidence.project().usage.output_tokens.is_none()
    );
    Ok(())
}

#[test]
fn stream_partition_normalization_retains_original_presence_but_not_old_miss_equality() -> Result<()>
{
    use bitrouter_ai::tenancy::usage_evidence::Source;
    for (first, last, input, read) in [
        (
            json!({"prompt_tokens":10,"completion_tokens":1,"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":2}),
            json!({"prompt_tokens":12,"completion_tokens":2,"prompt_cache_hit_tokens":8}),
            Some(12),
            Some(8),
        ),
        (
            json!({"prompt_tokens":10,"completion_tokens":1,"prompt_cache_hit_tokens":2,"prompt_cache_miss_tokens":8}),
            json!({"prompt_tokens":10,"completion_tokens":2,"prompt_cache_hit_tokens":8}),
            None,
            None,
        ),
        (
            json!({"prompt_tokens":10,"completion_tokens":1,"prompt_cache_hit_tokens":2,"prompt_cache_miss_tokens":8}),
            json!({"prompt_tokens":12,"completion_tokens":2,"prompt_cache_miss_tokens":8}),
            Some(12),
            Some(4),
        ),
    ] {
        let mut evidence = Evidence::default();
        evidence.observe_frame(Protocol::ChatCompletions, Source::ChatChunk, &first);
        evidence.observe_frame(Protocol::ChatCompletions, Source::ChatChunk, &last);
        let projection = evidence.project();
        ensure!(
            projection.usage.input_tokens == input && projection.usage.cache_read_tokens == read
        );
        if last.get("prompt_cache_hit_tokens").is_none() {
            ensure!(
                projection
                    .native_usage
                    .iter()
                    .any(|q| q.name == UsageDimension::CacheReadTokens && q.value == 2)
            );
        }
    }
    Ok(())
}
