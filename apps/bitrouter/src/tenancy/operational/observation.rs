//! Bind the shared process exporter for tenant operational facts.

use crate::tenancy::Service;

impl Service {
    #[cfg(any(feature = "otel-http", feature = "otel-grpc"))]
    pub(crate) fn bind_operational_exporter(
        &self,
        exporter: std::sync::Arc<crate::telemetry::exporter::OtelExporter>,
    ) {
        // This private one-time startup binding shares the existing process
        // exporter. Exporter availability is never an admission prerequisite.
        if self.operational_exporter.set(exporter).is_err() {
            tracing::warn!("tenant operational exporter was already bound");
        }
    }
}
