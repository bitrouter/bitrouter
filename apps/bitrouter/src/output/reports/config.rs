//! Reports for `config validate`. (`bro init` now emits the onboarding
//! result envelope via `crate::onboarding` rather than a dedicated report.)

use serde::Serialize;

use crate::output::CliReport;
use crate::output::human::Human;

/// What a command that writes `bitrouter.yaml` can prove about activation.
///
/// The write itself proves only that the file was saved. The status action is
/// responsible for comparing it with the configuration held by a daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigActivation {
    SavedOnly,
}

/// One unset `${VAR}` substituted with a placeholder during validation.
#[derive(Serialize)]
pub struct UnsetVar {
    pub unset_env: String,
}

/// Result of `bitrouter config validate`. `valid: false` carries `errors` and
/// exits non-zero (CI-safe); `valid: true` carries the catalog counts and any
/// unset-var `warnings`.
#[derive(Serialize)]
pub struct ValidateReport {
    pub valid: bool,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub providers: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<usize>,
    /// Named router definitions in this file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routers: Option<usize>,
    /// Guidance for other independently supported configuration updates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub migration_hint: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<UnsetVar>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

impl ValidateReport {
    pub fn valid(path: String, providers: usize, models: usize, warnings: Vec<UnsetVar>) -> Self {
        Self {
            valid: true,
            path,
            providers: Some(providers),
            models: Some(models),
            routers: None,
            migration_hint: None,
            warnings,
            errors: Vec::new(),
        }
    }

    pub fn with_routers(mut self, count: usize) -> Self {
        self.routers = Some(count);
        self
    }

    pub fn invalid(path: String, error: String) -> Self {
        Self {
            valid: false,
            path,
            providers: None,
            models: None,
            routers: None,
            migration_hint: None,
            warnings: Vec::new(),
            errors: vec![error],
        }
    }
}

impl CliReport for ValidateReport {
    fn render(&self, h: &mut Human<'_>) -> std::io::Result<()> {
        if self.valid {
            h.line(&format!("✓ {} is valid", self.path))?;
            h.line(&format!(
                "  providers: {}  models: {}",
                self.providers.unwrap_or(0),
                self.models.unwrap_or(0),
            ))?;
            if let Some(routers) = self.routers {
                h.line(&format!("  routers: {routers}"))?;
            }
            if let Some(hint) = &self.migration_hint {
                h.line(hint)?;
            }
            if !self.warnings.is_empty() {
                h.blank()?;
                h.line(&format!(
                    "  note: {} unset environment variable(s) substituted with a placeholder \
                     for validation (re-validate at runtime):",
                    self.warnings.len()
                ))?;
                for w in &self.warnings {
                    h.line(&format!("    - ${{{}}}", w.unset_env))?;
                }
            }
            Ok(())
        } else {
            h.line(&format!("✗ {} is invalid", self.path))?;
            for e in &self.errors {
                h.line(&format!("  {e}"))?;
            }
            Ok(())
        }
    }

    fn exit_code(&self) -> i32 {
        if self.valid { 0 } else { 1 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::CliReport;

    #[test]
    fn validate_exit_code_and_shape() -> anyhow::Result<()> {
        let ok = ValidateReport::valid("p".into(), 1, 2, vec![]);
        assert_eq!(ok.exit_code(), 0);
        let bad = ValidateReport::invalid("p".into(), "boom".into());
        assert_eq!(bad.exit_code(), 1);
        let v = serde_json::to_value(&bad)?;
        assert_eq!(v["valid"], false);
        assert_eq!(v["errors"][0], "boom");
        // valid report omits the empty errors array.
        assert!(serde_json::to_value(&ok)?.get("errors").is_none());
        Ok(())
    }
}
