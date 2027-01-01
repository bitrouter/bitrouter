//! Telemetry export settings.

pub mod otel;

use self::otel::OtelConfig;
use bitrouter_ai::tenancy::identity::CorrelationId;
use serde::Deserialize;

use crate::gateway::error::{BitrouterError, Result};

/// Telemetry export. Nothing is exported unless one destination is selected.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct TelemetryConfig {
    /// Export to BitRouter's own telemetry service. Cannot be combined with `otel`.
    pub first_party: FirstPartyConfig,
    /// Export to an OpenTelemetry collector you operate. Its presence enables export.
    pub otel: Option<OtelConfig>,
    /// Receipt latency metrics for a local tenancy. Requires `otel` with metrics.
    pub receipt_latency: ReceiptLatencyConfig,
}

impl TelemetryConfig {
    /// Reject settings that select two destinations.
    ///
    /// # Errors
    /// Returns an error if `first_party` is enabled and `otel` is present.
    pub fn validate(&self) -> Result<()> {
        if self.first_party.enabled && self.otel.is_some() {
            return Err(BitrouterError::bad_request(
                "telemetry.first_party and telemetry.otel cannot both be enabled; keep one",
            ));
        }
        Ok(())
    }
}

/// Opt-in export to BitRouter's telemetry service. Off by default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct FirstPartyConfig {
    /// Nothing is exported unless this is `true`.
    pub enabled: bool,
    /// Override the default first-party endpoint.
    pub endpoint: Option<String>,
    /// Whether exported spans include message content.
    pub level: TelemetryLevel,
    /// Optional bearer token authenticating the export to an account. Falls
    /// back to the `BITROUTER_TELEMETRY_TOKEN` env var when unset.
    pub bearer_token: Option<String>,
    /// How to attribute the export to an account.
    pub attribution: TelemetryAttribution,
}

/// Capture level for the first-party export.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryLevel {
    /// Spans without message bodies.
    #[default]
    Metadata,
    /// Also include request and response content.
    Full,
}

/// How an enabled first-party export attributes itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryAttribution {
    /// Account-attributed when explicit Authorization credentials are available,
    /// or with OTLP/HTTP when saved account credentials are available; anonymous
    /// otherwise. Signing in upgrades HTTP attribution without a config change.
    #[default]
    Auto,
    /// Request account attribution: use explicit Authorization credentials or,
    /// with OTLP/HTTP, the signed-in session. gRPC requires static credentials.
    /// If none are available, export still proceeds anonymously with a warning;
    /// missing attribution must not drop telemetry.
    Account,
    /// Always anonymous — never attach a bearer, even when signed in or a
    /// `bearer_token` is configured. The opt-out for users who want telemetry
    /// without tying it to their account.
    Anonymous,
}

/// Bounded receipt latency measurement. Off by default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ReceiptLatencyConfig {
    /// Record receipt latency histograms.
    pub enabled: bool,
    /// Measure only executions with this exact correlation ID, at most 128 bytes.
    #[schemars(with = "Option<String>")]
    pub correlation_id: Option<CorrelationId>,
}

#[cfg(test)]
mod tests {
    use crate::config::parse;

    #[test]
    fn misspelled_telemetry_settings_are_rejected_at_every_level() {
        for settings in [
            "otlp_endpoint: http://collector:4318",
            "first_party: {enable: true}",
            "otel: {endpont: http://collector:4318}",
            "otel: {sampler: not_a_real_sampler}",
            "otel: {traces: {batch: {flush: 1}}}",
            "otel: {traces: {batches: {}}}",
            "otel: {metrics: {enable: false}}",
            "receipt_latency: {enable: true}",
        ] {
            assert!(
                parse(&format!("telemetry: {{{settings}}}\n")).is_err(),
                "accepted {settings}"
            );
        }
    }

    #[test]
    fn first_party_and_collector_export_are_exclusive() -> crate::gateway::error::Result<()> {
        let both = parse("telemetry: {first_party: {enabled: true}, otel: {}}\n")
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();
        assert!(both.contains("telemetry.first_party"), "{both}");
        let disabled = parse("telemetry: {first_party: {enabled: false}, otel: {}}\n")?;
        assert!(disabled.telemetry.otel.is_some());
        Ok(())
    }
}
