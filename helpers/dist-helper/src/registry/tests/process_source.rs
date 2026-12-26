//! Hostile source YAML and feed mappings must not kill the maintenance process.
use registry_json as serde_json;
use std::io::{BufRead, Write};
use std::process::{Command, Stdio};

use crate::registry::{mapping, source};
use bitrouter_registry::document::{Document, ReaderPolicy, SPEC_REVISION, parse_json};
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;
const CHILD: &str = "BITROUTER_REGISTRY_SOURCE_TEST_CHILD";

#[test]
fn source_probe_worker() -> TestResult {
    if std::env::var_os(CHILD).is_none() {
        return Ok(());
    }
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let result = parse_json(line.as_bytes()).and_then(|value| {
            if let Some(input) = value["source_probe"].as_str() {
                source::parse(input).map(|_| ())
            } else if let Some(feed) = value.get("mapping_probe") {
                mapping::normalize(feed, &[json!({"data":[{"id":"A"}]})]).map(|_| ())
            } else {
                Document::from_value(value, &ReaderPolicy::default()).map(|_| ())
            }
        });
        match result {
            Ok(_) => println!("registry-probe:accepted"),
            Err(error) => println!("registry-probe:rejected:{}", error.code),
        }
    }
    Ok(())
}

#[test]
fn chained_aliases_and_extreme_pointer_paths_reject_without_killing_worker() -> TestResult {
    let mut child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "registry::tests::process_source::source_probe_worker",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut aliases = String::from("- &a0 [0]\n");
    use std::fmt::Write as _;
    for index in 1..100_000 {
        writeln!(aliases, "- &a{index} [*a{}]", index - 1)?;
    }
    let path = format!("/interfaces/0/limits{}", "/x".repeat(100_000));
    let feed = json!({"kind":"v1_models","writes":["models","metadata"],"response":{"items_path":"/data","mapping":{"/id":["/provider_model_id",path]},"defaults":{"status":"active","interfaces":[]}}});
    let valid = json!({"version":1,"spec_revision":SPEC_REVISION,"as_of":"2026-10-23T00:00:00Z","data":{"models":[],"providers":[]}});
    let mut input = child.stdin.take().ok_or("child stdin unavailable")?;
    for value in [
        json!({"source_probe":aliases}),
        json!({"mapping_probe":feed}),
        valid,
    ] {
        writeln!(input, "{}", serde_json::to_string(&value)?)?;
    }
    drop(input);
    let output = child.wait_with_output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout)?;
    let events = stdout
        .lines()
        .filter(|l| l.starts_with("registry-probe:"))
        .collect::<Vec<_>>();
    assert_eq!(
        events,
        [
            "registry-probe:rejected:registry.invalid_data",
            "registry-probe:rejected:registry.invalid_data",
            "registry-probe:accepted"
        ]
    );
    Ok(())
}
