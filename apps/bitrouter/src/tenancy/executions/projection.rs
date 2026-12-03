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

/// Project the committed tenant receipt in the requested wire version.
pub(super) fn committed_receipt(
    id: &str,
    terminal: &crate::tenancy::receipts::store::format::Terminal,
    version: Version,
) -> anyhow::Result<Receipt> {
    use crate::tenancy::receipts::store::format::Terminal;
    let source = match terminal {
        Terminal::Strict(candidate) => &candidate.receipt,
        Terminal::Ordered(candidate) => &candidate.receipt,
    };
    receipt(id, source, &terminal.finishes()?, version)
}

/// `finishes` follows attempt order; a receipt captured before finish
/// capture has none, so beta.2 reports each attempt's finish as unobserved.
fn receipt(
    id: &str,
    source: &ExecutionReceipt,
    finishes: &[Option<FinishReason>],
    version: Version,
) -> anyhow::Result<Receipt> {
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
                finish_reason: finish(version, finishes.get(index).copied().flatten()),
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let receipt = Receipt {
        spec_version: version,
        execution_id: id.to_owned(),
        revision: 1,
        state: outcome(source.outcome),
        attempts,
    };
    anyhow::ensure!(receipt.matches(id), "invalid projected receipt");
    Ok(receipt)
}

/// Beta.1 omits the field; beta.2 always carries it, null when unobserved.
pub(super) fn finish(
    version: Version,
    observed: Option<FinishReason>,
) -> Option<Option<FinishReason>> {
    (version == Version::Beta2).then_some(observed)
}

/// Possible attempts are retained without a finish: none was validated.
pub(super) fn possible(attempts: &[Attempt], version: Version) -> Vec<Attempt> {
    attempts
        .iter()
        .cloned()
        .map(|attempt| Attempt {
            finish_reason: finish(version, None),
            ..attempt
        })
        .collect()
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
