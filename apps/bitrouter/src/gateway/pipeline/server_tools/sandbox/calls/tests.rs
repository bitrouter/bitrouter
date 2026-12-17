use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::json;

use super::*;
use crate::gateway::pipeline::server_tools::sandbox::driver::Result as SandboxResult;
use crate::gateway::pipeline::server_tools::sandbox::edit::EditErrorCode;
use crate::gateway::pipeline::server_tools::sandbox::exec::FileRead;
use crate::gateway::pipeline::server_tools::sandbox::patch::{PatchFiles, PatchOutcome};
use bitrouter_ai::types::ProviderMetadata;

type TestResult = anyhow::Result<()>;

fn call(name: &str, provider_metadata: ProviderMetadata) -> RouterCall {
    RouterCall {
        id: "call_1".to_owned(),
        name: name.to_owned(),
        arguments: "{}".to_owned(),
        provider_metadata,
    }
}

fn openai(kind: &str) -> ProviderMetadata {
    ProviderMetadata::from([("openai".to_owned(), json!({"type": kind, "item": {}}))])
}

#[test]
fn the_dialect_is_the_name_and_the_native_item_kind() {
    let plain = ProviderMetadata::new;
    for (call, kind) in [
        (
            call("shell", openai("shell_call")),
            Some(CallKind::NativeShell),
        ),
        (call("shell", plain()), Some(CallKind::FunctionShell)),
        (
            call("apply_patch", openai("apply_patch_call")),
            Some(CallKind::NativeApplyPatch),
        ),
        (
            call("apply_patch", plain()),
            Some(CallKind::FunctionApplyPatch),
        ),
        (call("bash", plain()), Some(CallKind::Bash)),
        (
            call("str_replace_based_edit_tool", plain()),
            Some(CallKind::Editor),
        ),
        (call("lookup", plain()), None),
    ] {
        assert_eq!(CallKind::of(&call), kind, "{call:?}");
    }
    assert!(CallKind::Editor.exclusive());
    assert!(CallKind::NativeApplyPatch.exclusive());
    assert!(CallKind::FunctionApplyPatch.exclusive());
    assert!(!CallKind::NativeShell.exclusive());
    assert!(!CallKind::Bash.exclusive());
}

fn parse(kind: CallKind, arguments: serde_json::Value) -> Result<SandboxCall, String> {
    SandboxCall::parse(kind, &arguments.to_string())
}

#[test]
fn shell_inputs_are_the_native_action() {
    let action = json!({"commands": ["ls", "pwd"], "timeout_ms": 500, "max_output_length": null});
    let expected = ShellAction {
        commands: vec!["ls".into(), "pwd".into()],
        timeout_ms: Some(500),
        max_output_length: None,
    };
    assert_eq!(
        parse(CallKind::NativeShell, action.clone()),
        Ok(SandboxCall::Shell {
            action: expected.clone(),
            native: true
        })
    );
    assert_eq!(
        parse(
            CallKind::FunctionShell,
            json!({"commands": ["ls", "pwd"], "timeout_ms": 500})
        ),
        Ok(SandboxCall::Shell {
            action: expected,
            native: false
        })
    );
    assert!(parse(CallKind::NativeShell, json!({"commands": []})).is_err());
    assert!(parse(CallKind::NativeShell, json!({"command": "ls"})).is_err());
    assert_eq!(
        ShellAction::max_output_length_of(r#"{"commands": ["ls"], "max_output_length": 7}"#),
        Some(7)
    );
    assert_eq!(ShellAction::max_output_length_of("not json"), None);
}

#[test]
fn bash_inputs_run_a_command_or_restart() {
    assert_eq!(
        parse(CallKind::Bash, json!({"command": "ls"})),
        Ok(SandboxCall::Bash(Bash::Command("ls".into())))
    );
    assert_eq!(
        parse(CallKind::Bash, json!({"command": "ls", "restart": true})),
        Ok(SandboxCall::Bash(Bash::Restart))
    );
    assert_eq!(
        parse(CallKind::Bash, json!({"command": "ls", "restart": false})),
        Ok(SandboxCall::Bash(Bash::Command("ls".into())))
    );
    assert!(parse(CallKind::Bash, json!({})).is_err());
    assert!(SandboxCall::parse(CallKind::Bash, "").is_err());
}

#[test]
fn editor_inputs_that_do_not_parse_are_invalid_tool_input() {
    assert_eq!(
        parse(CallKind::Editor, json!({"command": "view", "path": "/a"})),
        Ok(SandboxCall::Edit(Ok(EditCommand::View {
            path: "/a".into(),
            view_range: None
        })))
    );
    for arguments in ["not json", r#"{"command": "undo_edit", "path": "/a"}"#] {
        let parsed = SandboxCall::parse(CallKind::Editor, arguments);
        assert!(
            matches!(&parsed, Ok(SandboxCall::Edit(Err(error))) if error.code == EditErrorCode::InvalidToolInput),
            "{arguments}: {parsed:?}"
        );
    }
}

#[test]
fn native_patch_operations_become_v4a_patches() {
    let native = |operation: serde_json::Value| {
        parse(
            CallKind::NativeApplyPatch,
            json!({ "operation": operation }),
        )
    };
    let patch = |text: &str| {
        Ok(SandboxCall::ApplyPatch {
            patch: text.to_owned(),
            native: true,
        })
    };
    assert_eq!(
        native(json!({"type": "create_file", "path": "a.txt", "diff": "+alpha\n+beta\n"})),
        patch("*** Begin Patch\n*** Add File: a.txt\n+alpha\n+beta\n*** End Patch\n")
    );
    assert_eq!(
        native(json!({"type": "update_file", "path": "a.txt", "diff": "@@\n-beta\n+BETA"})),
        patch("*** Begin Patch\n*** Update File: a.txt\n@@\n-beta\n+BETA\n*** End Patch\n")
    );
    assert_eq!(
        native(json!({"type": "delete_file", "path": "a.txt"})),
        patch("*** Begin Patch\n*** Delete File: a.txt\n*** End Patch\n")
    );
    // An empty file has no lines.
    assert_eq!(
        native(json!({"type": "create_file", "path": "e", "diff": ""})),
        patch("*** Begin Patch\n*** Add File: e\n*** End Patch\n")
    );
    for invalid in [
        json!({"type": "create_file", "path": "a\n*** Delete File: b", "diff": ""}),
        json!({"type": "delete_file", "path": " "}),
        json!({"type": "rename_file", "path": "a"}),
        json!({"type": "update_file", "path": "a"}),
    ] {
        assert!(native(invalid.clone()).is_err(), "{invalid}");
    }
    assert_eq!(
        parse(
            CallKind::FunctionApplyPatch,
            json!({"input": "*** Begin Patch"})
        ),
        Ok(SandboxCall::ApplyPatch {
            patch: "*** Begin Patch".into(),
            native: false
        })
    );
}

/// Files in memory, standing in for a sandbox.
#[derive(Default)]
struct MemoryFiles(Mutex<BTreeMap<String, Vec<u8>>>);

impl MemoryFiles {
    fn get(&self, path: &str) -> Option<Vec<u8>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(path)
            .cloned()
    }
}

#[async_trait]
impl PatchFiles for MemoryFiles {
    async fn read(&self, path: &str) -> SandboxResult<FileRead> {
        Ok(self.get(path).map_or(FileRead::Missing, FileRead::Contents))
    }

    async fn write(&self, path: &str, contents: Vec<u8>) -> SandboxResult<()> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(path.to_owned(), contents);
        Ok(())
    }

    async fn delete(&self, path: &str) -> SandboxResult<bool> {
        Ok(self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(path)
            .is_some())
    }
}

#[tokio::test]
async fn native_patch_envelopes_apply_as_the_operations_say() -> TestResult {
    let files = MemoryFiles::default();
    let operation = |value: serde_json::Value| -> anyhow::Result<String> {
        let operation: PatchOperation = serde_json::from_value(value)?;
        operation.to_v4a().map_err(anyhow::Error::msg)
    };
    let applied = |summary: &str| PatchOutcome {
        exit_code: 0,
        stdout: format!("Success. Updated the following files:\n{summary}\n"),
        stderr: String::new(),
    };

    let create =
        operation(json!({"type": "create_file", "path": "a.txt", "diff": "+alpha\n+beta\n"}))?;
    assert_eq!(
        apply_patch(&files, "/mnt/data", &create).await?,
        applied("A a.txt")
    );
    assert_eq!(
        files.get("/mnt/data/a.txt"),
        Some(b"alpha\nbeta\n".to_vec())
    );

    let update = operation(
        json!({"type": "update_file", "path": "/mnt/data/a.txt", "diff": "@@\n alpha\n-beta\n+BETA\n"}),
    )?;
    assert_eq!(
        apply_patch(&files, "/mnt/data", &update).await?,
        applied("M /mnt/data/a.txt")
    );
    assert_eq!(
        files.get("/mnt/data/a.txt"),
        Some(b"alpha\nBETA\n".to_vec())
    );

    let delete = operation(json!({"type": "delete_file", "path": "a.txt"}))?;
    assert_eq!(
        apply_patch(&files, "/mnt/data", &delete).await?,
        applied("D a.txt")
    );
    assert_eq!(files.get("/mnt/data/a.txt"), None);

    // A diff without its `+` prefixes does not apply.
    let unprefixed = operation(json!({"type": "create_file", "path": "b.txt", "diff": "plain\n"}))?;
    assert_eq!(
        apply_patch(&files, "/mnt/data", &unprefixed)
            .await?
            .exit_code,
        1
    );
    Ok(())
}

fn limits() -> CallLimits {
    CallLimits {
        default_timeout: Duration::from_secs(120),
        max_timeout: Duration::from_secs(600),
        output_cap: 30_000,
    }
}

#[test]
fn a_model_timeout_is_capped_and_a_missing_one_defaulted() {
    let limits = limits();
    assert_eq!(limits.shell_timeout(None), Duration::from_secs(120));
    assert_eq!(
        limits.shell_timeout(Some(1500)),
        Duration::from_millis(1500)
    );
    assert_eq!(
        limits.shell_timeout(Some(900_000)),
        Duration::from_secs(600)
    );
    assert_eq!(
        limits.shell_timeout(Some(u64::MAX)),
        Duration::from_secs(600)
    );
    assert_eq!(limits.output_cap(None), 30_000);
    assert_eq!(limits.output_cap(Some(100)), 100);
}

#[test]
fn limits_come_from_the_settings() -> TestResult {
    let settings: SandboxSettings = serde_saphyr::from_str(
        "driver: {kind: docker, image: unused}\nnetwork: none\ncommand_timeout_secs: 5\n\
         command_timeout_max_secs: 9\noutput_cap: 77\n",
    )?;
    assert_eq!(
        CallLimits::new(&settings),
        CallLimits {
            default_timeout: Duration::from_secs(5),
            max_timeout: Duration::from_secs(9),
            output_cap: 77,
        }
    );
    Ok(())
}
