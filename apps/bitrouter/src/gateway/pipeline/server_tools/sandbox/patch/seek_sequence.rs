//! Locates a patch chunk's lines in a file, with decreasing strictness.
//!
//! OpenAI Codex is Copyright 2025 OpenAI and licensed under Apache-2.0; see
//! the repository's `NOTICE`.
//!
//! Adapted from openai/codex `codex-rs/apply-patch/src/seek_sequence.rs` at
//! dea51a32737c50287a7e211404691d1c3fce285b (Apache-2.0). Each pass accepts
//! the same positions as Codex's, in the same order. Changes:
//!
//! - The file comes as [`FileLines`], which keys each line once per pass,
//!   when a search first reaches the pass: the line itself, trimmed at the
//!   end, trimmed, or trimmed and normalised. A key is kept as a hash, so a
//!   comparison neither allocates nor reads the line again. A window whose
//!   hashes all match is checked against the keys themselves.
//! - Each line comparison spends one unit of the patch's [`MatchBudget`]. A
//!   search that would spend more fails with [`BudgetExhausted`], so a file
//!   of repeated lines and a chunk that repeats them cannot keep the search
//!   going for minutes.
//! - `seek_sequence` is visible to the patch module only, and the tests
//!   build [`FileLines`].

use std::borrow::Cow;
use std::cell::OnceCell;
use std::hash::{BuildHasher, RandomState};

/// Line comparisons one patch may make while locating its chunks: about 0.6
/// seconds of work in a debug build. A chunk found in its last pass after
/// the first three scanned a whole file of 10 MiB in five-byte lines takes
/// about 6 million.
pub(super) const MATCH_BUDGET: u64 = 100_000_000;

/// The line comparisons a patch has left.
#[derive(Debug, Clone, Copy)]
pub(super) struct MatchBudget {
    left: u64,
}

impl MatchBudget {
    pub(super) fn new() -> Self {
        Self { left: MATCH_BUDGET }
    }

    fn spend(&mut self, comparisons: usize) -> Result<(), BudgetExhausted> {
        let comparisons = u64::try_from(comparisons).unwrap_or(u64::MAX);
        self.left = self.left.checked_sub(comparisons).ok_or(BudgetExhausted)?;
        Ok(())
    }
}

/// A search stopped because the patch spent its [`MatchBudget`].
#[derive(Debug, PartialEq, Eq)]
pub(super) struct BudgetExhausted;

/// How strictly a pass compares lines, from the strictest.
#[derive(Debug, Clone, Copy)]
enum Pass {
    /// The lines are equal.
    Exact,
    /// They are equal without trailing whitespace.
    TrimEnd,
    /// They are equal without leading and trailing whitespace.
    Trim,
    /// They are equal once trimmed and with common Unicode punctuation as
    /// ASCII.
    Normalised,
}

const PASSES: [Pass; 4] = [Pass::Exact, Pass::TrimEnd, Pass::Trim, Pass::Normalised];

impl Pass {
    /// What the pass compares of `line`.
    fn key(self, line: &str) -> Cow<'_, str> {
        match self {
            Self::Exact => Cow::Borrowed(line),
            Self::TrimEnd => Cow::Borrowed(line.trim_end()),
            Self::Trim => Cow::Borrowed(line.trim()),
            Self::Normalised => normalise(line),
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Exact => 0,
            Self::TrimEnd => 1,
            Self::Trim => 2,
            Self::Normalised => 3,
        }
    }
}

/// The lines of a file, with each pass's line keys hashed on first use.
pub(super) struct FileLines<'a> {
    lines: &'a [String],
    hasher: RandomState,
    hashes: [OnceCell<Vec<u64>>; 4],
}

impl<'a> FileLines<'a> {
    pub(super) fn new(lines: &'a [String]) -> Self {
        Self {
            lines,
            hasher: RandomState::new(),
            hashes: Default::default(),
        }
    }

    fn hash(&self, key: &str) -> u64 {
        self.hasher.hash_one(key)
    }

    /// The hash of each line's key in `pass`.
    fn hashes(&self, pass: Pass) -> &[u64] {
        self.hashes[pass.index()].get_or_init(|| {
            self.lines
                .iter()
                .map(|line| self.hash(&pass.key(line)))
                .collect()
        })
    }
}

/// Attempt to find the sequence of `pattern` lines within `lines` beginning at or after `start`.
/// Returns the starting index of the match or `None` if not found. Matches are attempted with
/// decreasing strictness: exact match, then ignoring trailing whitespace, then ignoring leading
/// and trailing whitespace. When `eof` is true, we first try starting at the end-of-file (so that
/// patterns intended to match file endings are applied at the end), and fall back to searching
/// from `start` if needed.
///
/// Special cases handled defensively:
///  • Empty `pattern` → returns `Some(start)` (no-op match)
///  • `pattern.len() > lines.len()` → returns `None` (cannot match, avoids
///    out‑of‑bounds panic that occurred pre‑2025‑04‑12)
///
/// Each line comparison spends one unit of `budget`; a search that would
/// spend more than is left fails with [`BudgetExhausted`].
pub(super) fn seek_sequence(
    lines: &FileLines<'_>,
    pattern: &[String],
    start: usize,
    eof: bool,
    budget: &mut MatchBudget,
) -> Result<Option<usize>, BudgetExhausted> {
    if pattern.is_empty() {
        return Ok(Some(start));
    }

    // When the pattern is longer than the available input there is no possible
    // match. Early‑return to avoid the out‑of‑bounds slice that would occur in
    // the search loops below (previously caused a panic when
    // `pattern.len() > lines.len()`).
    if pattern.len() > lines.lines.len() {
        return Ok(None);
    }
    let search_start = if eof && lines.lines.len() >= pattern.len() {
        let eof_start = lines.lines.len() - pattern.len();
        eof_start.max(start)
    } else {
        start
    };
    // Exact match first, then rstrip match, then trim both sides to allow
    // more lenience. The final, most permissive pass matches after
    // normalising common Unicode punctuation to its ASCII equivalent (see
    // `normalise`).
    for pass in PASSES {
        if let Some(found) = find(lines, pattern, pass, search_start, budget)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// The first position at or after `search_start` where `pattern` matches
/// `lines` in `pass`.
fn find(
    lines: &FileLines<'_>,
    pattern: &[String],
    pass: Pass,
    search_start: usize,
    budget: &mut MatchBudget,
) -> Result<Option<usize>, BudgetExhausted> {
    let keys: Vec<Cow<'_, str>> = pattern.iter().map(|line| pass.key(line)).collect();
    let wanted: Vec<u64> = keys.iter().map(|key| lines.hash(key)).collect();
    let hashes = lines.hashes(pass);
    for i in search_start..=lines.lines.len().saturating_sub(pattern.len()) {
        // A plain loop: iterator adapters cost several times as much in a
        // debug build.
        let window = &hashes[i..i + wanted.len()];
        let mut matched = 0;
        while matched < wanted.len() && window[matched] == wanted[matched] {
            matched += 1;
        }
        budget.spend((matched + 1).min(wanted.len()))?;
        if matched < wanted.len() {
            continue;
        }
        // Equal hashes almost surely mean equal keys; check them.
        budget.spend(wanted.len())?;
        if lines.lines[i..i + keys.len()]
            .iter()
            .zip(&keys)
            .all(|(line, key)| pass.key(line) == *key)
        {
            return Ok(Some(i));
        }
    }
    Ok(None)
}

/// `s` trimmed, with common Unicode punctuation as its ASCII equivalent, so
/// that diffs authored with plain ASCII characters can still be applied to
/// source files that contain typographic dashes, quotes, etc. This mirrors
/// the fuzzy behaviour of `git apply`, which ignores minor byte-level
/// differences when locating context lines. Borrowed when nothing changes.
fn normalise(s: &str) -> Cow<'_, str> {
    let trimmed = s.trim();
    if trimmed.chars().all(|c| normalise_char(c) == c) {
        Cow::Borrowed(trimmed)
    } else {
        Cow::Owned(trimmed.chars().map(normalise_char).collect())
    }
}

fn normalise_char(c: char) -> char {
    match c {
        // Various dash / hyphen code-points → ASCII '-'
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
        | '\u{2212}' => '-',
        // Fancy single quotes → '\''
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        // Fancy double quotes → '"'
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        // Non-breaking space and other odd spaces → normal space
        '\u{00A0}' | '\u{2002}' | '\u{2003}' | '\u{2004}' | '\u{2005}' | '\u{2006}'
        | '\u{2007}' | '\u{2008}' | '\u{2009}' | '\u{200A}' | '\u{202F}' | '\u{205F}'
        | '\u{3000}' => ' ',
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::{BudgetExhausted, FileLines, MATCH_BUDGET, MatchBudget, seek_sequence};
    use std::string::ToString;

    fn to_vec(strings: &[&str]) -> Vec<String> {
        strings.iter().map(ToString::to_string).collect()
    }

    fn seek(
        lines: &[String],
        pattern: &[String],
        start: usize,
        eof: bool,
    ) -> Result<Option<usize>, BudgetExhausted> {
        seek_sequence(
            &FileLines::new(lines),
            pattern,
            start,
            eof,
            &mut MatchBudget::new(),
        )
    }

    #[test]
    fn test_exact_match_finds_sequence() {
        let lines = to_vec(&["foo", "bar", "baz"]);
        let pattern = to_vec(&["bar", "baz"]);
        assert_eq!(
            seek(&lines, &pattern, /*start*/ 0, /*eof*/ false,),
            Ok(Some(1))
        );
    }

    #[test]
    fn test_rstrip_match_ignores_trailing_whitespace() {
        let lines = to_vec(&["foo   ", "bar\t\t"]);
        // Pattern omits trailing whitespace.
        let pattern = to_vec(&["foo", "bar"]);
        assert_eq!(
            seek(&lines, &pattern, /*start*/ 0, /*eof*/ false,),
            Ok(Some(0))
        );
    }

    #[test]
    fn test_trim_match_ignores_leading_and_trailing_whitespace() {
        let lines = to_vec(&["    foo   ", "   bar\t"]);
        // Pattern omits any additional whitespace.
        let pattern = to_vec(&["foo", "bar"]);
        assert_eq!(
            seek(&lines, &pattern, /*start*/ 0, /*eof*/ false,),
            Ok(Some(0))
        );
    }

    #[test]
    fn test_pattern_longer_than_input_returns_none() {
        let lines = to_vec(&["just one line"]);
        let pattern = to_vec(&["too", "many", "lines"]);
        // Should not panic – must return None when pattern cannot possibly fit.
        assert_eq!(
            seek(&lines, &pattern, /*start*/ 0, /*eof*/ false,),
            Ok(None)
        );
    }

    /// A stricter pass wins over a looser one at an earlier position, and
    /// the last pass maps typographic punctuation to ASCII.
    #[test]
    fn passes_run_from_the_strictest() {
        let lines = to_vec(&[" x ", "x", "a \u{2013} b", "a - b"]);
        assert_eq!(seek(&lines, &to_vec(&["x"]), 0, false), Ok(Some(1)));
        assert_eq!(seek(&lines, &to_vec(&[" x"]), 0, false), Ok(Some(0)));
        assert_eq!(seek(&lines, &to_vec(&["a - b"]), 0, false), Ok(Some(3)));
        assert_eq!(
            seek(&lines, &to_vec(&["a \u{2014} b"]), 0, false),
            Ok(Some(2))
        );
        assert_eq!(seek(&lines, &to_vec(&["x"]), 2, false), Ok(None));
    }

    #[test]
    fn the_budget_counts_line_comparisons() {
        let lines = to_vec(&["a", "a", "a", "b"]);
        let pattern = to_vec(&["a", "b"]);
        // Position 0 compares two lines, 1 two and 2 two more, which match
        // and are checked again.
        let mut budget = MatchBudget::new();
        assert_eq!(
            seek_sequence(&FileLines::new(&lines), &pattern, 0, false, &mut budget),
            Ok(Some(2))
        );
        assert_eq!(MATCH_BUDGET - budget.left, 8);
        let mut budget = MatchBudget { left: 7 };
        assert_eq!(
            seek_sequence(&FileLines::new(&lines), &pattern, 0, false, &mut budget),
            Err(BudgetExhausted)
        );
    }
}
