//! Conversations that the gateway continues for a client, in either API.

use std::sync::Arc;
use std::time::Duration;

use axum::http::HeaderMap;
use bitrouter_ai::conversion::stream::SseFrame;
use chrono::{TimeDelta, Utc};
use futures::{Stream, StreamExt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::{MAX_INFERENCE_BODY_BYTES, message_threads, stored_responses};
use crate::auth::AuthHook;
use crate::continuation::ContinuationKeySource;
use crate::continuation::conversation::{Conversations, Position};
use crate::gateway::error::Result;

const PRUNE_INTERVAL: Duration = Duration::from_secs(60);

/// Opens the stored conversations of the client that sent a request.
pub(crate) struct Store {
    conversations: Conversations,
    auth: AuthHook,
    local: bool,
}

/// Where the next turn of a conversation is stored.
pub(super) struct Place {
    conversations: Conversations,
    owner: String,
    after: Option<Position>,
    /// Size of the turns before this one.
    stored_bytes: usize,
}

impl Store {
    /// `retention` counts from the last use of a conversation.
    pub(crate) fn new(
        db: sea_orm::DatabaseConnection,
        keys: ContinuationKeySource,
        local: bool,
        retention: TimeDelta,
    ) -> Self {
        Self {
            conversations: Conversations::new(db.clone(), keys, retention),
            auth: AuthHook::new(db),
            local,
        }
    }

    /// Delete expired conversations, whichever store wrote them, while anything
    /// uses this one.
    pub(super) fn prune(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(PRUNE_INTERVAL);
            loop {
                ticks.tick().await;
                let Some(store) = weak.upgrade() else { break };
                if let Err(error) = store.conversations.prune(Utc::now()).await {
                    tracing::warn!(%error, "could not delete expired conversations");
                }
            }
        });
    }

    /// Who sent a request. `None` means that its credential is not valid.
    pub(super) async fn owner(&self, headers: &HeaderMap) -> Result<Option<String>> {
        self.auth.resource_owner(headers, self.local).await
    }

    /// The place of a conversation's first turn.
    pub(super) fn start(&self, owner: String) -> Place {
        Place {
            conversations: self.conversations.clone(),
            owner,
            after: None,
            stored_bytes: 0,
        }
    }

    /// The turns up to reply `id`, oldest first, and the place after it. A
    /// conversation that cannot be read is a lost one: the client has its own
    /// copy and sends it again.
    pub(super) async fn open<T: DeserializeOwned>(
        &self,
        owner: &str,
        id: &str,
    ) -> Option<(Vec<T>, Place)> {
        let loaded = self.conversations.load(owner, id, Utc::now()).await;
        let conversation = match loaded {
            Ok(conversation) => conversation?,
            Err(error) => {
                tracing::warn!(%error, "could not read a stored conversation");
                return None;
            }
        };
        let turns = conversation
            .turns
            .iter()
            .map(|turn| serde_json::from_slice(turn))
            .collect();
        match turns {
            Ok(turns) => Some((
                turns,
                Place {
                    conversations: self.conversations.clone(),
                    owner: owner.to_owned(),
                    after: Some(conversation.end),
                    stored_bytes: conversation.turns.iter().map(Vec::len).sum(),
                },
            )),
            Err(error) => {
                tracing::warn!(%error, "a stored conversation has an unknown format");
                None
            }
        }
    }
}

impl Place {
    /// Store the turn that ends with reply `id`.
    pub(super) async fn save(&self, id: &str, turn: &impl Serialize) {
        let content = match serde_json::to_vec(turn) {
            Ok(content) => content,
            Err(error) => {
                tracing::warn!(%error, "could not encode a conversation");
                return;
            }
        };
        if self.stored_bytes + content.len() > MAX_INFERENCE_BODY_BYTES {
            tracing::warn!("a conversation is too large to store");
            return;
        }
        if let Err(error) = self
            .conversations
            .save(&self.owner, id, self.after.as_ref(), &content, Utc::now())
            .await
        {
            tracing::warn!(%error, "could not store a conversation");
        }
    }
}

/// What continues conversations in each API.
#[derive(Clone)]
pub(crate) struct Services {
    pub(crate) threads: Arc<message_threads::Service>,
    pub(crate) responses: Arc<stored_responses::Service>,
}

impl Services {
    pub(crate) fn new(
        db: sea_orm::DatabaseConnection,
        keys: ContinuationKeySource,
        local: bool,
        responses_retention: TimeDelta,
    ) -> Self {
        Self {
            threads: message_threads::Service::new(db.clone(), keys.clone(), local),
            responses: Arc::new(stored_responses::Service(Store::new(
                db,
                keys,
                local,
                responses_retention,
            ))),
        }
    }
}

/// Stores a conversation once its reply is complete.
pub(super) enum Recorder {
    Thread(message_threads::Recorder),
    Response(stored_responses::Recorder),
}

impl Recorder {
    pub(super) async fn save(&self, reply: &Value) {
        match self {
            Self::Thread(recorder) => recorder.save(reply).await,
            Self::Response(recorder) => recorder.save(reply).await,
        }
    }
}

/// Assembles a streamed reply.
enum Assembly {
    Thread(message_threads::StreamedReply),
    /// The last event of a response has all of it.
    Response,
}

impl Assembly {
    fn of(recorder: &Recorder) -> Self {
        match recorder {
            Recorder::Thread(_) => Self::Thread(Default::default()),
            Recorder::Response(_) => Self::Response,
        }
    }

    /// Apply one event. Returns the reply at its end, and an error for an event
    /// that this version cannot apply.
    fn apply(&mut self, event: Option<&str>, data: &str) -> std::result::Result<Option<Value>, ()> {
        match self {
            Self::Thread(reply) => match reply.apply(data) {
                Some(true) => Ok(Some(reply.message.take())),
                Some(false) => Ok(None),
                None => Err(()),
            },
            Self::Response => stored_responses::completed(event, data).map_err(|_| ()),
        }
    }
}

/// Pass encoded frames through, and store the reply before its last event tells
/// the client that it can continue.
pub(super) fn record<E: Send + 'static>(
    frames: impl Stream<Item = std::result::Result<(SseFrame, Vec<u8>), E>> + Send + 'static,
    recorder: Option<Arc<Recorder>>,
) -> impl Stream<Item = std::result::Result<Vec<u8>, E>> + Send {
    async_stream::try_stream! {
        let mut recording = recorder.map(|recorder| {
            let assembly = Assembly::of(&recorder);
            (recorder, assembly)
        });
        let mut frames = std::pin::pin!(frames);
        while let Some(frame) = frames.next().await {
            let (frame, bytes) = frame?;
            if let SseFrame::Event { event, data } = &frame
                && let Some((recorder, reply)) = &mut recording
            {
                match reply.apply(event.as_deref(), data) {
                    Ok(None) => {}
                    Ok(Some(reply)) => recorder.save(&reply).await,
                    Err(()) => {
                        tracing::warn!("a streamed reply could not be stored");
                        recording = None;
                    }
                }
            }
            yield bytes;
        }
    }
}
