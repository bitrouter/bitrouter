//! Versioned public execution facts from the already validated tenant receipt.
use bitrouter_ai::{
    executions::{
        Attempt, FailureClass, FinishReason, Outcome, Receipt, Usage, UsageSource, Version,
        deployment::Deployment,
    },
    tenancy::{
        execution::{Dispatch, ExecutionReceipt, Outcome as NativeOutcome, Provenance, Target},
        identity::{AttemptId, AuthorityRevision, InstallationId, RevisionId},
        usage_evidence::{Dimension, Frame, Protocol, Quantity, Semantics},
    },
};
use sha2::{Digest, Sha256};

pub(super) fn owner(owner: &super::authority::Owner) -> bitrouter_ai::executions::Owner {
    bitrouter_ai::executions::Owner {
        installation_id: owner.installation.clone(),
        tenant_id: owner.tenant.clone(),
        principal_id: owner.principal.clone(),
    }
}

pub(super) fn source(
    terminal: &crate::tenancy::receipts::store::format::Terminal,
) -> &ExecutionReceipt {
    use crate::tenancy::receipts::store::format::Terminal;
    match terminal {
        Terminal::Strict(candidate) => &candidate.receipt,
        Terminal::Ordered(candidate) => &candidate.receipt,
    }
}

/// Project a committed terminal with the named evidence and attempt-ordered
/// finishes from its private disposition.
pub(super) fn receipt(
    id: &str,
    terminal: &crate::tenancy::receipts::store::format::Terminal,
    scope: &super::authority::Owner,
    accepted: chrono::DateTime<chrono::Utc>,
    first: Option<chrono::DateTime<chrono::Utc>>,
    ended: Option<chrono::DateTime<chrono::Utc>>,
) -> anyhow::Result<Receipt> {
    let source = self::source(terminal);
    let evidence = terminal.named()?;
    let conversion = evidence.as_ref().and_then(|e| e.conversion.as_ref());
    let presentation = conversion.map(|c| c.presentation.clone());
    let input_protocol = presentation.as_ref().map(|p| p.protocol);
    let finishes: Vec<Option<FinishReason>> = terminal.finishes()?;
    let usage_evidence = terminal.usage_evidence()?;
    // A truncated capture can omit the latest snapshot of any quantity.
    let frames: &[Frame] = if usage_evidence.truncated {
        &[]
    } else {
        &usage_evidence.frames
    };
    let first = first.map(|time| time.max(accepted));
    let ended = ended.map(|time| time.max(first.unwrap_or(accepted)));
    let attempts = source
        .attempts
        .iter()
        .enumerate()
        .map(|(index, attempt)| {
            let original =
                conversion.and_then(|facts| facts.attempts.get(attempt.attempt_id.as_str()));
            let deployment = match (&source.dispatch, attempt.candidate_index) {
                (
                    Dispatch::Ordered {
                        accepted_selection, ..
                    },
                    Some(ordinal),
                ) => {
                    let (protocol, ordinal) = accepted_selection
                        .candidate_origin(ordinal)
                        .ok_or_else(|| anyhow::anyhow!("missing native deployment origin"))?;
                    Deployment {
                        installation: source.installation_id.clone(),
                        tenant: source.tenant_id.clone(),
                        configuration: source.execution_revision.clone(),
                        route: accepted_selection.route.clone(),
                        protocol,
                        ordinal,
                        admission: accepted_selection.admission_mode,
                    }
                    .encode()?
                }
                (Dispatch::Strict, _) => {
                    let target = attempt
                        .target
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("missing observed deployment"))?;
                    match original
                        .map(|observation| {
                            observation
                                .original(conversion.and_then(|c| c.deployment_base.as_ref()))
                        })
                        .transpose()?
                        .flatten()
                    {
                        Some(reference) => reference,
                        None => strict_deployment(
                            &source.installation_id,
                            &source.execution_revision,
                            target,
                        )?,
                    }
                }
                _ => anyhow::bail!("missing admitted deployment ordinal"),
            };
            let observed = &attempt.usage;
            // The tenant receipt projection normalizes each provider into total
            // input and the separately observed cache bucket.
            let split = observed
                .input_tokens
                .zip(observed.cache_read_tokens)
                .and_then(|(total, cached)| {
                    total.checked_sub(cached).map(|uncached| (uncached, cached))
                });
            let reported = |dimensions| reported(frames, &attempt.attempt_id, dimensions);
            let mut usage = (observed.provenance == Provenance::Provider).then(|| Usage {
                source: UsageSource::Provider,
                // The total survives an unknown cache split.
                input_tokens: observed.input_tokens,
                uncached_input_tokens: split.map(|counts| counts.0),
                cached_input_tokens: split.map(|counts| counts.1),
                // The validated relationships keep a cache write inside the
                // uncached input and reasoning inside the output total.
                cache_write_tokens: observed.cache_write_tokens,
                output_tokens: observed.output_tokens,
                reasoning_tokens: observed.reasoning_tokens,
                web_search_requests: reported(&[Dimension::WebSearchRequests]),
                media_input_tokens: reported(&[
                    Dimension::InputAudioTokens,
                    Dimension::InputImageTokens,
                ]),
                media_output_tokens: reported(&[
                    Dimension::OutputAudioTokens,
                    Dimension::OutputImageTokens,
                ]),
            });
            if let Some(usage) = usage.as_mut() {
                bound_media(usage);
            }
            let target_protocol = original.map(|o| o.protocol).or_else(|| {
                let binding = Deployment::decode(&deployment).ok()?;
                match binding.protocol {
                    bitrouter_ai::tenancy::ordered::GenerationProtocol::ChatCompletions => {
                        Some(bitrouter_ai::executions::Protocol::ChatCompletions)
                    }
                    bitrouter_ai::tenancy::ordered::GenerationProtocol::Responses => {
                        Some(bitrouter_ai::executions::Protocol::Responses)
                    }
                    bitrouter_ai::tenancy::ordered::GenerationProtocol::Messages => {
                        Some(bitrouter_ai::executions::Protocol::Messages)
                    }
                    _ => None,
                }
            });
            Ok(Attempt {
                target_protocol,
                upstream_error: original.and_then(|o| o.failure.clone()),
                source_evidence: original.and_then(|o| o.source.clone()),
                attempt_id: attempt.attempt_id.to_string(),
                deployment,
                outcome: outcome(attempt.outcome),
                usage,
                // Attempt-ordered; a receipt committed before finish capture has none.
                finish_reason: finishes.get(index).copied().flatten(),
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let presentation_failed = presentation.as_ref().is_some_and(|p| {
        p.state == bitrouter_ai::executions::conversion::PresentationState::Failed
    });
    let mut receipt = Receipt {
        spec_version: Version::Beta4,
        input_protocol,
        presentation,
        owner: owner(scope),
        accepted_at: accepted.to_rfc3339(),
        first_output_at: first.map(|t| t.to_rfc3339()),
        ended_at: ended
            .filter(|_| source.outcome != NativeOutcome::Unknown)
            .map(|t| t.to_rfc3339()),
        // Measured output belongs to a settled terminal and failure evidence to
        // failed or cancelled work. Uncollected evidence stays absent.
        output: evidence
            .as_ref()
            .filter(|_| source.outcome != NativeOutcome::Unknown)
            .map(|evidence| evidence.output.clone()),
        failure: evidence
            .and_then(|evidence| {
                let requested = evidence.caller_requested;
                evidence.failure.map(|mut failure| {
                    // Released beta.2 recorded Core-side cancels (deadline,
                    // shutdown, lost admission) as caller_cancelled, before
                    // a caller could cancel at all.
                    if failure.class == FailureClass::CallerCancelled && !requested {
                        failure.class = FailureClass::PlatformFault;
                    }
                    failure
                })
            })
            .filter(|_| {
                matches!(
                    source.outcome,
                    NativeOutcome::Failed | NativeOutcome::Cancelled
                )
            }),
        execution_id: id.to_owned(),
        revision: 1,
        state: if presentation_failed && source.outcome == NativeOutcome::Completed {
            Outcome::Failed
        } else {
            outcome(source.outcome)
        },
        attempts,
    };
    if presentation_failed
        && source.outcome == NativeOutcome::Completed
        && let Some(ended) = receipt.ended_at.as_ref()
    {
        receipt.failure = Some(bitrouter_ai::executions::FailureObservation {
            class: FailureClass::PlatformFault,
            attempt_id: None,
            upstream_status: None,
            progress_floor_secs: None,
            observed_at: ended.clone(),
        });
    }
    anyhow::ensure!(receipt.matches(id), "invalid projected receipt");
    Ok(receipt)
}

pub(super) fn strict_deployment(
    installation: &InstallationId,
    revision: &RevisionId,
    target: &Target,
) -> anyhow::Result<String> {
    let bytes = serde_json::to_vec(&(installation, revision, target))?;
    Ok(format!("observed1_{}", hex::encode(Sha256::digest(bytes))))
}

pub(super) fn outcome(outcome: NativeOutcome) -> Outcome {
    match outcome {
        NativeOutcome::Completed => Outcome::Succeeded,
        NativeOutcome::Failed => Outcome::Failed,
        NativeOutcome::Cancelled => Outcome::Cancelled,
        NativeOutcome::Unknown => Outcome::Unknown,
    }
}

/// The sum of the provider's latest reported values of these quantities for one
/// attempt, under the same rules as the other usage counts: each frame is a
/// snapshot that replaces the quantities it names, repeated Chat Completions and
/// Responses values must agree, and Messages and GenerateContent values may only
/// grow. Null when no frame reported any of them, a frame naming one is invalid
/// or not a snapshot, a value is invalid, differs or decreases, or the sum
/// overflows. Null is never a partial or clamped value.
fn reported(frames: &[Frame], attempt: &AttemptId, dimensions: &[Dimension]) -> Option<u64> {
    let mut latest = vec![None; dimensions.len()];
    for frame in frames.iter().filter(|frame| &frame.attempt_id == attempt) {
        let named = |quantity: &&Quantity| dimensions.contains(&quantity.dimension);
        if !frame.quantities.iter().any(|quantity| named(&quantity)) {
            continue;
        }
        if frame.invalid || frame.semantics != Semantics::Snapshot {
            return None;
        }
        let cumulative = matches!(
            frame.protocol,
            Protocol::Messages | Protocol::GenerateContent
        );
        for quantity in frame.quantities.iter().filter(named) {
            let index = dimensions
                .iter()
                .position(|dimension| *dimension == quantity.dimension)?;
            let value = quantity.value?;
            latest[index] = match latest[index] {
                None => Some(value),
                Some(previous) if value == previous || (cumulative && value > previous) => {
                    Some(value)
                }
                Some(_) => return None,
            };
        }
    }
    let mut total = None;
    for value in latest.into_iter().flatten() {
        total = Some(total.unwrap_or(0_u64).checked_add(value)?);
    }
    total.filter(|total| *total <= AuthorityRevision::MAX)
}

/// Media counts are parts of the attempt's input total and of `output_tokens`.
/// A part above its whole leaves both unknown, as a cache bucket above its input
/// does; neither is clamped.
fn bound_media(usage: &mut Usage) {
    if usage
        .media_input_tokens
        .zip(usage.input_tokens)
        .is_some_and(|(media, input)| media > input)
    {
        usage.media_input_tokens = None;
        usage.input_tokens = None;
        usage.uncached_input_tokens = None;
        usage.cached_input_tokens = None;
        usage.cache_write_tokens = None;
    }
    if usage
        .media_output_tokens
        .zip(usage.output_tokens)
        .is_some_and(|(media, output)| media > output)
    {
        usage.media_output_tokens = None;
        usage.output_tokens = None;
        usage.reasoning_tokens = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitrouter_ai::tenancy::usage_evidence::Source;

    fn frame(
        attempt: &AttemptId,
        protocol: Protocol,
        values: &[(Dimension, Option<u64>)],
    ) -> Frame {
        Frame {
            sequence: 0,
            attempt_id: attempt.clone(),
            protocol,
            source: Source::Json,
            semantics: Semantics::Snapshot,
            quantities: values
                .iter()
                .map(|(dimension, value)| Quantity {
                    dimension: *dimension,
                    value: *value,
                })
                .collect(),
            unsupported: false,
            invalid: false,
        }
    }

    #[test]
    fn reported_counts_follow_the_accumulator_rules() -> anyhow::Result<()> {
        let a1: AttemptId = "a1".try_into()?;
        let web = |frames: &[Frame]| reported(frames, &a1, &[Dimension::WebSearchRequests]);
        use Dimension::{InputAudioTokens as Audio, InputImageTokens as Image, WebSearchRequests};
        let messages = |value| frame(&a1, Protocol::Messages, &[(WebSearchRequests, Some(value))]);
        let chat = |value| frame(&a1, Protocol::ChatCompletions, &[(Audio, Some(value))]);
        let audio = |frames: &[Frame]| reported(frames, &a1, &[Audio, Image]);
        // Messages counts are cumulative: growth wins, a decrease is unknown.
        assert_eq!(web(&[messages(1), messages(2)]), Some(2));
        assert_eq!(web(&[messages(2), messages(0)]), None);
        // Chat and Responses repeat one snapshot; a differing repeat is unknown.
        assert_eq!(audio(&[chat(3), chat(3)]), Some(3));
        assert_eq!(audio(&[chat(3), chat(4)]), None);
        // An invalid source value or a frame flagged invalid is unknown.
        assert_eq!(
            web(&[frame(&a1, Protocol::Messages, &[(WebSearchRequests, None)])]),
            None
        );
        let mut invalid = messages(2);
        invalid.invalid = true;
        assert_eq!(web(&[invalid]), None);
        // A frame without snapshot arithmetic is unknown.
        let mut delta = messages(2);
        delta.semantics = Semantics::Delta;
        assert_eq!(web(&[delta]), None);
        // The parts are summed and an overflowing sum is unknown.
        let both = |audio_value, image_value| {
            frame(
                &a1,
                Protocol::Responses,
                &[(Audio, Some(audio_value)), (Image, Some(image_value))],
            )
        };
        assert_eq!(audio(&[both(1, 2)]), Some(3));
        assert_eq!(audio(&[both(AuthorityRevision::MAX, 1)]), None);
        // Frames of other attempts and unrelated quantities do not count.
        let mut other = messages(9);
        other.attempt_id = "a2".try_into()?;
        assert_eq!(web(&[other]), None);
        assert_eq!(web(&[chat(3)]), None);
        Ok(())
    }

    #[test]
    fn a_media_count_above_its_total_leaves_both_unknown() {
        let usage = |input, media_input, media_output| Usage {
            source: UsageSource::Provider,
            input_tokens: input,
            uncached_input_tokens: Some(8),
            cached_input_tokens: Some(2),
            cache_write_tokens: Some(1),
            output_tokens: Some(5),
            reasoning_tokens: Some(2),
            web_search_requests: None,
            media_input_tokens: Some(media_input),
            media_output_tokens: Some(media_output),
        };
        let mut within = usage(Some(10), 10, 5);
        bound_media(&mut within);
        assert_eq!(within, usage(Some(10), 10, 5));
        let mut over = usage(Some(10), 11, 6);
        bound_media(&mut over);
        assert_eq!(
            [
                over.media_input_tokens,
                over.input_tokens,
                over.uncached_input_tokens,
                over.cached_input_tokens,
                over.cache_write_tokens,
                over.media_output_tokens,
                over.output_tokens,
                over.reasoning_tokens,
            ],
            [None; 8]
        );
        // An unknown input total leaves the media count as reported.
        let mut unknown = usage(None, 11, 5);
        bound_media(&mut unknown);
        assert_eq!(unknown.media_input_tokens, Some(11));
    }
}
