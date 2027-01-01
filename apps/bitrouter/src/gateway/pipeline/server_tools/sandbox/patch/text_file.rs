//! A file's lines with their line endings, so an update keeps them.
//!
//! OpenAI Codex is Copyright 2025 OpenAI and licensed under Apache-2.0; see
//! the repository's `NOTICE`.
//!
//! Copied from openai/codex `codex-rs/apply-patch/src/text_file.rs` at
//! dea51a32737c50287a7e211404691d1c3fce285b (Apache-2.0). Changes:
//!
//! - [`SourceFile::apply_replacements`] checks that the replacements are in
//!   source order and do not overlap, and returns [`OverlappingReplacements`]
//!   without changing the file when they do, where Codex had a
//!   `debug_assert!`.
//! - [`line_count`] counts the lines [`SourceFile::parse`] would make,
//!   without making them.
//! - Tests are added; the source has none.

pub(super) type Replacement = (usize, usize, Vec<String>);

/// How many lines [`SourceFile::parse`] makes of `contents`: one per line
/// ending (`\r\n`, `\r` or `\n`), and one for text after the last ending.
/// Counted with the standard library's byte search, so it allocates nothing
/// and is fast even in a debug build.
pub(super) fn line_count(contents: &str) -> usize {
    let endings = contents.matches('\n').count() + contents.matches('\r').count()
        - contents.matches("\r\n").count();
    let unterminated = !contents.is_empty() && !contents.ends_with(['\n', '\r']);
    endings + usize::from(unterminated)
}

/// Replacements that are out of source order or overlap.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct OverlappingReplacements;

#[derive(Clone, Copy)]
enum LineEnding {
    Lf,
    CrLf,
    Cr,
}

impl LineEnding {
    fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
            Self::Cr => "\r",
        }
    }
}

struct SourceLine {
    text: String,
    ending: Option<LineEnding>,
}

pub(super) struct SourceFile {
    lines: Vec<SourceLine>,
    preferred_ending: LineEnding,
}

impl SourceFile {
    /// Splits contents into logical lines while retaining each line ending.
    ///
    /// The first existing ending becomes the preferred style for inserted
    /// lines; files without an ending default to LF.
    pub(super) fn parse(contents: &str) -> Self {
        let mut lines = Vec::new();
        let mut preferred_ending = None;
        let mut line_start = 0;
        let mut cursor = 0;

        while cursor < contents.len() {
            let (ending, ending_len) = match contents.as_bytes()[cursor] {
                b'\r' if contents.as_bytes().get(cursor + 1) == Some(&b'\n') => {
                    (LineEnding::CrLf, 2)
                }
                b'\r' => (LineEnding::Cr, 1),
                b'\n' => (LineEnding::Lf, 1),
                _ => {
                    cursor += 1;
                    continue;
                }
            };
            preferred_ending.get_or_insert(ending);
            lines.push(SourceLine {
                text: contents[line_start..cursor].to_string(),
                ending: Some(ending),
            });
            cursor += ending_len;
            line_start = cursor;
        }

        if line_start < contents.len() {
            lines.push(SourceLine {
                text: contents[line_start..].to_string(),
                ending: None,
            });
        }

        Self {
            lines,
            preferred_ending: preferred_ending.unwrap_or(LineEnding::Lf),
        }
    }

    pub(super) fn line_texts(&self) -> Vec<String> {
        self.lines.iter().map(|line| line.text.clone()).collect()
    }

    /// Rebuilds the file from source-ordered, non-overlapping replacements.
    ///
    /// Unchanged lines retain their original endings, inserted lines use the
    /// preferred ending, and every resulting line receives an ending to match
    /// apply-patch's historical trailing-newline behavior.
    ///
    /// Replacements out of source order or overlapping leave the file
    /// unchanged and return [`OverlappingReplacements`].
    pub(super) fn apply_replacements(
        &mut self,
        replacements: &[Replacement],
    ) -> Result<(), OverlappingReplacements> {
        let mut end = 0;
        for (start_idx, old_len, _) in replacements {
            if *start_idx < end {
                return Err(OverlappingReplacements);
            }
            end = start_idx + old_len;
        }

        let mut source_lines = std::mem::take(&mut self.lines).into_iter();
        let mut new_lines = Vec::new();
        let mut source_index = 0;

        for (start_idx, old_len, new_segment) in replacements {
            for line in source_lines.by_ref().take(*start_idx - source_index) {
                new_lines.push(line);
            }
            for _ in source_lines.by_ref().take(*old_len) {}
            new_lines.extend(new_segment.iter().map(|text| SourceLine {
                text: text.clone(),
                ending: Some(self.preferred_ending),
            }));
            source_index = start_idx + old_len;
        }
        new_lines.extend(source_lines);
        self.lines = new_lines;

        // Updates have historically added a trailing newline. This also gives
        // an unterminated last line an ending if an insertion moved it inward.
        for line in &mut self.lines {
            line.ending.get_or_insert(self.preferred_ending);
        }
        Ok(())
    }

    pub(super) fn into_contents(self) -> String {
        let mut contents = String::new();
        for line in self.lines {
            contents.push_str(&line.text);
            if let Some(ending) = line.ending {
                contents.push_str(ending.as_str());
            }
        }
        contents
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replaced(contents: &str, replacements: &[Replacement]) -> String {
        let mut file = SourceFile::parse(contents);
        assert_eq!(file.apply_replacements(replacements), Ok(()));
        file.into_contents()
    }

    fn lines(texts: &[&str]) -> Vec<String> {
        texts.iter().map(|text| (*text).to_owned()).collect()
    }

    #[test]
    fn lines_split_at_every_ending_kind() {
        let file = SourceFile::parse("a\r\nb\nc\rd");
        assert_eq!(file.line_texts(), lines(&["a", "b", "c", "d"]));
        assert_eq!(file.into_contents(), "a\r\nb\nc\rd");
        assert!(SourceFile::parse("").line_texts().is_empty());
    }

    #[test]
    fn lines_are_counted_as_they_are_parsed() {
        for contents in [
            "",
            "a",
            "a\n",
            "\n",
            "\n\n",
            "\r",
            "\r\r\n",
            "a\r\nb",
            "a\r\nb\r\n",
            "a\rb\nc",
            "\r\n\r",
            "a\n\rb",
            "é\r\n\u{2028}",
        ] {
            assert_eq!(
                line_count(contents),
                SourceFile::parse(contents).line_texts().len(),
                "{contents:?}"
            );
        }
    }

    #[test]
    fn crlf_endings_survive_and_inserted_lines_use_them() {
        assert_eq!(
            replaced("one\r\ntwo\r\nthree\r\n", &[(1, 1, lines(&["2", "2.5"]))]),
            "one\r\n2\r\n2.5\r\nthree\r\n"
        );
    }

    #[test]
    fn mixed_endings_keep_unchanged_lines_and_prefer_the_first() {
        assert_eq!(
            replaced("a\r\nb\nc\n", &[(1, 1, lines(&["B"]))]),
            "a\r\nB\r\nc\n"
        );
    }

    #[test]
    fn files_without_an_ending_default_to_lf_and_gain_a_final_one() {
        assert_eq!(replaced("", &[(0, 0, lines(&["x"]))]), "x\n");
        assert_eq!(replaced("a\nb", &[(2, 0, lines(&["c"]))]), "a\nb\nc\n");
        assert_eq!(replaced("a\r\nb", &[]), "a\r\nb\r\n");
    }

    #[test]
    fn overlapping_replacements_leave_the_file_unchanged() {
        let mut file = SourceFile::parse("a\nb\nc\n");
        assert_eq!(
            file.apply_replacements(&[(0, 2, lines(&["x"])), (1, 1, lines(&["y"]))]),
            Err(OverlappingReplacements)
        );
        assert_eq!(
            file.apply_replacements(&[(2, 0, Vec::new()), (1, 0, Vec::new())]),
            Err(OverlappingReplacements)
        );
        assert_eq!(file.into_contents(), "a\nb\nc\n");
    }
}
