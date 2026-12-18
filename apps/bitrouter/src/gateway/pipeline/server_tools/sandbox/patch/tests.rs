//! End-to-end tests of [`apply_patch`] over files kept in memory. Several
//! follow the tests of openai/codex `codex-rs/apply-patch/src/lib.rs` at
//! dea51a32737c50287a7e211404691d1c3fce285b, with paths inside a sandbox.
//! OpenAI Codex is Copyright 2025 OpenAI and licensed under Apache-2.0; see
//! the repository's `NOTICE`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;

use super::super::driver::{Result, SandboxError};
use super::super::edit::{EDIT_LINE_LIMIT, EDIT_SLOTS, EditGate, EditSlots};
use super::super::exec::{EDIT_FILE_LIMIT, FileRead};
use super::seek_sequence::MATCH_BUDGET;
use super::{PatchFiles, PatchOutcome, apply_patch};

const CWD: &str = "/mnt/data";
/// Longest file [`MemoryFiles`] reads unless told otherwise.
const LIMIT: u64 = 64;

/// A way into edit slots of the tests' own that waits up to ten minutes.
fn gate() -> EditGate<'static> {
    static SLOTS: std::sync::LazyLock<EditSlots> = std::sync::LazyLock::new(EditSlots::default);
    SLOTS.until(tokio::time::Instant::now() + Duration::from_secs(600))
}

/// Paths and their file contents.
type Contents<'a> = &'a [(&'a str, &'a [u8])];

/// Files in memory, standing in for a sandbox. They have no links, so a
/// path names the file it names once `.`, `..` and repeated slashes are
/// resolved, and directories exist wherever a path needs them.
#[derive(Default)]
struct MemoryFiles {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    /// The longest file read, when not [`LIMIT`].
    limit: Option<u64>,
    /// Reading, writing or deleting these is refused.
    directories: BTreeSet<String>,
    /// Writing or deleting these is refused, as on a permission error.
    read_only: BTreeSet<String>,
    /// Every operation on these fails as if the sandbox were gone.
    unreachable: BTreeSet<String>,
}

impl MemoryFiles {
    fn new(files: Contents<'_>) -> Self {
        let files = files
            .iter()
            .map(|(path, contents)| ((*path).to_owned(), contents.to_vec()))
            .collect();
        Self {
            files: Mutex::new(files),
            ..Self::default()
        }
    }

    fn limit(mut self, limit: u64) -> Self {
        self.limit = Some(limit);
        self
    }

    fn directory(mut self, path: &str) -> Self {
        self.directories.insert(path.to_owned());
        self
    }

    fn read_only(mut self, path: &str) -> Self {
        self.read_only.insert(path.to_owned());
        self
    }

    fn unreachable(mut self, path: &str) -> Self {
        self.unreachable.insert(path.to_owned());
        self
    }

    /// Every file and its text.
    fn snapshot(&self) -> BTreeMap<String, String> {
        self.lock()
            .iter()
            .map(|(path, contents)| (path.clone(), String::from_utf8_lossy(contents).into_owned()))
            .collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Vec<u8>>> {
        self.files
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn check_reachable(&self, path: &str) -> Result<()> {
        if self.unreachable.contains(path) {
            return Err(SandboxError::Unavailable("the sandbox is gone".into()));
        }
        Ok(())
    }
}

/// `path` with `.`, `..` and repeated slashes resolved.
fn canonical(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

#[async_trait]
impl PatchFiles for MemoryFiles {
    async fn read(&self, path: &str) -> Result<FileRead> {
        let key = canonical(path);
        self.check_reachable(&key)?;
        if self.directories.contains(&key) {
            return Err(SandboxError::Refused(format!(
                "{path} is not a regular file"
            )));
        }
        let limit = self.limit.unwrap_or(LIMIT);
        Ok(match self.lock().get(&key) {
            None => FileRead::Missing,
            Some(contents) if contents.len() as u64 > limit => FileRead::TooLarge {
                size: contents.len() as u64,
            },
            Some(contents) => FileRead::Contents(contents.clone()),
        })
    }

    async fn write(&self, path: &str, contents: Vec<u8>) -> Result<()> {
        let key = canonical(path);
        self.check_reachable(&key)?;
        if self.directories.contains(&key) || self.read_only.contains(&key) {
            return Err(SandboxError::Refused(format!(
                "sh: can't create {path}: Permission denied"
            )));
        }
        self.lock().insert(key, contents);
        Ok(())
    }

    async fn delete(&self, path: &str) -> Result<bool> {
        let key = canonical(path);
        self.check_reachable(&key)?;
        if self.directories.contains(&key) {
            return Err(SandboxError::Refused(format!("{path} is a directory")));
        }
        if self.read_only.contains(&key) {
            return Err(SandboxError::Refused(format!(
                "rm: can't remove '{path}': Permission denied"
            )));
        }
        Ok(self.lock().remove(&key).is_some())
    }

    async fn same_file(&self, path: &str, other: &str) -> Result<bool> {
        let (key, other) = (canonical(path), canonical(other));
        Ok(key == other && self.lock().contains_key(&key))
    }
}

fn wrap_patch(body: &str) -> String {
    format!("*** Begin Patch\n{body}\n*** End Patch")
}

fn success(stdout: &str) -> PatchOutcome {
    PatchOutcome {
        exit_code: 0,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    }
}

fn failure(stderr: &str) -> PatchOutcome {
    PatchOutcome {
        exit_code: 1,
        stdout: String::new(),
        stderr: format!("{stderr}\n"),
    }
}

fn files(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
        .collect()
}

#[tokio::test]
async fn add_update_delete_and_move_apply_in_order() -> Result<()> {
    let sandbox = MemoryFiles::new(&[
        ("/mnt/data/update.txt", b"foo\nbar\n"),
        ("/mnt/data/delete.txt", b"x"),
        ("/mnt/data/src.txt", b"line\n"),
    ]);
    let patch = wrap_patch(
        "*** Add File: new/dir/add.txt\n+ab\n+cd\n\
         *** Delete File: delete.txt\n\
         *** Update File: update.txt\n@@\n foo\n-bar\n+baz\n\
         *** Update File: src.txt\n*** Move to: dst.txt\n@@\n-line\n+line2",
    );

    let outcome = apply_patch(&sandbox, CWD, &patch, gate()).await?;

    assert_eq!(
        outcome,
        success(
            "Success. Updated the following files:\n\
             A new/dir/add.txt\n\
             M update.txt\n\
             M dst.txt\n\
             D delete.txt\n"
        )
    );
    assert_eq!(
        sandbox.snapshot(),
        files(&[
            ("/mnt/data/dst.txt", "line2\n"),
            ("/mnt/data/new/dir/add.txt", "ab\ncd\n"),
            ("/mnt/data/update.txt", "foo\nbaz\n"),
        ])
    );
    Ok(())
}

/// `test_apply_patch_hunks_accept_relative_and_absolute_paths` and
/// `test_hunk_resolve_path_accepts_relative_and_absolute_paths` at dea51a3.
/// The path join itself is tested with `edit::resolve`.
#[tokio::test]
async fn relative_paths_resolve_against_cwd_and_absolute_ones_stay() -> Result<()> {
    let sandbox = MemoryFiles::new(&[
        ("/mnt/data/relative-delete.txt", b"delete relative\n"),
        ("/srv/absolute-delete.txt", b"delete absolute\n"),
        ("/mnt/data/relative-update.txt", b"relative old\n"),
        ("/srv/absolute-update.txt", b"absolute old\n"),
    ]);
    let patch = wrap_patch(
        "*** Add File: relative-add.txt\n+relative add\n\
         *** Add File: /srv/absolute-add.txt\n+absolute add\n\
         *** Delete File: relative-delete.txt\n\
         *** Delete File: /srv/absolute-delete.txt\n\
         *** Update File: relative-update.txt\n@@\n-relative old\n+relative new\n\
         *** Update File: /srv/absolute-update.txt\n@@\n-absolute old\n+absolute new",
    );

    let outcome = apply_patch(&sandbox, CWD, &patch, gate()).await?;

    assert_eq!(
        outcome,
        success(
            "Success. Updated the following files:\n\
             A relative-add.txt\n\
             A /srv/absolute-add.txt\n\
             M relative-update.txt\n\
             M /srv/absolute-update.txt\n\
             D relative-delete.txt\n\
             D /srv/absolute-delete.txt\n"
        )
    );
    assert_eq!(
        sandbox.snapshot(),
        files(&[
            ("/mnt/data/relative-add.txt", "relative add\n"),
            ("/mnt/data/relative-update.txt", "relative new\n"),
            ("/srv/absolute-add.txt", "absolute add\n"),
            ("/srv/absolute-update.txt", "absolute new\n"),
        ])
    );
    Ok(())
}

#[tokio::test]
async fn context_markers_and_the_end_of_file_marker_place_changes() -> Result<()> {
    let sandbox = MemoryFiles::new(&[(
        "/mnt/data/m.py",
        b"def f():\n    pass\n\ndef g():\n    pass\n",
    )]);
    let patch = wrap_patch(
        "*** Update File: m.py\n\
         @@ def g():\n-    pass\n+    return 1\n\
         @@\n+\n+def h():\n+    pass\n*** End of File",
    );

    let outcome = apply_patch(&sandbox, CWD, &patch, gate()).await?;

    assert_eq!(
        outcome,
        success("Success. Updated the following files:\nM m.py\n")
    );
    assert_eq!(
        sandbox.snapshot(),
        files(&[(
            "/mnt/data/m.py",
            "def f():\n    pass\n\ndef g():\n    return 1\n\ndef h():\n    pass\n"
        )])
    );
    Ok(())
}

#[tokio::test]
async fn crlf_files_keep_their_line_endings() -> Result<()> {
    let sandbox = MemoryFiles::new(&[("/mnt/data/w.txt", b"one\r\ntwo\r\nthree\r\n")]);
    let patch = wrap_patch("*** Update File: w.txt\n@@\n one\n-two\n+TWO\n+2.5\n three");

    let outcome = apply_patch(&sandbox, CWD, &patch, gate()).await?;

    assert_eq!(outcome.exit_code, 0);
    assert_eq!(
        sandbox.snapshot(),
        files(&[("/mnt/data/w.txt", "one\r\nTWO\r\n2.5\r\nthree\r\n")])
    );
    Ok(())
}

#[tokio::test]
async fn heredoc_wrapped_patches_apply() -> Result<()> {
    let sandbox = MemoryFiles::default();
    let patch = format!("<<'EOF'\n{}\nEOF\n", wrap_patch("*** Add File: a.txt\n+a"));

    let outcome = apply_patch(&sandbox, CWD, &patch, gate()).await?;

    assert_eq!(
        outcome,
        success("Success. Updated the following files:\nA a.txt\n")
    );
    assert_eq!(sandbox.snapshot(), files(&[("/mnt/data/a.txt", "a\n")]));
    Ok(())
}

#[tokio::test]
async fn a_failing_hunk_stops_the_patch_and_earlier_hunks_stay() -> Result<()> {
    let sandbox = MemoryFiles::default();
    let patch = wrap_patch(
        "*** Add File: first.txt\n+first\n\
         *** Update File: missing.txt\n@@\n-a\n+b\n\
         *** Add File: never.txt\n+never",
    );

    let outcome = apply_patch(&sandbox, CWD, &patch, gate()).await?;

    assert_eq!(
        outcome,
        failure("Failed to read file to update /mnt/data/missing.txt: No such file or directory")
    );
    assert_eq!(
        sandbox.snapshot(),
        files(&[("/mnt/data/first.txt", "first\n")])
    );
    Ok(())
}

#[tokio::test]
async fn parse_errors_fail_without_touching_files() -> Result<()> {
    let sandbox = MemoryFiles::new(&[("/mnt/data/a.txt", b"a\n")]);

    let outcome = apply_patch(&sandbox, CWD, "*** Add File: b.txt\n+b", gate()).await?;
    assert_eq!(
        outcome,
        failure("Invalid patch: The first line of the patch must be '*** Begin Patch'")
    );

    let patch = wrap_patch("*** Add File: b.txt\n+b\n*** Frobnicate File: a.txt");
    let outcome = apply_patch(&sandbox, CWD, &patch, gate()).await?;
    assert_eq!(
        outcome,
        failure(
            "Invalid patch hunk on line 4: '*** Frobnicate File: a.txt' is not a valid hunk \
             header. Valid hunk headers: '*** Add File: {path}', '*** Delete File: {path}', \
             '*** Update File: {path}'"
        )
    );
    assert_eq!(sandbox.snapshot(), files(&[("/mnt/data/a.txt", "a\n")]));
    Ok(())
}

#[tokio::test]
async fn an_empty_patch_modifies_nothing() -> Result<()> {
    let outcome = apply_patch(
        &MemoryFiles::default(),
        CWD,
        "*** Begin Patch\n*** End Patch",
        gate(),
    )
    .await?;
    assert_eq!(outcome, failure("No files were modified."));
    Ok(())
}

#[tokio::test]
async fn hunks_that_do_not_apply_fail_with_codex_messages() -> Result<()> {
    let large = vec![b'x'; 100];
    let cases: [(&str, Contents<'_>, &str); 7] = [
        (
            "*** Delete File: gone.txt",
            &[],
            "Failed to delete file /mnt/data/gone.txt: No such file or directory",
        ),
        (
            "*** Delete File: dir",
            &[],
            "Failed to delete file /mnt/data/dir: /mnt/data/dir is a directory",
        ),
        (
            "*** Update File: a.txt\n@@\n-zzz\n+yyy",
            &[("/mnt/data/a.txt", b"a\n")],
            "Failed to find expected lines in /mnt/data/a.txt:\nzzz",
        ),
        (
            "*** Update File: a.txt\n@@ fn missing()\n-a\n+b",
            &[("/mnt/data/a.txt", b"a\n")],
            "Failed to find context 'fn missing()' in /mnt/data/a.txt",
        ),
        (
            "*** Update File: bin.dat\n@@\n-a\n+b",
            &[("/mnt/data/bin.dat", &[0xff, 0xfe, b'\n'])],
            "Failed to read file to update /mnt/data/bin.dat: stream did not contain valid UTF-8",
        ),
        (
            "*** Update File: big.txt\n@@\n-a\n+b",
            &[("/mnt/data/big.txt", &large)],
            "Failed to read file to update /mnt/data/big.txt: the file is too large (100 bytes)",
        ),
        (
            "*** Update File: dir\n@@\n-a\n+b",
            &[],
            "Failed to read file to update /mnt/data/dir: /mnt/data/dir is not a regular file",
        ),
    ];
    for (body, existing, message) in cases {
        let sandbox = MemoryFiles::new(existing).directory("/mnt/data/dir");
        let outcome = apply_patch(&sandbox, CWD, &wrap_patch(body), gate()).await?;
        assert_eq!(outcome, failure(message), "{body}");
    }
    Ok(())
}

#[tokio::test]
async fn refused_writes_fail_the_hunk() -> Result<()> {
    let sandbox = MemoryFiles::default().read_only("/mnt/data/locked.txt");
    let outcome = apply_patch(
        &sandbox,
        CWD,
        &wrap_patch("*** Add File: locked.txt\n+after"),
        gate(),
    )
    .await?;
    assert_eq!(
        outcome,
        failure(
            "Failed to write file /mnt/data/locked.txt: \
             sh: can't create /mnt/data/locked.txt: Permission denied"
        )
    );
    assert!(sandbox.snapshot().is_empty());
    Ok(())
}

/// `test_failed_move_returns_committed_destination_delta` at dea51a3: the
/// destination is written before the source fails to go.
#[tokio::test]
async fn a_move_whose_source_cannot_go_keeps_the_written_destination() -> Result<()> {
    let sandbox = MemoryFiles::new(&[("/mnt/data/locked/src.txt", b"line\n")])
        .read_only("/mnt/data/locked/src.txt");
    let patch =
        wrap_patch("*** Update File: locked/src.txt\n*** Move to: out/dst.txt\n@@\n-line\n+line2");

    let outcome = apply_patch(&sandbox, CWD, &patch, gate()).await?;

    assert_eq!(
        outcome,
        failure(
            "Failed to remove original /mnt/data/locked/src.txt: \
             rm: can't remove '/mnt/data/locked/src.txt': Permission denied"
        )
    );
    assert_eq!(
        sandbox.snapshot(),
        files(&[
            ("/mnt/data/locked/src.txt", "line\n"),
            ("/mnt/data/out/dst.txt", "line2\n"),
        ])
    );
    Ok(())
}

#[tokio::test]
async fn a_move_onto_its_own_path_keeps_the_file() -> Result<()> {
    let sandbox = MemoryFiles::new(&[("/mnt/data/same.txt", b"old\n")]);
    let patch =
        wrap_patch("*** Update File: same.txt\n*** Move to: /mnt/data/same.txt\n@@\n-old\n+new");

    let outcome = apply_patch(&sandbox, CWD, &patch, gate()).await?;

    assert_eq!(
        outcome,
        success("Success. Updated the following files:\nM /mnt/data/same.txt\n")
    );
    assert_eq!(
        sandbox.snapshot(),
        files(&[("/mnt/data/same.txt", "new\n")])
    );
    Ok(())
}

#[tokio::test]
async fn a_move_onto_an_alias_of_its_own_path_keeps_the_file() -> Result<()> {
    for destination in [
        "same.txt",
        "./same.txt",
        "/mnt/data//same.txt",
        "sub/../same.txt",
        "missing/dir/../../same.txt",
    ] {
        let sandbox = MemoryFiles::new(&[("/mnt/data/same.txt", b"old\n")]);
        let patch = wrap_patch(&format!(
            "*** Update File: same.txt\n*** Move to: {destination}\n@@\n-old\n+new"
        ));

        let outcome = apply_patch(&sandbox, CWD, &patch, gate()).await?;

        assert_eq!(
            outcome,
            success(&format!(
                "Success. Updated the following files:\nM {destination}\n"
            )),
            "{destination}"
        );
        assert_eq!(
            sandbox.snapshot(),
            files(&[("/mnt/data/same.txt", "new\n")]),
            "{destination}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn other_sandbox_failures_are_errors() {
    let sandbox = MemoryFiles::default().unreachable("/mnt/data/b.txt");
    let patch = wrap_patch("*** Add File: a.txt\n+a\n*** Add File: b.txt\n+b");

    let outcome = apply_patch(&sandbox, CWD, &patch, gate()).await;

    assert!(
        matches!(outcome, Err(SandboxError::Unavailable(_))),
        "{outcome:?}"
    );
    assert_eq!(sandbox.snapshot(), files(&[("/mnt/data/a.txt", "a\n")]));
}

/// A file of 80,000 equal lines and a chunk with 8,000 of them before a
/// line the file lacks: the search runs out of its budget. It runs on a
/// blocking thread, so the runtime's only worker keeps serving other tasks
/// meanwhile.
#[tokio::test(flavor = "current_thread")]
async fn a_search_past_the_budget_fails_the_patch_off_the_async_worker() -> Result<()> {
    let original = "a\n".repeat(80_000);
    let sandbox = MemoryFiles::new(&[("/mnt/data/p.txt", original.as_bytes())]).limit(1024 * 1024);
    let patch = wrap_patch(&format!(
        "*** Update File: p.txt\n@@\n{}-b\n+c",
        " a\n".repeat(8_000)
    ));
    let started = Instant::now();
    let mut longest_gap = Duration::ZERO;
    let ticker = async {
        let mut last = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_millis(5)).await;
            longest_gap = longest_gap.max(last.elapsed());
            last = Instant::now();
        }
    };
    let outcome = tokio::select! {
        outcome = apply_patch(&sandbox, CWD, &patch, gate()) => outcome?,
        () = ticker => return Err(SandboxError::Protocol("the ticker stopped".into())),
    };
    let elapsed = started.elapsed();

    assert_eq!(
        outcome,
        failure(&format!(
            "Failed to find expected lines in /mnt/data/p.txt: the search gave up after \
             {MATCH_BUDGET} line comparisons; use fewer or more distinctive context lines"
        ))
    );
    assert_eq!(
        sandbox.snapshot(),
        files(&[("/mnt/data/p.txt", original.as_str())])
    );
    assert!(elapsed < Duration::from_secs(20), "{elapsed:?}");
    assert!(
        longest_gap < elapsed / 2,
        "the worker stalled for {longest_gap:?} of {elapsed:?}"
    );
    Ok(())
}

/// A file over the line limit is refused before its lines are built, with
/// lines counted as the patch splits them: at `\n`, `\r\n` and `\r`.
#[tokio::test]
async fn a_file_over_the_line_limit_is_refused() -> Result<()> {
    let lines = EDIT_LINE_LIMIT + 1;
    for ending in ["\n", "\r", "\r\n"] {
        let text = ending.repeat(lines);
        let sandbox =
            MemoryFiles::new(&[("/mnt/data/big.txt", text.as_bytes())]).limit(EDIT_FILE_LIMIT);
        let patch = wrap_patch("*** Update File: big.txt\n@@\n-x\n+y");
        let started = Instant::now();
        let outcome = apply_patch(&sandbox, CWD, &patch, gate()).await?;
        assert_eq!(
            outcome,
            failure(&format!(
                "Failed to read file to update /mnt/data/big.txt: the file has {lines} lines, \
                 more than the {EDIT_LINE_LIMIT} a patch updates"
            )),
            "{ending:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(5), "{ending:?}");
    }
    Ok(())
}

/// The way into `slots` of a call with `left` until its deadline.
fn gate_in(slots: &EditSlots, left: Duration) -> EditGate<'_> {
    slots.until(tokio::time::Instant::now() + left)
}

/// Every slot of `slots`, taken within a moment.
async fn every_slot(slots: &EditSlots) -> Result<Vec<tokio::sync::OwnedSemaphorePermit>> {
    let mut taken = Vec::new();
    for _ in 0..EDIT_SLOTS {
        taken.push(gate_in(slots, Duration::from_millis(100)).enter().await?);
    }
    Ok(taken)
}

/// With every one of the gateway's edit slots taken, a patch waits for one
/// until its call's deadline, then fails with a sandbox error and changes
/// nothing; once a slot is free, it applies.
#[tokio::test]
async fn a_patch_waits_for_an_edit_slot_until_its_deadline() -> Result<()> {
    let slots = EditSlots::default();
    let mut taken = every_slot(&slots).await?;
    let sandbox = MemoryFiles::new(&[("/mnt/data/a.txt", b"one\n")]);
    let patch = wrap_patch("*** Update File: a.txt\n@@\n-one\n+two");

    let waited = apply_patch(
        &sandbox,
        CWD,
        &patch,
        gate_in(&slots, Duration::from_millis(50)),
    )
    .await;
    assert!(
        matches!(&waited, Err(SandboxError::Unavailable(message)) if message.contains("slots for editing files")),
        "{waited:?}"
    );
    assert_eq!(sandbox.snapshot(), files(&[("/mnt/data/a.txt", "one\n")]));

    taken.pop();
    let applied = apply_patch(
        &sandbox,
        CWD,
        &patch,
        gate_in(&slots, Duration::from_secs(5)),
    );
    assert_eq!(
        applied.await?,
        success("Success. Updated the following files:\nM a.txt\n")
    );
    assert_eq!(sandbox.snapshot(), files(&[("/mnt/data/a.txt", "two\n")]));
    Ok(())
}

/// Files whose reads wait until `open` has a permit.
struct SlowReads {
    files: MemoryFiles,
    open: tokio::sync::Semaphore,
}

#[async_trait]
impl PatchFiles for SlowReads {
    async fn read(&self, path: &str) -> Result<FileRead> {
        let _open = self
            .open
            .acquire()
            .await
            .map_err(|_| SandboxError::Unavailable("closed".into()))?;
        self.files.read(path).await
    }

    async fn write(&self, path: &str, contents: Vec<u8>) -> Result<()> {
        self.files.write(path, contents).await
    }

    async fn delete(&self, path: &str) -> Result<bool> {
        self.files.delete(path).await
    }

    async fn same_file(&self, path: &str, other: &str) -> Result<bool> {
        self.files.same_file(path, other).await
    }
}

/// A patch takes an edit slot only while it works on its file's text: one
/// whose sandbox is slow to read holds none meanwhile, and every slot is
/// free again once the patches are done.
#[tokio::test]
async fn a_patch_holds_an_edit_slot_only_while_it_works_on_text() -> Result<()> {
    let slots = EditSlots::default();
    let mut taken = every_slot(&slots).await?;
    taken.pop();
    let slow = SlowReads {
        files: MemoryFiles::new(&[("/mnt/data/slow.txt", b"one\n")]),
        open: tokio::sync::Semaphore::new(0),
    };
    let quick = MemoryFiles::new(&[("/mnt/data/quick.txt", b"one\n")]);
    let patch = |path: &str| wrap_patch(&format!("*** Update File: {path}\n@@\n-one\n+two"));
    let slow_patch = patch("slow.txt");
    let waiting = apply_patch(
        &slow,
        CWD,
        &slow_patch,
        gate_in(&slots, Duration::from_secs(5)),
    );
    tokio::pin!(waiting);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut waiting)
            .await
            .is_err()
    );

    // The last slot is still free while the slow patch reads its file.
    let quick_patch = patch("quick.txt");
    let applied = apply_patch(
        &quick,
        CWD,
        &quick_patch,
        gate_in(&slots, Duration::from_millis(50)),
    );
    assert_eq!(
        applied.await?,
        success("Success. Updated the following files:\nM quick.txt\n")
    );
    slow.open.add_permits(1);
    assert_eq!(
        waiting.await?,
        success("Success. Updated the following files:\nM slow.txt\n")
    );
    drop(taken);
    assert_eq!(every_slot(&slots).await?.len(), EDIT_SLOTS);
    Ok(())
}
