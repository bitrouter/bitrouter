//! Bounded in-memory attempt facts. This is neither send authorization nor durability.
//!
//! Integration must reserve before effectful work, arm at the existing final
//! send gate, and retain the permit through protocol validation/stream finish.
//! Dropping a permit records unresolved armed work synchronously, without tasks.

use std::sync::{Arc, Mutex, MutexGuard};

use bitrouter_ai::executions::FinishReason;
use bitrouter_ai::tenancy::{
    authority::{OwnerKind, ResourceKind},
    configuration::ResourceRef,
    execution::{Attempt, Outcome, Target, Usage},
    identity::{AttemptId, ExecutionId, InstallationId},
    operation::DispatchState,
    validation::Validate,
};
use sha2::{Digest, Sha256};

use super::evidence::{self, Evidence, Protocol};
use crate::{gateway::pipeline::types::RoutingTarget, tenancy::execution::TenantExecution};

#[cfg(test)]
mod tests;

const SLOTS: usize = 8;
const MAX_CANDIDATE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Error {
    #[error("receipt attempt capacity exhausted")]
    Capacity,
    #[error("receipt journal is closed")]
    Closed,
    #[error("receipt producers remain live")]
    Busy,
    #[error("receipt owner or actual target mismatch")]
    Binding,
    #[error("receipt target is not representable")]
    Target,
    #[error("receipt attempt phase conflict")]
    Phase,
    #[error("receipt provider observations conflict")]
    Conflict,
    #[error("receipt journal unavailable")]
    Poisoned,
}

#[derive(Clone, PartialEq, Eq)]
struct Owner {
    installation: InstallationId,
    execution: ExecutionId,
}

impl Owner {
    fn execution(execution: &TenantExecution) -> Self {
        Self {
            installation: execution.installation_id().clone(),
            execution: execution.id().clone(),
        }
    }
}

/// Created only from an admitted execution and exact retained candidate lookup.
/// Not a public Target DTO, caller context, grant, or provider-verified account.
/// Exact private bytes live only through the permit/auth handoff, never in facts.
#[derive(Clone)]
pub(crate) struct TargetStamp {
    owner: Owner,
    route: ResourceRef,
    credential: ResourceRef,
    candidate: Arc<[u8]>,
    target: Target,
    ordinal: Option<u16>,
}

impl TargetStamp {
    /// Prepare before authentication. Current authority and authenticated-request
    /// identity still have to be checked by the real send gate after every await.
    pub(crate) fn for_execution(
        execution: &TenantExecution,
        target: &RoutingTarget,
    ) -> Result<Self, Error> {
        let retained = execution.route();
        let credential = retained
            .match_candidate(target)
            .map_err(|_| Error::Binding)?;
        let candidate = retained.candidate_key(target).map_err(|_| Error::Binding)?;
        if candidate.len() > MAX_CANDIDATE_BYTES {
            return Err(Error::Target);
        }
        let owner = Owner::execution(execution);
        let route = retained.reference().clone();
        let projected = project_target(
            &owner.installation,
            &route,
            &credential,
            &target.provider_name,
            &target.service_id,
            target.account_label.as_deref(),
        )?;
        Ok(Self {
            owner,
            route,
            credential,
            candidate: candidate.into(),
            target: projected,
            ordinal: execution
                .actual_ordinal(target)
                .map_err(|_| Error::Binding)?,
        })
    }

    pub(crate) fn candidate(&self) -> &[u8] {
        &self.candidate
    }
    pub(crate) fn credential(&self) -> &ResourceRef {
        &self.credential
    }
    pub(crate) fn target(&self) -> &Target {
        &self.target
    }
    pub(crate) fn matches(&self, other: &Self) -> bool {
        self.owner == other.owner
            && self.route == other.route
            && self.credential == other.credential
            && self.candidate == other.candidate
            && self.ordinal == other.ordinal
    }
}

/// Pure mapping over private exact retained references. It supplies opaque
/// configured-slot IDs, not new authentication or provider account assertions.
pub(in crate::tenancy) fn project_target(
    installation: &InstallationId,
    route: &ResourceRef,
    credential: &ResourceRef,
    provider: &str,
    model: &str,
    account: Option<&str>,
) -> Result<Target, Error> {
    if route.resource_kind != ResourceKind::Route
        || credential.resource_kind != ResourceKind::Credential
    {
        return Err(Error::Target);
    }
    let account = account.unwrap_or("default");
    if account.is_empty() || account.len() > 1024 * 1024 {
        return Err(Error::Target);
    }
    let account_id = opaque(
        "acct1",
        b"bitrouter.receipt.configured-account.v1",
        &[
            installation.as_str(),
            owner_name(route.owner_kind),
            route.owner_id.as_str(),
            "route",
            route.resource_id.as_str(),
            provider,
            account,
        ],
    );
    let credential_id = opaque(
        "cred1",
        b"bitrouter.receipt.credential-slot.v1",
        &[
            installation.as_str(),
            owner_name(credential.owner_kind),
            credential.owner_id.as_str(),
            "credential",
            credential.resource_id.as_str(),
        ],
    );
    let target = Target {
        provider_id: provider.try_into().map_err(|_| Error::Target)?,
        model_id: model.to_owned(),
        account_id: account_id.try_into().map_err(|_| Error::Target)?,
        credential_id: credential_id.try_into().map_err(|_| Error::Target)?,
        credential_version: credential.revision_id.clone(),
    };
    target.validate().map_err(|_| Error::Target)?;
    Ok(target)
}

fn owner_name(kind: OwnerKind) -> &'static str {
    match kind {
        OwnerKind::Tenant => "tenant",
        OwnerKind::OperatorPool => "operator_pool",
    }
}

fn opaque(prefix: &str, domain: &[u8], parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    hash.update(domain);
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    format!("{prefix}-{}", hex::encode(hash.finalize()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Reserved,
    Armed,
    Completed,
    Failed,
    Unknown,
    /// Core stopped reading the response because its caller cancelled.
    Cancelled,
}

struct Entry {
    id: AttemptId,
    target: Target,
    order: u8,
    phase: Phase,
    status: Option<u16>,
    /// A WebSocket response started. It carries no HTTP status.
    accepted: bool,
    evidence: Evidence,
    terminal_observed: bool,
    /// Latest finish read from an original provider payload; committed only
    /// with a validated terminal when the journal is frozen.
    finish: Option<FinishReason>,
    live: bool,
    ordinal: Option<u16>,
    /// Encrypted reasoning items this attempt produced, recorded only if it completes.
    reasoning: std::collections::BTreeSet<crate::tenancy::executions::provenance::Digest>,
}

// Ordinary executions retain their inline eight slots. Extended allocation is
// made only for an explicitly selected execution, proportional to its bound.
struct Slots {
    inline: [Option<Entry>; SLOTS],
    ordered: Option<Box<[Option<Entry>]>>,
}
impl std::ops::Deref for Slots {
    type Target = [Option<Entry>];
    fn deref(&self) -> &Self::Target {
        self.ordered.as_deref().unwrap_or(&self.inline)
    }
}
impl std::ops::DerefMut for Slots {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.ordered.as_deref_mut().unwrap_or(&mut self.inline)
    }
}

struct State {
    slots: Slots,
    armed: u8,
    last_selected: Option<usize>,
    closed: bool,
    /// The caller cancelled: no further send, and a live attempt released
    /// without a validated terminal is cancelled rather than unknown.
    caller_cancelled: bool,
    usage_evidence: super::usage_evidence::Snapshot,
}

/// Contains no Service/transport handle and cannot cause provider work.
pub(crate) struct Journal {
    pub(crate) technical: Arc<super::provider_technical::Capture>,
    owner: Owner,
    ordered: Option<Box<[u16]>>,
    state: Mutex<State>,
    changed: tokio::sync::Notify,
}

/// Consumed by the future receipt owner only after producers have relinquished
/// their permits. The DTO outcome of the invocation is a separate decision.
pub(crate) struct Frozen {
    owner: Owner,
    pub(crate) attempts: Vec<Attempt>,
    pub(crate) usage: Usage,
    pub(crate) dispatch: DispatchState,
    /// Same order as attempts; status is classification evidence, not diagnostic text.
    pub(crate) http_statuses: Vec<Option<u16>>,
    /// Same order as attempts; provider finishes committed with validated terminals.
    pub(crate) finishes: Vec<Option<FinishReason>>,
    pub(crate) candidate_ordinals: Vec<Option<u16>>,
    pub(crate) usage_evidence: super::usage_evidence::Snapshot,
    /// Reasoning items produced by completed attempts, with their credentials.
    pub(crate) reasoning: Vec<crate::tenancy::executions::provenance::Produced>,
}

/// Evidence for the existing fallback classifier, never permission to retry.
pub(crate) struct SettledAttempt {
    pub(crate) outcome: Outcome,
    pub(crate) http_status: Option<u16>,
}

pub(in crate::tenancy) struct PossibleAttempt {
    pub(in crate::tenancy) id: AttemptId,
    pub(in crate::tenancy) target: Target,
    pub(in crate::tenancy) outcome: Outcome,
    pub(in crate::tenancy) ordinal: Option<u16>,
}

impl Frozen {
    pub(crate) fn belongs_to_identity(
        &self,
        installation: &InstallationId,
        execution: &ExecutionId,
    ) -> bool {
        &self.owner.installation == installation && &self.owner.execution == execution
    }
}

impl Journal {
    /// Read an armed source observation without freezing or closing its journal.
    #[cfg(all(test, feature = "server-tools"))]
    pub(crate) fn received_usage_for_test(&self, input: u64, output: u64) -> Result<bool, Error> {
        Ok(self.lock()?.slots.iter().flatten().any(|entry| {
            let usage = entry.evidence.project().usage;
            entry.live
                && entry.phase == Phase::Armed
                && usage.input_tokens == Some(input)
                && usage.output_tokens == Some(output)
        }))
    }

    /// One journal per admission must be retained by the execution's future
    /// receipt owner. Public headers/CallerContext cannot construct this owner.
    pub(crate) fn new(execution: &TenantExecution) -> Result<Arc<Self>, Error> {
        Self::with_selection(
            Owner::execution(execution),
            execution.route().ordered_ordinals(),
        )
    }

    #[cfg(test)]
    fn owned(owner: Owner) -> Arc<Self> {
        Self::with_capture(owner, None, super::usage_evidence::Snapshot::default())
    }

    fn with_selection(owner: Owner, ordered: Option<&[u16]>) -> Result<Arc<Self>, Error> {
        let capture = match ordered {
            Some(indices) => super::usage_evidence::Snapshot::ordered(indices.len())
                .map_err(|_| Error::Capacity)?,
            None => super::usage_evidence::Snapshot::default(),
        };
        Ok(Self::with_capture(owner, ordered, capture))
    }

    fn with_capture(
        owner: Owner,
        ordered: Option<&[u16]>,
        capture: super::usage_evidence::Snapshot,
    ) -> Arc<Self> {
        Arc::new(Self {
            owner,
            ordered: ordered.map(Into::into),
            changed: tokio::sync::Notify::new(),
            technical: Arc::new(super::provider_technical::Capture::default()),
            state: Mutex::new(State {
                slots: Slots {
                    inline: std::array::from_fn(|_| None),
                    ordered: ordered.map(|indices| (0..indices.len()).map(|_| None).collect()),
                },
                armed: 0,
                last_selected: None,
                closed: false,
                caller_cancelled: false,
                usage_evidence: capture,
            }),
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>, Error> {
        self.state.lock().map_err(|_| Error::Poisoned)
    }

    /// A reservation is not a send. Its drop frees its slot and proves no work
    /// only because arming must precede the first poll of the actual send future.
    pub(crate) fn reserve(self: &Arc<Self>, stamp: TargetStamp) -> Result<AttemptPermit, Error> {
        if self.owner != stamp.owner {
            return Err(Error::Binding);
        }
        let id = uuid::Uuid::new_v4()
            .to_string()
            .try_into()
            .map_err(|_| Error::Target)?;
        self.reserve_identity(stamp, id)
    }

    fn reserve_identity(
        self: &Arc<Self>,
        stamp: TargetStamp,
        id: AttemptId,
    ) -> Result<AttemptPermit, Error> {
        if self.owner != stamp.owner {
            return Err(Error::Binding);
        }
        let mut state = self.lock()?;
        if state.closed || state.caller_cancelled {
            return Err(Error::Closed);
        }
        if state.slots.iter().flatten().any(|entry| entry.id == id) {
            return Err(Error::Conflict);
        }
        let index = state
            .slots
            .iter()
            .position(Option::is_none)
            .ok_or(Error::Capacity)?;
        state.slots[index] = Some(Entry {
            id,
            target: stamp.target.clone(),
            order: 0,
            phase: Phase::Reserved,
            status: None,
            accepted: false,
            evidence: Evidence::default(),
            terminal_observed: false,
            finish: None,
            live: true,
            ordinal: stamp.ordinal,
            reasoning: std::collections::BTreeSet::new(),
        });
        Ok(AttemptPermit {
            operational: None,
            producer: None,
            journal: self.clone(),
            index,
            stamp,
        })
    }

    /// Inspect only after all transport custody is relinquished. Any unknown
    /// attempt, then any completed attempt, dominates the latest rejection so
    /// concurrent producers cannot conceal uncertain or completed work. These
    /// facts never authorize retry; known rejection still requires policy/grants.
    pub(crate) fn fallback_evidence(&self) -> Result<Option<SettledAttempt>, Error> {
        let state = self.lock()?;
        if state.slots.iter().flatten().any(|entry| entry.live) {
            return Err(Error::Busy);
        }
        let entries = || state.slots.iter().flatten();
        entries()
            .find(|entry| entry.phase == Phase::Unknown)
            .or_else(|| entries().find(|entry| entry.phase == Phase::Completed))
            .or_else(|| entries().max_by_key(|entry| entry.order))
            .map(|entry| {
                Ok(SettledAttempt {
                    outcome: outcome(entry.phase)?,
                    http_status: entry.status,
                })
            })
            .transpose()
    }

    pub(crate) async fn settled(&self) -> Result<Frozen, Error> {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.freeze() {
                Err(Error::Busy) => notified.await,
                result => return result,
            }
        }
    }

    /// Record a caller cancel. Arming and reservation fail from now on, and a
    /// live attempt released without a validated terminal becomes cancelled
    /// with the usage it observed. Returns false once any attempt validated its
    /// provider terminal: that work is already complete.
    /// Whether any attempt validated its provider terminal.
    pub(in crate::tenancy) fn terminal_observed(&self) -> Result<bool, Error> {
        Ok(self
            .lock()?
            .slots
            .iter()
            .flatten()
            .any(|entry| entry.terminal_observed))
    }

    pub(in crate::tenancy) fn cancel_for_caller(&self) -> Result<bool, Error> {
        let mut state = self.lock()?;
        if state
            .slots
            .iter()
            .flatten()
            .any(|entry| entry.terminal_observed)
        {
            return Ok(false);
        }
        state.caller_cancelled = true;
        Ok(true)
    }

    pub(crate) fn dispatch(&self) -> Result<DispatchState, Error> {
        let state = self.lock()?;
        let mut result = DispatchState::NotStarted;
        for entry in state
            .slots
            .iter()
            .flatten()
            .filter(|entry| entry.phase != Phase::Reserved)
        {
            if matches!(entry.phase, Phase::Armed | Phase::Unknown) {
                return Ok(DispatchState::Unknown);
            }
            result = DispatchState::Started;
        }
        Ok(result)
    }

    /// Snapshot the send journal without closing it. Arming records
    /// possible dispatch, which remains uncertain until a transport observation.
    pub(in crate::tenancy) fn possible_attempts(&self) -> Result<Vec<PossibleAttempt>, Error> {
        let state = self.lock()?;
        let mut entries: Vec<_> = state
            .slots
            .iter()
            .flatten()
            .filter(|entry| entry.phase != Phase::Reserved)
            .collect();
        entries.sort_by_key(|entry| entry.order);
        entries
            .into_iter()
            .map(|entry| {
                let observed = if entry.phase == Phase::Armed {
                    Outcome::Unknown
                } else {
                    outcome(entry.phase)?
                };
                Ok(PossibleAttempt {
                    id: entry.id.clone(),
                    target: entry.target.clone(),
                    outcome: observed,
                    ordinal: entry.ordinal,
                })
            })
            .collect()
    }

    /// Close admission first, then obtain facts only after every permit is dropped.
    /// Busy does not cancel a producer or manufacture an Unknown terminal.
    pub(crate) fn freeze(&self) -> Result<Frozen, Error> {
        let mut state = self.lock()?;
        state.closed = true;
        if state.slots.iter().flatten().any(|entry| entry.live) {
            return Err(Error::Busy);
        }
        let mut entries: Vec<_> = state.slots.iter().flatten().collect();
        entries.sort_by_key(|entry| entry.order);
        let mut attempts = Vec::with_capacity(entries.len());
        let mut statuses = Vec::with_capacity(entries.len());
        let mut finishes = Vec::with_capacity(entries.len());
        let mut candidate_ordinals = Vec::with_capacity(entries.len());
        let mut reasoning = Vec::new();
        let mut dispatch = DispatchState::NotStarted;
        for entry in entries {
            let outcome = outcome(entry.phase)?;
            if outcome == Outcome::Completed {
                let origin = crate::tenancy::executions::provenance::Origin::of(&entry.target);
                reasoning.extend(entry.reasoning.iter().map(|digest| {
                    crate::tenancy::executions::provenance::Produced {
                        digest: *digest,
                        origin: origin.clone(),
                    }
                }));
            }
            dispatch = if outcome == Outcome::Unknown || dispatch == DispatchState::Unknown {
                DispatchState::Unknown
            } else {
                DispatchState::Started
            };
            let evidence = entry.evidence.project();
            attempts.push(Attempt {
                candidate_index: None,
                observed_http_status: entry.status,
                attempt_id: entry.id.clone(),
                target: Some(entry.target.clone()),
                outcome,
                usage: evidence.usage,
                native_usage: evidence.native_usage,
            });
            statuses.push(entry.status);
            // A disconnect before a validated terminal leaves the finish
            // unobserved; every validated failure is a provider error terminal.
            finishes.push(match (entry.terminal_observed, outcome) {
                (true, Outcome::Failed) => Some(FinishReason::Error),
                // The adapter derives the outcome and the finish from the same
                // terminal; a successful one never commits an error finish, so a
                // disagreement cannot block the receipt.
                (true, Outcome::Completed) => {
                    entry.finish.filter(|finish| *finish != FinishReason::Error)
                }
                _ => None,
            });
            candidate_ordinals.push(entry.ordinal);
        }
        let usage = match &self.ordered {
            Some(selected) => evidence::aggregate_bounded(&attempts, selected.len()),
            None => evidence::aggregate(&attempts),
        };
        let mut usage_evidence = state.usage_evidence.clone();
        usage_evidence.terminals = state
            .slots
            .iter()
            .flatten()
            .filter(|entry| entry.terminal_observed)
            .map(|entry| entry.id.clone())
            .collect();
        Ok(Frozen {
            owner: self.owner.clone(),
            attempts,
            usage,
            dispatch,
            http_statuses: statuses,
            finishes,
            candidate_ordinals,
            usage_evidence,
            reasoning,
        })
    }
}

fn outcome(phase: Phase) -> Result<Outcome, Error> {
    match phase {
        Phase::Completed => Ok(Outcome::Completed),
        Phase::Failed => Ok(Outcome::Failed),
        Phase::Unknown => Ok(Outcome::Unknown),
        Phase::Cancelled => Ok(Outcome::Cancelled),
        Phase::Reserved | Phase::Armed => Err(Error::Phase),
    }
}

/// Non-Clone, Send+Sync custody of exactly one slot. No writable fields or public constructor.
pub(crate) struct AttemptPermit {
    operational: Option<Arc<crate::tenancy::operational::Hop>>,
    producer: Option<crate::tenancy::executions::provenance::Producer>,
    journal: Arc<Journal>,
    index: usize,
    stamp: TargetStamp,
}

impl AttemptPermit {
    pub(in crate::tenancy) fn bind_operational(
        &mut self,
        hop: Option<Arc<crate::tenancy::operational::Hop>>,
    ) {
        self.operational = hop;
    }

    /// Register this attempt's observed reasoning while its receipt is pending.
    pub(in crate::tenancy) fn bind_producer(
        &mut self,
        producer: crate::tenancy::executions::provenance::Producer,
    ) {
        self.producer = Some(producer);
    }

    pub(crate) fn operational(&self) -> Option<&Arc<crate::tenancy::operational::Hop>> {
        self.operational.as_ref()
    }

    pub(crate) fn stamp(&self) -> &TargetStamp {
        &self.stamp
    }

    /// Call inside the final authority/send linearization, with the stamp carried
    /// by the exact authenticated request. This comparison is not a grant check.
    /// Arming precedes polling send; even connect failure thereafter is unknown.
    pub(crate) fn arm(&mut self, authenticated: &TargetStamp) -> Result<AttemptId, Error> {
        if !self.stamp.matches(authenticated) {
            return Err(Error::Binding);
        }
        let mut state = self.journal.lock()?;
        if state.closed || state.caller_cancelled {
            return Err(Error::Closed);
        }
        let order = state.armed;
        if usize::from(order) >= state.slots.len() {
            return Err(Error::Capacity);
        }
        let selected = match (&self.journal.ordered, self.stamp.ordinal) {
            (None, None) => None,
            (Some(ordinals), Some(ordinal)) => {
                let selected = ordinals
                    .iter()
                    .position(|value| *value == ordinal)
                    .ok_or(Error::Binding)?;
                if state
                    .last_selected
                    .is_some_and(|previous| selected <= previous)
                    || state.slots.iter().flatten().any(|entry| {
                        matches!(
                            entry.phase,
                            Phase::Unknown | Phase::Completed | Phase::Cancelled
                        ) || (entry.phase != Phase::Reserved && entry.live)
                    })
                {
                    return Err(Error::Phase);
                }
                Some(selected)
            }
            _ => return Err(Error::Binding),
        };
        let entry = state.slots[self.index].as_mut().ok_or(Error::Phase)?;
        if entry.phase != Phase::Reserved {
            return Err(Error::Phase);
        }
        entry.phase = Phase::Armed;
        entry.order = order;
        let id = entry.id.clone();
        state.armed += 1;
        state.last_selected = selected;
        Ok(id)
    }

    /// Record immediately at headers, before any diagnostic-body read. A known
    /// non-2xx rejection remains Failed when its body truncates, stalls, or drops.
    pub(crate) fn http_status(&mut self, status: u16) -> Result<(), Error> {
        if !(200..=599).contains(&status) {
            return Err(Error::Phase);
        }
        self.edit(|entry| {
            if let Some(previous) = entry.status {
                if previous == status {
                    return Ok(());
                }
                entry.phase = Phase::Unknown;
                entry.evidence.mark_incomplete();
                return Err(Error::Conflict);
            }
            entry.status = Some(status);
            if status >= 300 {
                entry.phase = Phase::Failed;
            }
            Ok(())
        })
    }

    /// Record that the provider started its response on a WebSocket. Nothing
    /// reports a status there, so none is recorded.
    pub(crate) fn accepted(&mut self) -> Result<(), Error> {
        self.edit(|entry| {
            if entry.phase != Phase::Armed || entry.status.is_some() {
                return Err(Error::Conflict);
            }
            entry.accepted = true;
            Ok(())
        })
    }

    pub(crate) fn observe_usage(
        &mut self,
        protocol: Protocol,
        original: &serde_json::Value,
    ) -> Result<(), Error> {
        self.observe_usage_frame(
            protocol,
            bitrouter_ai::tenancy::usage_evidence::Source::Json,
            original,
        )
    }

    pub(crate) fn observe_usage_frame(
        &mut self,
        protocol: Protocol,
        source: bitrouter_ai::tenancy::usage_evidence::Source,
        original: &serde_json::Value,
    ) -> Result<(), Error> {
        self.edit(|entry| {
            entry.evidence.observe_frame(protocol, source, original);
            Ok(())
        })?;
        let mut state = self.journal.lock()?;
        let id = state.slots[self.index]
            .as_ref()
            .ok_or(Error::Phase)?
            .id
            .clone();
        use bitrouter_ai::tenancy::usage_evidence::Protocol as Wire;
        let protocol = match protocol {
            Protocol::ChatCompletions => Wire::ChatCompletions,
            Protocol::Responses => Wire::Responses,
            Protocol::Messages => Wire::Messages,
            Protocol::Decisions => Wire::Decisions,
            Protocol::GenerateContent => Wire::GenerateContent,
        };
        state
            .usage_evidence
            .observe(&id, protocol, source, original);
        Ok(())
    }

    /// Retain original facts but invalidate final normalized usage after an
    /// explicit usage validation failure (not an unrelated content failure).
    pub(crate) fn invalidate_usage(&mut self) -> Result<(), Error> {
        self.edit(|entry| {
            entry.evidence.invalidate_usage();
            Ok(())
        })
    }

    /// Record a finish read from an original provider payload. A validated
    /// terminal is final: later payloads cannot rewrite its finish.
    pub(crate) fn observe_finish(&mut self, finish: Option<FinishReason>) -> Result<(), Error> {
        self.edit(|entry| {
            if !entry.terminal_observed {
                entry.finish = finish;
            }
            Ok(())
        })
    }

    /// Record an encrypted reasoning item from an original provider payload.
    /// It becomes provenance only if this attempt completes.
    pub(crate) fn observe_reasoning(&mut self, encrypted_content: &str) -> Result<(), Error> {
        let digest = crate::tenancy::executions::provenance::digest(encrypted_content);
        let mut recorded = false;
        self.edit(|entry| {
            if entry.reasoning.len() < crate::tenancy::executions::provenance::MAX_PER_ATTEMPT {
                recorded = entry.reasoning.insert(digest);
            }
            Ok(())
        })?;
        if recorded && let Some(producer) = &self.producer {
            producer.observed(digest);
        }
        Ok(())
    }

    /// The adapter must call this if its available raw payload was filtered or
    /// evidence could not be retained; default-filled canonical counts are forbidden.
    pub(crate) fn incomplete_usage(&mut self) -> Result<(), Error> {
        self.edit(|entry| {
            entry.evidence.mark_incomplete();
            Ok(())
        })
    }

    /// A caller-addressed execution observed its accepted upstream response end
    /// without a valid terminal: the stream broke, or Core abandoned a stall,
    /// including one before the response headers arrived. The generation
    /// failed. Its counts cannot be certified as final.
    pub(crate) fn interrupted(&mut self) {
        let edited = self.edit(|entry| {
            if entry.phase == Phase::Armed && entry.status.is_none_or(|status| status < 300) {
                entry.phase = Phase::Failed;
                entry.evidence.mark_incomplete();
            }
            Ok(())
        });
        if edited.is_err() {
            tracing::debug!("interrupted attempt is no longer live");
        }
    }

    /// Only after the existing protocol validator accepts its terminal (and SSE
    /// EOF/trailing-event checks). A later local failure/drop cannot erase it.
    pub(crate) fn validated_completion(&mut self, successful: bool) -> Result<(), Error> {
        self.edit(|entry| {
            let desired = if successful {
                Phase::Completed
            } else {
                Phase::Failed
            };
            if entry.phase == desired {
                entry.terminal_observed = true;
                return Ok(());
            }
            let accepted = entry.accepted || entry.status.is_some_and(|status| status < 300);
            if entry.phase != Phase::Armed || !accepted {
                entry.phase = Phase::Unknown;
                entry.evidence.mark_incomplete();
                return Err(Error::Conflict);
            }
            entry.phase = desired;
            entry.terminal_observed = true;
            Ok(())
        })
    }

    fn edit(&mut self, f: impl FnOnce(&mut Entry) -> Result<(), Error>) -> Result<(), Error> {
        let mut state = self.journal.lock()?;
        let entry = state.slots[self.index].as_mut().ok_or(Error::Phase)?;
        if entry.phase == Phase::Reserved || !entry.live {
            return Err(Error::Phase);
        }
        f(entry)
    }
}

impl Drop for AttemptPermit {
    fn drop(&mut self) {
        // Poison is never ignored: recover only to record bounded terminal facts.
        // The poisoned mutex remains poisoned, so subsequent freeze/admission
        // fail closed rather than asserting healthy completion.
        let mut state = match self.journal.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        let caller_cancelled = state.caller_cancelled;
        if let Some(entry) = state.slots[self.index].as_mut() {
            if entry.phase == Phase::Reserved {
                state.slots[self.index] = None;
            } else {
                if entry.phase == Phase::Armed {
                    // Core itself stopped reading a caller-cancelled response;
                    // otherwise the send outcome is unresolved.
                    entry.phase = if caller_cancelled {
                        Phase::Cancelled
                    } else {
                        Phase::Unknown
                    };
                    // Counts already observed remain useful, but an unresolved
                    // response cannot certify that its usage stream was final.
                    entry.evidence.mark_incomplete();
                }
                entry.live = false;
            }
        }
        drop(state);
        self.journal.changed.notify_waiters();
    }
}

impl Journal {
    /// Records the installed stream finalizer's result or the native JSON
    /// executor's affirmative non-use observation before receipt preparation.
    pub(crate) fn observe_estimator(
        &self,
        estimate: Option<bitrouter_ai::tenancy::usage_evidence::Estimate>,
    ) -> Result<(), Error> {
        if let Some(value) = &estimate {
            value.validate().map_err(|_| Error::Conflict)?;
        }
        let mut state = self.lock()?;
        if state.closed {
            return Err(Error::Closed);
        }
        if state.usage_evidence.estimator_seen && state.usage_evidence.estimate != estimate {
            return Err(Error::Conflict);
        }
        state.usage_evidence.estimator_seen = true;
        state.usage_evidence.estimate = estimate;
        Ok(())
    }

    #[cfg(test)]
    fn link_child(&self, child: &Self) -> Result<(), Error> {
        if self.ordered.is_some()
            || child.ordered.is_some()
            || self.owner.installation != child.owner.installation
            || self.owner.execution == child.owner.execution
        {
            return Err(Error::Binding);
        }
        // Stable lock order prevents inverse-parent calls from deadlocking.
        let (mut parent_state, mut child_state) = if self.owner.execution < child.owner.execution {
            (self.lock()?, child.lock()?)
        } else {
            let child_state = child.lock()?;
            (self.lock()?, child_state)
        };
        if parent_state.closed
            || child_state.closed
            || child_state.armed != 0
            || child_state.slots.iter().any(Option::is_some)
            || child_state.usage_evidence.parent.is_some()
            || !child_state.usage_evidence.children.is_empty()
        {
            return Err(Error::Phase);
        }
        if parent_state.usage_evidence.children.len() >= 64 {
            return Err(Error::Capacity);
        }
        if parent_state.usage_evidence.parent.as_ref() == Some(&child.owner.execution)
            || parent_state
                .usage_evidence
                .children
                .contains(&child.owner.execution)
        {
            return Err(Error::Conflict);
        }
        parent_state
            .usage_evidence
            .children
            .push(child.owner.execution.clone());
        child_state.usage_evidence.parent = Some(self.owner.execution.clone());
        Ok(())
    }
}
