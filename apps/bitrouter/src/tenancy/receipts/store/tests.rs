use super::*;
use bitrouter_ai::tenancy::execution::{Outcome, Provenance, Usage};
use sea_orm::{DatabaseConnection, TransactionTrait};

pub(super) fn candidate(
    installation: &str,
    tenant: &str,
    id: &str,
    principal: &str,
) -> Result<Candidate> {
    Candidate::new(
        ExecutionReceipt {
            dispatch: bitrouter_ai::tenancy::execution::Dispatch::Strict,
            installation_id: installation.try_into()?,
            tenant_id: tenant.try_into()?,
            principal_id: principal.try_into()?,
            execution_id: id.try_into()?,
            correlation_id: "same-correlation".try_into()?,
            execution_revision: "revision".try_into()?,
            state: ReceiptState::Incomplete,
            outcome: Outcome::Failed,
            attempts: Vec::new(),
            usage: Usage {
                input_tokens: None,
                output_tokens: None,
                cache_read_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
                provenance: Provenance::Unknown,
                complete: false,
            },
            recorded_at: "2026-10-25T00:00:00Z".try_into()?,
        },
        Disposition {
            dispatch: DispatchState::NotStarted,
            statuses: Vec::new(),
            finishes: Vec::new(),
            auxiliary_digest: None,
            named: None,
        },
    )
}
async fn open() -> Result<DatabaseConnection> {
    let db = crate::db::connect("sqlite::memory:").await?;
    crate::db::run_migrations(&db).await?;
    Ok(db)
}
pub(super) async fn commit(db: &DatabaseConnection, candidate: &Candidate) -> Result<bool> {
    let tx = db.begin().await?;
    let result = async {
        let inserted = insert(&tx, candidate).await?;
        super::super::auxiliary_store::insert(&tx, candidate).await?;
        if db.get_database_backend() == DatabaseBackend::Sqlite {
            let change = obligations::reconcile(
                &tx,
                &candidate.receipt.installation_id,
                &obligations::Key {
                    tenant: candidate.receipt.tenant_id.clone(),
                    execution: candidate.receipt.execution_id.clone(),
                },
                &|_, _| Ok(()),
            )
            .await?;
            drop(change);
        }
        Ok::<_, anyhow::Error>(inserted)
    }
    .await;
    match result {
        Ok(inserted) => {
            tx.commit().await?;
            Ok(inserted)
        }
        Err(error) => {
            tx.rollback().await?;
            Err(error)
        }
    }
}
#[tokio::test]
async fn committed_exact_replay_is_immutable_and_every_identity_is_scoped() -> Result<()> {
    let db = open().await?;
    let initial = candidate("installation", "tenant", "A", "creator")?;
    ensure!(commit(&db, &initial).await?);
    ensure!(!commit(&db, &initial).await?);
    let tx = db.begin().await?;
    let loaded = lookup(
        &tx,
        &initial.receipt.installation_id,
        &initial.receipt.tenant_id,
        &initial.receipt.execution_id,
    )
    .await?
    .context("committed receipt")?;
    ensure!(serde_json::to_string(&loaded)? == initial.json);
    tx.rollback().await?;
    ensure!(
        commit(
            &db,
            &candidate("installation", "tenant", "A", "other-creator")?
        )
        .await
        .is_err()
    );
    for (installation, tenant) in [
        ("other-installation", "tenant"),
        ("installation", "other-tenant"),
    ] {
        ensure!(
            lookup(
                &db,
                &installation.try_into()?,
                &tenant.try_into()?,
                &"A".try_into()?
            )
            .await?
            .is_none()
        );
        ensure!(commit(&db, &candidate(installation, tenant, "A", "creator")?).await?);
    }
    let loaded = lookup(
        &db,
        &initial.receipt.installation_id,
        &initial.receipt.tenant_id,
        &initial.receipt.execution_id,
    )
    .await?
    .context("unchanged creator")?;
    ensure!(loaded.principal_id.as_str() == "creator");
    db.close().await?;
    Ok(())
}
#[tokio::test]
async fn correlation_multiplicity_is_query_wide_case_sensitive_and_cursor_bounded() -> Result<()> {
    let db = open().await?;
    for id in ["A", "B", "a"] {
        commit(&db, &candidate("installation", "tenant", id, "creator")?).await?;
    }
    commit(
        &db,
        &candidate("installation", "other-tenant", "AA", "other")?,
    )
    .await?;
    let tx = db.begin().await?;
    let installation = "installation".try_into()?;
    let tenant = "tenant".try_into()?;
    let correlation = "same-correlation".try_into()?;
    let first = page(&tx, &installation, &tenant, &correlation, None, 1).await?;
    ensure!(
        first.execution_ids == vec!["A".try_into()?]
            && first.multiple_executions
            && first.next_after == Some("A".try_into()?)
    );
    let second = page(
        &tx,
        &installation,
        &tenant,
        &correlation,
        first.next_after.as_ref(),
        1,
    )
    .await?;
    ensure!(second.execution_ids == vec!["B".try_into()?] && second.multiple_executions);
    let last = page(
        &tx,
        &installation,
        &tenant,
        &correlation,
        second.next_after.as_ref(),
        1,
    )
    .await?;
    ensure!(
        last.execution_ids == vec!["a".try_into()?]
            && last.multiple_executions
            && last.next_after.is_none()
    );
    let empty = page(
        &tx,
        &installation,
        &tenant,
        &correlation,
        Some(&"z".try_into()?),
        1,
    )
    .await?;
    ensure!(
        empty.execution_ids.is_empty() && empty.multiple_executions && empty.next_after.is_none()
    );
    ensure!(
        page(&tx, &installation, &tenant, &correlation, None, 101)
            .await
            .is_err()
    );
    tx.rollback().await?;
    db.close().await?;
    Ok(())
}
#[tokio::test]
async fn corrupt_projection_digest_and_oversized_payload_fail_before_returning_evidence()
-> Result<()> {
    for corruption in [
        "UPDATE tenancy_execution_receipts SET principal_id='changed'",
        "UPDATE tenancy_execution_receipts SET content_digest='bad'",
        "UPDATE tenancy_execution_receipts SET byte_count=0",
        "UPDATE tenancy_execution_receipts SET unknown_outcome=1",
        "UPDATE tenancy_execution_receipts SET receipt_json=CAST(zeroblob(1048577) AS TEXT)",
    ] {
        let db = open().await?;
        let value = candidate("installation", "tenant", "execution", "creator")?;
        commit(&db, &value).await?;
        db.execute_unprepared(corruption).await?;
        ensure!(
            lookup(
                &db,
                &value.receipt.installation_id,
                &value.receipt.tenant_id,
                &value.receipt.execution_id
            )
            .await
            .is_err(),
            "corruption was exposed: {corruption}"
        );
        db.close().await?;
    }
    Ok(())
}
#[tokio::test]
async fn rollback_is_not_a_receipt_and_restart_preserves_exact_committed_bytes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let url = format!("sqlite://{}", dir.path().join("receipts.sqlite").display());
    let db = crate::db::connect(&url).await?;
    crate::db::run_migrations(&db).await?;
    let value = candidate("installation", "tenant", "execution", "creator")?;
    let tx = db.begin().await?;
    ensure!(insert(&tx, &value).await?);
    tx.rollback().await?;
    ensure!(
        lookup(
            &db,
            &value.receipt.installation_id,
            &value.receipt.tenant_id,
            &value.receipt.execution_id
        )
        .await?
        .is_none()
    );
    commit(&db, &value).await?;
    db.close().await?;
    let db = crate::db::connect(&url).await?;
    let saved = lookup(
        &db,
        &value.receipt.installation_id,
        &value.receipt.tenant_id,
        &value.receipt.execution_id,
    )
    .await?
    .context("reopened receipt")?;
    ensure!(serde_json::to_string(&saved)? == value.json);
    let inventory = inventory(&db, &value.receipt.installation_id).await?;
    ensure!(
        inventory.bytes == value.bytes() + value.auxiliary_bytes() && inventory.unknown_count == 0
    );
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn startup_inventory_rejects_understated_bytes_and_hidden_unknown_before_admission()
-> Result<()> {
    for corruption in [
        "UPDATE tenancy_execution_receipts SET byte_count=-1",
        "UPDATE tenancy_execution_receipts SET byte_count=byte_count-1",
        "UPDATE tenancy_execution_receipts SET unknown_outcome=1",
        "UPDATE tenancy_execution_receipts SET receipt_json=json_set(receipt_json,'$.state','unknown'),byte_count=length(CAST(json_set(receipt_json,'$.state','unknown') AS BLOB))+length(CAST(disposition_json AS BLOB))",
        "UPDATE tenancy_execution_receipts SET execution_id=CAST(zeroblob(129) AS TEXT)",
        "UPDATE tenancy_execution_receipts SET disposition_json=CAST(zeroblob(1025) AS TEXT),byte_count=length(CAST(receipt_json AS BLOB))+1025",
    ] {
        let db = open().await?;
        let value = candidate("installation", "tenant", "execution", "creator")?;
        commit(&db, &value).await?;
        ensure!(inventory(&db, &value.receipt.installation_id).await?.rows == 1);
        db.execute_unprepared(corruption).await?;
        ensure!(
            inventory(&db, &value.receipt.installation_id)
                .await
                .is_err(),
            "startup admitted corrupted inventory: {corruption}"
        );
        db.close().await?;
    }
    Ok(())
}

#[cfg(any(feature = "db-postgres", feature = "db-mysql"))]
mod server;

mod counts;

mod ordered;

#[test]
fn finish_codes_fit_the_bound_and_keep_legacy_bytes() -> Result<()> {
    let legacy = r#"{"dispatch":"started","statuses":[200],"usage_evidence_digest":"d"}"#;
    let stored: StoredDisposition = serde_json::from_str(legacy)?;
    ensure!(stored.finishes.is_empty() && serde_json::to_string(&stored)? == legacy);
    let full = StoredDisposition {
        dispatch: DispatchState::Started,
        statuses: vec![Some(503); 64],
        finishes: vec![Some(FinishReason::ContentFilter); 64],
        auxiliary_digest: Some("a".repeat(64)),
        usage_evidence_digest: "e".repeat(64),
        named: Some(NamedEvidence {
            conversion: None,
            output: bitrouter_ai::executions::OutputProgress {
                events: u64::MAX,
                bytes: u64::MAX,
                last_output_at: Some("2026-12-06T00:00:00.000000000+00:00".into()),
            },
            failure: Some(bitrouter_ai::executions::FailureObservation {
                class: bitrouter_ai::executions::FailureClass::UpstreamDisconnect,
                attempt_id: Some("a".repeat(64)),
                upstream_status: Some(599),
                progress_floor_secs: Some(u64::MAX),
                observed_at: "2026-12-06T00:00:00.000000000+00:00".into(),
            }),
            // The largest disposition carries every optional member.
            caller_requested: true,
        }),
    };
    let encoded = serde_json::to_string(&full)?;
    ensure!(encoded.len() <= MAX_DISPOSITION, "{}", encoded.len());
    let decoded: StoredDisposition = serde_json::from_str(&encoded)?;
    ensure!(decoded.finishes == full.finishes);
    let mixed = r#"{"dispatch":"started","statuses":[200,503],"finishes":"e-","usage_evidence_digest":"d"}"#;
    let mixed: StoredDisposition = serde_json::from_str(mixed)?;
    ensure!(mixed.finishes == [Some(FinishReason::Error), None]);
    ensure!(
        serde_json::from_str::<StoredDisposition>(
            r#"{"dispatch":"started","statuses":[200],"finishes":"x","usage_evidence_digest":"d"}"#
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn finishes_must_match_attempts_and_their_outcomes() -> Result<()> {
    let mut receipt = candidate("installation", "tenant", "finish", "principal")?.receipt;
    receipt.attempts = vec![bitrouter_ai::tenancy::execution::Attempt {
        attempt_id: "attempt".try_into()?,
        candidate_index: None,
        observed_http_status: Some(200),
        target: None,
        outcome: Outcome::Completed,
        usage: receipt.usage.clone(),
        native_usage: Vec::new(),
    }];
    let stored = |finishes| StoredDisposition {
        dispatch: DispatchState::Started,
        statuses: vec![Some(200)],
        finishes,
        auxiliary_digest: None,
        usage_evidence_digest: String::new(),
        named: None,
    };
    ensure!(stored(Vec::new()).validate_finishes(&receipt).is_ok());
    ensure!(stored(vec![None]).validate_finishes(&receipt).is_ok());
    ensure!(
        stored(vec![Some(FinishReason::Stop)])
            .validate_finishes(&receipt)
            .is_ok()
    );
    ensure!(
        stored(vec![Some(FinishReason::Error)])
            .validate_finishes(&receipt)
            .is_err()
    );
    ensure!(
        stored(vec![None, None])
            .validate_finishes(&receipt)
            .is_err()
    );
    receipt.attempts[0].outcome = Outcome::Unknown;
    ensure!(
        stored(vec![Some(FinishReason::Stop)])
            .validate_finishes(&receipt)
            .is_err()
    );
    Ok(())
}

#[test]
fn all_64_attempt_conversion_observations_fit_one_disposition() -> Result<()> {
    use crate::tenancy::executions::output::presentation::{ConversionFacts, NativeAttempt};
    use bitrouter_ai::executions::{
        Protocol,
        conversion::{Diagnostic, Presentation, PresentationState, SourceDigest, Stage},
    };
    let mut attempts = std::collections::BTreeMap::new();
    for index in 0..64 {
        let id = format!("{index:064x}");
        attempts.insert(
            id.clone(),
            NativeAttempt {
                discovered_ordinal: Some(index),
                protocol: Protocol::ChatCompletions,
                failure: Some(Diagnostic {
                    stage: Stage::Upstream,
                    code: "upstream_invalid_output".into(),
                    message: "The upstream attempt failed.".into(),
                    attempt_id: Some(id),
                    upstream_status: Some(599),
                }),
                source: Some(SourceDigest {
                    byte_count: u64::MAX,
                    sha256: "f".repeat(64),
                    complete: false,
                }),
            },
        );
    }
    let named = NamedEvidence {
        conversion: Some(ConversionFacts {
            deployment_base: Some(serde_json::from_value(serde_json::json!({
                "installation":"installation","tenant":"tenant","configuration":"configuration",
                "route":{"owner_kind":"tenant","owner_id":"tenant","resource_kind":"route","resource_id":"model","revision_id":"route-revision"},
                "protocol":"chat_completions","ordinal":0,"admission":"unprofiled"
            }))?),
            presentation: Presentation {
                state: PresentationState::Failed,
                protocol: Protocol::Messages,
                error: None,
            },
            attempts,
        }),
        output: bitrouter_ai::executions::OutputProgress {
            events: u64::MAX,
            bytes: u64::MAX,
            last_output_at: None,
        },
        failure: None,
        caller_requested: false,
    };
    let stored = StoredDisposition {
        dispatch: DispatchState::Started,
        statuses: vec![Some(599); 64],
        finishes: vec![None; 64],
        auxiliary_digest: None,
        usage_evidence_digest: "a".repeat(64),
        named: Some(named.clone()),
    };
    let encoded = serde_json::to_vec(&stored)?;
    ensure!(encoded.len() <= MAX_DISPOSITION);
    ensure!(serde_json::from_slice::<StoredDisposition>(&encoded)?.named == Some(named));
    Ok(())
}
