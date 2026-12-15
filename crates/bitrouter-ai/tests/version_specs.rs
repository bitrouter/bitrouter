#![cfg(feature = "contracts")]

use std::{fs, path::Path};

use anyhow::{Context, Result, ensure};
use bitrouter_ai::{control, eval, executions, policy, revision};

fn check_revision(doc: &str, implemented: &str) -> Result<()> {
    let status = doc
        .lines()
        .find(|line| line.starts_with("Status:"))
        .context("missing status declaration")?;
    // Only the leading identifier declares the current revision. Later ones
    // can document compatibility or the revision being replaced.
    let (declared, _) = status
        .split_once('`')
        .and_then(|(_, rest)| rest.split_once('`'))
        .context("missing quoted contract identifier")?;
    ensure!(
        declared == implemented,
        "spec declares {declared} but the code declares {implemented}"
    );
    Ok(())
}

#[test]
fn a_superseded_revision_on_the_status_line_is_not_current() -> Result<()> {
    let doc = "Status: **accepted, `service-api/1.0.0-beta.7`** \
               (supersedes `service-api/1.0.0-beta.6`).";
    check_revision(doc, "service-api/1.0.0-beta.7")?;
    assert!(check_revision(doc, "service-api/1.0.0-beta.6").is_err());
    Ok(())
}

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
        check_revision(&doc, implemented).with_context(|| path.display().to_string())?;
    }
    Ok(())
}
