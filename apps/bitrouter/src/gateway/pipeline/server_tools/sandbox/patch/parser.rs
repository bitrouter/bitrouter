//! Parses a V4A patch into a list of hunks. It does not check that the patch
//! can be applied to the files.
//!
//! OpenAI Codex is Copyright 2025 OpenAI and licensed under Apache-2.0; see
//! the repository's `NOTICE`.
//!
//! Copied from openai/codex `codex-rs/apply-patch/src/parser.rs` at
//! 7b3de6304154ea7cbc4575f9e7d9b96a617d2a3d, the last revision before Codex
//! parsed patches with its streaming parser (Apache-2.0). Changes:
//!
//! - Only lenient batch parsing remains. The streaming mode, the strict-mode
//!   switch, `ApplyPatchArgs` and `Hunk::resolve_path`/`Hunk::path` are gone,
//!   and [`parse_patch`] returns the hunks.
//! - Paths are `String`s. They name POSIX paths inside a sandbox.
//! - The [`Hunk`] variants are `Add`, `Delete` and `Update`, so the enum needs
//!   no `clippy::enum_variant_names` exception.
//! - [`UpdateFileChunk`] records which of its lines are context, as Codex's
//!   parser does at dea51a32737c50287a7e211404691d1c3fce285b, for the
//!   replacement logic copied from that revision.
//! - [`ParseError`] displays the message Codex's `apply_patch` prints.
//! - Trailing whitespace is ignored on the `@@`, `@@ <context>`,
//!   `*** End of File` and `*** Move to:` lines of an update hunk, as Codex's
//!   streaming parser does at dea51a3. So `@@ ` means no context,
//!   `*** End of File ` is accepted, and neither the context nor the move
//!   path keeps trailing spaces.
//! - The tests are adapted to these changes. The batch parsing cases of
//!   `parser.rs` and `streaming_parser.rs` at dea51a3 are added to check that
//!   this parser agrees with today's Codex.
//!
//! The official Lark grammar for the apply-patch format is:
//!
//! start: begin_patch hunk+ end_patch
//! begin_patch: "*** Begin Patch" LF
//! end_patch: "*** End Patch" LF?
//!
//! hunk: add_hunk | delete_hunk | update_hunk
//! add_hunk: "*** Add File: " filename LF add_line+
//! delete_hunk: "*** Delete File: " filename LF
//! update_hunk: "*** Update File: " filename LF change_move? change?
//! filename: /(.+)/
//! add_line: "+" /(.+)/ LF -> line
//!
//! change_move: "*** Move to: " filename LF
//! change: (change_context | change_line)+ eof_line?
//! change_context: ("@@" | "@@ " /(.+)/) LF
//! change_line: ("+" | "-" | " ") /(.+)/ LF
//! eof_line: "*** End of File" LF
//!
//! The parser below is a little more lenient than the explicit spec and allows for
//! leading/trailing whitespace around patch markers.

use thiserror::Error;

const BEGIN_PATCH_MARKER: &str = "*** Begin Patch";
const END_PATCH_MARKER: &str = "*** End Patch";
const ADD_FILE_MARKER: &str = "*** Add File: ";
const DELETE_FILE_MARKER: &str = "*** Delete File: ";
const UPDATE_FILE_MARKER: &str = "*** Update File: ";
const MOVE_TO_MARKER: &str = "*** Move to: ";
const EOF_MARKER: &str = "*** End of File";
const CHANGE_CONTEXT_MARKER: &str = "@@ ";
const EMPTY_CHANGE_CONTEXT_MARKER: &str = "@@";

#[derive(Debug, PartialEq, Error, Clone)]
pub(super) enum ParseError {
    #[error("Invalid patch: {0}")]
    InvalidPatchError(String),
    #[error("Invalid patch hunk on line {line_number}: {message}")]
    InvalidHunkError { message: String, line_number: usize },
}
use ParseError::*;

#[derive(Debug, PartialEq, Clone)]
pub(super) enum Hunk {
    Add {
        path: String,
        contents: String,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_path: Option<String>,

        /// Chunks should be in order, i.e. the `change_context` of one chunk
        /// should occur later in the file than the previous chunk.
        chunks: Vec<UpdateFileChunk>,
    },
}

use Hunk::*;

#[derive(Debug, Default, PartialEq, Clone)]
pub(super) struct UpdateFileChunk {
    /// A single line of context used to narrow down the position of the chunk
    /// (this is usually a class, method, or function definition.)
    pub(super) change_context: Option<String>,

    /// A contiguous block of lines that should be replaced with `new_lines`.
    /// `old_lines` must occur strictly after `change_context`.
    pub(super) old_lines: Vec<String>,
    pub(super) new_lines: Vec<String>,

    /// Pairs of indices into `old_lines` and `new_lines` that identify lines
    /// parsed as context rather than inferred to be equal by their contents.
    pub(super) context_line_indices: Vec<(usize, usize)>,

    /// If set to true, `old_lines` must occur at the end of the source file.
    /// (Tolerance around trailing newlines should be encouraged.)
    pub(super) is_end_of_file: bool,
}

impl UpdateFileChunk {
    /// Adds a context line to both sides while recording its corresponding
    /// indices so it remains distinguishable from identical changed lines.
    fn push_context_line(&mut self, line: String) {
        self.context_line_indices
            .push((self.old_lines.len(), self.new_lines.len()));
        self.old_lines.push(line.clone());
        self.new_lines.push(line);
    }
}

/// Parses `patch` into hunks.
///
/// Parsing is lenient: a patch wrapped in a heredoc is accepted (see
/// [`check_patch_boundaries_lenient`]). Currently, the only OpenAI model that
/// knowingly requires lenient parsing is gpt-4.1, but Codex allows it for all
/// models, and so does this parser.
pub(super) fn parse_patch(patch: &str) -> Result<Vec<Hunk>, ParseError> {
    let lines: Vec<&str> = patch.trim().lines().collect();
    let hunk_lines = check_patch_boundaries_lenient(&lines)?;

    let mut hunks: Vec<Hunk> = Vec::new();
    let mut remaining_lines = hunk_lines;
    let mut line_number = 2;
    while !remaining_lines.is_empty() {
        let (hunk, hunk_lines) = parse_one_hunk(remaining_lines, line_number)?;
        hunks.push(hunk);
        line_number += hunk_lines;
        remaining_lines = &remaining_lines[hunk_lines..]
    }
    Ok(hunks)
}

/// Checks the start and end lines of the patch text for `apply_patch`,
/// returning an error if they do not match the expected markers.
///
/// If successful, returns the lines between the markers.
fn check_patch_boundaries_strict<'a>(lines: &'a [&'a str]) -> Result<&'a [&'a str], ParseError> {
    let (first_line, last_line) = match lines {
        [] => (None, None),
        [first] => (Some(first), Some(first)),
        [first, .., last] => (Some(first), Some(last)),
    };
    check_start_and_end_lines_strict(first_line, last_line)?;
    Ok(&lines[1..lines.len() - 1])
}

/// GPT-4.1 is known to formulate the `command` array for the `local_shell`
/// tool call for `apply_patch` call using something like the following:
///
/// ```json
/// [
///   "apply_patch",
///   "<<'EOF'\n*** Begin Patch\n*** Update File: README.md\n@@...\n*** End Patch\nEOF\n",
/// ]
/// ```
///
/// This is a problem because `local_shell` is a bit of a misnomer: the
/// `command` is not invoked by passing the arguments to a shell like Bash,
/// but are invoked using something akin to `execvpe(3)`.
///
/// This is significant in this case because where a shell would interpret
/// `<<'EOF'...` as a heredoc and pass the contents via stdin (which is
/// fine, as `apply_patch` is specified to read from stdin if no argument is
/// passed), `execvpe(3)` interprets the heredoc as a literal string. To get
/// the `local_shell` tool to run a command the way shell would, the
/// `command` array must be something like:
///
/// ```json
/// [
///   "bash",
///   "-lc",
///   "apply_patch <<'EOF'\n*** Begin Patch\n*** Update File: README.md\n@@...\n*** End Patch\nEOF\n",
/// ]
/// ```
///
/// In lenient mode, we check if the first line starts with `<<EOF`
/// (possibly quoted) and the last line ends with `EOF`. There must be at least
/// 4 lines total because the heredoc markers take up 2 lines and the patch text
/// must have at least 2 lines.
///
/// If successful, returns the lines of the patch text that contain the patch
/// contents, excluding the heredoc markers.
fn check_patch_boundaries_lenient<'a>(
    original_lines: &'a [&'a str],
) -> Result<&'a [&'a str], ParseError> {
    let original_parse_error = match check_patch_boundaries_strict(original_lines) {
        Ok(lines) => return Ok(lines),
        Err(e) => e,
    };

    match original_lines {
        [first, .., last] => {
            if (first == &"<<EOF" || first == &"<<'EOF'" || first == &"<<\"EOF\"")
                && last.ends_with("EOF")
                && original_lines.len() >= 4
            {
                let inner_lines = &original_lines[1..original_lines.len() - 1];
                check_patch_boundaries_strict(inner_lines)
            } else {
                Err(original_parse_error)
            }
        }
        _ => Err(original_parse_error),
    }
}

fn check_start_and_end_lines_strict(
    first_line: Option<&&str>,
    last_line: Option<&&str>,
) -> Result<(), ParseError> {
    let first_line = first_line.map(|line| line.trim());
    let last_line = last_line.map(|line| line.trim());

    match (first_line, last_line) {
        (Some(first), Some(last)) if first == BEGIN_PATCH_MARKER && last == END_PATCH_MARKER => {
            Ok(())
        }
        (Some(first), _) if first != BEGIN_PATCH_MARKER => Err(InvalidPatchError(String::from(
            "The first line of the patch must be '*** Begin Patch'",
        ))),
        _ => Err(InvalidPatchError(String::from(
            "The last line of the patch must be '*** End Patch'",
        ))),
    }
}

/// Attempts to parse a single hunk from the start of lines.
/// Returns the parsed hunk and the number of lines parsed (or a ParseError).
fn parse_one_hunk(lines: &[&str], line_number: usize) -> Result<(Hunk, usize), ParseError> {
    // Be tolerant of case mismatches and extra padding around marker strings.
    let first_line = lines[0].trim();
    if let Some(path) = first_line.strip_prefix(ADD_FILE_MARKER) {
        // Add File
        let mut contents = String::new();
        let mut parsed_lines = 1;
        for add_line in &lines[1..] {
            if let Some(line_to_add) = add_line.strip_prefix('+') {
                contents.push_str(line_to_add);
                contents.push('\n');
                parsed_lines += 1;
            } else {
                break;
            }
        }
        return Ok((
            Add {
                path: path.to_owned(),
                contents,
            },
            parsed_lines,
        ));
    } else if let Some(path) = first_line.strip_prefix(DELETE_FILE_MARKER) {
        // Delete File
        return Ok((
            Delete {
                path: path.to_owned(),
            },
            1,
        ));
    } else if let Some(path) = first_line.strip_prefix(UPDATE_FILE_MARKER) {
        // Update File
        let mut remaining_lines = &lines[1..];
        let mut parsed_lines = 1;

        // Optional: move file line, ignoring trailing whitespace as Codex's
        // streaming parser does.
        let move_path = remaining_lines
            .first()
            .and_then(|x| x.trim_end().strip_prefix(MOVE_TO_MARKER));

        if move_path.is_some() {
            remaining_lines = &remaining_lines[1..];
            parsed_lines += 1;
        }

        let mut chunks = Vec::new();
        // NOTE: we need to know to stop once we reach the next special marker header.
        while !remaining_lines.is_empty() {
            // Skip over any completely blank lines that may separate chunks.
            if remaining_lines[0].trim().is_empty() {
                parsed_lines += 1;
                remaining_lines = &remaining_lines[1..];
                continue;
            }

            if remaining_lines[0].starts_with('*') {
                break;
            }

            let (chunk, chunk_lines) = parse_update_file_chunk(
                remaining_lines,
                line_number + parsed_lines,
                chunks.is_empty(),
            )?;
            chunks.push(chunk);
            parsed_lines += chunk_lines;
            remaining_lines = &remaining_lines[chunk_lines..]
        }

        if chunks.is_empty() {
            return Err(InvalidHunkError {
                message: format!("Update file hunk for path '{path}' is empty"),
                line_number,
            });
        }

        return Ok((
            Update {
                path: path.to_owned(),
                move_path: move_path.map(str::to_owned),
                chunks,
            },
            parsed_lines,
        ));
    }

    Err(InvalidHunkError {
        message: format!(
            "'{first_line}' is not a valid hunk header. Valid hunk headers: '*** Add File: {{path}}', '*** Delete File: {{path}}', '*** Update File: {{path}}'"
        ),
        line_number,
    })
}

fn parse_update_file_chunk(
    lines: &[&str],
    line_number: usize,
    allow_missing_context: bool,
) -> Result<(UpdateFileChunk, usize), ParseError> {
    if lines.is_empty() {
        return Err(InvalidHunkError {
            message: "Update hunk does not contain any lines".to_string(),
            line_number,
        });
    }
    // If we see an explicit context marker @@ or @@ <context>, consume it; otherwise, optionally
    // allow treating the chunk as starting directly with diff lines. Trailing whitespace after
    // a marker is ignored, as Codex's streaming parser does.
    let marker_line = lines[0].trim_end();
    let (change_context, start_index) = if marker_line == EMPTY_CHANGE_CONTEXT_MARKER {
        (None, 1)
    } else if let Some(context) = marker_line.strip_prefix(CHANGE_CONTEXT_MARKER) {
        (Some(context.to_string()), 1)
    } else {
        if !allow_missing_context {
            return Err(InvalidHunkError {
                message: format!(
                    "Expected update hunk to start with a @@ context marker, got: '{}'",
                    lines[0]
                ),
                line_number,
            });
        }
        (None, 0)
    };
    if start_index >= lines.len() {
        return Err(InvalidHunkError {
            message: "Update hunk does not contain any lines".to_string(),
            line_number: line_number + 1,
        });
    }
    let mut chunk = UpdateFileChunk {
        change_context,
        ..UpdateFileChunk::default()
    };
    let mut parsed_lines = 0;
    for line in &lines[start_index..] {
        match *line {
            eof_line if eof_line.trim_end() == EOF_MARKER => {
                if parsed_lines == 0 {
                    return Err(InvalidHunkError {
                        message: "Update hunk does not contain any lines".to_string(),
                        line_number: line_number + 1,
                    });
                }
                chunk.is_end_of_file = true;
                parsed_lines += 1;
                break;
            }
            line_contents => {
                match line_contents.chars().next() {
                    None => {
                        // Interpret this as an empty line.
                        chunk.push_context_line(String::new());
                    }
                    Some(' ') => {
                        chunk.push_context_line(line_contents[1..].to_string());
                    }
                    Some('+') => {
                        chunk.new_lines.push(line_contents[1..].to_string());
                    }
                    Some('-') => {
                        chunk.old_lines.push(line_contents[1..].to_string());
                    }
                    _ => {
                        if parsed_lines == 0 {
                            return Err(InvalidHunkError {
                                message: format!(
                                    "Unexpected line found in update hunk: '{line_contents}'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)"
                                ),
                                line_number: line_number + 1,
                            });
                        }
                        // Assume this is the start of the next hunk.
                        break;
                    }
                }
                parsed_lines += 1;
            }
        }
    }

    Ok((chunk, parsed_lines + start_index))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|line| (*line).to_owned()).collect()
    }

    /// The strict boundary check, which accepts no heredoc.
    fn check_strict(patch: &str) -> Result<(), ParseError> {
        let lines: Vec<&str> = patch.trim().lines().collect();
        check_patch_boundaries_strict(&lines).map(|_| ())
    }

    #[test]
    fn test_parse_patch() {
        assert_eq!(
            parse_patch("bad"),
            Err(InvalidPatchError(
                "The first line of the patch must be '*** Begin Patch'".to_string()
            ))
        );
        assert_eq!(
            parse_patch("*** Begin Patch\nbad"),
            Err(InvalidPatchError(
                "The last line of the patch must be '*** End Patch'".to_string()
            ))
        );

        assert_eq!(
            parse_patch(concat!(
                "*** Begin Patch",
                " ",
                "\n*** Add File: foo\n+hi\n",
                " ",
                "*** End Patch"
            )),
            Ok(vec![Add {
                path: "foo".to_owned(),
                contents: "hi\n".to_string()
            }])
        );
        assert_eq!(
            parse_patch(
                "*** Begin Patch\n\
                 *** Update File: test.py\n\
                 *** End Patch"
            ),
            Err(InvalidHunkError {
                message: "Update file hunk for path 'test.py' is empty".to_string(),
                line_number: 2,
            })
        );
        assert_eq!(
            parse_patch(
                "*** Begin Patch\n\
                 *** End Patch"
            ),
            Ok(Vec::new())
        );
        assert_eq!(
            parse_patch(
                "*** Begin Patch\n\
                 *** Add File: path/add.py\n\
                 +abc\n\
                 +def\n\
                 *** Delete File: path/delete.py\n\
                 *** Update File: path/update.py\n\
                 *** Move to: path/update2.py\n\
                 @@ def f():\n\
                 -    pass\n\
                 +    return 123\n\
                 *** End Patch"
            ),
            Ok(vec![
                Add {
                    path: "path/add.py".to_owned(),
                    contents: "abc\ndef\n".to_string()
                },
                Delete {
                    path: "path/delete.py".to_owned()
                },
                Update {
                    path: "path/update.py".to_owned(),
                    move_path: Some("path/update2.py".to_owned()),
                    chunks: vec![UpdateFileChunk {
                        change_context: Some("def f():".to_string()),
                        old_lines: vec!["    pass".to_string()],
                        new_lines: vec!["    return 123".to_string()],
                        context_line_indices: vec![],
                        is_end_of_file: false
                    }]
                }
            ])
        );
        // Update hunk followed by another hunk (Add File).
        assert_eq!(
            parse_patch(
                "*** Begin Patch\n\
                 *** Update File: file.py\n\
                 @@\n\
                 +line\n\
                 *** Add File: other.py\n\
                 +content\n\
                 *** End Patch"
            ),
            Ok(vec![
                Update {
                    path: "file.py".to_owned(),
                    move_path: None,
                    chunks: vec![UpdateFileChunk {
                        change_context: None,
                        old_lines: vec![],
                        new_lines: vec!["line".to_string()],
                        context_line_indices: vec![],
                        is_end_of_file: false
                    }],
                },
                Add {
                    path: "other.py".to_owned(),
                    contents: "content\n".to_string()
                }
            ])
        );

        // Update hunk without an explicit @@ header for the first chunk should parse.
        // Use a raw string to preserve the leading space diff marker on the context line.
        assert_eq!(
            parse_patch(
                r#"*** Begin Patch
*** Update File: file2.py
 import foo
+bar
*** End Patch"#
            ),
            Ok(vec![Update {
                path: "file2.py".to_owned(),
                move_path: None,
                chunks: vec![UpdateFileChunk {
                    change_context: None,
                    old_lines: vec!["import foo".to_string()],
                    new_lines: vec!["import foo".to_string(), "bar".to_string()],
                    context_line_indices: vec![(0, 0)],
                    is_end_of_file: false,
                }],
            }])
        );
    }

    /// `test_parse_patch_preserves_end_of_file_marker` at dea51a3, which also
    /// covers `test_streaming_patch_parser_ignores_empty_lines_after_end_of_file`.
    #[test]
    fn test_parse_patch_preserves_end_of_file_marker() {
        let patch = "*** Begin Patch\n*** Update File: file.txt\n@@\n+quux\n*** End of File\n\n*** End Patch";
        assert_eq!(
            parse_patch(patch),
            Ok(vec![Update {
                path: "file.txt".to_owned(),
                move_path: None,
                chunks: vec![UpdateFileChunk {
                    change_context: None,
                    old_lines: Vec::new(),
                    new_lines: vec!["quux".to_string()],
                    context_line_indices: vec![],
                    is_end_of_file: true,
                }],
            }])
        );
    }

    #[test]
    fn test_parse_patch_accepts_relative_and_absolute_hunk_paths() {
        let patch_text = r#"*** Begin Patch
*** Add File: relative-add.py
+content
*** Delete File: /mnt/data/absolute-delete.py
*** Update File: /mnt/data/absolute-update.py
@@
-old
+new
*** End Patch"#;

        assert_eq!(
            parse_patch(patch_text),
            Ok(vec![
                Add {
                    path: "relative-add.py".to_owned(),
                    contents: "content\n".to_string()
                },
                Delete {
                    path: "/mnt/data/absolute-delete.py".to_owned()
                },
                Update {
                    path: "/mnt/data/absolute-update.py".to_owned(),
                    move_path: None,
                    chunks: vec![UpdateFileChunk {
                        change_context: None,
                        old_lines: vec!["old".to_string()],
                        new_lines: vec!["new".to_string()],
                        context_line_indices: vec![],
                        is_end_of_file: false
                    }]
                },
            ])
        );
    }

    #[test]
    fn test_parse_patch_lenient() {
        let patch_text = r#"*** Begin Patch
*** Update File: file2.py
 import foo
+bar
*** End Patch"#;
        let expected_patch = vec![Update {
            path: "file2.py".to_owned(),
            move_path: None,
            chunks: vec![UpdateFileChunk {
                change_context: None,
                old_lines: vec!["import foo".to_string()],
                new_lines: vec!["import foo".to_string(), "bar".to_string()],
                context_line_indices: vec![(0, 0)],
                is_end_of_file: false,
            }],
        }];
        let expected_error =
            InvalidPatchError("The first line of the patch must be '*** Begin Patch'".to_string());

        let patch_text_in_heredoc = format!("<<EOF\n{patch_text}\nEOF\n");
        assert_eq!(
            check_strict(&patch_text_in_heredoc),
            Err(expected_error.clone())
        );
        assert_eq!(
            parse_patch(&patch_text_in_heredoc),
            Ok(expected_patch.clone())
        );

        let patch_text_in_single_quoted_heredoc = format!("<<'EOF'\n{patch_text}\nEOF\n");
        assert_eq!(
            check_strict(&patch_text_in_single_quoted_heredoc),
            Err(expected_error.clone())
        );
        assert_eq!(
            parse_patch(&patch_text_in_single_quoted_heredoc),
            Ok(expected_patch.clone())
        );

        let patch_text_in_double_quoted_heredoc = format!("<<\"EOF\"\n{patch_text}\nEOF\n");
        assert_eq!(
            check_strict(&patch_text_in_double_quoted_heredoc),
            Err(expected_error.clone())
        );
        assert_eq!(
            parse_patch(&patch_text_in_double_quoted_heredoc),
            Ok(expected_patch)
        );

        let patch_text_in_mismatched_quotes_heredoc = format!("<<\"EOF'\n{patch_text}\nEOF\n");
        assert_eq!(
            check_strict(&patch_text_in_mismatched_quotes_heredoc),
            Err(expected_error.clone())
        );
        assert_eq!(
            parse_patch(&patch_text_in_mismatched_quotes_heredoc),
            Err(expected_error.clone())
        );

        let patch_text_with_missing_closing_heredoc =
            "<<EOF\n*** Begin Patch\n*** Update File: file2.py\nEOF\n".to_string();
        assert_eq!(
            check_strict(&patch_text_with_missing_closing_heredoc),
            Err(expected_error)
        );
        assert_eq!(
            parse_patch(&patch_text_with_missing_closing_heredoc),
            Err(InvalidPatchError(
                "The last line of the patch must be '*** End Patch'".to_string()
            ))
        );
    }

    #[test]
    fn test_parse_one_hunk() {
        assert_eq!(
            parse_one_hunk(&["bad"], /*line_number*/ 234),
            Err(InvalidHunkError {
                message: "'bad' is not a valid hunk header. \
                Valid hunk headers: '*** Add File: {path}', '*** Delete File: {path}', '*** Update File: {path}'".to_string(),
                line_number: 234
            })
        );
        // Other edge cases are already covered by tests above/below.
    }

    #[test]
    fn test_update_file_chunk() {
        assert_eq!(
            parse_update_file_chunk(
                &["bad"],
                /*line_number*/ 123,
                /*allow_missing_context*/ false
            ),
            Err(InvalidHunkError {
                message: "Expected update hunk to start with a @@ context marker, got: 'bad'"
                    .to_string(),
                line_number: 123
            })
        );
        assert_eq!(
            parse_update_file_chunk(
                &["@@"],
                /*line_number*/ 123,
                /*allow_missing_context*/ false
            ),
            Err(InvalidHunkError {
                message: "Update hunk does not contain any lines".to_string(),
                line_number: 124
            })
        );
        assert_eq!(
            parse_update_file_chunk(
                &["@@", "bad"],
                /*line_number*/ 123,
                /*allow_missing_context*/ false
            ),
            Err(InvalidHunkError {
                message: "Unexpected line found in update hunk: 'bad'. \
                           Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)".to_string(),
                line_number: 124
            })
        );
        assert_eq!(
            parse_update_file_chunk(
                &["@@", "*** End of File"],
                /*line_number*/ 123,
                /*allow_missing_context*/ false
            ),
            Err(InvalidHunkError {
                message: "Update hunk does not contain any lines".to_string(),
                line_number: 124
            })
        );
        assert_eq!(
            parse_update_file_chunk(
                &[
                    "@@ change_context",
                    "",
                    " context",
                    "-remove",
                    "+add",
                    " context2",
                    "*** End Patch",
                ],
                /*line_number*/ 123,
                /*allow_missing_context*/ false
            ),
            Ok((
                (UpdateFileChunk {
                    change_context: Some("change_context".to_string()),
                    old_lines: vec![
                        "".to_string(),
                        "context".to_string(),
                        "remove".to_string(),
                        "context2".to_string()
                    ],
                    new_lines: vec![
                        "".to_string(),
                        "context".to_string(),
                        "add".to_string(),
                        "context2".to_string()
                    ],
                    context_line_indices: vec![(0, 0), (1, 1), (3, 3)],
                    is_end_of_file: false
                }),
                6
            ))
        );
        assert_eq!(
            parse_update_file_chunk(
                &["@@", "+line", "*** End of File"],
                /*line_number*/ 123,
                /*allow_missing_context*/ false
            ),
            Ok((
                (UpdateFileChunk {
                    change_context: None,
                    old_lines: vec![],
                    new_lines: vec!["line".to_string()],
                    context_line_indices: vec![],
                    is_end_of_file: true
                }),
                3
            ))
        );
    }

    /// The finished patch of
    /// `test_streaming_patch_parser_large_patch_split_by_character` at
    /// dea51a3.
    #[test]
    fn test_parse_patch_large_patch() {
        let patch = "\
*** Begin Patch
*** Add File: docs/release-notes.md
+# Release notes
+
+## CLI
+- Surface apply_patch progress while arguments stream.
+- Keep final patch application gated on the completed tool call.
+- Include file summaries in the progress event payload.
*** Update File: src/config.rs
@@ impl Config
-    pub apply_patch_progress: bool,
+    pub stream_apply_patch_progress: bool,
     pub include_diagnostics: bool,
@@ fn default_progress_interval()
-    Duration::from_millis(500)
+    Duration::from_millis(250)
*** Delete File: src/legacy_patch_progress.rs
*** Update File: crates/cli/src/main.rs
*** Move to: crates/cli/src/bin/codex.rs
@@ fn run()
-    let args = Args::parse();
-    dispatch(args)
+    let cli = Cli::parse();
+    dispatch(cli)
*** Add File: tests/fixtures/apply_patch_progress.json
+{
+  \"type\": \"apply_patch_progress\",
+  \"hunks\": [
+    { \"operation\": \"add\", \"path\": \"docs/release-notes.md\" },
+    { \"operation\": \"update\", \"path\": \"src/config.rs\" }
+  ]
+}
*** Update File: README.md
@@ Development workflow
 Build the Rust workspace before opening a pull request.
+When touching streamed tool calls, include parser coverage for partial input.
+Prefer tests that exercise the exact event payload shape.
*** Delete File: docs/old-apply-patch-progress.md
*** End Patch";

        let hunks = parse_patch(patch).unwrap();
        assert_eq!(
            hunks
                .iter()
                .map(|hunk| match hunk {
                    Add { .. } => "add",
                    Delete { .. } => "delete",
                    Update {
                        move_path: Some(_), ..
                    } => "move-update",
                    Update {
                        move_path: None, ..
                    } => "update",
                })
                .collect::<Vec<_>>(),
            vec![
                "add",
                "update",
                "delete",
                "move-update",
                "add",
                "update",
                "delete"
            ]
        );
    }

    /// `test_parse_patch_environment_id_preamble` at dea51a3 DISAGREES: Codex
    /// later added an `*** Environment ID:` preamble that picks one of several
    /// execution environments. This parser predates it and rejects the line
    /// as a hunk header. A sandbox is the only environment, so the preamble
    /// is not supported.
    #[test]
    fn test_parse_patch_rejects_environment_id_preamble() {
        assert_eq!(
            parse_patch(
                "*** Begin Patch\n\
                 *** Environment ID: remote\n\
                 *** Add File: hello.txt\n\
                 +hello\n\
                 *** End Patch"
            ),
            Err(InvalidHunkError {
                message: "'*** Environment ID: remote' is not a valid hunk header. \
                Valid hunk headers: '*** Add File: {path}', '*** Delete File: {path}', '*** Update File: {path}'".to_string(),
                line_number: 2,
            })
        );
    }

    /// `test_streaming_patch_parser_keeps_indented_update_markers_as_context_lines`
    /// at dea51a3.
    #[test]
    fn test_parse_patch_keeps_indented_update_markers_as_context_lines() {
        assert_eq!(
            parse_patch(
                "\
*** Begin Patch
*** Update File: a.txt
@@
-old a
+new a
 *** Update File: b.txt
@@
-old b
+new b
*** End Patch
",
            ),
            Ok(vec![Update {
                path: "a.txt".to_owned(),
                move_path: None,
                chunks: vec![
                    UpdateFileChunk {
                        change_context: None,
                        old_lines: strings(&["old a", "*** Update File: b.txt"]),
                        new_lines: strings(&["new a", "*** Update File: b.txt"]),
                        context_line_indices: vec![(1, 1)],
                        is_end_of_file: false,
                    },
                    UpdateFileChunk {
                        change_context: None,
                        old_lines: strings(&["old b"]),
                        new_lines: strings(&["new b"]),
                        context_line_indices: vec![],
                        is_end_of_file: false,
                    },
                ],
            }])
        );
    }

    /// `test_streaming_patch_parser_preserves_bare_empty_update_lines` at
    /// dea51a3.
    #[test]
    fn test_parse_patch_preserves_bare_empty_update_lines() {
        let lines = strings(&["context before", "", "context after"]);
        assert_eq!(
            parse_patch(
                "\
*** Begin Patch
*** Update File: file.txt
@@
 context before

 context after
*** End Patch
",
            ),
            Ok(vec![Update {
                path: "file.txt".to_owned(),
                move_path: None,
                chunks: vec![UpdateFileChunk {
                    change_context: None,
                    old_lines: lines.clone(),
                    new_lines: lines,
                    context_line_indices: vec![(0, 0), (1, 1), (2, 2)],
                    is_end_of_file: false,
                }],
            }])
        );
    }

    /// `test_streaming_patch_parser_matches_line_ending_behavior` at dea51a3.
    #[test]
    fn test_parse_patch_matches_line_ending_behavior() {
        let update = |old: &str| {
            Ok(vec![Update {
                path: "file.txt".to_owned(),
                move_path: None,
                chunks: vec![UpdateFileChunk {
                    change_context: None,
                    old_lines: strings(&[old]),
                    new_lines: strings(&["new"]),
                    context_line_indices: vec![],
                    is_end_of_file: false,
                }],
            }])
        };
        assert_eq!(
            parse_patch(
                "*** Begin Patch\r\n*** Update File: file.txt\r\n@@\r\n-old\r\n+new\r\n*** End Patch\r\n"
            ),
            update("old")
        );
        assert_eq!(
            parse_patch(
                "*** Begin Patch\r\n*** Update File: file.txt\r\n@@\r\n-old\r\r\n+new\r\n*** End Patch\r\n"
            ),
            update("old\r")
        );
    }

    /// `test_streaming_patch_parser_finish_processes_final_line_without_newline`
    /// and `test_streaming_patch_parser_rejects_content_after_end_patch` at
    /// dea51a3.
    #[test]
    fn test_parse_patch_end_marker_handling() {
        assert_eq!(
            parse_patch("*** Begin Patch\n*** Add File: file.txt\n+hello\n*** End Patch"),
            Ok(vec![Add {
                path: "file.txt".to_owned(),
                contents: "hello\n".to_string(),
            }])
        );
        assert_eq!(
            parse_patch(
                "*** Begin Patch\n*** Update File: file.txt\n@@\n-old\n+new\n *** End Patch"
            ),
            Ok(vec![Update {
                path: "file.txt".to_owned(),
                move_path: None,
                chunks: vec![UpdateFileChunk {
                    change_context: None,
                    old_lines: strings(&["old"]),
                    new_lines: strings(&["new"]),
                    context_line_indices: vec![],
                    is_end_of_file: false,
                }],
            }])
        );
        assert_eq!(
            parse_patch("*** Begin Patch\n*** Add File: file.txt\n+hello\n"),
            Err(InvalidPatchError(
                "The last line of the patch must be '*** End Patch'".to_string(),
            ))
        );
        assert_eq!(
            parse_patch("*** Begin Patch\n*** Add File: file.txt\n+hello\n*** End Patch\nextra\n"),
            Err(InvalidPatchError(
                "The last line of the patch must be '*** End Patch'".to_string(),
            ))
        );
        assert_eq!(
            parse_patch("*** Begin Patch\n*** Add File: file.txt\n+hello\n*** End Patch\n \t\n"),
            Ok(vec![Add {
                path: "file.txt".to_owned(),
                contents: "hello\n".to_string(),
            }])
        );
    }

    /// The finished-patch cases of `test_streaming_patch_parser_returns_errors`
    /// at dea51a3, each closed with `*** End Patch`.
    #[test]
    fn test_parse_patch_returns_errors() {
        let invalid_header = |header: &str| {
            format!(
                "'{header}' is not a valid hunk header. Valid hunk headers: '*** Add File: {{path}}', '*** Delete File: {{path}}', '*** Update File: {{path}}'"
            )
        };
        let unexpected_line = |line: &str| {
            format!(
                "Unexpected line found in update hunk: '{line}'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)"
            )
        };
        let cases = [
            (
                "bad\n",
                InvalidPatchError("The first line of the patch must be '*** Begin Patch'".into()),
            ),
            (
                "*** Begin Patch\nbad\n*** End Patch",
                InvalidHunkError {
                    message: invalid_header("bad"),
                    line_number: 2,
                },
            ),
            (
                "*** Begin Patch\n*** Add File: file.txt\nbad\n*** End Patch",
                InvalidHunkError {
                    message: invalid_header("bad"),
                    line_number: 3,
                },
            ),
            (
                "*** Begin Patch\n*** Delete File: file.txt\nbad\n*** End Patch",
                InvalidHunkError {
                    message: invalid_header("bad"),
                    line_number: 3,
                },
            ),
            (
                "*** Begin Patch\n*** Update File: file.txt\n*** End Patch\n",
                InvalidHunkError {
                    message: "Update file hunk for path 'file.txt' is empty".into(),
                    line_number: 2,
                },
            ),
            (
                "*** Begin Patch\n*** Update File: old.txt\n*** Move to: new.txt\n*** Delete File: other.txt\n*** End Patch",
                InvalidHunkError {
                    message: "Update file hunk for path 'old.txt' is empty".into(),
                    line_number: 2,
                },
            ),
            (
                "*** Begin Patch\n*** Update File: file.txt\n@@\n*** End Patch\n",
                InvalidHunkError {
                    message: "Update hunk does not contain any lines".into(),
                    line_number: 4,
                },
            ),
            (
                "*** Begin Patch\n*** Update File: file.txt\n@@\n*** End of File\n*** End Patch",
                InvalidHunkError {
                    message: "Update hunk does not contain any lines".into(),
                    line_number: 4,
                },
            ),
            (
                "*** Begin Patch\n*** Update File: file.txt\n@@\n@@\n*** End Patch",
                InvalidHunkError {
                    message: unexpected_line("@@"),
                    line_number: 4,
                },
            ),
            (
                "*** Begin Patch\n*** Update File: file.txt\n@@\n-old\nbad\n*** End Patch",
                InvalidHunkError {
                    message: "Expected update hunk to start with a @@ context marker, got: 'bad'"
                        .into(),
                    line_number: 5,
                },
            ),
            (
                "*** Begin Patch\n*** Update File: file.txt\n@@\n*** Update File: other.txt\n*** End Patch",
                InvalidHunkError {
                    message: unexpected_line("*** Update File: other.txt"),
                    line_number: 4,
                },
            ),
        ];
        for (patch, error) in cases {
            assert_eq!(parse_patch(patch), Err(error), "{patch:?}");
        }
    }

    #[test]
    fn test_parse_errors_display_codex_messages() {
        assert_eq!(
            InvalidPatchError("The first line of the patch must be '*** Begin Patch'".into())
                .to_string(),
            "Invalid patch: The first line of the patch must be '*** Begin Patch'"
        );
        assert_eq!(
            InvalidHunkError {
                message: "Update hunk does not contain any lines".into(),
                line_number: 4,
            }
            .to_string(),
            "Invalid patch hunk on line 4: Update hunk does not contain any lines"
        );
    }

    /// The single chunk of a one-hunk update patch with `body`.
    fn single_chunk(body: &str) -> Result<UpdateFileChunk, String> {
        let patch = format!("*** Begin Patch\n*** Update File: f\n{body}\n*** End Patch");
        match parse_patch(&patch) {
            Ok(hunks) => match hunks.as_slice() {
                [Update { chunks, .. }] => match chunks.as_slice() {
                    [chunk] => Ok(chunk.clone()),
                    other => Err(format!("expected one chunk, got {other:?}")),
                },
                other => Err(format!("expected one update hunk, got {other:?}")),
            },
            Err(error) => Err(error.to_string()),
        }
    }

    fn chunk(change_context: Option<&str>, is_end_of_file: bool) -> UpdateFileChunk {
        UpdateFileChunk {
            change_context: change_context.map(str::to_owned),
            old_lines: strings(&["a"]),
            new_lines: strings(&["b"]),
            context_line_indices: vec![],
            is_end_of_file,
        }
    }

    /// Codex's streaming parser at dea51a3 trims trailing whitespace before
    /// it compares marker lines, so `@@ ` is the bare context marker.
    #[test]
    fn test_parse_patch_bare_context_marker_ignores_trailing_whitespace() {
        assert_eq!(single_chunk("@@ \n-a\n+b"), Ok(chunk(None, false)));
        assert_eq!(single_chunk("@@ \t \n-a\n+b"), Ok(chunk(None, false)));
    }

    #[test]
    fn test_parse_patch_change_context_drops_trailing_whitespace() {
        assert_eq!(
            single_chunk("@@ fn f()  \n-a\n+b"),
            Ok(chunk(Some("fn f()"), false))
        );
        // Only trailing whitespace goes, as in Codex's streaming parser.
        assert_eq!(
            single_chunk("@@  fn f()\t\n-a\n+b"),
            Ok(chunk(Some(" fn f()"), false))
        );
    }

    #[test]
    fn test_parse_patch_end_of_file_marker_ignores_trailing_whitespace() {
        assert_eq!(
            single_chunk("@@\n-a\n+b\n*** End of File  "),
            Ok(chunk(None, true))
        );
    }

    #[test]
    fn test_parse_patch_move_path_drops_trailing_whitespace() {
        assert_eq!(
            parse_patch(
                "*** Begin Patch\n*** Update File: f\n*** Move to: g  \n@@\n-a\n+b\n*** End Patch"
            ),
            Ok(vec![Update {
                path: "f".to_owned(),
                move_path: Some("g".to_owned()),
                chunks: vec![chunk(None, false)],
            }])
        );
    }
}
