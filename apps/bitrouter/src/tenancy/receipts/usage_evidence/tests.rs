use super::super::{
    read,
    store::{self, Candidate, Disposition, format::Format},
};
use super::*;
use anyhow::{Context, Result, ensure};
use bitrouter_ai::tenancy::{
    execution::{ExecutionReceipt, Outcome, Provenance, ReceiptState, Usage},
    operation::{DispatchState, ErrorCode},
    validation::Validate,
};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement, TransactionTrait};
use serde_json::json;

mod chat_metadata;
mod deepseek;
mod text_tokens;

fn receipt() -> Result<ExecutionReceipt> {
    Ok(ExecutionReceipt {
        dispatch: bitrouter_ai::tenancy::execution::Dispatch::Strict,
        installation_id: "installation".try_into()?,
        tenant_id: "tenant".try_into()?,
        principal_id: "principal".try_into()?,
        execution_id: "execution".try_into()?,
        correlation_id: "correlation".try_into()?,
        execution_revision: "revision".try_into()?,
        state: ReceiptState::Unknown,
        outcome: Outcome::Unknown,
        attempts: vec![],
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
    })
}
fn candidate() -> Result<Candidate> {
    Candidate::new(
        receipt()?,
        Disposition {
            dispatch: DispatchState::NotStarted,
            statuses: vec![],
            finishes: Vec::new(),
            auxiliary_digest: None,
            named: None,
        },
    )?
    .with_usage_evidence(Snapshot::default())
}
async fn open() -> Result<DatabaseConnection> {
    let db = crate::db::connect("sqlite::memory:").await?;
    crate::db::run_migrations(&db).await?;
    Ok(db)
}
async fn write(db: &DatabaseConnection, candidate: &Candidate) -> Result<bool> {
    let tx = db.begin().await?;
    match store::insert(&tx, candidate).await {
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
async fn sql(db: &DatabaseConnection, sql: &str) -> Result<()> {
    db.execute(Statement::from_string(
        DatabaseBackend::Sqlite,
        sql.to_owned(),
    ))
    .await?;
    Ok(())
}
async fn load(db: &DatabaseConnection) -> Result<Candidate> {
    let r = receipt()?;
    store::lookup_candidate(db, &r.installation_id, &r.tenant_id, &r.execution_id)
        .await?
        .context("receipt missing")
}
#[test]
fn messages_delta_can_partition_an_earlier_cache_write_total() -> Result<()> {
    let mut capture = Snapshot::default();
    let id = "attempt".try_into()?;
    capture.observe(
        &id,
        Protocol::Messages,
        Source::MessageStart,
        &json!({"cache_creation_input_tokens":248}),
    );
    let mut delta =
        json!({"cache_creation":{"ephemeral_5m_input_tokens":148,"ephemeral_1h_input_tokens":100}});
    capture.observe(&id, Protocol::Messages, Source::MessageDelta, &delta);
    delta["cache_creation_input_tokens"] = json!(249);
    capture.observe(&id, Protocol::Messages, Source::MessageDelta, &delta);
    ensure!(!capture.frames[1].invalid && capture.frames[1].quantities.len() == 2);
    ensure!(capture.frames[2].invalid);
    Ok(())
}

#[test]
fn retains_original_zero_absence_invalid_and_media_search_without_raw_content() -> Result<()> {
    let mut capture = Snapshot::default();
    let id = "attempt".try_into()?;
    capture.observe(&id,Protocol::Messages,Source::MessageStart,&json!({"input_tokens":0,"server_tool_use":{"web_search_requests":2},"secret":"canary-never-retained"}));
    capture.observe(
        &id,
        Protocol::Messages,
        Source::MessageDelta,
        &json!({"output_tokens":4}),
    );
    capture.observe(
        &id,
        Protocol::Messages,
        Source::MessageDelta,
        &json!({"output_tokens":3}),
    );
    capture.observe(&id,Protocol::ChatCompletions,Source::ChatChunk,&json!({"prompt_tokens_details":{"audio_tokens":0,"image_tokens":8},"completion_tokens":-1}));
    ensure!(capture.frames.len() == 4 && capture.frames[0].unsupported);
    ensure!(
        capture.frames[0]
            .quantities
            .iter()
            .any(|q| q.dimension == Dimension::InputTokens && q.value == Some(0))
    );
    ensure!(
        !capture.frames[0]
            .quantities
            .iter()
            .any(|q| q.dimension == Dimension::OutputTokens)
    );
    ensure!(
        capture.frames[0]
            .quantities
            .iter()
            .any(|q| q.dimension == Dimension::WebSearchRequests && q.value == Some(2))
    );
    ensure!(
        capture.frames[1].quantities[0].value == Some(4)
            && capture.frames[2].quantities[0].value == Some(3)
    );
    ensure!(
        capture.frames[3].invalid
            && capture.frames[3]
                .quantities
                .iter()
                .any(|q| q.dimension == Dimension::OutputTokens && q.value.is_none())
    );
    ensure!(
        capture
            .frames
            .iter()
            .enumerate()
            .all(|(i, f)| f.sequence == i as u64 && f.semantics == Semantics::Snapshot)
    );
    ensure!(!serde_json::to_string(&capture.frames)?.contains("canary"));
    Ok(())
}
#[test]
fn bounds_are_sticky_and_keep_a_prefix_across_attempts() -> Result<()> {
    let mut capture = Snapshot::default();
    let id = "attempt".try_into()?;
    for _ in 0..(MAX_ATTEMPT_FRAMES + 7) {
        capture.observe(
            &id,
            Protocol::Messages,
            Source::MessageDelta,
            &json!({"output_tokens":1}),
        );
    }
    capture.observe(
        &"other".try_into()?,
        Protocol::Messages,
        Source::MessageDelta,
        &json!({"output_tokens":2}),
    );
    ensure!(capture.frames.len() == MAX_ATTEMPT_FRAMES && capture.dropped == 8);
    let mut global = Snapshot::default();
    for i in 0..8 {
        for _ in 0..100 {
            global.observe(
                &format!("a{i}").try_into()?,
                Protocol::Responses,
                Source::ResponseTerminal,
                &json!({"output_tokens":0}),
            );
        }
    }
    ensure!(global.frames.len() == EvidenceBudget::STRICT.max_frames && global.dropped == 288);
    Ok(())
}

#[test]
fn ordered_capture_scales_only_with_the_accepted_selection() -> Result<()> {
    ensure!(Snapshot::ordered(0).is_err());
    ensure!(Snapshot::ordered(65).is_err());
    for count in [1, 8, 9, 64] {
        let mut capture = Snapshot::ordered(count)?;
        let budget = EvidenceBudget::for_attempts(count)?;
        let retained = budget.max_frames.min(count * MAX_ATTEMPT_FRAMES);
        for sequence in 0..retained {
            capture.observe(
                &format!("attempt-{}", sequence % count).try_into()?,
                Protocol::Messages,
                Source::MessageDelta,
                &json!({"output_tokens":sequence}),
            );
        }
        ensure!(capture.frames.len() == retained && capture.dropped == 0);
        ensure!(serde_json::to_vec(&capture.frames)?.len() <= budget.max_frame_bytes);
        capture.observe(
            &"attempt-0".try_into()?,
            Protocol::Messages,
            Source::MessageDelta,
            &json!({"output_tokens":1}),
        );
        capture.observe(
            &"attempt-1".try_into()?,
            Protocol::Messages,
            Source::MessageDelta,
            &json!({"output_tokens":2}),
        );
        ensure!(capture.frames.len() == retained && capture.dropped == 2);
    }
    Ok(())
}
#[tokio::test]
async fn atomic_failure_replay_deletion_and_inventory_corruption() -> Result<()> {
    let db = open().await?;
    let candidate = candidate()?;
    sql(&db,"CREATE TRIGGER evidence_failure BEFORE INSERT ON tenancy_usage_evidence BEGIN SELECT RAISE(ABORT,'injected storage failure'); END").await?;
    ensure!(write(&db, &candidate).await.is_err());
    let count = db
        .query_one(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT COUNT(*) AS count FROM tenancy_execution_receipts".to_owned(),
        ))
        .await?
        .context("receipt count")?;
    ensure!(
        count.try_get::<i64>("", "count")? == 0,
        "sidecar failure must roll back the receipt insert"
    );

    ensure!(load(&db).await.is_err());
    sql(&db, "DROP TRIGGER evidence_failure").await?;
    ensure!(write(&db, &candidate).await? && !write(&db, &candidate).await?);
    let saved = load(&db).await?;
    ensure!(saved.digest == candidate.digest);
    let evidence = saved.usage_evidence;
    evidence.document.validate()?;
    ensure!(
        storage::inventory(&db, &receipt()?.installation_id).await?
            == evidence.json.len() as u64 + 16 * 1024
    );
    sql(&db, "UPDATE tenancy_usage_evidence SET byte_count=1").await?;
    ensure!(
        load(&db).await.is_err()
            && storage::inventory(&db, &receipt()?.installation_id)
                .await
                .is_err()
    );
    sql(
        &db,
        "UPDATE tenancy_usage_evidence SET byte_count=length(CAST(evidence_json AS BLOB))",
    )
    .await?;
    sql(&db, "DELETE FROM tenancy_usage_evidence").await?;
    ensure!(
        load(&db).await.is_err()
            && storage::inventory(&db, &receipt()?.installation_id)
                .await
                .is_err()
    );
    ensure!(
        write(&db, &candidate).await.is_err(),
        "replay must not repair missing evidence"
    );
    db.close().await?;
    Ok(())
}
#[tokio::test]
async fn strict_writer_stores_capture_and_restart_refuses_missing_evidence() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let candidate = candidate()?;
    let receipt = &candidate.receipt;
    let request = read::Request::UsageEvidence(receipt.execution_id.clone());
    for strip_binding in [false, true] {
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.path()
                .join(format!("missing-{strip_binding}.db"))
                .display()
        );
        let db = crate::db::connect(&url).await?;
        crate::db::run_migrations(&db).await?;
        ensure!(write(&db, &candidate).await?);
        let captured = load(&db).await?.usage_evidence;
        ensure!(captured.document.capture == Capture::Captured);
        ensure!(captured.json == candidate.usage_evidence.json);
        sql(&db, "DELETE FROM tenancy_usage_evidence").await?;
        if strip_binding {
            let json = serde_json::to_string(receipt)?;
            let private = serde_json::to_string(&Disposition {
                dispatch: DispatchState::NotStarted,
                statuses: vec![],
                finishes: Vec::new(),
                auxiliary_digest: None,
                named: None,
            })?;
            let digest = store::digest_for(Format::Strict, &json, &private);
            let bytes = i64::try_from(json.len() + private.len())?;
            db.execute(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "UPDATE tenancy_execution_receipts SET disposition_json=?,content_digest=?,byte_count=?",
                [private.into(), digest.into(), bytes.into()],
            ))
            .await?;
        }
        db.close().await?;

        let db = crate::db::connect(&url).await?;
        ensure!(load(&db).await.is_err());
        ensure!(
            storage::inventory(&db, &receipt.installation_id)
                .await
                .is_err()
        );
        let read = read::body(
            &db,
            &receipt.installation_id,
            &receipt.tenant_id,
            &request,
            || ErrorCode::StorageUnavailable.into(),
        )
        .await;
        ensure!(matches!(read, Err(failure) if failure.0.code == ErrorCode::StorageUnavailable));
        ensure!(write(&db, &candidate).await.is_err());
        db.close().await?;
    }
    Ok(())
}
#[tokio::test]
async fn durable_evidence_survives_restart_and_digest_corruption_fails_closed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("evidence.db").display()
    );
    let db = crate::db::connect(&url).await?;
    crate::db::run_migrations(&db).await?;
    let original = candidate()?;
    write(&db, &original).await?;
    db.close().await?;
    let db = crate::db::connect(&url).await?;
    ensure!(load(&db).await?.digest == original.digest);
    sql(
        &db,
        r#"UPDATE tenancy_usage_evidence SET evidence_json=replace(evidence_json,'"capture":"captured"','"capture":"unavailable"'),byte_count=byte_count+3"#,
    )
    .await?;
    ensure!(
        load(&db).await.is_err()
            && storage::inventory(&db, &receipt()?.installation_id)
                .await
                .is_err()
    );
    db.close().await?;
    Ok(())
}

#[test]
fn chat_null_chunks_do_not_exhaust_original_frame_capacity() -> Result<()> {
    let mut snapshot = Snapshot::default();
    let id = "attempt".try_into()?;
    for _ in 0..1024 {
        snapshot.observe(
            &id,
            Protocol::ChatCompletions,
            Source::ChatChunk,
            &serde_json::Value::Null,
        );
    }
    snapshot.observe(
        &id,
        Protocol::ChatCompletions,
        Source::ChatChunk,
        &json!({"prompt_tokens":0,"completion_tokens":8}),
    );
    ensure!(snapshot.frames.len() == 1 && snapshot.dropped == 0 && !snapshot.frames[0].invalid);
    Ok(())
}

#[tokio::test]
async fn missing_table_extra_index_and_oversized_cells_are_refused() -> Result<()> {
    let db = open().await?;
    let candidate = candidate()?;
    write(&db, &candidate).await?;
    sql(
        &db,
        "CREATE INDEX extra_usage_index ON tenancy_usage_evidence(tenant_id)",
    )
    .await?;
    ensure!(
        storage::inventory(&db, &receipt()?.installation_id)
            .await
            .is_err()
    );
    sql(&db, "DROP INDEX extra_usage_index").await?;
    sql(
        &db,
        "UPDATE tenancy_usage_evidence SET evidence_json=printf('%300000s','x'), byte_count=300000",
    )
    .await?;
    ensure!(
        load(&db).await.is_err()
            && storage::inventory(&db, &receipt()?.installation_id)
                .await
                .is_err()
    );
    sql(&db, "DROP TABLE tenancy_usage_evidence").await?;
    ensure!(
        storage::inventory(&db, &receipt()?.installation_id)
            .await
            .is_err()
    );
    db.close().await?;
    Ok(())
}

#[test]
fn native_generate_content_frames_preserve_exact_scalars_without_implicit_dimensions() -> Result<()>
{
    let mut capture = Snapshot::ordered(1)?;
    let attempt = "native-attempt".try_into()?;
    capture.observe(&attempt, Protocol::GenerateContent, Source::GenerateContentChunk,
        &json!({"promptTokenCount":2,"candidatesTokenCount":0,"promptTokensDetails":[{"modality":"TEXT","tokenCount":2}]}));
    ensure!(capture.frames.len() == 1);
    let first = &capture.frames[0];
    ensure!(first.protocol == Protocol::GenerateContent && first.semantics == Semantics::Snapshot);
    ensure!(
        first.quantities
            == vec![
                Quantity {
                    dimension: Dimension::InputTokens,
                    value: Some(2)
                },
                Quantity {
                    dimension: Dimension::OutputTokens,
                    value: Some(0)
                }
            ]
    );
    ensure!(first.unsupported && !first.invalid);
    capture.observe(
        &attempt,
        Protocol::GenerateContent,
        Source::GenerateContentChunk,
        &json!({"candidatesTokenCount":2147483648_u64,"thoughtsTokenCount":null}),
    );
    let next = &capture.frames[1];
    ensure!(
        next.invalid
            && next
                .quantities
                .iter()
                .all(|quantity| quantity.value.is_none())
    );
    ensure!(capture.frames[0].quantities[1].value == Some(0));
    Ok(())
}

#[test]
fn cumulative_chat_snapshots_keep_the_latest_totals_without_truncation() -> Result<()> {
    let mut snapshot = Snapshot::default();
    let id = "attempt".try_into()?;
    let mut chunk = |usage: serde_json::Value| {
        snapshot.observe(&id, Protocol::ChatCompletions, Source::ChatChunk, &usage);
    };
    // vLLM names the cached prompt only on the first and final chunk.
    chunk(
        json!({"prompt_tokens":10,"completion_tokens":0,"total_tokens":10,
        "prompt_tokens_details":{"cached_tokens":4}}),
    );
    for output in 1..=5_000 {
        chunk(json!({"prompt_tokens":10,"completion_tokens":output,"total_tokens":10 + output}));
    }
    chunk(
        json!({"prompt_tokens":10,"completion_tokens":5_000,"total_tokens":5_010,
        "prompt_tokens_details":{"cached_tokens":4}}),
    );
    // The first reports stay one by one; only the last frame keeps moving.
    ensure!(snapshot.frames.len() == MAX_ATTEMPT_FRAMES && snapshot.dropped == 0);
    ensure!(snapshot.bytes == encoded(&snapshot.frames)?);
    let output = |frame: &Frame| {
        frame
            .quantities
            .iter()
            .find(|quantity| quantity.dimension == Dimension::OutputTokens)
            .and_then(|quantity| quantity.value)
    };
    let last = snapshot.frames.last().context("last frame")?;
    ensure!(output(&snapshot.frames[0]) == Some(0) && output(&snapshot.frames[1]) == Some(1));
    ensure!(output(last) == Some(5_000) && last.quantities.len() == 4);
    ensure!(
        snapshot
            .frames
            .iter()
            .enumerate()
            .all(|(index, frame)| frame.sequence == index as u64)
    );
    Ok(())
}

fn encoded(frames: &[Frame]) -> Result<usize> {
    let mut total = 0;
    for frame in frames {
        total += serde_json::to_vec(frame)?.len();
    }
    Ok(total)
}

#[test]
fn a_full_capture_drops_chat_snapshots_that_do_not_cover_the_last_one() -> Result<()> {
    let full = json!({"prompt_tokens":10,"completion_tokens":5,
        "completion_tokens_details":{"audio_tokens":2}});
    for next in [
        // A lower count, a missing count, a different media count, an invalid
        // count and a new unknown field are separate facts.
        json!({"prompt_tokens":10,"completion_tokens":4,
            "completion_tokens_details":{"audio_tokens":2}}),
        json!({"prompt_tokens":10,"completion_tokens":6}),
        json!({"prompt_tokens":10,"completion_tokens":6,
            "completion_tokens_details":{"audio_tokens":3}}),
        json!({"prompt_tokens":10,"completion_tokens":-1,
            "completion_tokens_details":{"audio_tokens":2}}),
        json!({"prompt_tokens":10,"completion_tokens":6,"future_tokens":1,
            "completion_tokens_details":{"audio_tokens":2}}),
    ] {
        let mut snapshot = Snapshot::default();
        let id = "attempt".try_into()?;
        for _ in 0..MAX_ATTEMPT_FRAMES {
            snapshot.observe(&id, Protocol::ChatCompletions, Source::ChatChunk, &full);
        }
        ensure!(snapshot.dropped == 0);
        snapshot.observe(&id, Protocol::ChatCompletions, Source::ChatChunk, &next);
        ensure!(snapshot.dropped == 1, "{next}");
        // Truncation stays sticky, even for a snapshot that would cover it.
        snapshot.observe(&id, Protocol::ChatCompletions, Source::ChatChunk, &full);
        ensure!(snapshot.frames.len() == MAX_ATTEMPT_FRAMES && snapshot.dropped == 2);
    }
    Ok(())
}
