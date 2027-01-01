use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use anyhow::ensure;
use async_trait::async_trait;
use serde_json::json;

use super::*;
use crate::gateway::pipeline::server_tools::sandbox::audit::Audit;
use crate::gateway::pipeline::server_tools::sandbox::driver::{
    Dormancy, Result as SandboxResult, SandboxDriver, SandboxHandle, ShellProcess, ShellRun,
};
use crate::gateway::pipeline::server_tools::sandbox::edit::{
    EDIT_LINE_LIMIT, EDIT_SLOTS, EditErrorCode, EditGate, EditSlots,
};
use crate::gateway::pipeline::server_tools::sandbox::exec::FileRead;
use crate::gateway::pipeline::server_tools::sandbox::patch::{PatchFiles, PatchOutcome};
use bitrouter_ai::types::{ProviderMetadata, ToolResultOutput};

type TestResult = anyhow::Result<()>;

/// A way into edit slots of the tests' own that waits up to ten minutes.
fn gate() -> EditGate<'static> {
    static SLOTS: std::sync::LazyLock<EditSlots> = std::sync::LazyLock::new(EditSlots::default);
    SLOTS.until(Instant::now() + Duration::from_secs(600))
}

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

    /// Files in memory have no links.
    async fn same_file(&self, _: &str, _: &str) -> SandboxResult<bool> {
        Ok(false)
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
        apply_patch(&files, "/mnt/data", &create, gate()).await?,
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
        apply_patch(&files, "/mnt/data", &update, gate()).await?,
        applied("M /mnt/data/a.txt")
    );
    assert_eq!(
        files.get("/mnt/data/a.txt"),
        Some(b"alpha\nBETA\n".to_vec())
    );

    let delete = operation(json!({"type": "delete_file", "path": "a.txt"}))?;
    assert_eq!(
        apply_patch(&files, "/mnt/data", &delete, gate()).await?,
        applied("D a.txt")
    );
    assert_eq!(files.get("/mnt/data/a.txt"), None);

    // A diff without its `+` prefixes does not apply.
    let unprefixed = operation(json!({"type": "create_file", "path": "b.txt", "diff": "plain\n"}))?;
    assert_eq!(
        apply_patch(&files, "/mnt/data", &unprefixed, gate())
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

#[test]
fn a_zero_timeout_is_invalid_input() {
    for kind in [CallKind::NativeShell, CallKind::FunctionShell] {
        let parsed = parse(
            kind,
            json!({"commands": ["echo hi"], "timeout_ms": 0, "max_output_length": null}),
        );
        assert!(
            matches!(&parsed, Err(message) if message.contains("timeout_ms")),
            "{kind:?}: {parsed:?}"
        );
    }
}

/// A sandbox holding one regular file: every path names it.
struct OneFile(Vec<u8>);

#[async_trait]
impl SandboxDriver for OneFile {
    async fn create(&self, _: &SandboxHandle) -> SandboxResult<()> {
        Ok(())
    }

    async fn run(
        &self,
        _: &SandboxHandle,
        _: &str,
        args: &[&str],
        _: Option<Vec<u8>>,
        _: usize,
    ) -> SandboxResult<ShellRun> {
        let stdout = match args {
            // The path's kind.
            [_] => b"file\n".to_vec(),
            // The file's length, then its bytes.
            [_, _] => {
                let mut reply = format!("{}\n", self.0.len()).into_bytes();
                reply.extend_from_slice(&self.0);
                reply
            }
            _ => return Err(SandboxError::Unavailable("unexpected script".into())),
        };
        Ok(ShellRun {
            status: Some(0),
            stdout,
            stderr: Vec::new(),
        })
    }

    async fn spawn(&self, _: &SandboxHandle, _: &str, _: &[&str]) -> SandboxResult<ShellProcess> {
        Err(SandboxError::Unavailable("no shell".into()))
    }

    async fn suspend(&self, _: &SandboxHandle) -> SandboxResult<()> {
        Ok(())
    }

    async fn archive(&self, _: &SandboxHandle) -> SandboxResult<()> {
        Ok(())
    }

    async fn resume(&self, _: &SandboxHandle, _: Dormancy) -> SandboxResult<()> {
        Ok(())
    }

    async fn dormancy(&self, _: &SandboxHandle) -> SandboxResult<Option<Dormancy>> {
        Ok(None)
    }

    async fn destroy(&self, _: &SandboxHandle) -> SandboxResult<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_file_view_keeps_the_output_cap() -> TestResult {
    let limits = CallLimits {
        output_cap: 100,
        ..limits()
    };
    let lines = "xxxxxxxxx\n".repeat(100_000);
    let one_line = "y".repeat(6_000_000);
    for (file, shown, total) in [
        (lines.as_str(), "     1\txxxxxxxxx\n", 100_001),
        (one_line.as_str(), "     1\tyyyyyyyyyy", 1),
    ] {
        let sandbox = Sandbox::new(
            Arc::new(OneFile(file.as_bytes().to_vec())),
            SandboxHandle::new("one-file"),
            1,
            EditSlots::default(),
        );
        let call = parse(
            CallKind::Editor,
            json!({"command": "view", "path": "/big.txt"}),
        )
        .map_err(anyhow::Error::msg)?;
        let trail = Audit::default();
        let audit = trail.call("test-request", "container", "call_1", "/");
        let deadline = limits.deadline(Instant::now());
        let execution = call
            .run(&sandbox, "call_1", "/", &limits, deadline, &audit)
            .await?;
        let ToolResultOutput::Text { value: text } = &execution.output else {
            anyhow::bail!("not a text result: {:?}", execution.output);
        };
        ensure!(text.chars().count() < 1_000, "{} characters", text.len());
        ensure!(text.contains(shown), "{text}");
        let detail = execution.detail.unwrap_or_default();
        ensure!(detail["total_lines"] == total, "{detail}");
    }
    Ok(())
}

/// Run the editor `input` on a sandbox holding `file` whose edits work in
/// `slots`, stopping at `deadline`.
async fn edited(
    file: &[u8],
    input: serde_json::Value,
    slots: &EditSlots,
    deadline: Instant,
) -> std::result::Result<ToolExecution, SandboxError> {
    let sandbox = Sandbox::new(
        Arc::new(OneFile(file.to_vec())),
        SandboxHandle::new("one-file"),
        1,
        slots.clone(),
    );
    let call = parse(CallKind::Editor, input).map_err(SandboxError::Protocol)?;
    let trail = Audit::default();
    let audit = trail.call("test-request", "container", "call_1", "/");
    call.run(&sandbox, "call_1", "/", &limits(), deadline, &audit)
        .await
}

/// `view`, `str_replace` and `insert` refuse a file over the line limit,
/// counted before its lines are built, with the hosted
/// `invalid_tool_input` code; a file at the limit is shown.
#[tokio::test]
async fn the_editor_refuses_a_file_over_the_line_limit() -> TestResult {
    let slots = EditSlots::default();
    let deadline = limits().deadline(Instant::now());
    // `\n` ends EDIT_LINE_LIMIT lines, and the empty piece after it is one
    // more.
    let over = "\n".repeat(EDIT_LINE_LIMIT);
    for input in [
        json!({"command": "view", "path": "/big.txt"}),
        json!({"command": "str_replace", "path": "/big.txt", "old_str": "x", "new_str": "y"}),
        json!({"command": "insert", "path": "/big.txt", "insert_line": 1, "insert_text": "x"}),
    ] {
        let started = std::time::Instant::now();
        let execution = edited(over.as_bytes(), input.clone(), &slots, deadline).await?;
        ensure!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        let detail = execution.detail.unwrap_or_default();
        ensure!(
            detail["error_code"] == "invalid_tool_input"
                && detail["error_message"]
                    == format!(
                        "/big.txt has {} lines, more than the {EDIT_LINE_LIMIT} lines the \
                         editor reads",
                        EDIT_LINE_LIMIT + 1
                    ),
            "{input}: {detail}"
        );
    }
    let at = "\n".repeat(EDIT_LINE_LIMIT - 1);
    let view = edited(
        at.as_bytes(),
        json!({"command": "view", "path": "/big.txt", "view_range": [1, 1]}),
        &slots,
        deadline,
    )
    .await?;
    let detail = view.detail.unwrap_or_default();
    ensure!(detail["total_lines"] == EDIT_LINE_LIMIT, "{detail}");
    Ok(())
}

/// With every one of the gateway's edit slots taken, an editor command
/// waits for one until its call's deadline, then fails with a sandbox
/// error; once a slot is free, it runs.
#[tokio::test]
async fn an_edit_waits_for_an_edit_slot_until_its_deadline() -> TestResult {
    let slots = EditSlots::default();
    let far = Instant::now() + Duration::from_secs(5);
    let mut taken = Vec::new();
    for _ in 0..EDIT_SLOTS {
        taken.push(slots.until(far).enter().await?);
    }
    let view = json!({"command": "view", "path": "/notes.txt"});
    let soon = Instant::now() + Duration::from_millis(50);
    let waited = edited(b"alpha\n", view.clone(), &slots, soon).await;
    ensure!(
        matches!(&waited, Err(SandboxError::Unavailable(message)) if message.contains("slots for editing files")),
        "{waited:?}"
    );
    taken.pop();
    let shown = edited(b"alpha\n", view, &slots, far).await?;
    ensure!(
        matches!(&shown.output, ToolResultOutput::Text { value } if value.contains("alpha")),
        "{:?}",
        shown.output
    );
    Ok(())
}

#[test]
fn commands_stop_well_before_the_loop_gives_up_on_the_call() {
    let limits = limits();
    let start = Instant::now();
    assert_eq!(limits.call_timeout(), Duration::from_secs(660));
    assert_eq!(limits.deadline(start), start + Duration::from_secs(630));
    let unbounded = CallLimits {
        max_timeout: Duration::MAX,
        ..limits
    };
    assert!(unbounded.deadline(start) > start + Duration::from_secs(1_000_000));
}

/// The outcome of each command the call ran, in order, as
/// `[stdout, stderr, outcome]`.
fn command_outcomes(execution: &ToolExecution) -> Vec<serde_json::Value> {
    execution
        .detail
        .as_ref()
        .and_then(|detail| detail["commands"].as_array())
        .into_iter()
        .flatten()
        .map(|command| json!([command["stdout"], command["stderr"], command["outcome"]]))
        .collect()
}

/// The review's case: 32 commands of 25 s, eight at a time, in a call whose
/// commands must stop 40 s after it starts. The first eight finish, the
/// next eight are killed at the deadline, and the last sixteen never start;
/// the call reports all of them in time.
#[tokio::test(start_paused = true)]
async fn commands_left_at_the_deadline_time_out_and_the_call_reports_them_all() -> TestResult {
    use crate::gateway::pipeline::server_tools::sandbox::fake::{Commands, FakeDriver};

    let sandbox = Sandbox::new(
        Arc::new(FakeDriver::with_commands(Commands::Slow)),
        SandboxHandle::new("slow"),
        8,
        EditSlots::default(),
    );
    let commands: Vec<String> = (0..32)
        .map(|index| format!("sleep 25; echo {index}"))
        .collect();
    let call = parse(
        CallKind::NativeShell,
        json!({"commands": commands, "timeout_ms": 30_000, "max_output_length": null}),
    )
    .map_err(anyhow::Error::msg)?;
    let trail = Audit::default();
    let audit = trail.call("test-request", "container", "call_1", "/mnt/data");
    let start = Instant::now();
    let deadline = start + Duration::from_secs(40);

    let execution = call
        .run(&sandbox, "call_1", "/mnt/data", &limits(), deadline, &audit)
        .await?;

    let elapsed = start.elapsed();
    ensure!(
        elapsed >= Duration::from_secs(40) && elapsed < Duration::from_secs(45),
        "{elapsed:?}"
    );
    let finished = json!(["", "", {"type": "exit", "exit_code": 0}]);
    let killed = json!(["", "", {"type": "timeout"}]);
    let never_started = json!([
        "",
        "[never started: the call ran out of time waiting for a command slot]",
        {"type": "timeout"}
    ]);
    let expected: Vec<serde_json::Value> = [(8, finished), (8, killed), (16, never_started)]
        .into_iter()
        .flat_map(|(count, outcome)| std::iter::repeat_n(outcome, count))
        .collect();
    assert_eq!(command_outcomes(&execution), expected);
    Ok(())
}

/// Two `bash` calls at once in one container: the first holds the session
/// until the deadline kills it, and the second never gets the session.
#[tokio::test(start_paused = true)]
async fn a_bash_command_still_waiting_for_the_session_at_the_deadline_does_not_start() -> TestResult
{
    use crate::gateway::pipeline::server_tools::sandbox::fake::{Commands, FakeDriver};

    let sandbox = Sandbox::new(
        Arc::new(FakeDriver::with_commands(Commands::Slow)),
        SandboxHandle::new("slow"),
        8,
        EditSlots::default(),
    );
    let call =
        parse(CallKind::Bash, json!({"command": "sleep 600"})).map_err(anyhow::Error::msg)?;
    let trail = Audit::default();
    let deadline = Instant::now() + Duration::from_secs(40);
    let run = |call_id: &'static str| {
        let (sandbox, call, trail) = (&sandbox, &call, &trail);
        async move {
            let audit = trail.call("test-request", "container", call_id, "/");
            call.run(sandbox, call_id, "/", &limits(), deadline, &audit)
                .await
        }
    };

    let (first, second) = tokio::join!(run("call_1"), run("call_2"));

    assert_eq!(
        command_outcomes(&first?),
        [json!(["", "", {"type": "timeout"}])]
    );
    assert_eq!(
        command_outcomes(&second?),
        [json!([
            "",
            "[never started: the call ran out of time waiting for the bash session]",
            {"type": "timeout"}
        ])]
    );
    Ok(())
}
