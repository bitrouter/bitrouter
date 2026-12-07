//! CLI projections and redacted recovery diagnostics for the HTTP adapter.

use crate::gateway::error::BitrouterError;
use crate::output::{CliReport, human::Human};
use bitrouter_ai::control::CapabilitiesReport;
use bitrouter_ai::tenancy::{
    configuration::{ActiveRevision, ConfigurationRevision},
    identity::{InstallationId, OperationId},
    operation::{OperationResult, OperationStatus},
};
use bitrouter_sdk::error::Error;
use serde::Serialize;

pub(super) struct Completion {
    pub(super) report: Report,
    pub(super) recovery: Option<Recovery>,
}

impl Completion {
    pub(super) fn read(report: Report) -> Self {
        Self {
            report,
            recovery: None,
        }
    }

    pub(super) fn mutation(report: Report, recovery: Recovery) -> Self {
        Self {
            report,
            recovery: Some(recovery),
        }
    }
}

pub(super) struct Recovery {
    installation: InstallationId,
    operation: OperationId,
}

impl Recovery {
    pub(super) fn new(installation: &InstallationId, operation: &OperationId) -> Self {
        Self {
            installation: installation.clone(),
            operation: operation.clone(),
        }
    }

    pub(super) fn hint(&self) -> String {
        format!(
            "query `bitrouter tenancy operation --installation-id {} --operation-id {}` with the same --context or --endpoint/--token-env target and current read authority; keep the original request and do not retry with a new operation ID",
            self.installation, self.operation
        )
    }
}

#[derive(Serialize)]
pub(super) struct LocalValidation {
    valid: bool,
    validation: &'static str,
    contract: &'static str,
    server_checked: bool,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum Report {
    Validated(LocalValidation),
    Capabilities(Box<CapabilitiesReport>),
    Configuration(Box<ConfigurationRevision>),
    Active(ActiveRevision),
    Operation(OperationResult),
}

impl Report {
    pub(super) fn validated() -> Self {
        Self::Validated(LocalValidation {
            valid: true,
            validation: "local_shape_only",
            contract: "ConfigurationPut",
            server_checked: false,
        })
    }
}

impl CliReport for Report {
    fn render(&self, human: &mut Human<'_>) -> std::io::Result<()> {
        match self {
            Self::Validated(_) => {
                human.line("ConfigurationPut shape and bounds are valid (local only).")?;
                human.note("No server authorization, resource lookup, compilation, CAS, or dispatch checks were performed.")
            }
            Self::Capabilities(caps) => {
                human.embedded_json(&serde_json::to_value(caps).map_err(std::io::Error::other)?)
            }
            Self::Configuration(_) | Self::Active(_) => {
                human.embedded_json(&serde_json::to_value(self).map_err(std::io::Error::other)?)
            }
            Self::Operation(operation) => {
                human.embedded_json(
                    &serde_json::to_value(operation).map_err(std::io::Error::other)?,
                )?;
                if operation.status != OperationStatus::Applied {
                    human.note("This operation is not confirmed applied. Retain its original ID and request; an unknown result does not prove rollback.")?;
                }
                Ok(())
            }
        }
    }

    fn exit_code(&self) -> i32 {
        match self {
            Self::Operation(operation) if operation.status != OperationStatus::Applied => 1,
            _ => 0,
        }
    }
}

pub(super) fn client_error(error: Error, recovery: Option<&Recovery>) -> anyhow::Error {
    let classified = match error {
        Error::TenancyUnknown { operation_id, .. } => BitrouterError::Upstream {
            status: 502,
            message: recovery.map_or_else(
                || format!("tenancy mutation outcome is unknown; query operation {operation_id} under its original installation and do not retry with a new operation ID"),
                |recovery| format!("tenancy mutation outcome is unknown; {}", recovery.hint()),
            ),
        },
        Error::Control(failure) => {
            let Some(body) = failure.body else {
                return BitrouterError::UpstreamInvalidResponse {
                    message: "invalid tenant Control response".into(), usage: None,
                }.into();
            };
            let (kind, code) = match body.error.code.as_str() {
                "unauthorized" => (401, "unauthorized"),
                "forbidden" | "scope_denied" => (403, "forbidden"),
                "tenant_inactive" => (403, "tenant_inactive"),
                "not_found" => (404, "not_found"),
                "invalid_request" => (400, "invalid_request"),
                "payload_too_large" => (413, "payload_too_large"),
                "revision_conflict" => (409, "revision_conflict"),
                "operation_conflict" => (409, "operation_conflict"),
                "capability_mismatch" => (409, "capability_mismatch"),
                "operation_expired" => (410, "operation_expired"),
                _ => (failure.status, "service_failure"),
            };
            let message = format!("tenant Control request rejected ({code})");
            match kind {
                401 => BitrouterError::Unauthorized(message),
                403 => BitrouterError::Forbidden(message),
                404 => BitrouterError::NotFound(message),
                400 | 413 => BitrouterError::bad_request(message),
                status => BitrouterError::Upstream { status, message },
            }
        }
        Error::Options(message) | Error::Request(message) => BitrouterError::bad_request(message),
        Error::Transport(_) => BitrouterError::UpstreamUnavailable,
        _ => BitrouterError::UpstreamInvalidResponse {
            message: "invalid tenancy service response".into(), usage: None,
        },
    };
    classified.into()
}
