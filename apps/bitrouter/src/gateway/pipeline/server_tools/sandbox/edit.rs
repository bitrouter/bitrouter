//! The text editor: Anthropic's client `text_editor` tool
//! (`str_replace_based_edit_tool`) and the hosted `text_editor_code_execution`,
//! run by the gateway through the sandbox's file operations. The sandbox image
//! needs nothing installed for it.
//!
//! Outcomes follow the hosted result shapes measured against Anthropic's
//! `code_execution_20260521`: a view returns the text and its line counts, an
//! edit returns one unified diff hunk with three lines of context, and a
//! failure carries a hosted error code.
//!
//! The editor and `apply_patch` build structures with an entry per line of a
//! whole file in gateway memory. A file over [`EDIT_LINE_LIMIT`] lines is
//! refused before they are built, and at most [`EDIT_SLOTS`] edits and
//! patches across the gateway build them at once (see [`EditSlots`]).

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use super::driver::SandboxError;
use super::exec::{EDIT_FILE_LIMIT, FileRead, PathKind, Sandbox};

/// Lines of context around an edit's hunk.
const CONTEXT_LINES: usize = 3;
/// Lines a failed `str_replace` lists when `old_str` occurs on several.
const LISTED_LINES: usize = 10;

/// Most lines a file may have for the editor's `view`, `str_replace` and
/// `insert`, or for a patch to update it. Their per-line structures cost
/// about 130 MB for a 10 MiB file of a million lines in a debug build, where
/// ten million one-byte lines cost almost 1 GB. Every 10 MiB file whose lines
/// average ten bytes or more is within the limit, as are nearly all source
/// and data files.
pub const EDIT_LINE_LIMIT: usize = 1_000_000;

/// Edits and patches that may work on file text at once across the gateway:
/// the per-line work of an ordinary file takes milliseconds, and two at the
/// line limit stay under 300 MB.
pub const EDIT_SLOTS: usize = 2;

/// The gateway's slots for working on file text, shared by every call in
/// every container (see [`EDIT_SLOTS`]). A call takes one after it has read
/// its file and gives it back before it writes, so a slot is never held
/// while the sandbox works.
#[derive(Debug, Clone)]
pub struct EditSlots(Arc<Semaphore>);

impl Default for EditSlots {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(EDIT_SLOTS)))
    }
}

impl EditSlots {
    /// The way into these slots of a call that stops at `deadline`.
    pub fn until(&self, deadline: Instant) -> EditGate<'_> {
        EditGate {
            slots: self,
            deadline,
        }
    }
}

/// A call's way into the gateway's [`EditSlots`]: it waits for a slot until
/// its deadline.
#[derive(Debug, Clone, Copy)]
pub struct EditGate<'a> {
    slots: &'a EditSlots,
    deadline: Instant,
}

impl EditGate<'_> {
    /// Wait for a slot, which is held until the permit is dropped. Past the
    /// call's deadline the call fails with a sandbox error, having changed
    /// nothing since its last write.
    pub async fn enter(self) -> Result<OwnedSemaphorePermit, SandboxError> {
        match tokio::time::timeout_at(self.deadline, self.slots.0.clone().acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            Ok(Err(_)) => Err(SandboxError::Unavailable(
                "the gateway's edit slots are closed".into(),
            )),
            Err(_) => Err(SandboxError::Unavailable(format!(
                "the call ran out of time waiting for one of the gateway's {EDIT_SLOTS} slots \
                 for editing files"
            ))),
        }
    }
}

/// One text editor command, as the tool input carries it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum EditCommand {
    /// Show a file, or a range of its lines, or list a directory.
    View {
        /// The file or directory.
        path: String,
        /// First and last line, 1-based and inclusive; `-1` ends at the end.
        #[serde(default)]
        view_range: Option<(i64, i64)>,
    },
    /// Create or overwrite a file.
    Create {
        /// The file.
        path: String,
        /// Its new contents.
        file_text: String,
    },
    /// Replace the single occurrence of `old_str`.
    StrReplace {
        /// The file.
        path: String,
        /// Text that must occur exactly once.
        old_str: String,
        /// Its replacement.
        #[serde(default)]
        new_str: String,
    },
    /// Insert text after a line.
    Insert {
        /// The file.
        path: String,
        /// The line to insert after; 0 inserts at the start.
        insert_line: u64,
        /// The text to insert. Older tool versions call it `new_str`.
        #[serde(alias = "new_str")]
        insert_text: String,
    },
}

impl EditCommand {
    /// Parse a tool input. A malformed input is an `invalid_tool_input`
    /// failure, reported to the model rather than refused.
    pub fn from_input(input: &serde_json::Value) -> Result<Self, EditError> {
        serde_json::from_value(input.clone()).map_err(|error| EditError::invalid(error.to_string()))
    }

    /// The command's name, as the input's `command` spells it.
    pub fn name(&self) -> &'static str {
        match self {
            Self::View { .. } => "view",
            Self::Create { .. } => "create",
            Self::StrReplace { .. } => "str_replace",
            Self::Insert { .. } => "insert",
        }
    }

    /// The file or directory the command names, as the input spells it.
    pub fn path(&self) -> &str {
        match self {
            Self::View { path, .. }
            | Self::Create { path, .. }
            | Self::StrReplace { path, .. }
            | Self::Insert { path, .. } => path,
        }
    }
}

/// The hosted error codes the editor reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditErrorCode {
    /// The input is malformed or does not apply to the file.
    InvalidToolInput,
    /// The file does not exist.
    FileNotFound,
}

impl EditErrorCode {
    /// The hosted wire value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidToolInput => "invalid_tool_input",
            Self::FileNotFound => "file_not_found",
        }
    }

    /// The code with the hosted wire value `value`.
    pub fn parse(value: &str) -> Option<Self> {
        [Self::InvalidToolInput, Self::FileNotFound]
            .into_iter()
            .find(|code| code.as_str() == value)
    }
}

/// A failed command, reported to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditError {
    /// The hosted error code.
    pub code: EditErrorCode,
    /// What went wrong.
    pub message: String,
}

impl EditError {
    /// An `invalid_tool_input` failure.
    pub(super) fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: EditErrorCode::InvalidToolInput,
            message: message.into(),
        }
    }

    fn not_found(path: &str) -> Self {
        Self {
            code: EditErrorCode::FileNotFound,
            message: format!("The path {path} does not exist."),
        }
    }
}

/// One unified diff hunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    /// First old line shown, 1-based.
    pub old_start: u64,
    /// Old lines shown.
    pub old_lines: u64,
    /// First new line shown, 1-based.
    pub new_start: u64,
    /// New lines shown.
    pub new_lines: u64,
    /// The lines, each prefixed with ` `, `-` or `+`.
    pub lines: Vec<String>,
}

/// A finished command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditOutcome {
    /// Text shown by `view`.
    View(View),
    /// A file was written by `create`.
    Created {
        /// Whether a file already existed.
        is_file_update: bool,
    },
    /// A file was edited by `str_replace` or `insert`.
    Edited(Hunk),
    /// The command failed.
    Failed(EditError),
}

/// Text shown by `view`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    /// The shown lines, joined by `\n`.
    pub content: String,
    /// Lines shown.
    pub num_lines: u64,
    /// First line shown, 1-based.
    pub start_line: u64,
    /// Lines in the whole text.
    pub total_lines: u64,
    /// Whether the path is a directory, whose listing is the text.
    pub directory: bool,
}

impl View {
    /// Whether the cap cut the view (see [`capped`]): its content then ends
    /// with a marker line, which `num_lines` does not count.
    pub fn truncated(&self) -> bool {
        self.content.split('\n').count() as u64 > self.num_lines
    }
}

/// Run `command` in `sandbox`. Relative paths resolve against `cwd`, and a
/// `view` shows at most `cap` characters (see [`capped`]). The work on a
/// file's lines waits for a slot at `gate`. Driver failures, and a call out
/// of time for a slot, are errors; everything about the file itself is an
/// outcome.
pub async fn run(
    sandbox: &Sandbox,
    cwd: &str,
    command: &EditCommand,
    cap: usize,
    gate: EditGate<'_>,
) -> Result<EditOutcome, SandboxError> {
    let outcome = match command {
        EditCommand::View { path, view_range } => {
            let path = resolve(cwd, path);
            match sandbox.path_kind(&path).await? {
                PathKind::Missing => Err(EditError::not_found(&path)),
                PathKind::Directory if view_range.is_some() => Err(EditError::invalid(
                    "view_range is not allowed when path points to a directory",
                )),
                PathKind::Directory => {
                    let listing = sandbox.list_directory(&path, cap).await?;
                    view(&listing.text, None).map(|view| {
                        let view = View {
                            directory: true,
                            total_lines: listing.entries.saturating_add(1),
                            ..view
                        };
                        EditOutcome::View(capped(view, cap, listing.bytes))
                    })
                }
                PathKind::Other => Err(EditError::invalid(format!(
                    "{path} is not a regular file or directory"
                ))),
                PathKind::File => match read_text(sandbox, &path).await? {
                    Ok(text) => {
                        let _slot = gate.enter().await?;
                        view(&text, *view_range).map(|view| {
                            let total = view.content.len() as u64;
                            EditOutcome::View(capped(view, cap, total))
                        })
                    }
                    Err(error) => Err(error),
                },
            }
        }
        EditCommand::Create { path, file_text } => {
            let path = resolve(cwd, path);
            match sandbox.path_kind(&path).await? {
                PathKind::Directory | PathKind::Other => {
                    Err(EditError::invalid(format!("{path} is not a regular file")))
                }
                kind => match write(sandbox, &path, file_text).await? {
                    Ok(()) => Ok(EditOutcome::Created {
                        is_file_update: kind == PathKind::File,
                    }),
                    Err(error) => Err(error),
                },
            }
        }
        EditCommand::StrReplace {
            path,
            old_str,
            new_str,
        } => {
            let path = resolve(cwd, path);
            edit(sandbox, &path, gate, |text| {
                replace(text, old_str, new_str, &path)
            })
            .await?
        }
        EditCommand::Insert {
            path,
            insert_line,
            insert_text,
        } => {
            let path = resolve(cwd, path);
            edit(sandbox, &path, gate, |text| {
                insert(text, *insert_line, insert_text)
            })
            .await?
        }
    };
    Ok(outcome.unwrap_or_else(EditOutcome::Failed))
}

/// Read a file, apply `change` to its text in a slot from `gate` and write
/// the result back.
async fn edit(
    sandbox: &Sandbox,
    path: &str,
    gate: EditGate<'_>,
    change: impl FnOnce(&str) -> Result<(String, Hunk), EditError>,
) -> Result<Result<EditOutcome, EditError>, SandboxError> {
    let text = match read_text(sandbox, path).await? {
        Ok(text) => text,
        Err(error) => return Ok(Err(error)),
    };
    let changed = {
        let _slot = gate.enter().await?;
        change(&text)
    };
    let (changed, hunk) = match changed {
        Ok(result) => result,
        Err(error) => return Ok(Err(error)),
    };
    Ok(write(sandbox, path, &changed)
        .await?
        .map(|()| EditOutcome::Edited(hunk)))
}

/// A file's text, or why it cannot be edited as text: it is missing, over
/// [`EDIT_FILE_LIMIT`] bytes, not UTF-8, or over [`EDIT_LINE_LIMIT`] lines,
/// counted before any per-line structure is built.
async fn read_text(
    sandbox: &Sandbox,
    path: &str,
) -> Result<Result<String, EditError>, SandboxError> {
    let contents = match sandbox.read_file(path, EDIT_FILE_LIMIT).await {
        Ok(FileRead::Contents(contents)) => contents,
        Ok(FileRead::Missing) => return Ok(Err(EditError::not_found(path))),
        Ok(FileRead::TooLarge { size }) => {
            return Ok(Err(EditError::invalid(format!(
                "{path} is {size} bytes, more than the {EDIT_FILE_LIMIT} bytes the editor reads"
            ))));
        }
        Err(SandboxError::Refused(message)) => return Ok(Err(EditError::invalid(message))),
        Err(error) => return Err(error),
    };
    let Ok(text) = String::from_utf8(contents) else {
        return Ok(Err(EditError::invalid(format!(
            "{path} is not a UTF-8 text file"
        ))));
    };
    // The lines `view` counts: the pieces between `\n`.
    let lines = text.matches('\n').count().saturating_add(1);
    if lines > EDIT_LINE_LIMIT {
        return Ok(Err(EditError::invalid(format!(
            "{path} has {lines} lines, more than the {EDIT_LINE_LIMIT} lines the editor reads"
        ))));
    }
    Ok(Ok(text))
}

async fn write(
    sandbox: &Sandbox,
    path: &str,
    text: &str,
) -> Result<Result<(), EditError>, SandboxError> {
    match sandbox.write_file(path, text.as_bytes().to_vec()).await {
        Ok(()) => Ok(Ok(())),
        Err(SandboxError::Refused(message)) => Ok(Err(EditError::invalid(message))),
        Err(error) => Err(error),
    }
}

/// `path` against `cwd` unless it is absolute.
pub(super) fn resolve(cwd: &str, path: &str) -> String {
    if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("{}/{path}", cwd.trim_end_matches('/'))
    }
}

/// The lines `range` selects from `text`. Lines are the pieces between `\n`,
/// so a text ending in a newline has an empty last line, as the hosted tool
/// counts them.
fn view(text: &str, range: Option<(i64, i64)>) -> Result<View, EditError> {
    let lines: Vec<&str> = text.split('\n').collect();
    let total = lines.len() as u64;
    let Some((start, end)) = range else {
        return Ok(View {
            content: text.to_owned(),
            num_lines: total,
            start_line: 1,
            total_lines: total,
            directory: false,
        });
    };
    let end = if end == -1 { total as i64 } else { end };
    if start < 1 || start as u64 > total || end < start || end as u64 > total {
        return Err(EditError::invalid(format!(
            "Invalid view_range [{start}, {end}]: lines run from 1 to {total}"
        )));
    }
    let (first, last) = (start as usize - 1, end as usize);
    Ok(View {
        content: lines[first..last].join("\n"),
        num_lines: (last - first) as u64,
        start_line: start as u64,
        total_lines: total,
        directory: false,
    })
}

/// `view` showing at most `cap` characters, where its content is the first
/// bytes of a text `total` bytes long: a file's lines, or a directory
/// listing fetched in part.
///
/// Anthropic's reference editor keeps the start of a long view, so a view
/// past the cap keeps its whole lines from the start, or only the start of
/// its first line when that alone is longer. One marker line follows, which
/// `num_lines` does not count, naming the bytes left out.
fn capped(view: View, cap: usize, total: u64) -> View {
    let content = view.content.as_str();
    let head = content
        .char_indices()
        .nth(cap)
        .map_or(content, |(end, _)| &content[..end]);
    if head.len() == content.len() && content.len() as u64 >= total {
        return view;
    }
    let kept = if content[head.len()..].starts_with('\n') {
        head
    } else {
        head.rfind('\n').map_or(head, |end| &head[..end])
    };
    let omitted = total.saturating_sub(kept.len() as u64);
    let more = if view.directory {
        "view a subdirectory to see more"
    } else {
        "use view_range to see more"
    };
    let num_lines = kept.split('\n').count() as u64;
    let content = format!("{kept}\n[... {omitted} bytes omitted; {more} ...]");
    View {
        content,
        num_lines,
        ..view
    }
}

/// Replace the single occurrence of `old` with `new`.
fn replace(text: &str, old: &str, new: &str, path: &str) -> Result<(String, Hunk), EditError> {
    if old.is_empty() {
        return Err(EditError::invalid("old_str must not be empty"));
    }
    let mut occurrences = text.match_indices(old).map(|(at, _)| at);
    let Some(first) = occurrences.next() else {
        return Err(EditError::invalid(format!(
            "No replacement was performed, old_str did not appear verbatim in {path}."
        )));
    };
    let Some(second) = occurrences.next() else {
        let changed = format!("{}{new}{}", &text[..first], &text[first + old.len()..]);
        let hunk = hunk(text, &changed);
        return Ok((changed, hunk));
    };
    Err(EditError::invalid(format!(
        "No replacement was performed. Multiple occurrences of old_str in lines {}. \
         Please ensure it is unique.",
        occurrence_lines(text, [first, second].into_iter().chain(occurrences))
    )))
}

/// The lines, 1-based, on which the occurrences starting at the ascending
/// byte offsets `starts` begin: the first [`LISTED_LINES`] of them, then how
/// many more there are. One pass over `text`, however many occurrences.
fn occurrence_lines(text: &str, starts: impl Iterator<Item = usize>) -> String {
    let (mut listed, mut more) = (Vec::new(), 0_usize);
    let (mut line, mut last, mut scanned) = (1, 0, 0);
    for start in starts {
        line += text.as_bytes()[scanned..start]
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count();
        scanned = start;
        if line == last {
            continue;
        }
        last = line;
        if listed.len() < LISTED_LINES {
            listed.push(line.to_string());
        } else {
            more += 1;
        }
    }
    let listed = listed.join(", ");
    if more == 0 {
        listed
    } else {
        format!("{listed} and {more} more")
    }
}

/// Insert `inserted` after line `after` (0 inserts at the start).
fn insert(text: &str, after: u64, inserted: &str) -> Result<(String, Hunk), EditError> {
    let mut lines: Vec<&str> = text.split('\n').collect();
    let count = lines.len() as u64;
    if after > count {
        return Err(EditError::invalid(format!(
            "Invalid insert_line {after}: it must be between 0 and {count}"
        )));
    }
    let at = after as usize;
    lines.splice(at..at, inserted.split('\n'));
    let changed = lines.join("\n");
    let hunk = hunk(text, &changed);
    Ok((changed, hunk))
}

/// The hunk between two texts that differ in one contiguous region, with up
/// to [`CONTEXT_LINES`] lines of context on each side.
fn hunk(old: &str, new: &str) -> Hunk {
    let (old, new): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let prefix = old
        .iter()
        .zip(&new)
        .take_while(|(left, right)| left == right)
        .count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    let before = prefix.min(CONTEXT_LINES);
    let after = suffix.min(CONTEXT_LINES);
    let (old_end, new_end) = (old.len() - suffix, new.len() - suffix);
    let mut lines: Vec<String> = old[prefix - before..prefix]
        .iter()
        .map(|line| format!(" {line}"))
        .collect();
    lines.extend(old[prefix..old_end].iter().map(|line| format!("-{line}")));
    lines.extend(new[prefix..new_end].iter().map(|line| format!("+{line}")));
    lines.extend(
        old[old_end..old_end + after]
            .iter()
            .map(|line| format!(" {line}")),
    );
    let start = (prefix - before + 1) as u64;
    Hunk {
        old_start: start,
        old_lines: (before + old_end - prefix + after) as u64,
        new_start: start,
        new_lines: (before + new_end - prefix + after) as u64,
        lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_parse_from_tool_inputs() {
        let parse = |input: serde_json::Value| EditCommand::from_input(&input);
        assert_eq!(
            parse(serde_json::json!({"command": "view", "path": "/a", "view_range": [2, -1]})),
            Ok(EditCommand::View {
                path: "/a".into(),
                view_range: Some((2, -1)),
            })
        );
        assert_eq!(
            parse(
                serde_json::json!({"command": "insert", "path": "/a", "insert_line": 1, "new_str": "x"})
            ),
            Ok(EditCommand::Insert {
                path: "/a".into(),
                insert_line: 1,
                insert_text: "x".into(),
            })
        );
        for invalid in [
            serde_json::json!({"command": "undo_edit", "path": "/a"}),
            serde_json::json!({"command": "create", "path": "/a"}),
        ] {
            let error = parse(invalid).err().map(|error| error.code);
            assert_eq!(error, Some(EditErrorCode::InvalidToolInput));
        }
    }

    #[test]
    fn a_view_counts_lines_as_the_hosted_tool_does() {
        assert_eq!(
            view("alpha\nbeta\ngamma\n", None),
            Ok(View {
                content: "alpha\nbeta\ngamma\n".into(),
                num_lines: 4,
                start_line: 1,
                total_lines: 4,
                directory: false,
            })
        );
        assert_eq!(
            view("alpha\nbeta\ngamma\n", Some((2, -1))),
            Ok(View {
                content: "beta\ngamma\n".into(),
                num_lines: 3,
                start_line: 2,
                total_lines: 4,
                directory: false,
            })
        );
        assert_eq!(
            view("alpha\nbeta\ngamma\n", Some((2, 2))).map(|view| view.content),
            Ok("beta".into())
        );
        for range in [(0, 1), (5, 5), (3, 2), (1, 9)] {
            assert!(
                view("alpha\nbeta\ngamma\n", Some(range)).is_err(),
                "{range:?}"
            );
        }
    }

    #[test]
    fn views_past_the_cap_keep_whole_lines_from_the_start() -> Result<(), EditError> {
        let file = view("alpha\nbeta\ngamma\n", None)?;
        assert_eq!(capped(file.clone(), 17, 17), file);
        assert!(!file.truncated());
        assert!(!view("alpha\nbeta\ngamma\n", Some((2, 3)))?.truncated());
        let cut = capped(file.clone(), 12, 17);
        assert!(cut.truncated());
        assert_eq!(
            (cut.content.as_str(), cut.num_lines, cut.total_lines),
            (
                "alpha\nbeta\n[... 7 bytes omitted; use view_range to see more ...]",
                2,
                4
            )
        );
        assert_eq!(
            capped(file, 9, 17).content,
            "alpha\n[... 12 bytes omitted; use view_range to see more ...]"
        );
        // A first line longer than the cap keeps its start.
        let long = capped(view("abcdefgh\nij", None)?, 3, 11);
        assert_eq!(
            (long.content.as_str(), long.num_lines),
            (
                "abc\n[... 8 bytes omitted; use view_range to see more ...]",
                1
            )
        );
        // A listing fetched in part drops the entry the fetch cut.
        let listing = View {
            directory: true,
            ..view("/d\n/d/a\n/d/b", None)?
        };
        let listing = capped(listing, 100, 40);
        assert_eq!(
            (listing.content.as_str(), listing.num_lines),
            (
                "/d\n/d/a\n[... 33 bytes omitted; view a subdirectory to see more ...]",
                2
            )
        );
        Ok(())
    }

    #[test]
    fn a_replacement_reports_the_measured_hunk() -> Result<(), EditError> {
        let (changed, hunk) = replace("alpha\nbeta\ngamma\n", "beta", "BETA", "/tmp/ed.txt")?;
        assert_eq!(changed, "alpha\nBETA\ngamma\n");
        assert_eq!(
            hunk,
            Hunk {
                old_start: 1,
                old_lines: 3,
                new_start: 1,
                new_lines: 3,
                lines: vec![
                    " alpha".into(),
                    "-beta".into(),
                    "+BETA".into(),
                    " gamma".into()
                ],
            }
        );
        Ok(())
    }

    #[test]
    fn hunks_keep_three_lines_of_context() -> Result<(), EditError> {
        let text: String = (1..=10).map(|line| format!("{line}\n")).collect();
        let (_, hunk) = replace(&text, "6\n7\n", "six\n", "/f")?;
        assert_eq!((hunk.old_start, hunk.old_lines), (3, 8));
        assert_eq!((hunk.new_start, hunk.new_lines), (3, 7));
        assert_eq!(
            hunk.lines,
            [" 3", " 4", " 5", "-6", "-7", "+six", " 8", " 9", " 10"]
        );
        Ok(())
    }

    #[test]
    fn a_replacement_needs_exactly_one_occurrence() {
        let missing = replace("a\nb\n", "c", "d", "/f").err();
        assert!(missing.is_some_and(|error| error.message.contains("did not appear verbatim")));
        let repeated = replace("x\ny\nx\n", "x", "z", "/f").err();
        assert!(repeated.is_some_and(|error| error.message.contains("lines 1, 3")));
        assert!(replace("a", "", "b", "/f").is_err());
    }

    #[test]
    fn many_occurrences_list_ten_lines_and_count_the_rest() {
        let text = format!("{}\n", "a".repeat(99)).repeat(4_000);
        let started = std::time::Instant::now();
        let error = replace(&text, "a", "b", "/f").err();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(
            error.map(|error| error.message),
            Some(
                "No replacement was performed. Multiple occurrences of old_str in lines \
                 1, 2, 3, 4, 5, 6, 7, 8, 9, 10 and 3990 more. Please ensure it is unique."
                    .to_owned()
            )
        );
    }

    #[test]
    fn inserts_go_after_the_given_line() -> Result<(), EditError> {
        assert_eq!(insert("a\nb\n", 0, "x")?.0, "x\na\nb\n");
        let (changed, hunk) = insert("a\nb\n", 1, "x\ny")?;
        assert_eq!(changed, "a\nx\ny\nb\n");
        assert_eq!(hunk.lines, [" a", "+x", "+y", " b"]);
        assert_eq!(insert("a\nb\n", 2, "x")?.0, "a\nb\nx\n");
        assert!(insert("a\nb\n", 4, "x").is_err());
        Ok(())
    }

    #[test]
    fn relative_paths_resolve_against_the_working_directory() {
        assert_eq!(resolve("/mnt/data/", "notes.txt"), "/mnt/data/notes.txt");
        assert_eq!(resolve("/", "notes.txt"), "/notes.txt");
        assert_eq!(resolve("/mnt/data", "/etc/hosts"), "/etc/hosts");
    }
}
