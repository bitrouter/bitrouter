//! Docker integration tests for the sandbox execution semantics.
//!
//! They need a Docker daemon, so they are ignored by default. Run them with
//! `cargo nextest run -p bitrouter --all-features --run-ignored only -E
//! 'test(/sandbox::docker_tests/)'`. `BITROUTER_TEST_SANDBOX_IMAGE` selects
//! the image (default `debian:bookworm-slim`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::docker::DockerDriver;
use super::driver::{Dormancy, SandboxDriver, SandboxError, SandboxHandle};
use super::edit::{EditGate, EditSlots};
use super::exec::{ExecOutcome, ExecRequest, ExecStatus, Executed, FileRead, ROOT, Sandbox};
use super::output::OutputSize;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A container removed when the test ends, even on failure.
struct Container {
    driver: Arc<DockerDriver>,
    sandbox: Sandbox,
}

impl Container {
    async fn start() -> Result<Self, SandboxError> {
        let image = std::env::var("BITROUTER_TEST_SANDBOX_IMAGE")
            .unwrap_or_else(|_| "debian:bookworm-slim".to_owned());
        let label = format!("bitrouter.test={}", hex::encode(rand::random::<[u8; 8]>()));
        let driver = Arc::new(DockerDriver::new(
            "docker",
            image,
            vec!["--label".to_owned(), label.clone()],
        ));
        let handle = SandboxHandle::new(format!(
            "bitrouter-test-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        driver.create(&handle).await?;
        let sandbox = Sandbox::new(driver.clone(), handle, 8, EditSlots::default());
        Ok(Self { driver, sandbox })
    }

    fn handle(&self) -> &SandboxHandle {
        self.sandbox.handle()
    }

    async fn exec(&self, name: &str, command: &str) -> Result<ExecOutcome, SandboxError> {
        self.sandbox
            .exec(&request(name, command))
            .await
            .map(|executed| executed.outcome)
    }

    async fn session(&self, name: &str, command: &str) -> Result<ExecOutcome, SandboxError> {
        self.sandbox
            .session_exec(&request(name, command))
            .await
            .map(|executed| executed.outcome)
    }

    /// How many processes run exactly `command_line`.
    async fn count(&self, command_line: &str) -> Result<usize, Box<dyn std::error::Error>> {
        let probe = format!(
            "for p in /proc/[0-9]*; do tr '\\0' ' ' <\"$p/cmdline\" 2>/dev/null; echo; done | grep -cx '{command_line} ' || true"
        );
        let outcome = self.exec("probe", &probe).await?;
        Ok(outcome.stdout.trim().parse()?)
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        let _ = std::process::Command::new("docker")
            .args(["rm", "-f", self.handle().as_str()])
            .output();
    }
}

/// A way into `sandbox`'s edit slots that waits up to ten minutes.
fn gate(sandbox: &Sandbox) -> EditGate<'_> {
    sandbox
        .edit_slots()
        .until(tokio::time::Instant::now() + Duration::from_secs(600))
}

fn request<'a>(name: &'a str, command: &'a str) -> ExecRequest<'a> {
    ExecRequest {
        name,
        command,
        cwd: "/",
        timeout: Duration::from_secs(20),
        deadline: tokio::time::Instant::now() + Duration::from_secs(600),
        output_cap: 30_000,
    }
}

fn exited(status: i32, stdout: &str, stderr: &str) -> ExecOutcome {
    ExecOutcome {
        status: ExecStatus::Exited(status),
        stdout: stdout.to_owned(),
        stderr: stderr.to_owned(),
    }
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn a_command_reports_its_streams_status_and_working_directory() -> TestResult {
    let container = Container::start().await?;
    let outcome = container
        .sandbox
        .exec(&ExecRequest {
            cwd: "/tmp",
            ..request("call_1", "pwd; echo out; echo err >&2; exit 3")
        })
        .await?
        .outcome;
    assert_eq!(outcome, exited(3, "/tmp\nout\n", "err\n"));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn a_missing_working_directory_fails_the_command() -> TestResult {
    let container = Container::start().await?;
    let outcome = container
        .sandbox
        .exec(&ExecRequest {
            cwd: "/no/such/dir",
            ..request("call_1", "echo never")
        })
        .await?
        .outcome;
    assert!(matches!(outcome.status, ExecStatus::Exited(status) if status != 0));
    assert_eq!(outcome.stdout, "");
    assert!(outcome.stderr.contains("/no/such/dir"));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn the_command_group_is_killed_but_detached_processes_survive() -> TestResult {
    let container = Container::start().await?;
    let outcome = container
        .exec("call_1", "sleep 301 & setsid sleep 302 & echo started")
        .await?;
    assert_eq!(outcome, exited(0, "started\n", ""));
    assert_eq!(container.count("sleep 301").await?, 0);
    assert_eq!(container.count("sleep 302").await?, 1);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn a_timed_out_command_is_killed_and_keeps_its_partial_output() -> TestResult {
    let container = Container::start().await?;
    let started = Instant::now();
    let outcome = container
        .sandbox
        .exec(&ExecRequest {
            timeout: Duration::from_secs(1),
            ..request("call_1", "echo before; sleep 303; echo after")
        })
        .await?
        .outcome;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(
        outcome,
        ExecOutcome {
            status: ExecStatus::TimedOut,
            stdout: "before\n".into(),
            stderr: String::new(),
        }
    );
    assert_eq!(container.count("sleep 303").await?, 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn long_output_keeps_head_and_tail_and_spills_the_whole_stream() -> TestResult {
    let container = Container::start().await?;
    let Executed { outcome, size } = container
        .sandbox
        .exec(&ExecRequest {
            output_cap: 100,
            ..request("call_big", "seq 1 100000")
        })
        .await?;
    assert_eq!(outcome.status, ExecStatus::Exited(0));
    assert!(
        outcome.stdout.starts_with("1\n2\n3\n"),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome.stdout.ends_with("99999\n100000\n"),
        "{}",
        outcome.stdout
    );
    let spill = format!("{ROOT}/out/call_big.stdout");
    assert!(outcome.stdout.contains(&format!("full output in {spill}")));
    let sizes = container
        .exec("sizes", &format!("wc -c <{spill}; seq 1 100000 | wc -c"))
        .await?;
    let sizes: Vec<&str> = sizes.stdout.split_whitespace().collect();
    assert_eq!(sizes.len(), 2);
    assert_eq!(sizes[0], sizes[1]);
    assert!(
        outcome
            .stdout
            .contains(&format!("{} bytes omitted", sizes[0].parse::<u64>()? - 100))
    );
    // The audit trail records the whole stream's size and the cut.
    assert_eq!(
        size,
        OutputSize {
            stdout_bytes: sizes[0].parse()?,
            stderr_bytes: 0,
            truncated: true,
        }
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn short_output_leaves_no_files_behind() -> TestResult {
    let container = Container::start().await?;
    container.exec("call_small", "echo hi").await?;
    let listing = container
        .exec("listing", &format!("ls {ROOT}/out {ROOT}/run"))
        .await?;
    assert!(!listing.stdout.contains("call_small"), "{}", listing.stdout);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn the_session_keeps_its_directory_environment_and_jobs() -> TestResult {
    let container = Container::start().await?;
    container
        .session("call_1", "cd /tmp && export GREETING=hello; sleep 304 &")
        .await?;
    let outcome = container.session("call_2", "pwd; echo $GREETING").await?;
    assert_eq!(outcome, exited(0, "/tmp\nhello\n", ""));
    assert_eq!(container.count("sleep 304").await?, 1);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn a_session_timeout_kills_the_shell_and_the_next_command_starts_fresh() -> TestResult {
    let container = Container::start().await?;
    container.session("call_1", "cd /tmp; sleep 305 &").await?;
    let outcome = container
        .sandbox
        .session_exec(&ExecRequest {
            timeout: Duration::from_secs(1),
            ..request("call_2", "echo before; sleep 306")
        })
        .await?
        .outcome;
    assert_eq!(outcome.status, ExecStatus::TimedOut);
    assert_eq!(outcome.stdout, "before\n");
    assert_eq!(container.count("sleep 305").await?, 0);
    assert_eq!(container.count("sleep 306").await?, 0);
    let outcome = container.session("call_3", "pwd").await?;
    assert_eq!(outcome, exited(0, "/\n", ""));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn restart_replaces_the_session() -> TestResult {
    let container = Container::start().await?;
    container.session("call_1", "export GREETING=hello").await?;
    container.sandbox.restart_session().await?;
    let outcome = container
        .session("call_2", "echo ${GREETING:-unset}")
        .await?;
    assert_eq!(outcome, exited(0, "unset\n", ""));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn exit_in_the_session_reports_its_status_and_a_new_shell_follows() -> TestResult {
    let container = Container::start().await?;
    let outcome = container.session("call_1", "echo bye; exit 7").await?;
    assert_eq!(outcome, exited(7, "bye\n", ""));
    let outcome = container.session("call_2", "echo again").await?;
    assert_eq!(outcome, exited(0, "again\n", ""));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn files_round_trip_through_the_sandbox() -> TestResult {
    let container = Container::start().await?;
    let path = "/tmp/nested/dir/notes.txt";
    container
        .sandbox
        .write_file(path, b"line 1\nline 2\n".to_vec())
        .await?;
    assert_eq!(
        container.sandbox.read_file(path, 1024).await?,
        FileRead::Contents(b"line 1\nline 2\n".to_vec())
    );
    assert_eq!(
        container.sandbox.read_file(path, 3).await?,
        FileRead::TooLarge { size: 14 }
    );
    assert_eq!(
        container.sandbox.read_file("/tmp/absent", 1024).await?,
        FileRead::Missing
    );
    assert!(matches!(
        container.sandbox.read_file("/tmp", 1024).await,
        Err(SandboxError::Refused(_))
    ));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn suspend_keeps_processes_and_archive_keeps_only_files() -> TestResult {
    let container = Container::start().await?;
    container
        .exec("call_1", "setsid sleep 307 & echo kept >/tmp/kept")
        .await?;

    // A suspended container, and a stopped one, refuse to start a script,
    // with or without input, which tells the caller it never started, and
    // `inspect` confirms the state.
    let refused = |state: Dormancy| {
        let driver = container.driver.clone();
        let handle = container.handle().clone();
        async move {
            for stdin in [None, Some(vec![b'x'; 1 << 20])] {
                let run = driver
                    .run(&handle, "cat >/dev/null", &[], stdin, 1024)
                    .await;
                if !matches!(&run, Err(SandboxError::NotRunning(_))) {
                    return Err(format!("{state:?}: {run:?}"));
                }
            }
            match driver.dormancy(&handle).await {
                Ok(Some(actual)) if actual == state => Ok(()),
                other => Err(format!("{state:?}: inspected {other:?}")),
            }
        }
    };
    assert_eq!(container.driver.dormancy(container.handle()).await?, None);
    container.driver.suspend(container.handle()).await?;
    refused(Dormancy::Suspended).await?;
    container
        .driver
        .resume(container.handle(), Dormancy::Suspended)
        .await?;
    assert_eq!(container.count("sleep 307").await?, 1);

    container.driver.archive(container.handle()).await?;
    refused(Dormancy::Archived).await?;
    container
        .driver
        .resume(container.handle(), Dormancy::Archived)
        .await?;
    assert_eq!(container.count("sleep 307").await?, 0);
    assert_eq!(container.driver.dormancy(container.handle()).await?, None);
    let outcome = container.exec("call_3", "cat /tmp/kept").await?;
    assert_eq!(outcome, exited(0, "kept\n", ""));

    container.driver.destroy(container.handle()).await?;
    // Destroying a container that is already gone succeeds.
    container.driver.destroy(container.handle()).await?;
    assert!(matches!(
        container.exec("call_4", "true").await,
        Err(SandboxError::Unavailable(_))
    ));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn the_text_editor_edits_files_through_the_sandbox() -> TestResult {
    use super::edit::{EditCommand, EditErrorCode, EditOutcome, run};

    let container = Container::start().await?;
    let command = |input: serde_json::Value| EditCommand::from_input(&input);
    let edit = |input: serde_json::Value| {
        let sandbox = &container.sandbox;
        async move {
            let command = command(input).map_err(|error| error.message)?;
            run(sandbox, "/tmp", &command, 30_000, gate(sandbox))
                .await
                .map_err(|error| error.to_string())
        }
    };

    let created = edit(serde_json::json!({
        "command": "create", "path": "work/ed.txt", "file_text": "alpha\nbeta\ngamma\n"
    }))
    .await?;
    assert_eq!(
        created,
        EditOutcome::Created {
            is_file_update: false
        }
    );
    let replaced = edit(serde_json::json!({
        "command": "str_replace", "path": "/tmp/work/ed.txt", "old_str": "beta", "new_str": "BETA"
    }))
    .await?;
    assert!(
        matches!(replaced, EditOutcome::Edited(hunk) if hunk.lines == [" alpha", "-beta", "+BETA", " gamma"])
    );
    edit(serde_json::json!({
        "command": "insert", "path": "/tmp/work/ed.txt", "insert_line": 3, "insert_text": "delta"
    }))
    .await?;
    let viewed = edit(serde_json::json!({"command": "view", "path": "/tmp/work/ed.txt"})).await?;
    assert!(
        matches!(&viewed, EditOutcome::View(view) if view.content == "alpha\nBETA\ngamma\ndelta\n" && view.total_lines == 5),
        "{viewed:?}"
    );
    let overwritten = edit(serde_json::json!({
        "command": "create", "path": "/tmp/work/ed.txt", "file_text": "new\n"
    }))
    .await?;
    assert_eq!(
        overwritten,
        EditOutcome::Created {
            is_file_update: true
        }
    );
    let listing = edit(serde_json::json!({"command": "view", "path": "/tmp/work"})).await?;
    assert!(
        matches!(&listing, EditOutcome::View(view) if view.content.contains("/tmp/work/ed.txt")),
        "{listing:?}"
    );
    let missing = edit(serde_json::json!({"command": "view", "path": "/tmp/absent"})).await?;
    assert!(
        matches!(missing, EditOutcome::Failed(error) if error.code == EditErrorCode::FileNotFound)
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn apply_patch_changes_files_through_the_sandbox() -> TestResult {
    use super::patch::{PatchOutcome, apply_patch};

    let container = Container::start().await?;
    let sandbox = &container.sandbox;
    let read = move |path: &'static str| sandbox.read_file(path, 1024);
    sandbox
        .write_file(
            "/tmp/work/update.py",
            b"def f():\n    return 1\n\ndef g():\n    return 1\n".to_vec(),
        )
        .await?;
    sandbox
        .write_file("/tmp/work/old.txt", b"move me\n".to_vec())
        .await?;
    sandbox
        .write_file("/tmp/work/gone.txt", b"bye\n".to_vec())
        .await?;

    let patch = r"*** Begin Patch
*** Add File: new/added.txt
+added
*** Update File: update.py
@@ def g():
-    return 1
+    return 2
*** Update File: old.txt
*** Move to: moved/new.txt
@@
-move me
+moved
*** Delete File: gone.txt
*** End Patch";
    assert_eq!(
        apply_patch(sandbox, "/tmp/work", patch, gate(sandbox)).await?,
        PatchOutcome {
            exit_code: 0,
            stdout: "Success. Updated the following files:\nA new/added.txt\nM update.py\n\
                     M moved/new.txt\nD gone.txt\n"
                .to_owned(),
            stderr: String::new(),
        }
    );
    assert_eq!(
        read("/tmp/work/new/added.txt").await?,
        FileRead::Contents(b"added\n".to_vec())
    );
    assert_eq!(
        read("/tmp/work/update.py").await?,
        FileRead::Contents(b"def f():\n    return 1\n\ndef g():\n    return 2\n".to_vec())
    );
    assert_eq!(
        read("/tmp/work/moved/new.txt").await?,
        FileRead::Contents(b"moved\n".to_vec())
    );
    assert_eq!(read("/tmp/work/old.txt").await?, FileRead::Missing);
    assert_eq!(read("/tmp/work/gone.txt").await?, FileRead::Missing);

    // A failing hunk stops the patch; the hunks before it stay applied.
    let failing = "*** Begin Patch\n*** Add File: first.txt\n+first\n\
                   *** Delete File: absent.txt\n*** Add File: never.txt\n+never\n*** End Patch";
    assert_eq!(
        apply_patch(sandbox, "/tmp/work", failing, gate(sandbox)).await?,
        PatchOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: "Failed to delete file /tmp/work/absent.txt: No such file or directory\n"
                .to_owned(),
        }
    );
    // The sandbox refuses to delete a directory, which fails the hunk.
    let directory = "*** Begin Patch\n*** Delete File: new\n*** End Patch";
    assert_eq!(
        apply_patch(sandbox, "/tmp/work", directory, gate(sandbox)).await?,
        PatchOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: "Failed to delete file /tmp/work/new: /tmp/work/new is a directory\n"
                .to_owned(),
        }
    );
    let listing = container
        .exec("list", "cd /tmp/work && find . -type f | sort")
        .await?;
    assert_eq!(
        listing,
        exited(
            0,
            "./first.txt\n./moved/new.txt\n./new/added.txt\n./update.py\n",
            ""
        )
    );
    Ok(())
}

/// A sandbox toolset over the real Docker driver and an in-memory registry
/// database. Its containers carry a label of their own, so every container
/// the registry created is removed when the test ends, even on failure.
struct Hosted {
    toolset: super::toolset::SandboxToolset,
    registry: Arc<super::registry::ContainerRegistry>,
    settings: crate::config::server_tools::sandbox::SandboxSettings,
    db: sea_orm::DatabaseConnection,
    label: String,
    ids: Vec<String>,
}

impl Hosted {
    async fn start() -> Result<Self, Box<dyn std::error::Error>> {
        use crate::config::server_tools::sandbox::SandboxSettings;
        use crate::continuation::{ContinuationKey, ContinuationKeySource};

        let image = std::env::var("BITROUTER_TEST_SANDBOX_IMAGE")
            .unwrap_or_else(|_| "debian:bookworm-slim".to_owned());
        let settings: SandboxSettings = serde_saphyr::from_str(
            "driver: {kind: docker, image: unused}\nnetwork: none\ncommand_timeout_secs: 20\n\
             command_timeout_max_secs: 30\n",
        )?;
        let db = crate::db::connect("sqlite::memory:").await?;
        crate::db::run_migrations(&db).await?;
        let keys = ContinuationKeySource::fixed(ContinuationKey::from_bytes([7; 32])?);
        let label = format!("bitrouter.test={}", hex::encode(rand::random::<[u8; 8]>()));
        let driver = Arc::new(DockerDriver::new(
            "docker",
            image,
            vec!["--label".to_owned(), label.clone()],
        ));
        let registry = Arc::new(super::registry::ContainerRegistry::new(
            db.clone(),
            driver,
            "docker",
            keys,
            &settings,
        ));
        Ok(Self {
            toolset: super::toolset::SandboxToolset::new(
                registry.clone(),
                &settings,
                super::audit::Audit::default(),
            ),
            registry,
            settings,
            db,
            label,
            ids: Vec::new(),
        })
    }

    /// A tool context whose plan uses a new container of `protocol`.
    fn context(
        &mut self,
        protocol: super::registry::ClientProtocol,
    ) -> Result<
        crate::gateway::pipeline::server_tools::toolset::ToolContext,
        Box<dyn std::error::Error>,
    > {
        use super::selection::{SandboxPlan, sandbox_plan_plugin_id};
        use crate::gateway::caller::CallerContext;
        use crate::gateway::pipeline::server_tools::toolset::ToolContext;

        let plan = SandboxPlan {
            protocol,
            container_id: protocol.mint_id(),
            minted: true,
        };
        self.ids.push(plan.container_id.clone());
        let metadata = std::collections::HashMap::from([(
            sandbox_plan_plugin_id().clone(),
            serde_json::to_value(plan)?,
        )]);
        Ok(ToolContext::new(
            CallerContext::new("key-1", "alice"),
            metadata,
        ))
    }

    async fn call(
        &self,
        ctx: &crate::gateway::pipeline::server_tools::toolset::ToolContext,
        id: &str,
        name: &str,
        arguments: serde_json::Value,
        native: Option<&str>,
    ) -> Result<
        crate::gateway::pipeline::server_tools::toolset::ToolExecution,
        Box<dyn std::error::Error>,
    > {
        use crate::gateway::pipeline::server_tools::classify::RouterCall;
        use crate::gateway::pipeline::server_tools::toolset::RouterToolset;

        let provider_metadata = native
            .map(|kind| {
                bitrouter_ai::types::ProviderMetadata::from([(
                    "openai".to_owned(),
                    serde_json::json!({"type": kind, "item": {"status": "completed"}}),
                )])
            })
            .unwrap_or_default();
        let call = RouterCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_string(),
            provider_metadata,
        };
        Ok(self.toolset.execute(&call, ctx).await?)
    }

    /// The registry record of the container with gateway id `id`.
    async fn record(
        &self,
        id: &str,
    ) -> Result<super::registry::entity::Model, Box<dyn std::error::Error>> {
        use sea_orm::EntityTrait;

        super::registry::entity::Entity::find_by_id(id.to_owned())
            .one(&self.db)
            .await?
            .ok_or_else(|| format!("no record for {id}").into())
    }

    /// Whether Docker reports the container behind `id` as paused.
    async fn paused(&self, id: &str) -> Result<bool, Box<dyn std::error::Error>> {
        let handle = self.record(id).await?.handle;
        let output = std::process::Command::new("docker")
            .args(["inspect", "-f", "{{.State.Paused}}", &handle])
            .output()?;
        Ok(String::from_utf8_lossy(&output.stdout).trim() == "true")
    }
}

impl Drop for Hosted {
    fn drop(&mut self) {
        let filter = format!("label={}", self.label);
        let Ok(listed) = std::process::Command::new("docker")
            .args(["ps", "-aq", "--filter", &filter])
            .output()
        else {
            return;
        };
        for handle in String::from_utf8_lossy(&listed.stdout).split_whitespace() {
            let _ = std::process::Command::new("docker")
                .args(["rm", "-f", handle])
                .output();
        }
    }
}

fn text(execution: &crate::gateway::pipeline::server_tools::toolset::ToolExecution) -> String {
    match &execution.output {
        bitrouter_ai::types::ToolResultOutput::Text { value } => value.clone(),
        other => format!("{other:?}"),
    }
}

fn json_output(
    execution: &crate::gateway::pipeline::server_tools::toolset::ToolExecution,
) -> serde_json::Value {
    match &execution.output {
        bitrouter_ai::types::ToolResultOutput::Json { value } => value.clone(),
        other => serde_json::json!(format!("{other:?}")),
    }
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn messages_calls_run_in_one_persistent_container() -> TestResult {
    use super::registry::ClientProtocol;
    use serde_json::json;

    let mut hosted = Hosted::start().await?;
    let ctx = hosted.context(ClientProtocol::Messages)?;
    let id = hosted.ids[0].clone();

    // The first call creates the container in `/`; each call suspends it
    // after.
    let first = hosted
        .call(
            &ctx,
            "toolu_1",
            "bash",
            json!({"command": "pwd; cd /tmp && export GREETING=hello"}),
            None,
        )
        .await?;
    assert_eq!(text(&first), "/\n");
    assert_eq!(hosted.record(&id).await?.state, "suspended");
    assert!(hosted.paused(&id).await?);

    // The session keeps its directory and environment across calls.
    let second = hosted
        .call(
            &ctx,
            "toolu_2",
            "bash",
            json!({"command": "pwd; echo $GREETING; echo oops >&2; false"}),
            None,
        )
        .await?;
    assert_eq!(text(&second), "/tmp\nhello\n[stderr]\noops\n[exit code 1]");
    assert_eq!(
        second.detail,
        Some(json!({"kind": "commands", "commands": [{
            "stdout": "/tmp\nhello\n",
            "stderr": "oops\n",
            "outcome": {"type": "exit", "exit_code": 1}
        }]}))
    );

    // The editor works on the same container.
    let created = hosted
        .call(
            &ctx,
            "toolu_3",
            "str_replace_based_edit_tool",
            json!({"command": "create", "path": "/tmp/notes.txt", "file_text": "alpha\nbeta\n"}),
            None,
        )
        .await?;
    assert_eq!(
        text(&created),
        "File created successfully at: /tmp/notes.txt"
    );
    let edited = hosted
        .call(
            &ctx,
            "toolu_4",
            "str_replace_based_edit_tool",
            json!({"command": "str_replace", "path": "/tmp/notes.txt", "old_str": "beta", "new_str": "BETA"}),
            None,
        )
        .await?;
    assert_eq!(
        text(&edited),
        "The file /tmp/notes.txt has been edited:\n@@ -1,2 +1,2 @@\n alpha\n-beta\n+BETA"
    );
    let viewed = hosted
        .call(
            &ctx,
            "toolu_5",
            "str_replace_based_edit_tool",
            json!({"command": "view", "path": "/tmp/notes.txt"}),
            None,
        )
        .await?;
    assert_eq!(
        text(&viewed),
        "Here's the result of running `cat -n` on /tmp/notes.txt:\n     1\talpha\n     2\tBETA\n     3\t"
    );

    // The session survived the edits and the suspends between calls.
    let kept = hosted
        .call(
            &ctx,
            "toolu_6",
            "bash",
            json!({"command": "echo $GREETING"}),
            None,
        )
        .await?;
    assert_eq!(text(&kept), "hello\n");

    // A restart replaces the session.
    let restarted = hosted
        .call(&ctx, "toolu_7", "bash", json!({"restart": true}), None)
        .await?;
    assert_eq!(text(&restarted), "[session restarted]");
    let fresh = hosted
        .call(
            &ctx,
            "toolu_8",
            "bash",
            json!({"command": "echo ${GREETING:-unset}"}),
            None,
        )
        .await?;
    assert_eq!(text(&fresh), "unset\n");
    assert_eq!(hosted.record(&id).await?.state, "suspended");
    assert!(hosted.paused(&id).await?);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn responses_calls_run_native_shell_and_patches_in_mnt_data() -> TestResult {
    use super::registry::ClientProtocol;
    use serde_json::json;

    let mut hosted = Hosted::start().await?;
    let ctx = hosted.context(ClientProtocol::Responses)?;
    let id = hosted.ids[0].clone();

    // Two commands run concurrently: the quick one does not wait for the
    // one that times out.
    let started = Instant::now();
    let shell = hosted
        .call(
            &ctx,
            "call_shell",
            "shell",
            json!({
                "commands": ["pwd; echo one", "echo before; sleep 308; echo after"],
                "timeout_ms": 1000,
                "max_output_length": null
            }),
            Some("shell_call"),
        )
        .await?;
    assert!(started.elapsed() < Duration::from_secs(15));
    assert_eq!(
        json_output(&shell),
        json!([
            {"stdout": "/mnt/data\none\n", "stderr": "", "outcome": {"type": "exit", "exit_code": 0}},
            {"stdout": "before\n", "stderr": "", "outcome": {"type": "timeout"}}
        ])
    );
    assert_eq!(
        shell.provider_metadata["openai"],
        json!({"type": "shell_call_output", "item": {"status": "completed"}})
    );
    assert_eq!(hosted.record(&id).await?.state, "suspended");
    assert!(hosted.paused(&id).await?);

    // A native patch creates a file, then updates it.
    let create = hosted
        .call(
            &ctx,
            "call_create",
            "apply_patch",
            json!({"operation": {"type": "create_file", "path": "notes.txt", "diff": "+alpha\n+beta\n"}}),
            Some("apply_patch_call"),
        )
        .await?;
    assert_eq!(
        json_output(&create),
        json!({"status": "completed", "output": "Success. Updated the following files:\nA notes.txt\n"})
    );
    assert_eq!(
        create.provider_metadata["openai"]["type"],
        "apply_patch_call_output"
    );
    let update = hosted
        .call(
            &ctx,
            "call_update",
            "apply_patch",
            json!({"operation": {"type": "update_file", "path": "notes.txt", "diff": "@@\n alpha\n-beta\n+BETA\n"}}),
            Some("apply_patch_call"),
        )
        .await?;
    assert_eq!(json_output(&update)["status"], "completed");
    let missing = hosted
        .call(
            &ctx,
            "call_missing",
            "apply_patch",
            json!({"operation": {"type": "update_file", "path": "absent.txt", "diff": "@@\n-x\n+y\n"}}),
            Some("apply_patch_call"),
        )
        .await?;
    assert_eq!(json_output(&missing)["status"], "failed");

    // The function form takes a whole V4A patch.
    let function = hosted
        .call(
            &ctx,
            "call_function",
            "apply_patch",
            json!({"input": "*** Begin Patch\n*** Add File: extra.txt\n+extra\n*** End Patch"}),
            None,
        )
        .await?;
    assert_eq!(
        text(&function),
        "Success. Updated the following files:\nA extra.txt\n"
    );

    let listing = hosted
        .call(
            &ctx,
            "call_cat",
            "shell",
            json!({"commands": ["cat notes.txt extra.txt"], "timeout_ms": null, "max_output_length": null}),
            Some("shell_call"),
        )
        .await?;
    assert_eq!(json_output(&listing)[0]["stdout"], "alpha\nBETA\nextra\n");
    assert_eq!(hosted.record(&id).await?.state, "suspended");
    assert!(hosted.paused(&id).await?);
    Ok(())
}

/// Records the prompt of every upstream turn, then answers from a script.
struct RecordingUpstream {
    script: crate::gateway::pipeline::executor::MockExecutor,
    prompts: std::sync::Mutex<Vec<bitrouter_ai::types::Prompt>>,
}

impl RecordingUpstream {
    fn record(&self, prompt: &bitrouter_ai::types::Prompt) {
        self.prompts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(prompt.clone());
    }

    fn prompts(&self) -> Vec<bitrouter_ai::types::Prompt> {
        self.prompts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

#[async_trait::async_trait]
impl crate::gateway::pipeline::executor::Executor for RecordingUpstream {
    async fn execute(
        &self,
        target: &crate::gateway::pipeline::types::RoutingTarget,
        prompt: &bitrouter_ai::types::Prompt,
        ctx: &crate::gateway::pipeline::context::PipelineContext,
    ) -> crate::gateway::error::Result<crate::gateway::pipeline::types::ExecutionResult> {
        self.record(prompt);
        self.script.execute(target, prompt, ctx).await
    }

    async fn execute_stream(
        &self,
        target: &crate::gateway::pipeline::types::RoutingTarget,
        prompt: &bitrouter_ai::types::Prompt,
        ctx: &crate::gateway::pipeline::context::PipelineContext,
    ) -> crate::gateway::error::Result<crate::gateway::pipeline::executor::StreamPartStream> {
        self.record(prompt);
        self.script.execute_stream(target, prompt, ctx).await
    }
}

/// A Claude model with the native `bash` and editor tools.
fn claude_target() -> crate::gateway::pipeline::types::RoutingTarget {
    use bitrouter_ai::types::{ApiProtocol, MessagesCompatibility, ModelCompatibility};

    crate::gateway::pipeline::types::RoutingTarget {
        executions: None,
        registry: None,
        provider_name: "anthropic".to_owned(),
        service_id: "claude-haiku-5-5".to_owned(),
        api_base: "https://example.invalid".to_owned(),
        api_key: "k".to_owned(),
        api_protocol: ApiProtocol::Messages,
        compatibility: ModelCompatibility {
            messages: MessagesCompatibility {
                client_bash_editor: true,
                ..Default::default()
            },
            ..Default::default()
        },
        chat_token_limit_field: None,
        chat_supports_store: None,
        chat_supports_stream_options: None,
        chat_google_extensions: false,
        reasoning_effort: None,
        model_constraints: Default::default(),
        account_label: None,
        api_key_override: None,
        api_base_override: None,
        auth_scheme: Default::default(),
        headers: Vec::new(),
    }
}

/// A pipeline request from a client of `protocol`, as the HTTP server stamps
/// it.
fn client_request(
    protocol: bitrouter_ai::types::ApiProtocol,
    caller: crate::gateway::caller::CallerContext,
    prompt: bitrouter_ai::types::Prompt,
) -> crate::gateway::pipeline::types::PipelineRequest {
    let mut request =
        crate::gateway::pipeline::types::PipelineRequest::new("test-model", caller, prompt);
    request.inbound_protocol = Some(protocol);
    request
}

/// A GPT model with the native `shell` and `apply_patch` tools.
fn gpt_target() -> crate::gateway::pipeline::types::RoutingTarget {
    use bitrouter_ai::types::{ApiProtocol, ModelCompatibility, ResponsesCompatibility};

    let mut target = claude_target();
    target.provider_name = "openai".to_owned();
    target.service_id = "gpt-5.4-mini".to_owned();
    target.api_protocol = ApiProtocol::Responses;
    target.compatibility = ModelCompatibility {
        responses: ResponsesCompatibility {
            client_shell: true,
            ..Default::default()
        },
        ..Default::default()
    };
    target
}

/// A pipeline that emulates hosted sandbox tools in the containers of
/// `hosted`, with `target` as its only model, answering from `script`. The
/// recording upstream keeps the prompt of each turn.
fn emulating(
    hosted: &Hosted,
    target: crate::gateway::pipeline::types::RoutingTarget,
    script: Vec<crate::gateway::pipeline::executor::MockResponse>,
) -> Result<
    (
        Arc<crate::gateway::pipeline::execution::Pipeline>,
        Arc<RecordingUpstream>,
    ),
    Box<dyn std::error::Error>,
> {
    use crate::gateway::pipeline::builder::PipelineBuilder;
    use crate::gateway::pipeline::executor::MockExecutor;
    use crate::gateway::pipeline::routing::StaticRoutingTable;
    use crate::gateway::pipeline::server_tools::approval::AllowAll;
    use crate::gateway::pipeline::server_tools::config::ServerToolLoopConfig;
    use crate::gateway::pipeline::server_tools::loop_controller::ServerToolLoop;
    use crate::gateway::pipeline::server_tools::toolset::ToolsetRegistry;

    let upstream = Arc::new(RecordingUpstream {
        script: MockExecutor::new(script),
        prompts: std::sync::Mutex::new(Vec::new()),
    });
    let routes = Arc::new(StaticRoutingTable::new());
    routes.insert("test-model", vec![target]);
    let mut builder = PipelineBuilder::new();
    builder
        .routing_table(routes)
        .executor(upstream.clone())
        .pre_resolution_hook(super::selection::SandboxSelectionHook::new(
            &hosted.settings,
            hosted.registry.clone(),
        ))
        .server_tool_loop(Arc::new(ServerToolLoop::new(
            ToolsetRegistry::new(vec![Arc::new(super::toolset::SandboxToolset::new(
                hosted.registry.clone(),
                &hosted.settings,
                super::audit::Audit::default(),
            ))]),
            ServerToolLoopConfig::default(),
            Arc::new(AllowAll),
        )));
    Ok((Arc::new(builder.build()?), upstream))
}

/// A Messages client declares `code_execution` through the real pipeline,
/// over a scripted Claude upstream with the native `bash` tool. The client
/// sees the hosted blocks and its container; replaying that response reaches
/// the upstream as its own `tool_use` and `tool_result`; a stream carries the
/// same blocks and the container in its terminal delta.
#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn a_messages_client_sees_hosted_blocks_and_replays_them_unchanged() -> TestResult {
    use crate::gateway::caller::CallerContext;
    use crate::gateway::pipeline::builder::PipelineBuilder;
    use crate::gateway::pipeline::executor::{MockExecutor, MockResponse};
    use crate::gateway::pipeline::routing::StaticRoutingTable;
    use crate::gateway::pipeline::server_tools::approval::AllowAll;
    use crate::gateway::pipeline::server_tools::config::ServerToolLoopConfig;
    use crate::gateway::pipeline::server_tools::loop_controller::ServerToolLoop;
    use crate::gateway::pipeline::server_tools::toolset::ToolsetRegistry;
    use bitrouter_ai::conversion::protocol::messages::MessagesAdapter;
    use bitrouter_ai::conversion::protocol::{InboundAdapter, OutboundAdapter};
    use bitrouter_ai::conversion::stream::SseFrame;
    use bitrouter_ai::types::{
        ApiProtocol, FinishReason, ProviderMetadata, StreamPart, ToolCallBoundary, Usage,
    };
    use futures::StreamExt;
    use serde_json::{Value, json};

    let hosted = Hosted::start().await?;
    let upstream_turn = |content: Value, stop_reason: &str| {
        MessagesAdapter.parse_response(json!({
            "id": "msg_up",
            "type": "message",
            "role": "assistant",
            "model": "claude-haiku-5-5",
            "content": content,
            "stop_reason": stop_reason,
            "usage": {"input_tokens": 10, "output_tokens": 5}
        }))
    };
    let direct = ProviderMetadata::from([(
        "anthropic".to_owned(),
        json!({"blockExtra": {"caller": {"type": "direct"}}}),
    )]);
    let usage = || StreamPart::Usage {
        usage: Usage {
            prompt_tokens: 10,
            completion_tokens: 5,
            ..Default::default()
        },
    };
    let script = vec![
        MockResponse::Generate(upstream_turn(
            json!([
                {"type": "text", "text": "Running it."},
                {
                    "type": "tool_use",
                    "id": "toolu_01A",
                    "name": "bash",
                    "input": {"command": "echo hi; echo oops >&2"},
                    "caller": {"type": "direct"}
                }
            ]),
            "tool_use",
        )?),
        MockResponse::Generate(upstream_turn(
            json!([{"type": "text", "text": "done"}]),
            "end_turn",
        )?),
        MockResponse::Generate(upstream_turn(
            json!([{"type": "text", "text": "bye"}]),
            "end_turn",
        )?),
        MockResponse::Stream(vec![
            StreamPart::ToolCallDelta {
                id: "toolu_02B".to_owned(),
                name: Some("bash".to_owned()),
                arguments: "{\"command\":\"echo again\"}".to_owned(),
                provider_metadata: direct,
            },
            StreamPart::ToolCallEnd {
                id: "toolu_02B".to_owned(),
                boundary: ToolCallBoundary::MessagesBlock { complete: true },
            },
            usage(),
            StreamPart::Finish {
                reason: FinishReason::ToolCalls,
            },
        ]),
        MockResponse::Stream(vec![
            StreamPart::TextDelta {
                text: "ok".to_owned(),
            },
            usage(),
            StreamPart::Finish {
                reason: FinishReason::Stop,
            },
        ]),
    ];
    let upstream = Arc::new(RecordingUpstream {
        script: MockExecutor::new(script),
        prompts: std::sync::Mutex::new(Vec::new()),
    });
    let routes = Arc::new(StaticRoutingTable::new());
    routes.insert("test-model", vec![claude_target()]);
    let mut builder = PipelineBuilder::new();
    builder
        .routing_table(routes)
        .executor(upstream.clone())
        .pre_resolution_hook(super::selection::SandboxSelectionHook::new(
            &hosted.settings,
            hosted.registry.clone(),
        ))
        .server_tool_loop(Arc::new(ServerToolLoop::new(
            ToolsetRegistry::new(vec![Arc::new(super::toolset::SandboxToolset::new(
                hosted.registry.clone(),
                &hosted.settings,
                super::audit::Audit::default(),
            ))]),
            ServerToolLoopConfig::default(),
            Arc::new(AllowAll),
        )));
    let pipeline = Arc::new(builder.build()?);
    let alice = CallerContext::new("key-1", "alice");
    let tools = json!([{"type": "code_execution_20260120", "name": "code_execution"}]);

    // The first request: the upstream calls `bash`, then answers.
    let first = MessagesAdapter.parse_request(json!({
        "model": "test-model",
        "max_tokens": 1024,
        "tools": tools,
        "messages": [{"role": "user", "content": "Run it."}]
    }))?;
    let response = pipeline
        .execute(client_request(
            ApiProtocol::Messages,
            alice.clone(),
            first.clone(),
        ))
        .await?;
    let generation = response
        .result
        .generation()
        .ok_or("the response is not a generation")?;
    let client = MessagesAdapter.render_response(generation, &first, "msg_1")?;
    let content = client["content"].as_array().ok_or("no content")?;
    let [said, call, result, answered] = content.as_slice() else {
        return Err(format!("unexpected content {content:?}").into());
    };
    assert_eq!(said, &json!({"type": "text", "text": "Running it."}));
    assert_eq!(answered, &json!({"type": "text", "text": "done"}));
    let id = call["id"].as_str().ok_or("no call id")?;
    assert!(id.starts_with("srvtoolu_br1_"), "{id}");
    assert_eq!(
        call,
        &json!({
            "type": "server_tool_use",
            "id": id,
            "name": "bash_code_execution",
            "input": {"command": "echo hi; echo oops >&2"},
            "caller": {"type": "direct"}
        })
    );
    assert_eq!(
        result,
        &json!({
            "type": "bash_code_execution_tool_result",
            "tool_use_id": id,
            "content": {
                "type": "bash_code_execution_result",
                "stdout": "hi\n",
                "stderr": "oops\n",
                "return_code": 0,
                "content": []
            }
        })
    );
    let container = client["container"]["id"].as_str().ok_or("no container")?;
    assert!(container.starts_with("container_br"), "{container}");
    let expires_at = client["container"]["expires_at"]
        .as_str()
        .ok_or("no expiry")?;
    chrono::DateTime::parse_from_rfc3339(expires_at)?;
    assert_eq!(hosted.record(container).await?.state, "suspended");

    // The client replays the response with its container.
    let second = MessagesAdapter.parse_request(json!({
        "model": "test-model",
        "max_tokens": 1024,
        "tools": tools,
        "container": container,
        "messages": [
            {"role": "user", "content": "Run it."},
            {"role": "assistant", "content": content},
            {"role": "user", "content": "Thanks."}
        ]
    }))?;
    let reply = pipeline
        .execute(client_request(ApiProtocol::Messages, alice.clone(), second))
        .await?;
    assert!(reply.result.generation().is_some());
    let prompts = upstream.prompts();
    let [_, looped, replayed] = prompts.as_slice() else {
        return Err(format!("expected three upstream turns, got {}", prompts.len()).into());
    };
    // The replay reaches the upstream exactly as the loop fed it back.
    assert_eq!(replayed.messages.get(..3), looped.messages.get(..3));
    let wire = |prompt| -> Result<Value, Box<dyn std::error::Error>> {
        let body = MessagesAdapter.render_request(prompt)?;
        Ok(json!(body["messages"].as_array().map(|messages| {
            messages.iter().take(3).cloned().collect::<Vec<_>>()
        })))
    };
    let looped_wire = wire(looped)?;
    assert_eq!(wire(replayed)?, looped_wire);
    assert_eq!(
        looped_wire[1]["content"][1],
        json!({
            "type": "tool_use",
            "id": "toolu_01A",
            "name": "bash",
            "input": {"command": "echo hi; echo oops >&2"},
            "caller": {"type": "direct"}
        })
    );
    assert_eq!(looped_wire[2]["content"][0]["tool_use_id"], "toolu_01A");

    // A stream on the same container carries whole blocks and the
    // container in its terminal delta.
    let mut streamed = MessagesAdapter.parse_request(json!({
        "model": "test-model",
        "max_tokens": 1024,
        "stream": true,
        "tools": tools,
        "container": container,
        "messages": [{"role": "user", "content": "Run it again."}]
    }))?;
    streamed.stream = true;
    let mut stream = pipeline
        .execute_stream(client_request(ApiProtocol::Messages, alice, streamed))
        .await?;
    let mut encoder = MessagesAdapter.stream_encoder("msg_2", "test-model");
    let mut frames = Vec::new();
    while let Some(part) = stream.next().await {
        frames.extend(encoder.encode(&part?)?);
    }
    frames.extend(encoder.finish()?);
    let events: Vec<Value> = frames
        .iter()
        .filter_map(|frame| match frame {
            SseFrame::Event { data, .. } => serde_json::from_str(data).ok(),
            SseFrame::Comment(_) => None,
        })
        .collect();
    let blocks: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "content_block_start")
        .map(|event| &event["content_block"])
        .collect();
    let [call, result, ..] = blocks.as_slice() else {
        return Err(format!("unexpected blocks {blocks:?}").into());
    };
    assert_eq!(call["name"], "bash_code_execution");
    assert_eq!(result["tool_use_id"], call["id"]);
    assert_eq!(result["content"]["stdout"], "again\n");
    let terminal = events
        .iter()
        .find(|event| event["type"] == "message_delta")
        .ok_or("no message_delta")?;
    assert_eq!(terminal["delta"]["container"]["id"], container);
    Ok(())
}

/// The `data` of every event frame, parsed.
fn sse_events(frames: &[bitrouter_ai::conversion::stream::SseFrame]) -> Vec<serde_json::Value> {
    use bitrouter_ai::conversion::stream::SseFrame;

    frames
        .iter()
        .filter_map(|frame| match frame {
            SseFrame::Event { data, .. } => serde_json::from_str(data).ok(),
            SseFrame::Comment(_) => None,
        })
        .collect()
}

/// A Responses client declares a container `shell` through the real
/// pipeline, over a scripted GPT upstream with the native `shell` and
/// `apply_patch` tools. The client sees one hosted `shell_call` and one
/// completed `shell_call_output` for each upstream call, each naming its
/// container; replaying the response reaches the upstream as its own native
/// items; a stream carries the same whole items and none is in progress.
#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn a_responses_client_sees_hosted_shell_items_and_replays_them_unchanged() -> TestResult {
    use crate::gateway::caller::CallerContext;
    use crate::gateway::pipeline::executor::MockResponse;
    use bitrouter_ai::conversion::protocol::responses::ResponsesAdapter;
    use bitrouter_ai::conversion::protocol::{InboundAdapter, OutboundAdapter, SseEvent};
    use bitrouter_ai::types::{ApiProtocol, FinishReason, StreamPart, Usage};
    use futures::StreamExt;
    use serde_json::{Value, json};

    let hosted = Hosted::start().await?;
    let usage = json!({"input_tokens": 10, "output_tokens": 5, "total_tokens": 15});
    let upstream_turn = |output: Value| {
        ResponsesAdapter.parse_response(json!({
            "id": "resp_up",
            "status": "completed",
            "output": output,
            "usage": usage
        }))
    };
    let message = |text: &str| {
        json!({
            "type": "message",
            "id": "msg_up",
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": text, "annotations": []}]
        })
    };
    let shell_call = json!({
        "type": "shell_call",
        "id": "sh_up1",
        "call_id": "call_sh1",
        "status": "completed",
        "action": {
            "commands": ["pwd; echo hi", "echo oops >&2; exit 3"],
            "timeout_ms": null,
            "max_output_length": 4096
        }
    });
    let patch_call = json!({
        "type": "apply_patch_call",
        "id": "apc_up1",
        "call_id": "call_ap1",
        "status": "completed",
        "operation": {"type": "create_file", "path": "notes.txt", "diff": "+alpha\n"}
    });
    // The streamed turn calls `shell` once more, as OpenAI streams a local
    // `shell_call`.
    let streamed_call = |status: &str| {
        json!({
            "type": "shell_call",
            "id": "sh_up2",
            "call_id": "call_sh2",
            "status": status,
            "action": {"commands": ["cat notes.txt"], "timeout_ms": null, "max_output_length": null}
        })
    };
    let mut decoder = ResponsesAdapter.stream_decoder();
    let mut tool_turn = Vec::new();
    for event in [
        json!({"type": "response.created", "response": {"id": "resp_up2", "status": "in_progress"}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": streamed_call("in_progress")}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": streamed_call("completed")}),
        json!({"type": "response.completed", "response": {
            "id": "resp_up2", "status": "completed", "output": [streamed_call("completed")], "usage": usage
        }}),
    ] {
        tool_turn.extend(decoder.decode(&SseEvent {
            event: event["type"].as_str().map(str::to_owned),
            data: event.to_string(),
        })?);
    }
    tool_turn.extend(decoder.finish()?);
    let script = vec![
        MockResponse::Generate(upstream_turn(json!([shell_call, patch_call]))?),
        MockResponse::Generate(upstream_turn(json!([message("done")]))?),
        MockResponse::Generate(upstream_turn(json!([message("bye")]))?),
        MockResponse::Stream(tool_turn),
        MockResponse::Stream(vec![
            StreamPart::TextDelta {
                text: "ok".to_owned(),
            },
            StreamPart::Usage {
                usage: Usage {
                    prompt_tokens: 10,
                    completion_tokens: 5,
                    ..Default::default()
                },
            },
            StreamPart::Finish {
                reason: FinishReason::Stop,
            },
        ]),
    ];
    let (pipeline, upstream) = emulating(&hosted, gpt_target(), script)?;
    let alice = CallerContext::new("key-1", "alice");

    // The first request: the upstream calls `shell` and `apply_patch` in one
    // turn, then answers.
    let first = ResponsesAdapter.parse_request(json!({
        "model": "test-model",
        "tools": [{"type": "shell", "environment": {"type": "container_auto"}}],
        "input": [{"role": "user", "content": "Run it."}]
    }))?;
    let response = pipeline
        .execute(client_request(
            ApiProtocol::Responses,
            alice.clone(),
            first.clone(),
        ))
        .await?;
    let generation = response
        .result
        .generation()
        .ok_or("the response is not a generation")?;
    let client = ResponsesAdapter.render_response(generation, &first, "gateway")?;
    assert_eq!(client["status"], "completed");
    let output = client["output"].as_array().ok_or("no output")?;
    let [shell, patch, shell_output, patch_output, answered] = output.as_slice() else {
        return Err(format!("unexpected output {output:?}").into());
    };
    let container = shell["environment"]["container_id"]
        .as_str()
        .ok_or("no container")?;
    assert!(container.starts_with("cntr_br"), "{container}");
    assert_eq!(hosted.record(container).await?.state, "suspended");
    let environment = json!({"type": "container_reference", "container_id": container});
    let (shell_id, patch_id) = (
        shell["call_id"].as_str().ok_or("no call id")?,
        patch["call_id"].as_str().ok_or("no call id")?,
    );
    assert!(shell_id.starts_with("call_br1_") && patch_id.starts_with("call_br1_"));
    assert_eq!(
        shell,
        &json!({
            "id": shell["id"],
            "status": "completed",
            "environment": environment,
            "type": "shell_call",
            "call_id": shell_id,
            "action": {
                "commands": ["pwd; echo hi", "echo oops >&2; exit 3"],
                "timeout_ms": null,
                "max_output_length": 4096
            }
        })
    );
    assert_eq!(
        patch,
        &json!({
            "id": patch["id"],
            "status": "completed",
            "environment": environment,
            "type": "shell_call",
            "call_id": patch_id,
            "action": {
                "commands": ["apply_patch <<'EOF'\n*** Begin Patch\n*** Add File: notes.txt\n+alpha\n*** End Patch\nEOF"],
                "timeout_ms": null,
                "max_output_length": null
            }
        })
    );
    assert_eq!(
        shell_output,
        &json!({
            "id": shell_output["id"],
            "status": "completed",
            "max_output_length": 4096,
            "type": "shell_call_output",
            "call_id": shell_id,
            "output": [
                {"stdout": "/mnt/data\nhi\n", "stderr": "", "outcome": {"type": "exit", "exit_code": 0}},
                {"stdout": "", "stderr": "oops\n", "outcome": {"type": "exit", "exit_code": 3}}
            ]
        })
    );
    assert_eq!(
        patch_output,
        &json!({
            "id": patch_output["id"],
            "status": "completed",
            "type": "shell_call_output",
            "call_id": patch_id,
            "output": [{
                "stdout": "Success. Updated the following files:\nA notes.txt\n",
                "stderr": "",
                "outcome": {"type": "exit", "exit_code": 0}
            }]
        })
    );
    let ids: Vec<&str> = output
        .iter()
        .filter_map(|item| item["id"].as_str())
        .collect();
    let marked = |prefix: &str, id: &str| {
        id.strip_prefix(prefix)
            .is_some_and(|digest| digest.len() == 32)
    };
    assert!(
        ids.get(..2)
            .is_some_and(|calls| calls.iter().all(|id| marked("sh_br", id)))
    );
    assert!(
        ids.get(2..4)
            .is_some_and(|outputs| outputs.iter().all(|id| marked("sho_br", id)))
    );
    assert_eq!(
        ids.iter().collect::<std::collections::HashSet<_>>().len(),
        ids.len()
    );
    assert_eq!(answered["type"], "message");
    assert!(output.iter().all(|item| item["status"] != "in_progress"));

    // The client replays the output with a reference to its container.
    let reference = json!([{"type": "shell", "environment": environment}]);
    let mut input = vec![json!({"role": "user", "content": "Run it."})];
    input.extend(output.iter().cloned());
    input.push(json!({"role": "user", "content": "Thanks."}));
    let second = ResponsesAdapter.parse_request(json!({
        "model": "test-model",
        "tools": reference,
        "input": input
    }))?;
    let reply = pipeline
        .execute(client_request(
            ApiProtocol::Responses,
            alice.clone(),
            second,
        ))
        .await?;
    assert!(reply.result.generation().is_some());
    let prompts = upstream.prompts();
    let [_, looped, replayed] = prompts.as_slice() else {
        return Err(format!("expected three upstream turns, got {}", prompts.len()).into());
    };
    // The replay reaches the upstream exactly as the loop fed it back.
    let wire = |prompt| -> Result<Vec<Value>, Box<dyn std::error::Error>> {
        let body = ResponsesAdapter.render_request(prompt)?;
        Ok(body["input"]
            .as_array()
            .map(|items| items.iter().take(5).cloned().collect())
            .unwrap_or_default())
    };
    let looped_wire = wire(looped)?;
    assert_eq!(wire(replayed)?, looped_wire);
    assert_eq!(
        looped_wire.get(1..),
        Some(
            &[
                json!({
                    "status": "completed",
                    "type": "shell_call",
                    "call_id": "call_sh1",
                    "action": {
                        "commands": ["pwd; echo hi", "echo oops >&2; exit 3"],
                        "timeout_ms": null,
                        "max_output_length": 4096
                    }
                }),
                json!({
                    "status": "completed",
                    "type": "apply_patch_call",
                    "call_id": "call_ap1",
                    "operation": {"type": "create_file", "path": "notes.txt", "diff": "+alpha\n"}
                }),
                json!({
                    "status": "completed",
                    "max_output_length": 4096,
                    "type": "shell_call_output",
                    "call_id": "call_sh1",
                    "output": [
                        {"stdout": "/mnt/data\nhi\n", "stderr": "", "outcome": {"type": "exit", "exit_code": 0}},
                        {"stdout": "", "stderr": "oops\n", "outcome": {"type": "exit", "exit_code": 3}}
                    ]
                }),
                json!({
                    "type": "apply_patch_call_output",
                    "call_id": "call_ap1",
                    "status": "completed",
                    "output": "Success. Updated the following files:\nA notes.txt\n"
                }),
            ][..]
        ),
        "{looped_wire:?}"
    );

    // A stream on the same container carries whole, completed items.
    let mut streamed = ResponsesAdapter.parse_request(json!({
        "model": "test-model",
        "stream": true,
        "tools": reference,
        "input": "Show it."
    }))?;
    streamed.stream = true;
    let mut stream = pipeline
        .execute_stream(client_request(ApiProtocol::Responses, alice, streamed))
        .await?;
    let mut encoder = ResponsesAdapter.stream_encoder("gateway", "test-model");
    let mut frames = Vec::new();
    while let Some(part) = stream.next().await {
        frames.extend(encoder.encode(&part?)?);
    }
    frames.extend(encoder.finish()?);
    let events = sse_events(&frames);
    let done: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "response.output_item.done")
        .map(|event| &event["item"])
        .collect();
    let [call, call_output, ..] = done.as_slice() else {
        return Err(format!("unexpected items {done:?}").into());
    };
    assert_eq!(call["type"], "shell_call");
    assert_eq!(call["status"], "completed");
    assert_eq!(call["environment"], environment);
    assert_eq!(call["action"]["commands"], json!(["cat notes.txt"]));
    assert_eq!(call_output["type"], "shell_call_output");
    assert_eq!(call_output["call_id"], call["call_id"]);
    assert_eq!(call_output["status"], "completed");
    assert_eq!(
        call_output["output"],
        json!([{"stdout": "alpha\n", "stderr": "", "outcome": {"type": "exit", "exit_code": 0}}])
    );
    let terminal = events
        .iter()
        .find(|event| event["type"] == "response.completed")
        .ok_or("no response.completed")?;
    let terminal_output = terminal["response"]["output"]
        .as_array()
        .ok_or("no terminal output")?;
    assert_eq!(
        terminal_output.get(..2),
        Some(&[(*call).clone(), (*call_output).clone()][..])
    );
    assert!(
        terminal_output
            .iter()
            .chain(done.iter().copied())
            .all(|item| item["status"] != "in_progress"),
        "{terminal_output:?}"
    );
    Ok(())
}

/// A Responses client over a scripted Claude upstream with the native `bash`
/// tool. The client sees the `bash` command as a hosted `shell_call`; the
/// text before it, the call and the output arrive as separate items, and the
/// replay joins them back into the upstream's own assistant turn and tool
/// result.
#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn a_responses_client_replays_claude_bash_calls_as_the_upstream_turn() -> TestResult {
    use crate::gateway::caller::CallerContext;
    use crate::gateway::pipeline::executor::MockResponse;
    use bitrouter_ai::conversion::protocol::messages::MessagesAdapter;
    use bitrouter_ai::conversion::protocol::responses::ResponsesAdapter;
    use bitrouter_ai::conversion::protocol::{InboundAdapter, OutboundAdapter};
    use bitrouter_ai::types::ApiProtocol;
    use serde_json::{Value, json};

    let hosted = Hosted::start().await?;
    let upstream_turn = |content: Value, stop_reason: &str| {
        MessagesAdapter.parse_response(json!({
            "id": "msg_up",
            "type": "message",
            "role": "assistant",
            "model": "claude-haiku-5-5",
            "content": content,
            "stop_reason": stop_reason,
            "usage": {"input_tokens": 10, "output_tokens": 5}
        }))
    };
    let script = vec![
        MockResponse::Generate(upstream_turn(
            json!([
                {"type": "text", "text": "Running it."},
                {
                    "type": "tool_use",
                    "id": "toolu_01A",
                    "name": "bash",
                    "input": {"command": "pwd; echo hi; echo oops >&2"},
                    "caller": {"type": "direct"}
                }
            ]),
            "tool_use",
        )?),
        MockResponse::Generate(upstream_turn(
            json!([{"type": "text", "text": "done"}]),
            "end_turn",
        )?),
        MockResponse::Generate(upstream_turn(
            json!([{"type": "text", "text": "bye"}]),
            "end_turn",
        )?),
    ];
    let (pipeline, upstream) = emulating(&hosted, claude_target(), script)?;
    let alice = CallerContext::new("key-1", "alice");
    let first = ResponsesAdapter.parse_request(json!({
        "model": "test-model",
        "tools": [{"type": "shell", "environment": {"type": "container_auto"}}],
        "input": [{"role": "user", "content": "Run it."}]
    }))?;
    let response = pipeline
        .execute(client_request(
            ApiProtocol::Responses,
            alice.clone(),
            first.clone(),
        ))
        .await?;
    let generation = response
        .result
        .generation()
        .ok_or("the response is not a generation")?;
    let client = ResponsesAdapter.render_response(generation, &first, "gateway")?;
    let output = client["output"].as_array().ok_or("no output")?;
    let [said, call, result, answered] = output.as_slice() else {
        return Err(format!("unexpected output {output:?}").into());
    };
    assert_eq!(said["content"][0]["text"], "Running it.");
    assert_eq!(answered["content"][0]["text"], "done");
    let container = call["environment"]["container_id"]
        .as_str()
        .ok_or("no container")?;
    let call_id = call["call_id"].as_str().ok_or("no call id")?;
    assert!(call_id.starts_with("call_br1_"), "{call_id}");
    // The session starts in `/mnt/data`, the working directory of a
    // Responses container, whatever the upstream dialect.
    assert_eq!(
        call["action"],
        json!({"commands": ["pwd; echo hi; echo oops >&2"], "timeout_ms": null, "max_output_length": null})
    );
    assert_eq!(
        result,
        &json!({
            "id": result["id"],
            "status": "completed",
            "type": "shell_call_output",
            "call_id": call_id,
            "output": [{
                "stdout": "/mnt/data\nhi\n",
                "stderr": "oops\n",
                "outcome": {"type": "exit", "exit_code": 0}
            }]
        })
    );

    let mut input = vec![json!({"role": "user", "content": "Run it."})];
    input.extend(output.iter().cloned());
    input.push(json!({"role": "user", "content": "Thanks."}));
    let second = ResponsesAdapter.parse_request(json!({
        "model": "test-model",
        "tools": [{"type": "shell", "environment": {"type": "container_reference", "container_id": container}}],
        "input": input
    }))?;
    let reply = pipeline
        .execute(client_request(ApiProtocol::Responses, alice, second))
        .await?;
    assert!(reply.result.generation().is_some());
    let prompts = upstream.prompts();
    let [_, looped, replayed] = prompts.as_slice() else {
        return Err(format!("expected three upstream turns, got {}", prompts.len()).into());
    };
    let wire = |prompt| -> Result<Value, Box<dyn std::error::Error>> {
        let body = MessagesAdapter.render_request(prompt)?;
        Ok(json!(body["messages"].as_array().map(|messages| {
            messages.iter().take(3).cloned().collect::<Vec<_>>()
        })))
    };
    let looped_wire = wire(looped)?;
    assert_eq!(wire(replayed)?, looped_wire);
    assert_eq!(
        looped_wire[1]["content"],
        json!([
            {"type": "text", "text": "Running it."},
            {
                "type": "tool_use",
                "id": "toolu_01A",
                "name": "bash",
                "input": {"command": "pwd; echo hi; echo oops >&2"},
                "caller": {"type": "direct"}
            }
        ])
    );
    assert_eq!(looped_wire[2]["content"][0]["tool_use_id"], "toolu_01A");
    Ok(())
}

/// Wait up to `limit` for `check` to hold.
async fn eventually<F, Fut>(
    limit: Duration,
    mut check: F,
) -> Result<bool, Box<dyn std::error::Error>>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool, Box<dyn std::error::Error>>>,
{
    let started = Instant::now();
    while started.elapsed() < limit {
        if check().await? {
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(false)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a Docker daemon"]
async fn an_abandoned_command_does_not_outlive_its_call() -> TestResult {
    use super::registry::ClientProtocol;
    use serde_json::json;

    let mut hosted = Hosted::start().await?;
    let ctx = hosted.context(ClientProtocol::Messages)?;
    let id = hosted.ids[0].clone();
    hosted
        .call(&ctx, "warm", "bash", json!({"command": "true"}), None)
        .await?;
    for (name, arguments, command_line) in [
        ("bash", json!({"command": "exec sleep 4321"}), "sleep 4321"),
        (
            "shell",
            json!({"commands": ["exec sleep 4322"], "timeout_ms": null, "max_output_length": null}),
            "sleep 4322",
        ),
    ] {
        // The client disconnects while the command runs.
        let abandoned = tokio::time::timeout(
            Duration::from_secs(2),
            hosted.call(&ctx, &format!("call_{name}"), name, arguments, None),
        )
        .await
        .is_err();
        assert!(abandoned, "{name} finished");
        assert!(
            eventually(Duration::from_secs(15), || hosted.paused(&id)).await?,
            "{name}: the container was not suspended"
        );
        let probe = format!(
            "for p in /proc/[0-9]*; do tr '\\0' ' ' <\"$p/cmdline\" 2>/dev/null; echo; done | grep -cx '{command_line} ' || true"
        );
        let running = hosted
            .call(&ctx, "probe", "bash", json!({ "command": probe }), None)
            .await?;
        assert_eq!(text(&running), "0\n", "{name} still runs");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a Docker daemon"]
async fn abandoned_creations_leave_no_unrecorded_container() -> TestResult {
    use super::registry::ClientProtocol;
    use sea_orm::EntityTrait;
    use serde_json::json;

    let mut hosted = Hosted::start().await?;
    // Abandon calls at delays that span a container's creation.
    for delay in (20..700).step_by(40) {
        let ctx = hosted.context(ClientProtocol::Messages)?;
        let _ = tokio::time::timeout(
            Duration::from_millis(delay),
            hosted.call(&ctx, "call_1", "bash", json!({"command": "true"}), None),
        )
        .await;
    }
    // Every container is recorded once background work has settled: each
    // abandoned call's container is suspended after its lease ends, or
    // destroyed when a later creation beyond the user's limit evicted it.
    let unrecorded = || async {
        let listed = std::process::Command::new("docker")
            .args([
                "ps",
                "-a",
                "--no-trunc",
                "--filter",
                &format!("label={}", hosted.label),
                "--format",
                "{{.ID}} {{.Names}}",
            ])
            .output()?;
        let records = super::registry::entity::Entity::find()
            .all(&hosted.db)
            .await?;
        let settled = records
            .iter()
            .all(|record| matches!(record.state.as_str(), "suspended" | "destroyed"))
            && records
                .iter()
                .filter(|record| record.state != "destroyed")
                .count()
                <= 8;
        let handles: Vec<String> = records.into_iter().map(|record| record.handle).collect();
        let unrecorded: Vec<String> = String::from_utf8_lossy(&listed.stdout)
            .lines()
            .filter(|line| {
                !line
                    .split(' ')
                    .any(|name| handles.iter().any(|handle| handle == name))
            })
            .map(str::to_owned)
            .collect();
        Ok::<_, Box<dyn std::error::Error>>((settled, unrecorded))
    };
    eventually(Duration::from_secs(20), || async {
        let (settled, unrecorded) = unrecorded().await?;
        Ok(settled && unrecorded.is_empty())
    })
    .await?;
    assert_eq!(unrecorded().await?, (true, Vec::<String>::new()));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn a_container_whose_state_changed_behind_the_registry_still_resumes() -> TestResult {
    use super::registry::ClientProtocol;
    use serde_json::json;

    let mut hosted = Hosted::start().await?;
    let ctx = hosted.context(ClientProtocol::Messages)?;
    let id = hosted.ids[0].clone();
    hosted
        .call(
            &ctx,
            "call_1",
            "bash",
            json!({"command": "echo data > /tmp/keep"}),
            None,
        )
        .await?;
    let handle = hosted.record(&id).await?.handle;
    let docker = |verb: &str| {
        std::process::Command::new("docker")
            .args([verb, handle.as_str()])
            .output()
    };
    // A host or Docker restart stops the suspended container.
    docker("unpause")?;
    docker("stop")?;
    let read = hosted
        .call(
            &ctx,
            "call_2",
            "bash",
            json!({"command": "cat /tmp/keep"}),
            None,
        )
        .await?;
    assert_eq!(text(&read), "data\n");
    assert_eq!(hosted.record(&id).await?.state, "suspended");
    // A resume the registry did not record leaves it running.
    docker("unpause")?;
    let read = hosted
        .call(
            &ctx,
            "call_3",
            "bash",
            json!({"command": "cat /tmp/keep"}),
            None,
        )
        .await?;
    assert_eq!(text(&read), "data\n");
    assert!(hosted.paused(&id).await?);
    Ok(())
}

/// A container paused or stopped behind the registry's back while its
/// record says running refuses the next call's first script, which never
/// started: the container is resumed and each command runs once.
#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn a_container_paused_or_stopped_under_a_running_record_runs_each_command_once() -> TestResult
{
    use super::registry::{ClientProtocol, unix_now};
    use crate::gateway::caller::CallerContext;
    use serde_json::json;

    let mut hosted = Hosted::start().await?;
    let ctx = hosted.context(ClientProtocol::Messages)?;
    let id = hosted.ids[0].clone();
    hosted
        .call(
            &ctx,
            "call_1",
            "bash",
            json!({"command": "echo 1 >> /tmp/runs"}),
            None,
        )
        .await?;
    // A lease held meanwhile keeps the record running.
    let alice = CallerContext::new("key-1", "alice");
    let held = hosted
        .registry
        .acquire(&id, &alice, ClientProtocol::Messages, unix_now())
        .await?;
    let handle = hosted.record(&id).await?.handle;
    let docker = |verb: &str| {
        std::process::Command::new("docker")
            .args([verb, handle.as_str()])
            .output()
    };
    // The persistent session's next command is refused, then runs once.
    docker("pause")?;
    let ran = hosted
        .call(
            &ctx,
            "call_2",
            "bash",
            json!({"command": "echo 2 >> /tmp/runs; cat /tmp/runs"}),
            None,
        )
        .await?;
    assert_eq!(text(&ran), "1\n2\n");
    // So is a one-shot command on a stopped container, whose session died.
    docker("stop")?;
    let ran = hosted
        .call(
            &ctx,
            "call_3",
            "shell",
            json!({"commands": ["echo 3 >> /tmp/runs; cat /tmp/runs"],
                "timeout_ms": null, "max_output_length": null}),
            None,
        )
        .await?;
    assert!(text(&ran).contains("1\n2\n3\n"), "{}", text(&ran));
    let ran = hosted
        .call(
            &ctx,
            "call_4",
            "bash",
            json!({"command": "cat /tmp/runs"}),
            None,
        )
        .await?;
    assert_eq!(text(&ran), "1\n2\n3\n");
    assert_eq!(hosted.record(&id).await?.state, "running");
    held.release(unix_now()).await?;
    assert_eq!(hosted.record(&id).await?.state, "suspended");
    assert!(hosted.paused(&id).await?);
    Ok(())
}

/// The review's case: a `sh` earlier on the container's PATH runs each
/// script, then prints Docker's refusal of a stopped container. `inspect`
/// reads the container as running, so the refusal is not believed: the
/// command ran once, and the call fails instead of running it again.
#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn a_refusal_printed_inside_a_running_container_runs_nothing_again() -> TestResult {
    let container = Container::start().await?;
    // Installed and removed outside the driver, whose scripts would run
    // through the imitation as soon as it exists.
    let imitating = std::process::Command::new("docker")
        .args([
            "exec",
            container.handle().as_str(),
            "/bin/sh",
            "-c",
            "printf '#!/bin/sh\\n/bin/sh \"$@\"\\necho \"Error response from daemon: \
             Container x is not running\" >&2\\nexit 1\\n' >/usr/local/bin/sh && \
             chmod +x /usr/local/bin/sh",
        ])
        .output()?;
    assert!(imitating.status.success(), "{imitating:?}");
    let imitated = container.exec("once", "echo ran >>/tmp/runs").await;
    let removed = std::process::Command::new("docker")
        .args([
            "exec",
            container.handle().as_str(),
            "rm",
            "-f",
            "/usr/local/bin/sh",
        ])
        .output()?;
    assert!(removed.status.success());
    assert!(
        matches!(&imitated, Err(SandboxError::Unavailable(message)) if message.contains("neither suspended nor stopped")),
        "{imitated:?}"
    );
    assert_eq!(
        container.exec("count", "cat /tmp/runs").await?,
        exited(0, "ran\n", "")
    );
    assert_eq!(container.driver.dormancy(container.handle()).await?, None);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a Docker daemon"]
async fn output_past_the_driver_bound_fails_the_command_and_kills_it() -> TestResult {
    let container = Container::start().await?;
    for (name, session, command) in [
        (
            "flood_1",
            false,
            "head -c 600000000 /dev/zero >/proc/$PPID/fd/1; echo ok",
        ),
        ("flood_2", true, "head -c 600000000 /dev/zero >&9; echo ok"),
    ] {
        let started = Instant::now();
        let outcome = if session {
            container.session(name, command).await
        } else {
            container.exec(name, command).await
        };
        assert!(
            matches!(&outcome, Err(SandboxError::Protocol(_))),
            "{name}: {outcome:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{name}: {:?}",
            started.elapsed()
        );
        container.sandbox.settle().await;
        assert_eq!(
            container.count("head -c 600000000 /dev/zero").await?,
            0,
            "{name}"
        );
    }
    let outcome = container.session("after", "echo again").await?;
    assert_eq!(outcome, exited(0, "again\n", ""));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn a_command_past_the_argument_length_limit_runs() -> TestResult {
    let container = Container::start().await?;
    let body = "x".repeat(140_000);
    let command = format!("cat >/tmp/big <<'EOF'\n{body}\nEOF\nwc -c </tmp/big");
    let outcome = container.exec("big", &command).await?;
    assert_eq!(outcome, exited(0, "140001\n", ""));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn commands_that_end_the_session_report_their_status() -> TestResult {
    let container = Container::start().await?;
    let outcome = container
        .session("call_1", "trap 'echo bye' EXIT; echo hi; exit 3")
        .await?;
    assert_eq!(outcome, exited(3, "hi\nbye\n", ""));
    let outcome = container
        .session("call_2", "cd /tmp; exec sh -c 'echo replaced; exit 4'")
        .await?;
    assert_eq!(outcome, exited(4, "replaced\n", ""));
    let outcome = container
        .session("call_3", "set -e; false; echo never")
        .await?;
    assert_eq!(outcome, exited(1, "", ""));
    let outcome = container.session("call_4", "pwd").await?;
    assert_eq!(outcome, exited(0, "/\n", ""));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn views_keep_the_output_cap() -> TestResult {
    use super::audit::Audit;
    use super::calls::{CallKind, CallLimits, SandboxCall};

    let container = Container::start().await?;
    container
        .exec(
            "setup",
            "head -c 6000000 /dev/zero | tr '\\0' 'a' >/tmp/log; \
             mkdir -p /tmp/d && cd /tmp/d && seq 1 60000 | xargs touch",
        )
        .await?;
    let limits = CallLimits {
        default_timeout: Duration::from_secs(20),
        max_timeout: Duration::from_secs(20),
        output_cap: 30_000,
    };
    for (path, shown) in [
        ("/tmp/log", "     1\taaaa"),
        ("/tmp/d", "/tmp/d\n/tmp/d/1\n"),
    ] {
        let input = serde_json::json!({"command": "view", "path": path}).to_string();
        let call = SandboxCall::parse(CallKind::Editor, &input)?;
        let trail = Audit::default();
        let audit = trail.call("test-request", "container", "view", "/");
        let deadline = limits.deadline(tokio::time::Instant::now());
        let execution = call
            .run(&container.sandbox, "view", "/", &limits, deadline, &audit)
            .await?;
        let text = text(&execution);
        assert!(
            text.chars().count() < 31_000,
            "{path}: {} characters",
            text.chars().count()
        );
        assert!(
            text.contains(shown),
            "{path}: {}",
            &text[..200.min(text.len())]
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn a_patch_move_onto_an_alias_of_its_source_keeps_the_file() -> TestResult {
    use super::patch::apply_patch;

    let container = Container::start().await?;
    let sandbox = &container.sandbox;
    container
        .exec(
            "setup",
            "mkdir -p /tmp/w/sub && echo zero >/tmp/w/a.txt && ln -s a.txt /tmp/w/link.txt \
             && ln /tmp/w/a.txt /tmp/w/hard.txt",
        )
        .await?;
    for (index, destination) in [
        "./a.txt",
        "sub/../a.txt",
        "gone/../a.txt",
        "link.txt",
        "hard.txt",
    ]
    .into_iter()
    .enumerate()
    {
        sandbox
            .write_file("/tmp/w/a.txt", b"one\n".to_vec())
            .await?;
        let patch = format!(
            "*** Begin Patch\n*** Update File: a.txt\n*** Move to: {destination}\n\
             @@\n-one\n+ONE {index}\n*** End Patch\n"
        );
        let outcome = apply_patch(sandbox, "/tmp/w", &patch, gate(sandbox)).await?;
        assert_eq!(outcome.exit_code, 0, "{destination}: {outcome:?}");
        assert_eq!(
            sandbox.read_file("/tmp/w/a.txt", 1024).await?,
            FileRead::Contents(format!("ONE {index}\n").into_bytes()),
            "{destination}"
        );
    }
    // Writes keep the links: the symbolic one still points at the file, and
    // the hard one still shares it.
    let links = container
        .exec(
            "links",
            "[ -L /tmp/w/link.txt ] && [ /tmp/w/hard.txt -ef /tmp/w/a.txt ] && echo kept",
        )
        .await?;
    assert_eq!(links, exited(0, "kept\n", ""));
    Ok(())
}

/// `dir/..` is the parent of where `dir` points, not of `dir`: a move to
/// `link/../a.txt`, with `link` a symbolic link to `real/dir`, moves the file
/// to `real/a.txt`.
#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn a_patch_move_through_a_linked_directory_moves_the_file() -> TestResult {
    use super::patch::apply_patch;

    let container = Container::start().await?;
    let sandbox = &container.sandbox;
    container
        .exec(
            "setup",
            "mkdir -p /tmp/w/real/dir && ln -s real/dir /tmp/w/link && echo one >/tmp/w/a.txt",
        )
        .await?;
    let patch = "*** Begin Patch\n*** Update File: a.txt\n*** Move to: link/../a.txt\n\
                 @@\n-one\n+ONE\n*** End Patch\n";
    let outcome = apply_patch(sandbox, "/tmp/w", patch, gate(sandbox)).await?;
    assert_eq!(outcome.exit_code, 0, "{outcome:?}");
    assert_eq!(
        sandbox.read_file("/tmp/w/real/a.txt", 1024).await?,
        FileRead::Contents(b"ONE\n".to_vec())
    );
    assert_eq!(
        sandbox.read_file("/tmp/w/a.txt", 1024).await?,
        FileRead::Missing
    );
    Ok(())
}

/// Delegates to Docker, but delivers only the first `keep` bytes of each
/// script's stdin, as when the client stops mid-transfer.
struct CutStdin {
    docker: Arc<DockerDriver>,
    keep: usize,
}

#[async_trait::async_trait]
impl SandboxDriver for CutStdin {
    async fn create(&self, sandbox: &SandboxHandle) -> Result<(), SandboxError> {
        self.docker.create(sandbox).await
    }

    async fn run(
        &self,
        sandbox: &SandboxHandle,
        script: &str,
        args: &[&str],
        stdin: Option<Vec<u8>>,
        limit: usize,
    ) -> Result<super::driver::ShellRun, SandboxError> {
        let stdin = stdin.map(|mut bytes| {
            bytes.truncate(self.keep);
            bytes
        });
        self.docker.run(sandbox, script, args, stdin, limit).await
    }

    async fn spawn(
        &self,
        sandbox: &SandboxHandle,
        script: &str,
        args: &[&str],
    ) -> Result<super::driver::ShellProcess, SandboxError> {
        self.docker.spawn(sandbox, script, args).await
    }

    async fn suspend(&self, sandbox: &SandboxHandle) -> Result<(), SandboxError> {
        self.docker.suspend(sandbox).await
    }

    async fn archive(&self, sandbox: &SandboxHandle) -> Result<(), SandboxError> {
        self.docker.archive(sandbox).await
    }

    async fn resume(&self, sandbox: &SandboxHandle, from: Dormancy) -> Result<(), SandboxError> {
        self.docker.resume(sandbox, from).await
    }

    async fn dormancy(&self, sandbox: &SandboxHandle) -> Result<Option<Dormancy>, SandboxError> {
        self.docker.dormancy(sandbox).await
    }

    async fn destroy(&self, sandbox: &SandboxHandle) -> Result<(), SandboxError> {
        self.docker.destroy(sandbox).await
    }
}

/// Input that reaches the sandbox cut short fails the operation, which
/// changes no file and runs no command, in a fresh shell or the session.
#[tokio::test]
#[ignore = "requires a Docker daemon"]
async fn input_cut_short_changes_no_file_and_runs_no_command() -> TestResult {
    let container = Container::start().await?;
    container
        .sandbox
        .write_file("/tmp/doc.txt", b"ORIGINAL\n".to_vec())
        .await?;
    // Each command's first line alone would run and leave a file behind.
    let command = |name: &str| format!("echo ran >/tmp/{name}\n{}", "# padding\n".repeat(100));
    let keep = command("e").find('\n').unwrap_or_default() + 1;
    let cut = Sandbox::new(
        Arc::new(CutStdin {
            docker: container.driver.clone(),
            keep,
        }),
        container.handle().clone(),
        8,
        EditSlots::default(),
    );
    let cut_short = |result: Result<(), SandboxError>| match result {
        Err(SandboxError::Unavailable(message))
            if message.starts_with("the input reached the sandbox cut short: received") =>
        {
            "cut short".to_owned()
        }
        other => format!("{other:?}"),
    };

    let outcomes = [
        (
            "write",
            cut_short(cut.write_file("/tmp/doc.txt", vec![b'n'; 100_000]).await),
        ),
        (
            "create",
            cut_short(cut.write_file("/tmp/new.txt", vec![b'n'; 100_000]).await),
        ),
        (
            "exec",
            cut_short(cut.exec(&request("e", &command("e"))).await.map(drop)),
        ),
        (
            "session",
            cut_short(
                cut.session_exec(&request("s", &command("s")))
                    .await
                    .map(drop),
            ),
        ),
    ];
    let state = container
        .exec(
            "state",
            "cat /tmp/doc.txt; ls /tmp/new.txt /tmp/e /tmp/s 2>/dev/null; \
             ls /tmp/.bitrouter/run | grep -E '^(write-|[es][.]sh$)' || true",
        )
        .await?;

    assert_eq!(
        (outcomes, state),
        (
            ["write", "create", "exec", "session"].map(|name| (name, "cut short".to_owned())),
            exited(0, "ORIGINAL\n", "")
        )
    );
    Ok(())
}

/// Writes abandoned at many points of their transfer, as by a client that
/// disconnects, leave the file whole or as it was, never empty or partial.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a Docker daemon"]
async fn abandoned_writes_leave_the_file_whole_or_as_it_was() -> TestResult {
    let container = Container::start().await?;
    let sandbox = &container.sandbox;
    let contents = vec![b'n'; 8 * 1024 * 1024];
    let mut sizes = Vec::new();
    for delay in (20..=400).step_by(20) {
        sandbox
            .write_file("/tmp/doc.txt", b"ORIGINAL\n".to_vec())
            .await?;
        let write = sandbox.write_file("/tmp/doc.txt", contents.clone());
        let _ = tokio::time::timeout(Duration::from_millis(delay), write).await;
        // The abandoned script runs on until its stdin ends.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let settled = eventually(Duration::from_secs(10), || async {
            let left = container
                .exec("left", "ls /tmp/.bitrouter/run | grep -c '^write-' || true")
                .await?;
            Ok(left.stdout.trim() == "0")
        })
        .await?;
        assert!(settled, "{delay} ms: a temporary file stayed");
        let size = container.exec("size", "wc -c </tmp/doc.txt").await?;
        sizes.push((delay, size.stdout.trim().parse::<usize>()?));
    }
    let partial: Vec<_> = sizes
        .iter()
        .filter(|(_, size)| *size != 9 && *size != contents.len())
        .collect();
    assert!(partial.is_empty(), "(delay ms, bytes): {partial:?}");
    assert!(
        sizes.iter().any(|(_, size)| *size == 9),
        "no write was cut short"
    );
    Ok(())
}

/// Commands abandoned at many points of their transfer, in a fresh shell and
/// in the session, run whole or not at all. Each command first records the
/// length of the script it runs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a Docker daemon"]
async fn abandoned_commands_run_whole_or_not_at_all() -> TestResult {
    let container = Container::start().await?;
    let sandbox = &container.sandbox;
    container.exec("setup", "mkdir -p /tmp/t").await?;
    let padding = "#".repeat(99) + "\n";
    let mut commands = Vec::new();
    for delay in (20..=400).step_by(40) {
        for session in [false, true] {
            let tag = format!("{}{delay:03}", if session { 's' } else { 'e' });
            let command = format!(
                "wc -c <\"${{BASH_SOURCE[0]:-$0}}\" >/tmp/t/{tag}\n{}",
                padding.repeat(80_000)
            );
            let exec_request = request(&tag, &command);
            let run = async {
                if session {
                    sandbox.session_exec(&exec_request).await
                } else {
                    sandbox.exec(&exec_request).await
                }
            };
            let _ = tokio::time::timeout(Duration::from_millis(delay), run).await;
            commands.push((tag, command.len()));
        }
    }
    sandbox.settle().await;
    let mut ran = Vec::new();
    for (tag, length) in &commands {
        let recorded = container
            .exec("recorded", &format!("cat /tmp/t/{tag} 2>/dev/null || true"))
            .await?;
        let recorded = recorded.stdout.trim();
        if !recorded.is_empty() {
            ran.push((tag.as_str(), recorded.parse::<usize>()?, *length));
        }
    }
    let cut: Vec<_> = ran
        .iter()
        .filter(|(_, recorded, length)| recorded != length)
        .collect();
    assert!(
        cut.is_empty(),
        "(tag, script bytes run, command bytes): {cut:?}"
    );
    assert!(ran.len() < commands.len(), "no command was cut short");
    Ok(())
}
