//! Conversations that the gateway continues for its callers.
//!
//! Each row holds what one turn added and names the turn before it, so a reply
//! can be continued more than once. Content is encrypted with the continuation
//! key and is deleted some time after the conversation was last used.

use std::collections::HashMap;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::sea_query::{Alias, Expr, Query};
use sea_orm::{ConnectionTrait, DatabaseConnection, TransactionTrait};

use super::{ContinuationKey, ContinuationKeySource, decrypt, encrypt, hmac_bytes};
use crate::db::migration::conversation_turns::TABLE;

const IDENTITY_DOMAIN: &[u8] = b"bitrouter.conversation.turn.v1";
const AAD_DOMAIN: &[u8] = b"bitrouter.conversation.aead.v1";

#[derive(Clone)]
pub(crate) struct Conversations {
    db: DatabaseConnection,
    keys: ContinuationKeySource,
    retention: TimeDelta,
}

/// The stored turn that a new turn follows.
pub(crate) struct Position {
    root: String,
    turn: String,
}

pub(crate) struct Conversation {
    /// What each turn added, oldest first.
    pub(crate) turns: Vec<Vec<u8>>,
    pub(crate) end: Position,
}

fn column(name: &str) -> Alias {
    Alias::new(name)
}

fn turn_identity(key: &ContinuationKey, owner: &str, id: &str) -> Result<String> {
    Ok(hex::encode(hmac_bytes(
        &key.secret,
        IDENTITY_DOMAIN,
        &[owner, id],
    )?))
}

fn aad(turn: &str, root: &str, parent: Option<&str>) -> Vec<u8> {
    let mut aad = AAD_DOMAIN.to_vec();
    for field in [turn, root, parent.unwrap_or_default()] {
        aad.push(0);
        aad.extend_from_slice(field.as_bytes());
    }
    aad
}

/// Every turn of a conversation expires together.
async fn keep(db: &impl ConnectionTrait, root: &str, until: i64) -> Result<()> {
    let update = Query::update()
        .table(column(TABLE))
        .value(column("expires_at"), until)
        .and_where(Expr::col(column("root_identity")).eq(root))
        .to_owned();
    db.execute(db.get_database_backend().build(&update)).await?;
    Ok(())
}

impl Conversations {
    pub(crate) fn new(
        db: DatabaseConnection,
        keys: ContinuationKeySource,
        retention: TimeDelta,
    ) -> Self {
        Self {
            db,
            keys,
            retention,
        }
    }

    fn expiry(&self, now: DateTime<Utc>) -> i64 {
        now.timestamp() + self.retention.num_seconds()
    }

    /// The conversation that ends with reply `id`, or `None` if `owner` has no
    /// such reply or it has expired. Reading it starts its time again.
    pub(crate) async fn load(
        &self,
        owner: &str,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<Conversation>> {
        let key = self.keys.load()?;
        let turn = turn_identity(&key, owner, id)?;
        let backend = self.db.get_database_backend();
        let find = Query::select()
            .column(column("root_identity"))
            .from(column(TABLE))
            .and_where(Expr::col(column("turn_identity")).eq(turn.as_str()))
            .and_where(Expr::col(column("expires_at")).gt(now.timestamp()))
            .to_owned();
        let Some(row) = self.db.query_one(backend.build(&find)).await? else {
            return Ok(None);
        };
        let root: String = row.try_get("", "root_identity")?;
        keep(&self.db, &root, self.expiry(now)).await?;

        // Another branch of the same conversation can be large. Find the path
        // to this reply before reading any content.
        let links = Query::select()
            .columns([column("turn_identity"), column("parent_identity")])
            .from(column(TABLE))
            .and_where(Expr::col(column("root_identity")).eq(root.as_str()))
            .to_owned();
        let mut parents = HashMap::new();
        for row in self.db.query_all(backend.build(&links)).await? {
            let turn: String = row.try_get("", "turn_identity")?;
            let parent: Option<String> = row.try_get("", "parent_identity")?;
            parents.insert(turn, parent);
        }
        let mut path = Vec::new();
        let mut next = Some(turn.clone());
        while let Some(turn) = next {
            let Some(parent) = parents.remove(&turn) else {
                return Ok(None);
            };
            path.push((turn, parent.clone()));
            next = parent;
        }
        path.reverse();

        let contents = Query::select()
            .columns([
                column("turn_identity"),
                column("ciphertext"),
                column("nonce"),
            ])
            .from(column(TABLE))
            .and_where(
                Expr::col(column("turn_identity")).is_in(path.iter().map(|(turn, _)| turn.clone())),
            )
            .to_owned();
        let mut encrypted = HashMap::new();
        for row in self.db.query_all(backend.build(&contents)).await? {
            let turn: String = row.try_get("", "turn_identity")?;
            let ciphertext: String = row.try_get("", "ciphertext")?;
            let nonce: String = row.try_get("", "nonce")?;
            encrypted.insert(turn, (ciphertext, nonce));
        }
        let turns = path
            .iter()
            .map(|(turn, parent)| {
                let (ciphertext, nonce) = encrypted
                    .remove(turn)
                    .context("conversation turn was deleted while it was read")?;
                decrypt(
                    &key,
                    &ciphertext,
                    &nonce,
                    &aad(turn, &root, parent.as_deref()),
                )
            })
            .collect::<Result<_>>()?;
        Ok(Some(Conversation {
            turns,
            end: Position { root, turn },
        }))
    }

    /// Store what reply `id` added to the conversation that it follows, or
    /// start a conversation with it.
    pub(crate) async fn save(
        &self,
        owner: &str,
        id: &str,
        after: Option<&Position>,
        content: &[u8],
        now: DateTime<Utc>,
    ) -> Result<()> {
        let key = self.keys.load()?;
        let turn = turn_identity(&key, owner, id)?;
        let root = after.map_or(turn.as_str(), |position| position.root.as_str());
        let parent = after.map(|position| position.turn.as_str());
        let (ciphertext, nonce) = encrypt(&key, content, &aad(&turn, root, parent))?;
        let insert = Query::insert()
            .into_table(column(TABLE))
            .columns([
                column("turn_identity"),
                column("root_identity"),
                column("parent_identity"),
                column("nonce"),
                column("ciphertext"),
                column("expires_at"),
            ])
            .values([
                turn.as_str().into(),
                root.into(),
                parent.map(ToOwned::to_owned).into(),
                nonce.into(),
                ciphertext.into(),
                self.expiry(now).into(),
            ])?
            .to_owned();
        let tx = self.db.begin().await?;
        tx.execute(tx.get_database_backend().build(&insert)).await?;
        keep(&tx, root, self.expiry(now)).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Delete expired conversations.
    pub(crate) async fn prune(&self, now: DateTime<Utc>) -> Result<()> {
        let delete = Query::delete()
            .from_table(column(TABLE))
            .and_where(Expr::col(column("expires_at")).lte(now.timestamp()))
            .to_owned();
        self.db
            .execute(self.db.get_database_backend().build(&delete))
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
