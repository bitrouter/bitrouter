//! Versioned public execution facts from the already validated tenant receipt.
use bitrouter_ai::{
    executions::{
        Attempt, FinishReason, Outcome, Receipt, Usage, UsageSource, Version,
        deployment::Deployment,
    },
    tenancy::{
        execution::{Dispatch, ExecutionReceipt, Outcome as NativeOutcome, Provenance, Target},
        identity::{InstallationId, RevisionId},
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
    let finishes: Vec<Option<FinishReason>> = terminal.finishes()?;
    let first = first.map(|time| time.max(accepted));
    let ended = ended.map(|time| time.max(first.unwrap_or(accepted)));
    let attempts = source
        .attempts
        .iter()
        .enumerate()
        .map(|(index, attempt)| {
            let deployment = match (&source.dispatch, attempt.candidate_index) {
                (
                    Dispatch::Ordered {
                        accepted_selection, ..
                    },
                    Some(ordinal),
                ) => Deployment {
                    installation: source.installation_id.clone(),
                    tenant: source.tenant_id.clone(),
                    configuration: source.execution_revision.clone(),
                    route: accepted_selection.route.clone(),
                    protocol: accepted_selection.inbound_protocol,
                    ordinal,
                    admission: accepted_selection.admission_mode,
                }
                .encode()?,
                (Dispatch::Strict, _) => {
                    let target = attempt
                        .target
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("missing observed deployment"))?;
                    strict_deployment(&source.installation_id, &source.execution_revision, target)?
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
            let usage = (observed.provenance == Provenance::Provider).then(|| Usage {
                source: UsageSource::Provider,
                uncached_input_tokens: split.map(|counts| counts.0),
                cached_input_tokens: split.map(|counts| counts.1),
                output_tokens: observed.output_tokens,
            });
            Ok(Attempt {
                attempt_id: attempt.attempt_id.to_string(),
                deployment,
                outcome: outcome(attempt.outcome),
                usage,
                // Attempt-ordered; a receipt committed before finish capture has none.
                finish_reason: finishes.get(index).copied().flatten(),
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let receipt = Receipt {
        spec_version: Version::Beta2,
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
        failure: evidence.and_then(|evidence| evidence.failure).filter(|_| {
            matches!(
                source.outcome,
                NativeOutcome::Failed | NativeOutcome::Cancelled
            )
        }),
        execution_id: id.to_owned(),
        revision: 1,
        state: outcome(source.outcome),
        attempts,
    };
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
