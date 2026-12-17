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
use super::exec::{ExecOutcome, ExecRequest, ExecStatus, FileRead, ROOT, Sandbox};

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
        let handle = driver.create().await?;
        let sandbox = Sandbox::new(driver.clone(), handle);
        Ok(Self { driver, sandbox })
    }

    fn handle(&self) -> &SandboxHandle {
        self.sandbox.handle()
    }

    async fn exec(&self, name: &str, command: &str) -> Result<ExecOutcome, SandboxError> {
        self.sandbox.exec(&request(name, command)).await
    }

    async fn session(&self, name: &str, command: &str) -> Result<ExecOutcome, SandboxError> {
        self.sandbox.session_exec(&request(name, command)).await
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

fn request<'a>(name: &'a str, command: &'a str) -> ExecRequest<'a> {
    ExecRequest {
        name,
        command,
        cwd: "/",
        timeout: Duration::from_secs(20),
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
        .await?;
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
        .await?;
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
        .await?;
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
    let outcome = container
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
        .await?;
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

    container.driver.suspend(container.handle()).await?;
    assert!(matches!(
        container.exec("call_2", "true").await,
        Err(SandboxError::Unavailable(_))
    ));
    container
        .driver
        .resume(container.handle(), Dormancy::Suspended)
        .await?;
    assert_eq!(container.count("sleep 307").await?, 1);

    container.driver.archive(container.handle()).await?;
    container
        .driver
        .resume(container.handle(), Dormancy::Archived)
        .await?;
    assert_eq!(container.count("sleep 307").await?, 0);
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
            run(sandbox, "/tmp", &command)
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
        apply_patch(sandbox, "/tmp/work", patch).await?,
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
        apply_patch(sandbox, "/tmp/work", failing).await?,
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
        apply_patch(sandbox, "/tmp/work", directory).await?,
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
        let registry =
            super::registry::ContainerRegistry::new(db.clone(), driver, "docker", keys, &settings);
        Ok(Self {
            toolset: super::toolset::SandboxToolset::new(Arc::new(registry), &settings),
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
