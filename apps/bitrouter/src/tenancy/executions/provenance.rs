//! Which upstream credential and model produced each encrypted Responses
//! reasoning item.
//!
//! Only the organization that produced `encrypted_content` can decrypt it, and
//! another organization refuses the whole request. Core forwards an encrypted
//! reasoning item only to the credential and model that produced it and drops
//! it for every other target. Rows are written with the terminal receipt of a
//! caller-addressed execution or a WebSocket session's turn, are scoped to one
//! tenant and are kept for [`RETENTION`].
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use bitrouter_ai::conversion::admission::{ReasoningReplay, encrypted_content};
use bitrouter_ai::{
    tenancy::{
        execution::Target,
        identity::{InstallationId, TenantId},
    },
    types::{Content, NativeReasoning, Prompt, Role},
};
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{
    ConnectionTrait, DbErr,
    sea_query::{Alias, Expr, OnConflict, Query},
};
use sha2::{Digest as _, Sha256};

use crate::db::migration::reasoning_provenance::TABLE;
use crate::tenancy::receipts::owner::{Identity, Owner};

/// How long a recorded origin can prove a replay.
pub(crate) const RETENTION: TimeDelta = TimeDelta::days(30);
/// Recorded reasoning items per attempt; later items are not recorded. A
/// Responses turn normally produces one. Rows are outside receipt capacity, so
/// this bounds what one attempt can retain.
pub(crate) const MAX_PER_ATTEMPT: usize = 16;
/// Upper bound of one recorded row, for the receipt write reservation.
pub(crate) const ROW_BYTES: usize = 768;
/// Expired rows removed by one receipt transaction.
const PRUNE_BATCH: u64 = 64;
/// Reasoning items looked up for one submission; the rest are dropped.
const MAX_LOOKUP: usize = 1024;
/// How long a submission waits for a running attempt that produced one of its
/// replayed items to commit its receipt.
pub(crate) const SETTLE_WAIT: Duration = Duration::from_secs(10);

/// SHA-256 of the item's `encrypted_content`.
pub(crate) type Digest = [u8; 32];

pub(crate) fn digest(encrypted_content: &str) -> Digest {
    Sha256::digest(encrypted_content.as_bytes()).into()
}

/// One upstream credential at one version and one native model, as a receipt
/// attempt names them. A new credential version or another model is a
/// different origin.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Origin {
    credential_id: String,
    credential_version: String,
    model_id: String,
}

impl Origin {
    pub(crate) fn of(target: &Target) -> Self {
        Self {
            credential_id: target.credential_id.as_str().to_owned(),
            credential_version: target.credential_version.as_str().to_owned(),
            model_id: target.model_id.clone(),
        }
    }
}

/// A reasoning item a completed attempt produced, and that attempt's origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Produced {
    pub(crate) digest: Digest,
    pub(crate) origin: Origin,
}

/// Recorded origins of the reasoning items in one submission's input.
#[derive(Default)]
pub(crate) struct Index(HashMap<Digest, Origin>);

impl Index {
    /// Whether `origin` produced the item with this digest.
    pub(crate) fn produced_by(&self, digest: &Digest, origin: &Origin) -> bool {
        self.0.get(digest) == Some(origin)
    }
}

/// Keep inline text for Responses and encrypted items proven to come from `origin`.
/// Drop native reasoning for other protocols. Strip the paired assistant item IDs
/// when replaying without a proven provider identity. Return the encrypted replay
/// proof and the number of dropped reasoning items.
pub(crate) fn project(
    prompt: &mut Prompt,
    index: &Index,
    origin: Option<&Origin>,
) -> (ReasoningReplay, usize) {
    match origin {
        Some(origin) => project_proven(
            prompt,
            Some(&|encrypted| index.produced_by(&digest(encrypted), origin)),
        ),
        None => project_proven(prompt, None),
    }
}

/// [`project`] with any proof that the target produced some encrypted content.
/// A target of another protocol has no proof to offer.
pub(crate) fn project_proven(
    prompt: &mut Prompt,
    proven: Option<&dyn Fn(&str) -> bool>,
) -> (ReasoningReplay, usize) {
    let mut replay = ReasoningReplay::default();
    let (mut dropped, mut stripping) = (0_usize, false);
    let mut emptied = Vec::with_capacity(prompt.messages.len());
    for message in &mut prompt.messages {
        let held = !message.content.is_empty();
        if message.role != Role::Assistant {
            stripping = false;
            emptied.push(false);
            continue;
        }
        message.content.retain_mut(|content| match content {
            Content::Reasoning {
                native: Some(NativeReasoning::Responses(item)),
                ..
            } => {
                let produced = encrypted_content(item)
                    .filter(|encrypted| proven.is_some_and(|proven| proven(encrypted)));
                stripping = produced.is_none();
                if let Some(encrypted) = produced {
                    replay.prove(encrypted.to_owned());
                    true
                } else if proven.is_some()
                    && bitrouter_ai::conversion::protocol::responses::has_inline_reasoning(item)
                {
                    // The text survives. Its paired provider IDs still lack proof.
                    true
                } else {
                    dropped += 1;
                    false
                }
            }
            Content::Text {
                provider_metadata, ..
            }
            | Content::ToolCall {
                provider_metadata, ..
            } => {
                if stripping
                    && let Some(serde_json::Value::Object(fields)) =
                        provider_metadata.get_mut("openai")
                {
                    fields.remove("itemId");
                }
                true
            }
            _ => true,
        });
        emptied.push(held && message.content.is_empty());
    }
    let mut emptied = emptied.into_iter();
    prompt.messages.retain(|_| !emptied.next().unwrap_or(false));
    (replay, dropped)
}

/// Reasoning items that running caller-addressed attempts produced before
/// their receipts commit. A caller can submit its next turn as soon as it reads
/// the native terminal, before that turn's receipt records the items.
#[derive(Default)]
pub(crate) struct InFlight(Mutex<HashMap<Digest, Vec<Weak<Owner>>>>);

impl InFlight {
    fn register(&self, digest: Digest, owner: &Weak<Owner>) {
        let Ok(mut producers) = self.0.lock() else {
            return;
        };
        producers.retain(|_, owners| {
            owners.retain(|owner| owner.upgrade().is_some_and(|owner| !settled(&owner)));
            !owners.is_empty()
        });
        let owners = producers.entry(digest).or_default();
        if !owners.iter().any(|known| known.ptr_eq(owner)) {
            owners.push(owner.clone());
        }
    }

    /// Unsettled owners of this tenant that produced any of `digests`.
    fn producers(
        &self,
        installation: &InstallationId,
        tenant: &TenantId,
        digests: &HashSet<Digest>,
    ) -> Vec<Arc<Owner>> {
        let Ok(producers) = self.0.lock() else {
            return Vec::new();
        };
        let mut found: Vec<Arc<Owner>> = Vec::new();
        for owner in digests
            .iter()
            .filter_map(|digest| producers.get(digest))
            .flatten()
            .filter_map(Weak::upgrade)
        {
            if &owner.identity.installation == installation
                && &owner.identity.tenant == tenant
                && !settled(&owner)
                && !found.iter().any(|known| Arc::ptr_eq(known, &owner))
            {
                found.push(owner);
            }
        }
        found
    }
}

fn settled(owner: &Owner) -> bool {
    owner.durable() || owner.failure().is_some()
}

/// Registers the reasoning items one caller-addressed attempt observes.
pub(crate) struct Producer {
    in_flight: Arc<InFlight>,
    owner: Weak<Owner>,
}

impl Producer {
    pub(in crate::tenancy) fn new(in_flight: Arc<InFlight>, owner: &Arc<Owner>) -> Self {
        Self {
            in_flight,
            owner: Arc::downgrade(owner),
        }
    }

    pub(in crate::tenancy) fn observed(&self, digest: Digest) {
        self.in_flight.register(digest, &self.owner);
    }
}

/// Wait up to `wait` for the running attempts of this tenant that produced any
/// of `digests` to settle their receipts. A failed attempt records nothing, so
/// its items stay unproven.
pub(in crate::tenancy) async fn settle(
    in_flight: &InFlight,
    installation: &InstallationId,
    tenant: &TenantId,
    digests: &HashSet<Digest>,
    wait: Duration,
) {
    let producers = in_flight.producers(installation, tenant, digests);
    if producers.is_empty() {
        return;
    }
    let settled = futures::future::join_all(producers.iter().map(|owner| owner.settled()));
    if tokio::time::timeout(wait, settled).await.is_err() {
        tracing::debug!("replayed reasoning producer still running; its items are dropped");
    }
}

/// Read the live origins for `digests` within one tenant.
pub(in crate::tenancy) async fn lookup(
    db: &impl ConnectionTrait,
    installation: &InstallationId,
    tenant: &TenantId,
    digests: &HashSet<Digest>,
    now: DateTime<Utc>,
) -> Result<Index, DbErr> {
    let mut index = Index::default();
    if digests.is_empty() {
        return Ok(index);
    }
    let query = Query::select()
        .from(Alias::new(TABLE))
        .columns(
            [
                "reasoning_digest",
                "credential_id",
                "credential_version",
                "model_id",
            ]
            .map(Alias::new),
        )
        .and_where(Expr::col(Alias::new("installation_id")).eq(installation.as_str()))
        .and_where(Expr::col(Alias::new("tenant_id")).eq(tenant.as_str()))
        .and_where(Expr::col(Alias::new("recorded_at")).gte(cutoff(now)))
        .and_where(
            Expr::col(Alias::new("reasoning_digest"))
                .is_in(digests.iter().take(MAX_LOOKUP).map(hex::encode)),
        )
        .to_owned();
    for row in db
        .query_all(db.get_database_backend().build(&query))
        .await?
    {
        let digest: String = row.try_get("", "reasoning_digest")?;
        let Ok(Ok(digest)) = hex::decode(digest).map(Digest::try_from) else {
            return Err(DbErr::Custom("invalid reasoning provenance digest".into()));
        };
        index.0.insert(
            digest,
            Origin {
                credential_id: row.try_get("", "credential_id")?,
                credential_version: row.try_get("", "credential_version")?,
                model_id: row.try_get("", "model_id")?,
            },
        );
    }
    Ok(index)
}

/// Record a committed receipt's produced items in the receipt's transaction,
/// then remove a bounded batch of expired rows. The first origin recorded for
/// a digest is kept.
pub(in crate::tenancy) async fn record(
    db: &impl ConnectionTrait,
    identity: &Identity,
    produced: &[Produced],
    now: DateTime<Utc>,
) -> Result<(), DbErr> {
    let backend = db.get_database_backend();

    if !produced.is_empty() {
        let mut insert = Query::insert();
        insert.into_table(Alias::new(TABLE)).columns(
            [
                "installation_id",
                "tenant_id",
                "reasoning_digest",
                "credential_id",
                "credential_version",
                "model_id",
                "recorded_at",
            ]
            .map(Alias::new),
        );
        for row in produced {
            insert
                .values([
                    identity.installation.as_str().into(),
                    identity.tenant.as_str().into(),
                    hex::encode(row.digest).into(),
                    row.origin.credential_id.as_str().into(),
                    row.origin.credential_version.as_str().into(),
                    row.origin.model_id.as_str().into(),
                    now.timestamp().into(),
                ])
                .map_err(|error| DbErr::Custom(error.to_string()))?;
        }
        insert.on_conflict(
            OnConflict::columns(KEY.map(Alias::new))
                .do_nothing()
                .to_owned(),
        );
        db.execute(backend.build(&insert)).await?;
    }
    prune(db, now).await
}

const KEY: [&str; 3] = ["installation_id", "tenant_id", "reasoning_digest"];

/// Remove at most [`PRUNE_BATCH`] rows older than [`RETENTION`], in any
/// tenant, by primary key.
async fn prune(db: &impl ConnectionTrait, now: DateTime<Utc>) -> Result<(), DbErr> {
    let backend = db.get_database_backend();

    let expired = Query::select()
        .from(Alias::new(TABLE))
        .columns(KEY.map(Alias::new))
        .and_where(Expr::col(Alias::new("recorded_at")).lt(cutoff(now)))
        .limit(PRUNE_BATCH)
        .to_owned();
    let delete = Query::delete()
        .from_table(Alias::new(TABLE))
        .and_where(
            Expr::tuple(KEY.map(|column| Expr::col(Alias::new(column)).into()))
                .in_subquery(expired),
        )
        .to_owned();
    db.execute(backend.build(&delete)).await?;
    Ok(())
}

fn cutoff(now: DateTime<Utc>) -> i64 {
    (now - RETENTION).timestamp()
}

#[cfg(test)]
mod tests;
