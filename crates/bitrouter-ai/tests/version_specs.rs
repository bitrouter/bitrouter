#![cfg(feature = "contracts")]

use std::{fs, path::Path};

use anyhow::{Context, Result, ensure};
use bitrouter_ai::{control, eval, executions, policy, revision};

#[test]
fn active_revisions_match_the_owning_specs() -> Result<()> {
    let specs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../specs/protocol");
    for (family, implemented) in [
        ("configuration", revision::CONFIGURATION),
        ("control", control::CONTROL_SPEC_VERSION),
        ("eval", eval::SPEC_VERSION),
        ("executions", executions::SPEC_VERSION),
        ("policy", policy::SPEC_VERSION),
        ("registry", revision::REGISTRY),
        ("service-api", revision::SERVICE_API),
    ] {
        let path = specs.join(family).join("README.md");
        let doc = fs::read_to_string(&path).with_context(|| path.display().to_string())?;
        let status = doc
            .lines()
            .find(|line| line.starts_with("Status:"))
            .with_context(|| format!("{family} has no status declaration"))?;
        ensure!(
            status.contains(&format!("`{implemented}`")),
            "{family} declares {status:?} but the code declares {implemented}"
        );
    }
    Ok(())
}
