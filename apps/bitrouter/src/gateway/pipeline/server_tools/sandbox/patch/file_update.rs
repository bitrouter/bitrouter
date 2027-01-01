//! Applies the chunks of an update hunk to a file's text.
//!
//! OpenAI Codex is Copyright 2025 OpenAI and licensed under Apache-2.0; see
//! the repository's `NOTICE`.
//!
//! Copied from openai/codex `codex-rs/apply-patch/src/file_update.rs` at
//! dea51a32737c50287a7e211404691d1c3fce285b (Apache-2.0). Changes:
//!
//! - `derive_new_contents_from_chunks` is [`derive_new_contents`], which takes
//!   the file's text and returns the new text. The caller reads and writes the
//!   file.
//! - Errors are the message Codex prints, as a `String`. Overlapping
//!   replacements, which Codex only checked with a `debug_assert!`, fail the
//!   update.
//! - Locating the chunks spends the patch's [`MatchBudget`]; when it runs
//!   out, the update fails.
//! - The unified diff functions are gone.
//! - The tests of `file_update_tests.rs` check the new contents of the same
//!   patches instead of their diffs. The tests of `lib.rs` that only check
//!   file contents run here on text; `compute_replacements` tests are added.

use super::parser::UpdateFileChunk;
use super::seek_sequence::{self, BudgetExhausted, FileLines, MATCH_BUDGET, MatchBudget};
use super::text_file::{Replacement, SourceFile};

/// The text of the file at `path` after applying `chunks` to its `original`
/// text, or the message to report when they do not apply. Locating the
/// chunks spends `budget`.
pub(super) fn derive_new_contents(
    original: &str,
    path: &str,
    chunks: &[UpdateFileChunk],
    budget: &mut MatchBudget,
) -> Result<String, String> {
    let mut source_file = SourceFile::parse(original);
    let original_lines = source_file.line_texts();
    let replacements = compute_replacements(&original_lines, path, chunks, budget)?;
    source_file
        .apply_replacements(&replacements)
        .map_err(|_| format!("Failed to apply overlapping changes to {path}"))?;
    Ok(source_file.into_contents())
}

/// Compute a list of replacements needed to transform `original_lines` into the
/// new lines, given the patch `chunks`. Each replacement is returned as
/// `(start_index, old_len, new_lines)`.
fn compute_replacements(
    original_lines: &[String],
    path: &str,
    chunks: &[UpdateFileChunk],
    budget: &mut MatchBudget,
) -> Result<Vec<Replacement>, String> {
    let lines = FileLines::new(original_lines);
    let out_of_budget = |BudgetExhausted| {
        format!(
            "Failed to find expected lines in {path}: the search gave up after \
             {MATCH_BUDGET} line comparisons; use fewer or more distinctive context lines"
        )
    };
    let mut replacements: Vec<Replacement> = Vec::new();
    let mut line_index: usize = 0;

    for chunk in chunks {
        // If a chunk has a `change_context`, we use seek_sequence to find it, then
        // adjust our `line_index` to continue from there.
        if let Some(ctx_line) = &chunk.change_context {
            if let Some(idx) = seek_sequence::seek_sequence(
                &lines,
                std::slice::from_ref(ctx_line),
                line_index,
                /*eof*/ false,
                budget,
            )
            .map_err(out_of_budget)?
            {
                line_index = idx + 1;
            } else {
                return Err(format!("Failed to find context '{ctx_line}' in {path}"));
            }
        }

        if chunk.old_lines.is_empty() {
            replacements.push((original_lines.len(), 0, chunk.new_lines.clone()));
            continue;
        }

        // Otherwise, try to match the existing lines in the file with the old lines
        // from the chunk. If found, schedule that region for replacement.
        // Attempt to locate the `old_lines` verbatim within the file.  In many
        // real‑world diffs the last element of `old_lines` is an *empty* string
        // representing the terminating newline of the region being replaced.
        // This sentinel is not present in `original_lines` because `SourceFile`
        // stores the terminator on the preceding line rather than as an extra
        // trailing element. If a direct search fails and the pattern ends with
        // an empty string, retry without that final element so modifications
        // touching the end‑of‑file can be located reliably.

        let mut pattern: &[String] = &chunk.old_lines;
        let mut found =
            seek_sequence::seek_sequence(&lines, pattern, line_index, chunk.is_end_of_file, budget)
                .map_err(out_of_budget)?;

        let mut new_slice: &[String] = &chunk.new_lines;

        if found.is_none() && pattern.last().is_some_and(String::is_empty) {
            // Retry without the trailing empty line which represents the final
            // newline in the file.
            pattern = &pattern[..pattern.len() - 1];
            if new_slice.last().is_some_and(String::is_empty) {
                new_slice = &new_slice[..new_slice.len() - 1];
            }

            found = seek_sequence::seek_sequence(
                &lines,
                pattern,
                line_index,
                chunk.is_end_of_file,
                budget,
            )
            .map_err(out_of_budget)?;
        }

        if let Some(start_idx) = found {
            // Context lines occur in both sides of a patch chunk. Keep those
            // original lines in place so their exact contents and terminators
            // survive, especially when the file has mixed line endings.
            let mut old_start = 0;
            let mut new_start = 0;
            for &(old_context, new_context) in &chunk.context_line_indices {
                // A trailing empty context line can be removed from `pattern`
                // and `new_slice` above when it represents the final newline.
                if old_context >= pattern.len() || new_context >= new_slice.len() {
                    break;
                }
                if old_start != old_context || new_start != new_context {
                    replacements.push((
                        start_idx + old_start,
                        old_context - old_start,
                        new_slice[new_start..new_context].to_vec(),
                    ));
                }
                old_start = old_context + 1;
                new_start = new_context + 1;
            }
            if old_start != pattern.len() || new_start != new_slice.len() {
                replacements.push((
                    start_idx + old_start,
                    pattern.len() - old_start,
                    new_slice[new_start..].to_vec(),
                ));
            }
            line_index = start_idx + pattern.len();
        } else {
            return Err(format!(
                "Failed to find expected lines in {}:\n{}",
                path,
                chunk.old_lines.join("\n"),
            ));
        }
    }

    replacements.sort_by_key(|(index, _, _)| *index);

    Ok(replacements)
}

#[cfg(test)]
mod tests {
    use super::super::parser::{Hunk, parse_patch};
    use super::*;

    const PATH: &str = "/mnt/data/file.txt";

    fn wrap_patch(body: &str) -> String {
        format!("*** Begin Patch\n{body}\n*** End Patch")
    }

    /// The chunks of a patch that updates one file with `body`.
    fn chunks(body: &str) -> Vec<UpdateFileChunk> {
        let patch = wrap_patch(&format!("*** Update File: {PATH}\n{body}"));
        match parse_patch(&patch).as_deref() {
            Ok([Hunk::Update { chunks, .. }]) => chunks.clone(),
            other => panic!("expected a single update hunk, got {other:?}"),
        }
    }

    fn updated(original: &str, body: &str) -> Result<String, String> {
        derive_new_contents(original, PATH, &chunks(body), &mut MatchBudget::new())
    }

    fn lines(texts: &[&str]) -> Vec<String> {
        texts.iter().map(|text| (*text).to_owned()).collect()
    }

    /// `test_unified_diff` at dea51a3; also `lib.rs`'s
    /// `test_multiple_update_chunks_apply_to_single_file`.
    #[test]
    fn test_unified_diff() {
        assert_eq!(
            updated(
                "foo\nbar\nbaz\nqux\n",
                "@@\n foo\n-bar\n+BAR\n@@\n baz\n-qux\n+QUX"
            ),
            Ok("foo\nBAR\nbaz\nQUX\n".to_owned())
        );
    }

    #[test]
    fn test_unified_diff_first_line_replacement() {
        assert_eq!(
            updated("foo\nbar\nbaz\n", "@@\n-foo\n+FOO\n bar\n"),
            Ok("FOO\nbar\nbaz\n".to_owned())
        );
    }

    #[test]
    fn test_unified_diff_last_line_replacement() {
        assert_eq!(
            updated("foo\nbar\nbaz\n", "@@\n foo\n bar\n-baz\n+BAZ\n"),
            Ok("foo\nbar\nBAZ\n".to_owned())
        );
    }

    #[test]
    fn test_unified_diff_insert_at_eof() {
        assert_eq!(
            updated("foo\nbar\nbaz\n", "@@\n+quux\n*** End of File\n"),
            Ok("foo\nbar\nbaz\nquux\n".to_owned())
        );
    }

    #[test]
    fn test_unified_diff_interleaved_changes() {
        assert_eq!(
            updated(
                "a\nb\nc\nd\ne\nf\n",
                "@@\n a\n-b\n+B\n@@\n d\n-e\n+E\n@@\n f\n+g\n*** End of File"
            ),
            Ok("a\nB\nc\nd\nE\nf\ng\n".to_owned())
        );
    }

    /// `lib.rs`'s `test_update_file_hunk_interleaved_changes` at dea51a3.
    #[test]
    fn test_update_file_hunk_interleaved_changes() {
        assert_eq!(
            updated(
                "a\nb\nc\nd\ne\nf\n",
                "@@\n a\n-b\n+B\n@@\n c\n d\n-e\n+E\n@@\n f\n+g\n*** End of File"
            ),
            Ok("a\nB\nc\nd\nE\nf\ng\n".to_owned())
        );
    }

    /// `lib.rs`'s `test_pure_addition_chunk_followed_by_removal` at dea51a3.
    #[test]
    fn test_pure_addition_chunk_followed_by_removal() {
        assert_eq!(
            updated(
                "line1\nline2\nline3\n",
                "@@\n+after-context\n+second-line\n@@\n line1\n-line2\n-line3\n+line2-replacement"
            ),
            Ok("line1\nline2-replacement\nafter-context\nsecond-line\n".to_owned())
        );
    }

    /// `lib.rs`'s `test_update_line_with_unicode_dash` at dea51a3.
    #[test]
    fn test_update_line_with_unicode_dash() {
        assert_eq!(
            updated(
                "import asyncio  # local import \u{2013} avoids top\u{2011}level dep\n",
                "@@\n-import asyncio  # local import - avoids top-level dep\n+import asyncio  # HELLO"
            ),
            Ok("import asyncio  # HELLO\n".to_owned())
        );
    }

    #[test]
    fn context_lines_keep_their_original_text_and_endings() {
        // The context lines match only after trimming, so the file's own
        // spelling and line endings stay.
        assert_eq!(
            updated("  keep  \r\nold\nlast\r\n", "@@\n keep\n-old\n+new\n last"),
            Ok("  keep  \r\nnew\r\nlast\r\n".to_owned())
        );
    }

    #[test]
    fn change_context_narrows_the_search() {
        assert_eq!(
            updated(
                "fn a() {\n    x\n}\nfn b() {\n    x\n}\n",
                "@@ fn b() {\n-    x\n+    y"
            ),
            Ok("fn a() {\n    x\n}\nfn b() {\n    y\n}\n".to_owned())
        );
    }

    #[test]
    fn a_trailing_empty_old_line_matches_the_final_newline() {
        let chunk = UpdateFileChunk {
            old_lines: lines(&["foo", ""]),
            new_lines: lines(&["bar", ""]),
            ..UpdateFileChunk::default()
        };
        assert_eq!(
            compute_replacements(&lines(&["foo"]), PATH, &[chunk], &mut MatchBudget::new()),
            Ok(vec![(0, 1, lines(&["bar"]))])
        );
    }

    #[test]
    fn replacements_split_around_context_lines() {
        let chunk = UpdateFileChunk {
            old_lines: lines(&["a", "b", "c"]),
            new_lines: lines(&["A", "b", "C", "D"]),
            context_line_indices: vec![(1, 1)],
            ..UpdateFileChunk::default()
        };
        assert_eq!(
            compute_replacements(
                &lines(&["x", "a", "b", "c"]),
                PATH,
                &[chunk],
                &mut MatchBudget::new()
            ),
            Ok(vec![(1, 1, lines(&["A"])), (3, 1, lines(&["C", "D"]))])
        );
    }

    /// `@@ ` with a trailing space is the bare marker, not an empty context
    /// line that would need a blank line in the file.
    #[test]
    fn a_bare_context_marker_with_a_trailing_space_applies() {
        assert_eq!(updated("a\nb\n", "@@ \n-b\n+B"), Ok("a\nB\n".to_owned()));
    }

    /// A file of 80,000 equal lines and a chunk with 8,000 of them before a
    /// line the file lacks: every position matches 8,000 lines before it
    /// fails, in each pass. Without the budget this took minutes.
    #[test]
    fn a_search_past_the_budget_fails_fast() {
        let original = "a\n".repeat(80_000);
        let body = format!("@@\n{}-b\n+c", " a\n".repeat(8_000));
        let started = std::time::Instant::now();
        let result = updated(&original, &body);
        let elapsed = started.elapsed();
        assert_eq!(
            result,
            Err(format!(
                "Failed to find expected lines in {PATH}: the search gave up after \
                 {MATCH_BUDGET} line comparisons; use fewer or more distinctive context lines"
            ))
        );
        assert!(elapsed < std::time::Duration::from_secs(20), "{elapsed:?}");
    }

    #[test]
    fn missing_context_and_lines_are_reported() {
        assert_eq!(
            updated("a\nb\n", "@@ fn missing()\n-a\n+A"),
            Err(format!("Failed to find context 'fn missing()' in {PATH}"))
        );
        assert_eq!(
            updated("a\nb\n", "@@\n-x\n-y\n+z"),
            Err(format!("Failed to find expected lines in {PATH}:\nx\ny"))
        );
    }
}
