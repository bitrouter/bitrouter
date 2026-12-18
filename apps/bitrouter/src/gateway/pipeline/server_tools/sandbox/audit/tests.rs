use std::sync::{Mutex, PoisonError};

use serde_json::{Value, json};

use super::*;
use crate::gateway::pipeline::server_tools::sandbox::exec::ExecOutcome;
use crate::gateway::pipeline::server_tools::sandbox::results;

type TestResult = anyhow::Result<()>;

fn exited(code: i32, size: OutputSize) -> Result<Executed, SandboxError> {
    Ok(Executed {
        outcome: ExecOutcome {
            status: ExecStatus::Exited(code),
            stdout: String::new(),
            stderr: String::new(),
        },
        size,
    })
}

/// The recorded lines, without the fields that depend on the clock, after
/// checking that those are well-formed.
fn lines(path: &Path) -> anyhow::Result<Vec<Value>> {
    let mut lines = Vec::new();
    for line in fs::read_to_string(path)?.lines() {
        let mut line: Value = serde_json::from_str(line)?;
        let fields = line
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("a line is not an object"))?;
        let started_at = fields
            .remove("started_at")
            .and_then(|value| value.as_str().map(str::to_owned))
            .ok_or_else(|| anyhow::anyhow!("no started_at"))?;
        DateTime::parse_from_rfc3339(&started_at)?;
        anyhow::ensure!(
            fields
                .remove("duration_ms")
                .is_some_and(|value| value.is_u64()),
            "no duration_ms"
        );
        lines.push(line);
    }
    Ok(lines)
}

#[tokio::test]
async fn the_recorder_appends_one_line_per_operation_with_its_full_command() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("audit/sandbox.jsonl");
    let audit = Audit::new(None, Some(CommandRecorder::new(&path)?));
    let call = audit.call("req_1", "cntr_br1", "call_1", "/mnt/data");

    call.start(Operation::Shell {
        index: 1,
        command: "echo hi; exit 3",
    })
    .command(&exited(
        3,
        OutputSize {
            stdout_bytes: 3,
            stderr_bytes: 0,
            truncated: false,
        },
    ));
    let edit = EditCommand::Create {
        path: "notes.txt".to_owned(),
        file_text: "alpha\n".to_owned(),
    };
    let created = EditOutcome::Created {
        is_file_update: false,
    };
    let execution = results::editor("/mnt/data/notes.txt", &created);
    call.start(Operation::Editor(&edit))
        .edit(&created, &execution);
    let patch = "*** Begin Patch\n*** Delete File: a.txt\n*** End Patch\n";
    call.start(Operation::ApplyPatch(patch))
        .patch(&Err(SandboxError::Unavailable("gone".to_owned())));
    // The call stops waiting while the command runs.
    drop(call.start(Operation::Bash("sleep 600")));
    audit.flush().await;

    let ids = json!({"request_id": "req_1", "container_id": "cntr_br1", "call_id": "call_1",
        "cwd": "/mnt/data"});
    let with_ids = |mut line: Value| {
        if let (Some(line), Some(ids)) = (line.as_object_mut(), ids.as_object()) {
            line.extend(ids.clone());
        }
        line
    };
    let created_text = "File created successfully at: /mnt/data/notes.txt".len();
    assert_eq!(
        lines(&path)?,
        [
            with_ids(
                json!({"kind": "shell", "index": 1, "command": "echo hi; exit 3",
                "outcome": {"type": "exit", "exit_code": 3},
                "stdout_bytes": 3, "stderr_bytes": 0, "truncated": false})
            ),
            with_ids(json!({"kind": "text_editor",
                "edit": {"command": "create", "path": "notes.txt", "file_text": "alpha\n"},
                "outcome": {"type": "done"},
                "stdout_bytes": created_text, "stderr_bytes": 0, "truncated": false})),
            with_ids(json!({"kind": "apply_patch", "patch": patch,
                "outcome": {"type": "error", "error_kind": "unavailable",
                    "message": "sandbox unavailable: gone"},
                "truncated": false})),
            with_ids(json!({"kind": "bash", "command": "sleep 600",
                "outcome": {"type": "abandoned"}, "truncated": false})),
        ]
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    }
    Ok(())
}

#[tokio::test]
async fn a_line_that_cannot_be_written_is_dropped_and_recording_goes_on() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("sandbox.jsonl");
    let audit = Audit::new(None, Some(CommandRecorder::new(&path)?));
    let call = audit.call("req_1", "cntr_br1", "call_1", "/");
    // The file is replaced by a directory, so the next append fails.
    fs::remove_file(&path)?;
    fs::create_dir(&path)?;
    call.start(Operation::BashRestart).restart(&Ok(()));
    audit.flush().await;
    fs::remove_dir(&path)?;
    call.start(Operation::Bash("true"))
        .command(&exited(0, OutputSize::default()));
    audit.flush().await;
    let kinds: Vec<Value> = lines(&path)?
        .into_iter()
        .map(|line| line["kind"].clone())
        .collect();
    assert_eq!(kinds, [json!("bash")]);
    Ok(())
}

#[test]
fn the_recorder_is_off_unless_its_variable_names_a_file() -> TestResult {
    if std::env::var_os(COMMAND_JSONL_ENV).is_none() {
        assert!(CommandRecorder::from_env()?.is_none());
    }
    let directory = tempfile::tempdir()?;
    assert!(CommandRecorder::new(directory.path()).is_err());
    Ok(())
}

/// Collects what a `fmt` subscriber writes.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(PoisonError::into_inner)).into_owned()
    }
}

/// The span events of a command, an editor command that fails in the
/// sandbox and an abandoned command, with `content_limit`.
fn span_events(content_limit: Option<usize>) -> String {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        let audit = Audit::new(content_limit, None);
        let call = audit.call("req_1", "cntr_br1", "call_1", "/");
        let request = tracing::info_span!("request_span");
        request.in_scope(|| {
            call.start(Operation::Shell {
                index: 0,
                command: "echo secret-sentinel",
            })
            .command(&exited(
                0,
                OutputSize {
                    stdout_bytes: 21,
                    stderr_bytes: 0,
                    truncated: true,
                },
            ));
            let edit = EditCommand::View {
                path: "/private/path-sentinel".to_owned(),
                view_range: None,
            };
            call.start(Operation::Editor(&edit))
                .error(&SandboxError::Refused("message-sentinel".to_owned()));
        });
        // Dropped outside the span it started in.
        let abandoned = request.in_scope(|| call.start(Operation::Bash("sleep 600")));
        drop(abandoned);
    });
    captured.text()
}

#[test]
fn span_events_carry_metadata_but_no_content_by_default() {
    let events = span_events(None);
    let lines: Vec<&str> = events.lines().collect();
    assert_eq!(lines.len(), 3, "{events}");
    for line in &lines {
        assert!(line.contains("request_span"), "{line}");
        assert!(line.contains("sandbox operation"), "{line}");
        assert!(
            line.contains("cntr_br1") && line.contains("call_1"),
            "{line}"
        );
        assert!(line.contains("duration_ms="), "{line}");
    }
    assert!(lines[0].contains("exit_code=0"), "{}", lines[0]);
    assert!(lines[0].contains("truncated=true"), "{}", lines[0]);
    assert!(lines[0].contains("stdout_bytes=21"), "{}", lines[0]);
    assert!(lines[1].contains("text_editor"), "{}", lines[1]);
    assert!(lines[1].contains("refused"), "{}", lines[1]);
    assert!(lines[2].contains("abandoned"), "{}", lines[2]);
    for sentinel in [
        "secret-sentinel",
        "path-sentinel",
        "message-sentinel",
        "sleep 600",
        "view",
    ] {
        assert!(!events.contains(sentinel), "{sentinel} leaked: {events}");
    }
}

#[test]
fn span_events_carry_content_under_full_capture_up_to_its_limit() {
    let events = span_events(Some(1024));
    for content in [
        "echo secret-sentinel",
        "/private/path-sentinel",
        "message-sentinel",
        "sleep 600",
        "view",
    ] {
        assert!(events.contains(content), "{content} missing: {events}");
    }
    let events = span_events(Some(11));
    assert!(events.contains("echo secret"), "{events}");
    assert!(!events.contains("echo secret-"), "{events}");
}

#[test]
fn a_prefix_ends_on_a_character_boundary() {
    assert_eq!(prefix("abc", 5), "abc");
    assert_eq!(prefix("abc", 2), "ab");
    assert_eq!(prefix("aé", 2), "a");
    assert_eq!(prefix("é", 0), "");
}
