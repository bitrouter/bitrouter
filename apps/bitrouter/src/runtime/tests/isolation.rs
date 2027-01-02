//! The runtime stays free of the gateway around it.

use std::path::{Path, PathBuf};

use super::TestResult;

/// What the runtime may import. Its own paths are checked one by one.
const ALLOWED: [&str; 16] = [
    "async_stream",
    "async_trait",
    "bitrouter_ai",
    "futures",
    "futures_core",
    "hex",
    "serde",
    "serde_json",
    "sha2",
    "std",
    "thiserror",
    "tokio",
    "tokio_util",
    "uuid",
    "crate",
    "super",
];

fn sources(directory: &Path, found: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let path = entry?.path();
        if path.is_dir() {
            sources(&path, found)?;
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            found.push(path);
        }
    }
    Ok(())
}

#[test]
fn the_runtime_names_nothing_of_the_application() -> TestResult {
    let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/runtime");
    let mut files = Vec::new();
    sources(&runtime, &mut files)?;
    assert!(files.len() > 20, "only found {files:?}");
    for file in files {
        let text = std::fs::read_to_string(&file)?;
        let top = file == runtime.join("mod.rs");
        for (number, line) in text.lines().enumerate() {
            assert!(
                !leads_out(line, top),
                "{}:{}: {line}",
                file.display(),
                number + 1
            );
        }
    }
    Ok(())
}

/// Whether a line of the runtime names something outside of it. `top` says
/// that the line is in the runtime's own module, whose parent is the
/// application.
fn leads_out(line: &str, top: bool) -> bool {
    // Put together here, so that this file passes its own test.
    let [root, parent] = ["crate", "super"].map(|name| format!("{name}::"));
    let own = |path: &str| {
        path.strip_prefix("runtime").is_some_and(|rest| {
            !rest.starts_with(|next: char| next == '_' || next.is_alphanumeric())
        })
    };
    let import = line
        .trim_start()
        .trim_start_matches("pub ")
        .strip_prefix("use ")
        .and_then(|path| path.split("::").next());
    !line.split(&root).skip(1).all(own)
        || line.contains(&format!("{parent}super"))
        || top && line.contains(&parent)
        || import.is_some_and(|package| !ALLOWED.contains(&package))
}

#[test]
fn every_way_out_of_the_runtime_is_seen() {
    for (line, top, out) in [
        ("use CRATE::runtime::engine::Engine;", false, false),
        ("    pub(crate) fn open() {}", false, false),
        ("use SUPER::engine::Engine;", false, false),
        ("    SUPER::script::user(\"go\")", false, false),
        ("pub use std::sync::Arc;", false, false),
        ("pub mod engine;", true, false),
        ("use CRATE::gateway::route;", false, true),
        ("use CRATE::runtime_crypto::install;", false, true),
        ("use CRATE as application;", false, true),
        (
            "    CRATE::runtime::run(CRATE::gateway::route)",
            false,
            true,
        ),
        ("use SUPER::SUPER::gateway::route;", false, true),
        ("    SUPER::SUPER::gateway::route()", false, true),
        ("use SUPER::gateway::route;", true, true),
        ("use reqwest::Client;", false, true),
    ] {
        let line = line.replace("CRATE", "crate").replace("SUPER", "super");
        assert_eq!(leads_out(&line, top), out, "{line}");
    }
}
