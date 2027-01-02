use anyhow::{Context, Result, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};

use super::{Conversation, Conversations};
use crate::continuation::{ContinuationKey, ContinuationKeySource};

const COLUMNS: [&str; 6] = [
    "turn_identity",
    "root_identity",
    "parent_identity",
    "nonce",
    "ciphertext",
    "CAST(expires_at AS TEXT)",
];

async fn database() -> Result<DatabaseConnection> {
    let db = crate::db::connect("sqlite::memory:").await?;
    crate::db::run_migrations(&db).await?;
    Ok(db)
}

/// A store with a key of its own.
fn store(db: &DatabaseConnection) -> Result<Conversations> {
    let key = ContinuationKey::from_bytes(rand::random())?;
    Ok(Conversations::new(
        db.clone(),
        ContinuationKeySource::fixed(key),
        TimeDelta::hours(1),
    ))
}

fn texts(conversation: &Conversation) -> Vec<String> {
    conversation
        .turns
        .iter()
        .map(|turn| String::from_utf8_lossy(turn).into_owned())
        .collect()
}

async fn rows(db: &DatabaseConnection) -> Result<Vec<String>> {
    let sql = format!(
        "SELECT {} AS stored FROM conversation_turns",
        COLUMNS
            .map(|column| format!("coalesce({column}, '')"))
            .join(" || ' ' || ")
    );
    db.query_all(Statement::from_string(DatabaseBackend::Sqlite, sql))
        .await?
        .iter()
        .map(|row| Ok(row.try_get("", "stored")?))
        .collect()
}

/// Two turns, `one` and then `two`.
async fn two_turns(store: &Conversations, now: DateTime<Utc>) -> Result<()> {
    store
        .save("alice", "one", None, b"first words", now)
        .await?;
    let first = store.load("alice", "one", now).await?.context("first")?;
    store
        .save("alice", "two", Some(&first.end), b"second words", now)
        .await
}

#[tokio::test]
async fn a_reply_can_be_continued_more_than_once() -> Result<()> {
    let db = database().await?;
    let store = store(&db)?;
    let now = Utc::now();
    two_turns(&store, now).await?;
    let first = store.load("alice", "one", now).await?.context("first")?;
    store
        .save("alice", "other", Some(&first.end), b"other words", now)
        .await?;

    for (id, expected) in [
        ("one", vec!["first words"]),
        ("two", vec!["first words", "second words"]),
        ("other", vec!["first words", "other words"]),
    ] {
        let conversation = store.load("alice", id, now).await?.context(id)?;
        ensure!(texts(&conversation) == expected, "{id}");
    }
    Ok(())
}

#[tokio::test]
async fn a_conversation_belongs_to_one_owner_and_is_never_stored_as_text() -> Result<()> {
    let db = database().await?;
    let store = store(&db)?;
    let now = Utc::now();
    two_turns(&store, now).await?;

    ensure!(store.load("bob", "two", now).await?.is_none());
    ensure!(store.load("alice", "three", now).await?.is_none());
    let rows = rows(&db).await?;
    ensure!(rows.len() == 2);
    for row in rows {
        for plain in ["alice", "one", "two", "words"] {
            ensure!(!row.contains(plain), "{plain} is readable in {row}");
        }
    }
    // Each owner has its own identifiers.
    store.save("bob", "one", None, b"bob's words", now).await?;
    let bob = store.load("bob", "one", now).await?.context("bob")?;
    ensure!(texts(&bob) == ["bob's words"]);
    Ok(())
}

#[tokio::test]
async fn a_whole_conversation_lasts_one_hour_after_its_last_use() -> Result<()> {
    let db = database().await?;
    let store = store(&db)?;
    let start = Utc::now();
    let after = |minutes| start + TimeDelta::minutes(minutes);
    two_turns(&store, start).await?;

    // Using the first reply keeps the second one too.
    ensure!(store.load("alice", "one", after(59)).await?.is_some());
    store.prune(after(118)).await?;
    ensure!(store.load("alice", "two", after(118)).await?.is_some());

    ensure!(store.load("alice", "two", after(178)).await?.is_none());
    store.prune(after(178)).await?;
    ensure!(rows(&db).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn changed_or_incomplete_rows_never_become_a_conversation() -> Result<()> {
    let now = Utc::now();
    for (change, expected) in [
        // Content of another turn, or under another parent, does not decrypt.
        (
            "UPDATE conversation_turns SET ciphertext = (SELECT ciphertext FROM conversation_turns WHERE parent_identity IS NULL), nonce = (SELECT nonce FROM conversation_turns WHERE parent_identity IS NULL) WHERE parent_identity IS NOT NULL",
            "error",
        ),
        (
            "UPDATE conversation_turns SET parent_identity = NULL",
            "error",
        ),
        (
            "DELETE FROM conversation_turns WHERE parent_identity IS NULL",
            "none",
        ),
        (
            "UPDATE conversation_turns SET parent_identity = turn_identity",
            "none",
        ),
    ] {
        let db = database().await?;
        let store = store(&db)?;
        two_turns(&store, now).await?;
        db.execute_unprepared(change).await?;
        let found = match store.load("alice", "two", now).await {
            Ok(Some(_)) => "conversation",
            Ok(None) => "none",
            Err(_) => "error",
        };
        ensure!(found == expected, "{change}: {found}");
    }
    Ok(())
}

#[tokio::test]
async fn a_replaced_key_loses_earlier_conversations() -> Result<()> {
    let db = database().await?;
    let now = Utc::now();
    two_turns(&store(&db)?, now).await?;
    ensure!(store(&db)?.load("alice", "two", now).await?.is_none());
    Ok(())
}

/// Upgrade a store of the previous format, then use the new table.
async fn upgrade_and_continue(db: &DatabaseConnection) -> Result<()> {
    use crate::db::store_format::{State, inspect, pre_conversations_marker};
    crate::db::run_migrations(db).await?;
    crate::auth::db::upsert_user(db, "preserved-user").await?;
    db.execute_unprepared("DROP TABLE conversation_turns")
        .await?;
    let previous = pre_conversations_marker(db.get_database_backend());
    db.execute_unprepared(&format!("UPDATE seaql_migrations SET version='{previous}'"))
        .await?;
    ensure!(inspect(db).await? == State::PreConversations);

    crate::db::run_migrations(db).await?;
    ensure!(inspect(db).await? == State::Current);
    let user = "SELECT 1 FROM users WHERE id='preserved-user'";
    ensure!(
        db.query_one(Statement::from_string(db.get_database_backend(), user))
            .await?
            .is_some()
    );

    let store = store(db)?;
    let now = Utc::now();
    two_turns(&store, now).await?;
    let conversation = store.load("alice", "two", now).await?.context("two")?;
    ensure!(texts(&conversation) == ["first words", "second words"]);
    let expired = now + TimeDelta::hours(1);
    store.prune(expired).await?;
    ensure!(store.load("alice", "two", now).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn a_store_without_conversations_upgrades_in_place() -> Result<()> {
    upgrade_and_continue(&crate::db::connect("sqlite::memory:").await?).await
}

#[cfg(feature = "db-postgres")]
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL CREATEDB; no fallback"]
async fn db_server_postgres_store_without_conversations_upgrades_in_place() -> Result<()> {
    use crate::db::migration::server_fixture::OwnedServer;
    let server = OwnedServer::new(DatabaseBackend::Postgres, "BITROUTER_TEST_DATABASE_URL").await?;
    let result = upgrade_and_continue(&server.database).await;
    server.finish(result).await
}
