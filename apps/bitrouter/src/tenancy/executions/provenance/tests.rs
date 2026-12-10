use super::*;
use anyhow::{Context, Result, ensure};
use bitrouter_protocol::protocol::{InboundAdapter, responses::ResponsesAdapter};
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};
use serde_json::json;

fn origin(credential: &str, version: &str) -> Origin {
    Origin {
        credential_id: credential.into(),
        credential_version: version.into(),
    }
}

fn identity(tenant: &str) -> Result<Identity> {
    Ok(Identity {
        installation: "installation".try_into()?,
        tenant: tenant.try_into()?,
        principal: "principal".try_into()?,
        execution: "execution".try_into()?,
        correlation: "ex_reasoning".try_into()?,
        revision: "revision".try_into()?,
        named: true,
        ordered: None,
    })
}

async fn database() -> Result<DatabaseConnection> {
    let db = crate::db::connect("sqlite::memory:").await?;
    crate::db::run_migrations(&db).await?;
    Ok(db)
}

async fn origins(
    db: &impl ConnectionTrait,
    tenant: &str,
    encrypted: &[&str],
    now: DateTime<Utc>,
) -> Result<Index> {
    let digests = encrypted.iter().map(|value| digest(value)).collect();
    Ok(lookup(
        db,
        &"installation".try_into()?,
        &tenant.try_into()?,
        &digests,
        now,
    )
    .await?)
}

async fn rows(db: &impl ConnectionTrait) -> Result<i64> {
    let row = db
        .query_one(Statement::from_string(
            db.get_database_backend(),
            format!("SELECT COUNT(*) AS n FROM {TABLE}"),
        ))
        .await?
        .context("count")?;
    Ok(row.try_get("", "n")?)
}

fn produced(encrypted: &str, origin: &Origin) -> Produced {
    Produced {
        digest: digest(encrypted),
        origin: origin.clone(),
    }
}

#[tokio::test]
async fn recorded_origin_is_read_back_only_by_its_tenant() -> Result<()> {
    let db = database().await?;
    let now = Utc::now();
    let (a, b) = (origin("cred1-a", "v1"), origin("cred1-b", "v1"));
    record(
        &db,
        &identity("tenant-a")?,
        &[produced("opaque-1", &a)],
        now,
    )
    .await?;
    let own = origins(&db, "tenant-a", &["opaque-1"], now).await?;
    ensure!(own.produced_by(&digest("opaque-1"), &a));
    // Another credential, or another version of the same one, is another origin.
    ensure!(!own.produced_by(&digest("opaque-1"), &b));
    ensure!(!own.produced_by(&digest("opaque-1"), &origin("cred1-a", "v2")));
    let other = origins(&db, "tenant-b", &["opaque-1"], now).await?;
    ensure!(!other.produced_by(&digest("opaque-1"), &a));
    // The first recorded origin is kept.
    record(
        &db,
        &identity("tenant-a")?,
        &[produced("opaque-1", &b)],
        now,
    )
    .await?;
    let own = origins(&db, "tenant-a", &["opaque-1"], now).await?;
    ensure!(own.produced_by(&digest("opaque-1"), &a));
    Ok(())
}

#[tokio::test]
async fn expired_origins_prove_nothing_and_are_removed() -> Result<()> {
    let db = database().await?;
    let now = Utc::now();
    let a = origin("cred1-a", "v1");
    let old = now - RETENTION - TimeDelta::minutes(1);
    record(
        &db,
        &identity("tenant-a")?,
        &[produced("opaque-old", &a)],
        old,
    )
    .await?;
    ensure!(rows(&db).await? == 1);
    ensure!(
        !origins(&db, "tenant-a", &["opaque-old"], now)
            .await?
            .produced_by(&digest("opaque-old"), &a)
    );
    // The next receipt transaction removes expired rows and keeps live ones.
    record(
        &db,
        &identity("tenant-b")?,
        &[produced("opaque-new", &a)],
        now,
    )
    .await?;
    ensure!(rows(&db).await? == 1);
    ensure!(
        origins(&db, "tenant-b", &["opaque-new"], now)
            .await?
            .produced_by(&digest("opaque-new"), &a)
    );
    Ok(())
}

#[tokio::test]
async fn origins_survive_a_restart_and_the_format_upgrade() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("gateway.db").display()
    );
    let a = origin("cred1-a", "v1");
    let now = Utc::now();
    let db = crate::db::connect(&url).await?;
    crate::db::run_migrations(&db).await?;
    // A store written by the Executions format has no provenance table.
    db.execute_unprepared(&format!("DROP TABLE {TABLE}"))
        .await?;
    db.execute(Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Sqlite,
        "UPDATE seaql_migrations SET version = ?",
        [crate::db::store_format::PRE_PROVENANCE_SQLITE.into()],
    ))
    .await?;
    ensure!(
        crate::db::store_format::inspect(&db).await?
            == crate::db::store_format::State::PreProvenance
    );
    crate::db::run_migrations(&db).await?;
    ensure!(
        crate::db::store_format::inspect(&db).await? == crate::db::store_format::State::Current
    );
    record(
        &db,
        &identity("tenant-a")?,
        &[produced("opaque-1", &a)],
        now,
    )
    .await?;
    db.close().await?;

    let db = crate::db::connect(&url).await?;
    crate::db::run_migrations(&db).await?;
    ensure!(
        origins(&db, "tenant-a", &["opaque-1"], now)
            .await?
            .produced_by(&digest("opaque-1"), &a)
    );
    db.close().await?;
    Ok(())
}

/// A Codex second turn: the first turn's reasoning, its tool call and the
/// tool's output, sent statelessly.
fn codex_turn() -> Result<Prompt> {
    Ok(ResponsesAdapter.parse_request(json!({
        "model": "served",
        "store": false,
        "input": [
            {"type":"message","role":"user","content":[{"type":"input_text","text":"list files"}]},
            {"type":"reasoning","summary":[{"type":"summary_text","text":"run ls"}],"encrypted_content":"opaque-1"},
            {"type":"local_shell_call","id":"lsh_1","call_id":"call_1","status":"completed",
             "action":{"type":"exec","command":["ls"]}},
            {"type":"function_call_output","call_id":"call_1","output":"README.md"}
        ]
    }))?)
}

fn index(entries: &[(&str, &Origin)]) -> Index {
    Index(
        entries
            .iter()
            .map(|(encrypted, origin)| (digest(encrypted), (*origin).clone()))
            .collect(),
    )
}

#[test]
fn each_target_forwards_only_reasoning_its_credential_produced() -> Result<()> {
    let (a, b) = (origin("cred1-a", "v1"), origin("cred1-b", "v1"));
    let recorded = index(&[("opaque-1", &a)]);

    // The first target uses the producing credential: forwarded verbatim.
    let mut first = codex_turn()?;
    let (replay, dropped) = project(&mut first, &recorded, &a);
    ensure!(dropped == 0);
    let sent = ResponsesAdapter.render_request_with(&first, &replay)?;
    ensure!(
        sent["input"][1]
            == json!({"type":"reasoning","summary":[{"type":"summary_text","text":"run ls"}],"encrypted_content":"opaque-1"}),
        "{sent}"
    );
    ensure!(sent["input"][2]["id"] == "lsh_1", "{sent}");

    // A fallback target with another credential drops it and the paired ID.
    let mut fallback = codex_turn()?;
    let (replay, dropped) = project(&mut fallback, &recorded, &b);
    ensure!(dropped == 1);
    let sent = ResponsesAdapter.render_request_with(&fallback, &replay)?;
    let input = sent["input"].as_array().context("input")?;
    ensure!(input.len() == 3, "{sent}");
    ensure!(
        input
            .iter()
            .all(|item| item["type"] != "reasoning" && item.get("id") != Some(&json!("lsh_1"))),
        "{sent}"
    );
    ensure!(input[1]["type"] == "local_shell_call" && input[2]["call_id"] == "call_1");
    Ok(())
}

#[test]
fn unrecorded_or_unencrypted_reasoning_is_dropped() -> Result<()> {
    let a = origin("cred1-a", "v1");
    let mut prompt = codex_turn()?;
    let (replay, dropped) = project(&mut prompt, &Index::default(), &a);
    ensure!(dropped == 1);
    let sent = ResponsesAdapter.render_request_with(&prompt, &replay)?;
    ensure!(!sent.to_string().contains("opaque-1"), "{sent}");

    let mut summary_only = ResponsesAdapter.parse_request(json!({
        "model": "served",
        "input": [
            {"type":"message","role":"user","content":[{"type":"input_text","text":"task"}]},
            {"type":"reasoning","summary":[{"type":"summary_text","text":"plan"}]}
        ]
    }))?;
    let (replay, dropped) = project(&mut summary_only, &index(&[("opaque-1", &a)]), &a);
    ensure!(dropped == 1 && summary_only.messages.len() == 1);
    ResponsesAdapter.render_request_with(&summary_only, &replay)?;
    Ok(())
}
