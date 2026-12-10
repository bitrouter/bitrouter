use super::*;
use anyhow::{Context, Result, ensure};
use bitrouter_ai::tenancy::{
    execution::{ExecutionReceipt, Provenance, ReceiptState},
    identity::AuthorityRevision,
};
use serde_json::json;

mod ordered_cancellation;

// Unit-only construction bypasses admission to exercise the pure state machine.
// Production constructors require &TenantExecution and an exact retained lookup.
fn owner(execution: &str) -> Result<Owner> {
    Ok(Owner {
        installation: "installation".try_into()?,
        execution: execution.try_into()?,
    })
}

fn reference(kind: ResourceKind) -> Result<ResourceRef> {
    Ok(ResourceRef {
        owner_kind: OwnerKind::Tenant,
        owner_id: "tenant".try_into()?,
        resource_kind: kind,
        resource_id: "slot".try_into()?,
        revision_id: "r1".try_into()?,
    })
}

fn stamp(owner: &Owner, model: &str) -> Result<TargetStamp> {
    let route = reference(ResourceKind::Route)?;
    let credential = reference(ResourceKind::Credential)?;
    Ok(TargetStamp {
        owner: owner.clone(),
        google_chat_usage: false,
        target: project_target(
            &owner.installation,
            &route,
            &credential,
            "provider",
            model,
            None,
        )?,
        route,
        credential,
        ordinal: None,
        candidate: format!("exact-private-projection:{model}")
            .into_bytes()
            .into(),
    })
}

fn known_usage() -> serde_json::Value {
    json!({"input_tokens":10,"output_tokens":4,"total_tokens":14,
        "input_tokens_details":{"cached_tokens":2,"cache_write_tokens":1},
        "output_tokens_details":{"reasoning_tokens":3}})
}

fn receipt(frozen: Frozen, outcome: Outcome) -> Result<ExecutionReceipt> {
    Ok(ExecutionReceipt {
        dispatch: bitrouter_ai::tenancy::execution::Dispatch::Strict,
        installation_id: frozen.owner.installation,
        tenant_id: "tenant".try_into()?,
        principal_id: "principal".try_into()?,
        execution_id: frozen.owner.execution,
        correlation_id: "correlation".try_into()?,
        execution_revision: "r1".try_into()?,
        state: ReceiptState::Incomplete,
        outcome,
        attempts: frozen.attempts,
        usage: frozen.usage,
        recorded_at: "2026-10-25T00:00:00Z".try_into()?,
    })
}

#[test]
fn reserved_drop_releases_capacity_without_manufacturing_a_send() -> Result<()> {
    let owner = owner("execution")?;
    let journal = Journal::owned(owner.clone());
    for _ in 0..32 {
        drop(journal.reserve(stamp(&owner, "model")?)?);
    }
    let frozen = journal.freeze()?;
    ensure!(frozen.attempts.is_empty() && frozen.dispatch == DispatchState::NotStarted);
    ensure!(frozen.usage.provenance == Provenance::Unknown);
    receipt(frozen, Outcome::Failed)?.validate()?;
    Ok(())
}

#[test]
fn all_eight_slots_bound_reservations_and_actual_sends_with_unique_ids() -> Result<()> {
    let owner = owner("execution")?;
    let journal = Journal::owned(owner.clone());
    let stamp = stamp(&owner, "model")?;
    let mut permits = Vec::new();
    for _ in 0..SLOTS {
        permits.push(journal.reserve(stamp.clone())?);
    }
    ensure!(matches!(
        journal.reserve(stamp.clone()),
        Err(Error::Capacity)
    ));
    let mut ids = std::collections::HashSet::new();
    for permit in &mut permits {
        ensure!(ids.insert(permit.arm(&stamp)?));
    }
    drop(permits);
    ensure!(
        matches!(journal.reserve(stamp), Err(Error::Capacity)),
        "armed slots cannot be recycled"
    );
    let frozen = journal.freeze()?;
    ensure!(frozen.attempts.len() == SLOTS && frozen.dispatch == DispatchState::Unknown);
    ensure!(
        frozen
            .attempts
            .iter()
            .all(|attempt| attempt.outcome == Outcome::Unknown)
    );
    receipt(frozen, Outcome::Unknown)?.validate()?;
    Ok(())
}

#[test]
fn duplicate_generated_identity_is_rejected_without_overwriting_the_original_attempt() -> Result<()>
{
    let owner = owner("execution")?;
    let journal = Journal::owned(owner.clone());
    let stamp = stamp(&owner, "model")?;
    let id: AttemptId = "injected-duplicate".try_into()?;
    let mut original = journal.reserve_identity(stamp.clone(), id.clone())?;
    original.arm(&stamp)?;
    original.http_status(403)?;
    drop(original);
    ensure!(matches!(
        journal.reserve_identity(stamp, id.clone()),
        Err(Error::Conflict)
    ));
    let frozen = journal.freeze()?;
    ensure!(frozen.attempts.len() == 1 && frozen.attempts[0].attempt_id == id);
    ensure!(frozen.attempts[0].outcome == Outcome::Failed);
    Ok(())
}

#[test]
fn ordered_journal_retains_all_sixty_four_actual_attempts() -> Result<()> {
    let owner = owner("ordered-execution")?;
    let ordinals: Vec<u16> = (0..64).rev().collect();
    let journal = Journal::with_selection(owner.clone(), Some(&ordinals))?;
    let mut ids = std::collections::HashSet::new();
    for ordinal in &ordinals {
        let mut stamp = stamp(&owner, &format!("model-{ordinal}"))?;
        stamp.ordinal = Some(*ordinal);
        let mut permit = journal.reserve(stamp.clone())?;
        ensure!(ids.insert(permit.arm(&stamp)?));
        permit.http_status(503)?;
        drop(permit);
    }
    let frozen = journal.freeze()?;
    ensure!(frozen.attempts.len() == 64 && frozen.dispatch == DispatchState::Started);
    ensure!(frozen.candidate_ordinals == ordinals.into_iter().map(Some).collect::<Vec<_>>());
    ensure!(frozen.http_statuses == vec![Some(503); 64]);
    ensure!(
        frozen
            .attempts
            .iter()
            .all(|attempt| attempt.outcome == Outcome::Failed)
    );
    Ok(())
}

#[test]
fn ordered_arm_rejects_repetition_backwards_or_unknown_paid_work() -> Result<()> {
    for unknown in [false, true] {
        let owner = owner("ordered-guard")?;
        let journal = Journal::with_selection(owner.clone(), Some(&[3, 1, 0]))?;
        let mut first = stamp(&owner, "first")?;
        first.ordinal = Some(1);
        let mut active = journal.reserve(first.clone())?;
        active.arm(&first)?;
        let mut later = stamp(&owner, "later")?;
        later.ordinal = Some(0);
        let mut concurrent = journal.reserve(later.clone())?;
        ensure!(matches!(concurrent.arm(&later), Err(Error::Phase)));
        drop(concurrent);
        if !unknown {
            active.http_status(503)?;
        }
        drop(active);
        for ordinal in [3, 1, 2] {
            let mut denied = stamp(&owner, "denied")?;
            denied.ordinal = Some(ordinal);
            let mut permit = journal.reserve(denied.clone())?;
            ensure!(permit.arm(&denied).is_err());
        }
        let mut next = journal.reserve(later.clone())?;
        if unknown {
            ensure!(matches!(next.arm(&later), Err(Error::Phase)));
        } else {
            next.arm(&later)?;
            next.http_status(503)?;
        }
        drop(next);
        let frozen = journal.freeze()?;
        ensure!(frozen.attempts.len() == if unknown { 1 } else { 2 });
    }
    Ok(())
}

#[test]
fn armed_drop_is_synchronous_unknown_without_a_runtime() -> Result<()> {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<AttemptPermit>();
    let owner = owner("execution")?;
    let journal = Journal::owned(owner.clone());
    let stamp = stamp(&owner, "model")?;
    let mut permit = journal.reserve(stamp.clone())?;
    let id = permit.arm(&stamp)?;
    ensure!(matches!(permit.arm(&stamp), Err(Error::Phase)));
    drop(permit);
    let frozen = journal.freeze()?;
    let attempt = frozen.attempts.first().context("attempt")?;
    ensure!(attempt.attempt_id == id && attempt.outcome == Outcome::Unknown);
    ensure!(attempt.target.as_ref().context("actual target")?.model_id == "model");
    ensure!(frozen.http_statuses == vec![None] && frozen.dispatch == DispatchState::Unknown);
    Ok(())
}

#[tokio::test]
async fn cancelling_an_owned_future_drops_its_permit_at_the_actual_phase() -> Result<()> {
    for arm in [false, true] {
        let owner = owner("execution")?;
        let journal = Journal::owned(owner.clone());
        let stamp = stamp(&owner, "model")?;
        let mut permit = journal.reserve(stamp.clone())?;
        let (entered, wait) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            if arm {
                permit.arm(&stamp)?;
            }
            if entered.send(()).is_err() {
                return Err(Error::Closed);
            }
            std::future::pending::<()>().await;
            drop(permit);
            Ok::<_, Error>(())
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), wait).await??;
        task.abort();
        let joined = tokio::time::timeout(std::time::Duration::from_secs(2), task).await?;
        ensure!(joined.is_err_and(|error| error.is_cancelled()));
        let frozen = journal.freeze()?;
        ensure!(frozen.attempts.len() == usize::from(arm));
        ensure!(
            frozen.dispatch
                == if arm {
                    DispatchState::Unknown
                } else {
                    DispatchState::NotStarted
                }
        );
    }
    Ok(())
}

#[test]
fn observed_rejection_survives_dropped_truncated_or_stalled_diagnostics() -> Result<()> {
    for status in [301, 400, 401, 403, 429, 503] {
        let owner = owner(&format!("execution-{status}"))?;
        let journal = Journal::owned(owner.clone());
        let stamp = stamp(&owner, "rejected")?;
        let mut permit = journal.reserve(stamp.clone())?;
        permit.arm(&stamp)?;
        permit.http_status(status)?;
        ensure!(matches!(journal.fallback_evidence(), Err(Error::Busy)));
        // The body read may now error or be cancelled; no terminal decoder ran.
        drop(permit);
        let fact = journal.fallback_evidence()?.context("settled rejection")?;
        ensure!(fact.outcome == Outcome::Failed && fact.http_status == Some(status));
        let frozen = journal.freeze()?;
        ensure!(frozen.attempts[0].outcome == Outcome::Failed);
        ensure!(
            frozen.dispatch == DispatchState::Started && frozen.http_statuses == vec![Some(status)]
        );
        ensure!(frozen.usage.provenance == Provenance::Unknown);
        receipt(frozen, Outcome::Failed)?.validate()?;
    }
    Ok(())
}

#[test]
fn pre_send_observations_are_rejected_and_conflicting_status_cannot_restore_known_outcome()
-> Result<()> {
    let owner = owner("execution")?;
    let journal = Journal::owned(owner.clone());
    let stamp = stamp(&owner, "actual")?;
    let mut permit = journal.reserve(stamp.clone())?;
    ensure!(matches!(permit.http_status(200), Err(Error::Phase)));
    ensure!(matches!(
        permit.validated_completion(true),
        Err(Error::Phase)
    ));
    ensure!(matches!(
        permit.observe_usage(Protocol::Responses, &known_usage()),
        Err(Error::Phase)
    ));
    permit.arm(&stamp)?;
    ensure!(matches!(permit.http_status(199), Err(Error::Phase)));
    ensure!(matches!(permit.http_status(600), Err(Error::Phase)));
    permit.http_status(403)?;
    permit.http_status(403)?;
    ensure!(matches!(permit.http_status(200), Err(Error::Conflict)));
    permit.http_status(403)?;
    ensure!(matches!(
        permit.validated_completion(false),
        Err(Error::Conflict)
    ));
    drop(permit);
    let fact = journal
        .fallback_evidence()?
        .context("conflicting attempt")?;
    ensure!(fact.outcome == Outcome::Unknown && fact.http_status == Some(403));
    let frozen = journal.freeze()?;
    ensure!(frozen.attempts[0].outcome == Outcome::Unknown);
    ensure!(frozen.dispatch == DispatchState::Unknown && !frozen.usage.complete);
    Ok(())
}

#[test]
fn success_headers_are_not_completion_and_validated_work_survives_local_failure() -> Result<()> {
    for completed in [false, true] {
        let owner = owner("execution")?;
        let journal = Journal::owned(owner.clone());
        let stamp = stamp(&owner, "actual")?;
        let mut permit = journal.reserve(stamp.clone())?;
        permit.arm(&stamp)?;
        permit.http_status(200)?;
        permit.observe_usage(Protocol::Decisions, &known_usage())?;
        if completed {
            permit.validated_completion(true)?;
        }
        // Rendering/disconnect errors do not call validated_completion(false).
        drop(permit);
        let frozen = journal.freeze()?;
        ensure!(
            frozen.attempts[0].outcome
                == if completed {
                    Outcome::Completed
                } else {
                    Outcome::Unknown
                }
        );
        ensure!(frozen.usage.input_tokens == Some(10) && frozen.usage.complete == completed);
        receipt(frozen, Outcome::Failed)?.validate()?;
    }
    Ok(())
}

#[test]
fn validated_failure_retains_partial_usage_and_conflicting_provider_terminals_fail_closed()
-> Result<()> {
    let owner = owner("execution")?;
    let journal = Journal::owned(owner.clone());
    let stamp = stamp(&owner, "actual")?;
    let mut failed = journal.reserve(stamp.clone())?;
    failed.arm(&stamp)?;
    failed.http_status(200)?;
    failed.observe_usage(
        Protocol::Responses,
        &json!({"input_tokens":4,"output_tokens":2}),
    )?;
    failed.validated_completion(false)?;
    failed.incomplete_usage()?;
    drop(failed);
    let mut conflict = journal.reserve(stamp.clone())?;
    conflict.arm(&stamp)?;
    conflict.http_status(200)?;
    conflict.validated_completion(true)?;
    ensure!(matches!(
        conflict.validated_completion(false),
        Err(Error::Conflict)
    ));
    ensure!(matches!(
        conflict.validated_completion(true),
        Err(Error::Conflict)
    ));
    drop(conflict);
    let frozen = journal.freeze()?;
    ensure!(
        frozen.attempts[0].outcome == Outcome::Failed
            && frozen.attempts[0].usage.input_tokens == Some(4)
    );
    ensure!(frozen.attempts[1].outcome == Outcome::Unknown);
    ensure!(frozen.usage.provenance == Provenance::Unknown && frozen.usage.input_tokens.is_none());
    receipt(frozen, Outcome::Failed)?.validate()?;
    Ok(())
}

#[test]
fn freeze_waits_for_producers_and_prevents_late_reserved_send() -> Result<()> {
    let owner = owner("execution")?;
    let journal = Journal::owned(owner.clone());
    let stamp = stamp(&owner, "actual")?;
    let mut reserved = journal.reserve(stamp.clone())?;
    let mut armed = journal.reserve(stamp.clone())?;
    armed.arm(&stamp)?;
    ensure!(matches!(journal.freeze(), Err(Error::Busy)));
    ensure!(matches!(reserved.arm(&stamp), Err(Error::Closed)));
    ensure!(matches!(journal.reserve(stamp), Err(Error::Closed)));
    // Closing future sends must not suppress already-started evidence.
    armed.http_status(200)?;
    armed.validated_completion(true)?;
    ensure!(matches!(journal.freeze(), Err(Error::Busy)));
    drop((reserved, armed));
    let frozen = journal.freeze()?;
    ensure!(frozen.attempts.len() == 1 && frozen.attempts[0].outcome == Outcome::Completed);
    ensure!(
        serde_json::to_value(&frozen.attempts)?
            == serde_json::to_value(journal.freeze()?.attempts)?
    );
    Ok(())
}

#[test]
fn exact_binding_rejects_foreign_owner_revision_and_private_header_changes_before_arming()
-> Result<()> {
    let owner = owner("execution")?;
    let journal = Journal::owned(owner.clone());
    let stamp = stamp(&owner, "actual")?;
    let mut foreign = stamp.clone();
    foreign.owner.execution = "foreign".try_into()?;
    ensure!(matches!(journal.reserve(foreign), Err(Error::Binding)));
    let mut permit = journal.reserve(stamp.clone())?;
    let mut changed = stamp.clone();
    changed.credential.revision_id = "rotated-provider-key".try_into()?;
    ensure!(matches!(permit.arm(&changed), Err(Error::Binding)));
    changed = stamp.clone();
    changed.route.revision_id = "different-route".try_into()?;
    ensure!(matches!(permit.arm(&changed), Err(Error::Binding)));
    changed = stamp.clone();
    changed.candidate = Arc::from(&b"changed-private-fixed-header"[..]);
    ensure!(changed.target.account_id == stamp.target.account_id);
    ensure!(matches!(permit.arm(&changed), Err(Error::Binding)));
    drop(permit);
    ensure!(journal.freeze()?.attempts.is_empty());
    Ok(())
}

#[test]
fn arm_order_and_concurrent_drop_preserve_every_actual_attempt() -> Result<()> {
    let owner = owner("execution")?;
    let journal = Journal::owned(owner.clone());
    let first_stamp = stamp(&owner, "reserved-first")?;
    let second_stamp = stamp(&owner, "sent-first")?;
    let mut first = journal.reserve(first_stamp.clone())?;
    let mut second = journal.reserve(second_stamp.clone())?;
    second.arm(&second_stamp)?;
    first.arm(&first_stamp)?;
    let a = std::thread::spawn(move || -> Result<()> {
        first.http_status(403)?;
        Ok(())
    });
    let b = std::thread::spawn(move || -> Result<()> {
        second.http_status(200)?;
        second.validated_completion(true)?;
        Ok(())
    });
    a.join()
        .map_err(|_| anyhow::anyhow!("first worker failed"))??;
    b.join()
        .map_err(|_| anyhow::anyhow!("second worker failed"))??;
    let frozen = journal.freeze()?;
    ensure!(frozen.attempts.len() == 2);
    ensure!(
        frozen.attempts[0]
            .target
            .as_ref()
            .context("first target")?
            .model_id
            == "sent-first"
    );
    ensure!(
        frozen.attempts[0].outcome == Outcome::Completed
            && frozen.attempts[1].outcome == Outcome::Failed
    );
    ensure!(frozen.http_statuses == vec![Some(200), Some(403)]);
    Ok(())
}

#[test]
fn later_known_rejection_never_hides_earlier_uncertain_or_completed_work() -> Result<()> {
    for completed in [false, true] {
        let owner = owner("execution")?;
        let journal = Journal::owned(owner.clone());
        let stamp = stamp(&owner, "actual")?;
        let mut earlier = journal.reserve(stamp.clone())?;
        earlier.arm(&stamp)?;
        let mut later = journal.reserve(stamp.clone())?;
        later.arm(&stamp)?;
        later.http_status(503)?;
        drop(later);
        ensure!(matches!(journal.fallback_evidence(), Err(Error::Busy)));
        if completed {
            earlier.http_status(200)?;
            earlier.validated_completion(true)?;
        }
        drop(earlier);
        let evidence = journal.fallback_evidence()?.context("settled attempts")?;
        ensure!(
            evidence.outcome
                == if completed {
                    Outcome::Completed
                } else {
                    Outcome::Unknown
                }
        );
        ensure!(evidence.http_status == if completed { Some(200) } else { None });
        let frozen = journal.freeze()?;
        ensure!(frozen.attempts.len() == 2 && frozen.http_statuses[1] == Some(503));
        ensure!(frozen.attempts[1].outcome == Outcome::Failed);
    }
    Ok(())
}

#[test]
fn opaque_slot_ids_preserve_versions_and_separate_all_owner_namespaces() -> Result<()> {
    let installation = "installation".try_into()?;
    let mut route = reference(ResourceKind::Route)?;
    let mut credential = reference(ResourceKind::Credential)?;
    let default = project_target(
        &installation,
        &route,
        &credential,
        "provider",
        "model",
        None,
    )?;
    let named_default = project_target(
        &installation,
        &route,
        &credential,
        "provider",
        "model",
        Some("default"),
    )?;
    ensure!(default.account_id == named_default.account_id);
    let private = project_target(
        &installation,
        &route,
        &credential,
        "provider",
        "model",
        Some("private account / 租户"),
    )?;
    ensure!(
        private.account_id.as_str().starts_with("acct1-")
            && private.credential_id.as_str().starts_with("cred1-")
    );
    ensure!(!serde_json::to_string(&private)?.contains("private account"));
    let other_installation = project_target(
        &"other-installation".try_into()?,
        &route,
        &credential,
        "provider",
        "model",
        None,
    )?;
    ensure!(
        other_installation.account_id != default.account_id
            && other_installation.credential_id != default.credential_id
    );
    route.revision_id = "r2".try_into()?;
    credential.revision_id = "r3".try_into()?;
    let rotated = project_target(
        &installation,
        &route,
        &credential,
        "provider",
        "model",
        None,
    )?;
    ensure!(
        rotated.account_id == default.account_id && rotated.credential_id == default.credential_id
    );
    ensure!(rotated.credential_version.as_str() == "r3");
    credential.owner_kind = OwnerKind::OperatorPool;
    let pooled = project_target(
        &installation,
        &route,
        &credential,
        "provider",
        "model",
        None,
    )?;
    ensure!(
        pooled.credential_id != default.credential_id && pooled.account_id == default.account_id
    );
    route.owner_kind = OwnerKind::OperatorPool;
    let foreign = project_target(
        &installation,
        &route,
        &credential,
        "provider",
        "model",
        None,
    )?;
    ensure!(foreign.account_id != default.account_id);
    ensure!(
        project_target(
            &installation,
            &route,
            &credential,
            "invalid provider/id",
            "model",
            None
        )
        .is_err()
    );
    ensure!(
        project_target(
            &installation,
            &route,
            &credential,
            "provider",
            &"m".repeat(257),
            None
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn bounded_projection_satisfies_frozen_receipt_validation_even_when_sum_overflows() -> Result<()> {
    let owner = owner("execution")?;
    let journal = Journal::owned(owner.clone());
    let stamp = stamp(&owner, "model")?;
    for _ in 0..SLOTS {
        let mut permit = journal.reserve(stamp.clone())?;
        permit.arm(&stamp)?;
        permit.http_status(200)?;
        permit.observe_usage(
            Protocol::Responses,
            &json!({"input_tokens":AuthorityRevision::MAX,
            "output_tokens":1,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},
            "output_tokens_details":{"reasoning_tokens":0}}),
        )?;
        permit.validated_completion(true)?;
    }
    let frozen = journal.freeze()?;
    ensure!(frozen.usage.input_tokens.is_none() && frozen.usage.output_tokens == Some(8));
    ensure!(frozen.usage.provenance == Provenance::Provider && !frozen.usage.complete);
    for attempt in &frozen.attempts {
        ensure!(
            attempt.native_usage.len() <= 5
                && serde_json::to_vec(&attempt.native_usage)?.len() <= 8192
        );
    }
    let receipt = receipt(frozen, Outcome::Completed)?;
    receipt.validate()?;
    ensure!(serde_json::to_vec(&receipt)?.len() <= 1024 * 1024);
    Ok(())
}

#[test]
fn google_chat_binds_original_usage_to_the_named_receipt() -> Result<()> {
    use crate::tenancy::receipts::store::{Candidate, Disposition, format::Terminal};
    use bitrouter_ai::tenancy::usage_evidence::{Dimension, Source};
    for source in [Source::Json, Source::ChatChunk] {
        for qualified in [false, true] {
            let identity = owner("google-execution")?;
            let journal = Journal::owned(identity.clone());
            let mut target = stamp(&identity, "model")?;
            target.google_chat_usage = qualified;
            let mut permit = journal.reserve(target.clone())?;
            permit.arm(&target)?;
            permit.http_status(200)?;
            let original = json!({"prompt_tokens":36,"completion_tokens":5,"total_tokens":294});
            permit.observe_usage_frame(Protocol::ChatCompletions, source, &original)?;
            permit.validated_completion(true)?;
            drop(permit);
            let frozen = journal.freeze()?;
            let snapshot = frozen.usage_evidence.clone();
            let disposition = Disposition {
                dispatch: frozen.dispatch,
                statuses: frozen.http_statuses.clone(),
                finishes: frozen.finishes.clone(),
                auxiliary_digest: None,
                named: None,
            };
            let strict = receipt(frozen, Outcome::Completed)?;
            let scope = bitrouter_ai::executions::Owner {
                installation_id: strict.installation_id.clone(),
                tenant_id: strict.tenant_id.clone(),
                principal_id: strict.principal_id.clone(),
            };
            let terminal = Terminal::Strict(std::sync::Arc::new(Candidate::captured(
                strict,
                disposition,
                snapshot,
            )?));
            let evidence = terminal.usage_evidence()?;
            let raw = &evidence.frames[0].quantities;
            assert!(
                raw.iter()
                    .any(|q| q.dimension == Dimension::OutputTokens && q.value == Some(5))
            );
            assert!(
                raw.iter()
                    .any(|q| q.dimension == Dimension::TotalTokens && q.value == Some(294))
            );
            assert!(
                !raw.iter()
                    .any(|q| q.dimension == Dimension::ReasoningTokens)
            );
            let at = chrono::Utc::now();
            let named = crate::tenancy::executions::projection::receipt(
                "ex_google",
                &terminal,
                scope,
                at,
                None,
                Some(at),
            )?;
            let usage = named.attempts[0].usage.as_ref().context("attempt usage")?;
            assert_eq!(usage.input_tokens, qualified.then_some(36));
            assert_eq!(usage.output_tokens, qualified.then_some(258));
            assert_eq!(usage.reasoning_tokens, qualified.then_some(253));
            assert_eq!(usage.cached_input_tokens, None);
            assert_eq!(usage.uncached_input_tokens, None);
        }
    }
    Ok(())
}

#[test]
fn original_frames_survive_failed_attempt_disconnect_and_estimator_finalization() -> Result<()> {
    use bitrouter_ai::tenancy::usage_evidence::{
        Estimate, EstimateCoverage, EstimateTrigger, Estimation, EstimatorAlgorithm, Semantics,
        Source,
    };
    let identity = owner("execution")?;
    let journal = Journal::owned(identity.clone());
    let bound = stamp(&identity, "model")?;
    let mut rejected = journal.reserve(bound.clone())?;
    let rejected_id = rejected.arm(&bound)?;
    rejected.http_status(401)?;
    rejected.observe_usage_frame(
        Protocol::Responses,
        Source::HttpError,
        &json!({"input_tokens":2}),
    )?;
    drop(rejected);
    let mut disconnected = journal.reserve(bound.clone())?;
    let disconnected_id = disconnected.arm(&bound)?;
    disconnected.http_status(200)?;
    disconnected.observe_usage_frame(
        Protocol::Messages,
        Source::MessageStart,
        &json!({"input_tokens":0}),
    )?;
    disconnected.observe_usage_frame(
        Protocol::Messages,
        Source::MessageDelta,
        &json!({"output_tokens":3}),
    )?;
    drop(disconnected);
    journal.observe_estimator(Some(Estimate {
        algorithm: EstimatorAlgorithm::StreamCharacterCeiling,
        version: 1,
        characters_per_token: 4,
        coverage: EstimateCoverage::PromptTextAndObservedTextReasoning,
        trigger: EstimateTrigger::Disconnected,
        prompt_characters: 5,
        output_characters: 9,
        input_tokens: 2,
        output_tokens: 3,
    }))?;
    let frozen = journal.freeze()?;
    let snapshot = frozen.usage_evidence.clone();
    let document = snapshot.document(&receipt(frozen, Outcome::Unknown)?);
    document.validate()?;
    ensure!(
        document.frames.len() == 3
            && document.frames[0].attempt_id == rejected_id
            && document.frames[1].attempt_id == disconnected_id
    );
    ensure!(
        document
            .frames
            .iter()
            .enumerate()
            .all(|(n, f)| f.sequence == n as u64 && f.semantics == Semantics::Snapshot)
    );
    ensure!(
        document.attempts[0].outcome == Outcome::Failed
            && document.attempts[1].outcome == Outcome::Unknown
    );
    ensure!(document.attempts.iter().all(|a| !a.terminal_observed));
    ensure!(
        document.estimation == Estimation::Captured
            && document.estimate.context("estimate")?.output_tokens == 3
    );
    ensure!(matches!(
        journal.observe_estimator(None),
        Err(Error::Closed)
    ));
    Ok(())
}

#[test]
fn owned_linkage_is_bidirectional_bounded_and_refuses_reparenting_or_started_child() -> Result<()> {
    let parent = Journal::owned(owner("parent")?);
    let child = Journal::owned(owner("child")?);
    parent.link_child(&child)?;
    ensure!(parent.freeze()?.usage_evidence.children == vec!["child".try_into()?]);
    ensure!(child.freeze()?.usage_evidence.parent == Some("parent".try_into()?));
    ensure!(parent.link_child(&child).is_err());
    let parent = Journal::owned(owner("second-parent")?);
    let identity = owner("started")?;
    let child = Journal::owned(identity.clone());
    let bound = stamp(&identity, "model")?;
    let mut permit = child.reserve(bound.clone())?;
    permit.arm(&bound)?;
    ensure!(parent.link_child(&child).is_err());
    drop(permit);
    for index in 0..64 {
        parent.link_child(&Journal::owned(owner(&format!("child-{index}"))?))?;
    }
    ensure!(matches!(
        parent.link_child(&Journal::owned(owner("overflow")?)),
        Err(Error::Capacity)
    ));
    Ok(())
}

#[test]
fn estimator_provenance_is_idempotent_conflicting_and_closed_after_freeze() -> Result<()> {
    use bitrouter_ai::tenancy::usage_evidence::{
        Estimate, EstimateCoverage, EstimateTrigger, EstimatorAlgorithm,
    };
    let estimate = Estimate {
        algorithm: EstimatorAlgorithm::StreamCharacterCeiling,
        version: 1,
        characters_per_token: 4,
        coverage: EstimateCoverage::PromptTextAndObservedTextReasoning,
        trigger: EstimateTrigger::Completed,
        prompt_characters: 5,
        output_characters: 9,
        input_tokens: 2,
        output_tokens: 3,
    };
    for initial in [None, Some(estimate.clone())] {
        let journal = Journal::owned(owner("estimator-observation")?);
        journal.observe_estimator(initial.clone())?;
        journal.observe_estimator(initial.clone())?;
        let conflicting = if initial.is_some() {
            None
        } else {
            Some(estimate.clone())
        };
        ensure!(matches!(
            journal.observe_estimator(conflicting.clone()),
            Err(Error::Conflict)
        ));
        let frozen = journal.freeze()?;
        ensure!(frozen.usage_evidence.estimator_seen && frozen.usage_evidence.estimate == initial);
        ensure!(matches!(
            journal.observe_estimator(initial),
            Err(Error::Closed)
        ));
        ensure!(matches!(
            journal.observe_estimator(conflicting),
            Err(Error::Closed)
        ));
    }
    Ok(())
}

#[test]
fn technical_operation_uses_actual_arm_ids_without_merging_same_named_targets() -> Result<()> {
    let identity = owner("technical-execution")?;
    let journal = Journal::owned(identity.clone());
    let original = stamp(&identity, "same-model")?;
    // Dropping a reservation does not add a technical operation or real ID.
    drop(journal.reserve(original.clone())?);
    let first = journal.technical.begin(std::time::Instant::now(), false);
    let mut actual = Vec::new();
    for status in [401, 503] {
        let mut permit = journal.reserve(original.clone())?;
        let id = permit.arm(&original)?;
        first.armed(&id);
        actual.push(id);
        permit.http_status(status)?;
        drop(permit);
    }
    let mut other = original.clone();
    other.credential.revision_id = "other-credential-revision".try_into()?;
    other.target = project_target(
        &identity.installation,
        &other.route,
        &other.credential,
        "provider",
        "same-model",
        None,
    )?;
    other.candidate = b"exact-private-projection:same-model:other-credential"
        .to_vec()
        .into();
    // Name/model equality is irrelevant: this is a different original operation.
    let second = journal.technical.begin(std::time::Instant::now(), false);
    let mut permit = journal.reserve(other.clone())?;
    let id = permit.arm(&other)?;
    second.armed(&id);
    actual.push(id);
    permit.http_status(503)?;
    drop(permit);
    first.finish(false);
    second.finish(false);
    second.selected();
    let frozen = journal.freeze()?;
    let statuses = frozen.http_statuses.clone();
    let strict = receipt(frozen, Outcome::Failed)?;
    let terminal = crate::tenancy::receipts::store::format::Terminal::Strict(std::sync::Arc::new(
        crate::tenancy::receipts::store::Candidate::new(
            strict,
            crate::tenancy::receipts::store::Disposition {
                dispatch: DispatchState::Started,
                statuses,
                finishes: Vec::new(),
                auxiliary_digest: None,
                named: None,
            },
        )?,
    ));
    journal.technical.freeze();
    let data = journal
        .technical
        .take(&terminal)
        .context("real arm association")?;
    ensure!(data.operations.len() == 2 && data.operations[0].attempt_ids == actual[..2]);
    ensure!(data.operations[1].attempt_ids == actual[2..]);
    ensure!(data.operations[0].selected_attempt_id.is_none());
    ensure!(data.operations[1].selected_attempt_id.as_ref() == actual.last());
    Ok(())
}

/// Each attempt keeps its own finish. A rejected or lost attempt never carries
/// a finish, even one its payload reported, and never lends one to a fallback.
#[test]
fn finishes_are_committed_per_attempt_only_with_a_validated_terminal() -> Result<()> {
    use bitrouter_ai::executions::FinishReason;
    let owner = owner("execution")?;
    let journal = Journal::owned(owner.clone());
    let stamp = stamp(&owner, "actual")?;
    let mut rejected = journal.reserve(stamp.clone())?;
    rejected.arm(&stamp)?;
    rejected.observe_finish(Some(FinishReason::Stop))?;
    rejected.http_status(503)?;
    drop(rejected);
    let mut lost = journal.reserve(stamp.clone())?;
    lost.arm(&stamp)?;
    lost.http_status(200)?;
    lost.observe_finish(Some(FinishReason::Stop))?;
    drop(lost);
    let mut failed = journal.reserve(stamp.clone())?;
    failed.arm(&stamp)?;
    failed.http_status(200)?;
    failed.validated_completion(false)?;
    drop(failed);
    let mut fallback = journal.reserve(stamp.clone())?;
    fallback.arm(&stamp)?;
    fallback.http_status(200)?;
    fallback.observe_finish(Some(FinishReason::Length))?;
    fallback.validated_completion(true)?;
    // A validated terminal is final.
    fallback.observe_finish(Some(FinishReason::Other))?;
    drop(fallback);
    let frozen = journal.freeze()?;
    ensure!(
        frozen
            .attempts
            .iter()
            .map(|attempt| attempt.outcome)
            .collect::<Vec<_>>()
            == [
                Outcome::Failed,
                Outcome::Unknown,
                Outcome::Failed,
                Outcome::Completed
            ]
    );
    ensure!(
        frozen.finishes
            == [
                None,
                None,
                Some(FinishReason::Error),
                Some(FinishReason::Length)
            ],
        "{:?}",
        frozen.finishes
    );
    Ok(())
}

#[test]
fn caller_cancel_before_the_send_records_no_attempt_and_stops_arming() -> Result<()> {
    let owner = owner("execution")?;
    let journal = Journal::owned(owner.clone());
    let stamp = stamp(&owner, "model")?;
    let mut reserved = journal.reserve(stamp.clone())?;
    ensure!(journal.cancel_for_caller()?);
    // No send happens after the cancel, and no attempt is manufactured.
    ensure!(reserved.arm(&stamp).is_err());
    drop(reserved);
    ensure!(journal.reserve(stamp).is_err());
    ensure!(journal.freeze()?.attempts.is_empty());
    Ok(())
}

#[test]
fn caller_cancel_turns_a_live_attempt_cancelled_but_a_validated_terminal_wins() -> Result<()> {
    for validated in [false, true] {
        let owner = owner("execution")?;
        let journal = Journal::owned(owner.clone());
        let stamp = stamp(&owner, "model")?;
        let mut permit = journal.reserve(stamp.clone())?;
        permit.arm(&stamp)?;
        permit.http_status(200)?;
        permit.observe_usage(Protocol::Decisions, &known_usage())?;
        ensure!(journal.cancel_for_caller()?);
        ensure!(!journal.terminal_observed()?);
        if validated {
            // The provider terminal arrives after the cancel was accepted.
            permit.validated_completion(true)?;
            ensure!(journal.terminal_observed()?);
            ensure!(!journal.cancel_for_caller()?);
        }
        drop(permit);
        let frozen = journal.freeze()?;
        let attempt = frozen.attempts.first().context("attempt")?;
        ensure!(
            attempt.outcome
                == if validated {
                    Outcome::Completed
                } else {
                    Outcome::Cancelled
                },
            "validated={validated}"
        );
        ensure!(frozen.usage.input_tokens == Some(10));
    }
    Ok(())
}
