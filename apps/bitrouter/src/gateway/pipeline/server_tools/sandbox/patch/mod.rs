//! V4A `apply_patch`, run by the gateway through a sandbox's file operations.
//! The sandbox image needs nothing installed for it.
//!
//! The parser, matcher and replacement logic are copied from Codex's
//! `codex-rs/apply-patch`; each file names its source and its changes.
//! OpenAI Codex is Copyright 2025 OpenAI and licensed under Apache-2.0; see
//! the repository's `NOTICE`.
//! [`apply_patch`] follows `apply_patch`, `apply_hunks_to_files` and
//! `print_summary` in openai/codex `codex-rs/apply-patch/src/lib.rs` at
//! dea51a32737c50287a7e211404691d1c3fce285b (Apache-2.0), with these changes:
//!
//! - Files are read, written and deleted through [`PatchFiles`], and paths are
//!   POSIX paths inside the sandbox. A relative path resolves against the
//!   working directory.
//! - The result is an exit code with the text Codex writes to stdout and
//!   stderr. A failure inside the sandbox other than a refusal is an error.
//! - A failure message ends with the reason the file operation failed.
//! - The applied-change delta and the symlink option are gone.
//! - A move onto its own source path keeps the file, where Codex deleted it:
//!   the destination is the source when it is the same path once `.` and
//!   repeated slashes are removed, or when the sandbox reports, after the
//!   destination is written, that both are the same file, as for a link to
//!   the source or a path through `..` that leads back to it.
//! - Locating the chunks of a patch's updates spends one budget of line
//!   comparisons, and runs on a blocking thread (see [`MatchBudget`]).
//! - A file over [`EDIT_LINE_LIMIT`] lines is refused before its lines are
//!   built, and the work on a file's lines waits for one of the gateway's
//!   edit slots (see [`EditGate`]).

mod file_update;
mod parser;
mod seek_sequence;
mod text_file;

#[cfg(test)]
mod tests;

use async_trait::async_trait;

use super::driver::{Result, SandboxError};
use super::edit::{EDIT_LINE_LIMIT, EditGate, resolve};
use super::exec::{EDIT_FILE_LIMIT, FileRead, Sandbox};
use parser::{Hunk, UpdateFileChunk};
use seek_sequence::MatchBudget;

/// The file operations a patch needs.
#[async_trait]
pub trait PatchFiles: Send + Sync {
    /// Read the file at `path`.
    async fn read(&self, path: &str) -> Result<FileRead>;

    /// Write `contents` to `path`, creating its directory.
    async fn write(&self, path: &str, contents: Vec<u8>) -> Result<()>;

    /// Remove the file at `path`. `Ok(false)` when nothing exists there; a
    /// directory is [`SandboxError::Refused`].
    async fn delete(&self, path: &str) -> Result<bool>;

    /// Whether `path` and `other` both exist and are the same file, as when
    /// one is a link to the other.
    async fn same_file(&self, path: &str, other: &str) -> Result<bool>;
}

#[async_trait]
impl PatchFiles for Sandbox {
    async fn read(&self, path: &str) -> Result<FileRead> {
        self.read_file(path, EDIT_FILE_LIMIT).await
    }

    async fn write(&self, path: &str, contents: Vec<u8>) -> Result<()> {
        self.write_file(path, contents).await
    }

    async fn delete(&self, path: &str) -> Result<bool> {
        self.delete_file(path).await
    }

    async fn same_file(&self, path: &str, other: &str) -> Result<bool> {
        Sandbox::same_file(self, path, other).await
    }
}

/// How a patch ended, as Codex's `apply_patch` command reports it.
#[derive(Debug, PartialEq, Eq)]
pub struct PatchOutcome {
    /// 0 when every hunk applied, otherwise 1.
    pub exit_code: i32,
    /// The summary of the changed files on success.
    pub stdout: String,
    /// Why the patch failed.
    pub stderr: String,
}

impl PatchOutcome {
    fn failure(message: &str) -> Self {
        Self {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("{message}\n"),
        }
    }
}

/// Parse the V4A `patch` and apply its hunks in order to `files`. Relative
/// paths resolve against `cwd`. Each update works on its file's lines in a
/// slot from `gate`.
///
/// A patch that does not parse or a hunk that does not apply ends with exit
/// code 1 and the reason on stderr; the hunks before it stay applied. A
/// refusal inside the sandbox, such as a permission error, is such a failure.
/// Any other sandbox failure is an error, as is a call out of time for a
/// slot.
pub async fn apply_patch(
    files: &impl PatchFiles,
    cwd: &str,
    patch: &str,
    gate: EditGate<'_>,
) -> Result<PatchOutcome> {
    let hunks = match parser::parse_patch(patch) {
        Ok(hunks) => hunks,
        Err(error) => return Ok(PatchOutcome::failure(&error.to_string())),
    };
    match apply_hunks(files, cwd, hunks, gate).await {
        Ok(affected) => Ok(PatchOutcome {
            exit_code: 0,
            stdout: affected.summary(),
            stderr: String::new(),
        }),
        Err(Failure::Rejected(message)) => Ok(PatchOutcome::failure(&message)),
        Err(Failure::Sandbox(error)) => Err(error),
    }
}

/// Why applying the hunks stopped.
enum Failure {
    /// A hunk does not apply, for the reason given.
    Rejected(String),
    /// The sandbox failed.
    Sandbox(SandboxError),
}

/// The files a patch changed, with their paths as the patch spells them.
#[derive(Default)]
struct AffectedPaths {
    added: Vec<String>,
    modified: Vec<String>,
    deleted: Vec<String>,
}

impl AffectedPaths {
    /// Codex's `print_summary` output.
    fn summary(&self) -> String {
        let changes = self
            .added
            .iter()
            .map(|path| ("A", path))
            .chain(self.modified.iter().map(|path| ("M", path)))
            .chain(self.deleted.iter().map(|path| ("D", path)));
        let mut summary = String::from("Success. Updated the following files:\n");
        for (kind, path) in changes {
            summary.push_str(kind);
            summary.push(' ');
            summary.push_str(path);
            summary.push('\n');
        }
        summary
    }
}

async fn apply_hunks(
    files: &impl PatchFiles,
    cwd: &str,
    hunks: Vec<Hunk>,
    gate: EditGate<'_>,
) -> std::result::Result<AffectedPaths, Failure> {
    if hunks.is_empty() {
        return Err(Failure::Rejected("No files were modified.".to_owned()));
    }

    let mut affected = AffectedPaths::default();
    let mut budget = MatchBudget::new();
    for hunk in hunks {
        match hunk {
            Hunk::Add { path, contents } => {
                write(files, &resolve(cwd, &path), contents).await?;
                affected.added.push(path);
            }
            Hunk::Delete { path } => {
                let target = resolve(cwd, &path);
                remove(files, &target, format!("Failed to delete file {target}")).await?;
                affected.deleted.push(path);
            }
            Hunk::Update {
                path,
                move_path,
                chunks,
            } => {
                let source = resolve(cwd, &path);
                let original = read_text(files, &source).await?;
                let new_contents = update(original, &source, chunks, &mut budget, gate).await?;
                match move_path {
                    Some(destination) => {
                        let target = resolve(cwd, &destination);
                        move_file(files, &source, &target, new_contents).await?;
                        affected.modified.push(destination);
                    }
                    None => {
                        write(files, &source, new_contents).await?;
                        affected.modified.push(path);
                    }
                }
            }
        }
    }
    Ok(affected)
}

/// The text of the file at `path` after applying `chunks` to its `original`
/// text, which spends `budget`. Matching can take up to the budget's worth
/// of CPU time, so it runs on a blocking thread rather than an async worker.
/// It runs in a slot from `gate`, which it keeps until it finishes, even
/// when the call stops waiting for it.
async fn update(
    original: String,
    path: &str,
    chunks: Vec<UpdateFileChunk>,
    budget: &mut MatchBudget,
    gate: EditGate<'_>,
) -> std::result::Result<String, Failure> {
    let slot = gate.enter().await.map_err(Failure::Sandbox)?;
    let owned_path = path.to_owned();
    let mut left = *budget;
    let (updated, left) = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let updated = file_update::derive_new_contents(&original, &owned_path, &chunks, &mut left);
        (updated, left)
    })
    .await
    .map_err(|error| Failure::Sandbox(SandboxError::Io(error.into())))?;
    *budget = left;
    updated.map_err(Failure::Rejected)
}

/// Write the updated `contents` of `source` to `target` and remove `source`,
/// unless `target` turns out to be `source` itself: the same path once `.`
/// and repeated slashes are removed, or, as the sandbox reports once
/// `target` is written, the same file, as for a link to `source` or a path
/// through `..` that leads back to it.
async fn move_file(
    files: &impl PatchFiles,
    source: &str,
    target: &str,
    contents: String,
) -> std::result::Result<(), Failure> {
    if normalize(source) == normalize(target) {
        return write(files, source, contents).await;
    }
    write(files, target, contents).await?;
    let same = files.same_file(source, target).await.map_err(|error| {
        sandbox_failure(format!("Failed to compare {target} with {source}"), error)
    })?;
    if same {
        return Ok(());
    }
    remove(files, source, format!("Failed to remove original {source}")).await
}

/// The absolute `path` without `.` components and repeated slashes. `..`
/// stays: whether `dir/..` is the directory holding `dir` depends on
/// whether `dir` is a symbolic link.
fn normalize(path: &str) -> String {
    let parts: Vec<&str> = path
        .split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .collect();
    format!("/{}", parts.join("/"))
}

/// The text of the file to update at `path`. A file over [`EDIT_LINE_LIMIT`]
/// lines is refused, counted before any per-line structure is built.
async fn read_text(files: &impl PatchFiles, path: &str) -> std::result::Result<String, Failure> {
    let context = format!("Failed to read file to update {path}");
    let reason = match files.read(path).await {
        Ok(FileRead::Contents(bytes)) => match String::from_utf8(bytes) {
            Ok(text) => match text_file::line_count(&text) {
                lines if lines > EDIT_LINE_LIMIT => format!(
                    "the file has {lines} lines, more than the {EDIT_LINE_LIMIT} a patch updates"
                ),
                _ => return Ok(text),
            },
            Err(_) => "stream did not contain valid UTF-8".to_owned(),
        },
        Ok(FileRead::Missing) => "No such file or directory".to_owned(),
        Ok(FileRead::TooLarge { size }) => format!("the file is too large ({size} bytes)"),
        Err(error) => return Err(sandbox_failure(context, error)),
    };
    Err(Failure::Rejected(format!("{context}: {reason}")))
}

async fn write(
    files: &impl PatchFiles,
    path: &str,
    contents: String,
) -> std::result::Result<(), Failure> {
    files
        .write(path, contents.into_bytes())
        .await
        .map_err(|error| sandbox_failure(format!("Failed to write file {path}"), error))
}

/// Remove the file at `path`; a missing file fails with `context`.
async fn remove(
    files: &impl PatchFiles,
    path: &str,
    context: String,
) -> std::result::Result<(), Failure> {
    match files.delete(path).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(Failure::Rejected(format!(
            "{context}: No such file or directory"
        ))),
        Err(error) => Err(sandbox_failure(context, error)),
    }
}

/// A refusal inside the sandbox fails the hunk with `context` and the
/// sandbox's reason; any other sandbox error ends the patch.
fn sandbox_failure(context: String, error: SandboxError) -> Failure {
    match error {
        SandboxError::Refused(reason) => Failure::Rejected(format!("{context}: {reason}")),
        error => Failure::Sandbox(error),
    }
}
