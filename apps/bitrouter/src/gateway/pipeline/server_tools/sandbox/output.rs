//! Output capture: what the gateway keeps of one command output stream.
//!
//! A command writes each stream to a file inside the sandbox. The gateway
//! fetches at most [`MEMORY_CAP`] bytes of the file and keeps at most `cap`
//! characters: the first and last halves of that budget, joined by one marker
//! line that names the omitted size and the file holding the full output.

/// Most bytes of one stream the gateway holds in memory.
pub const MEMORY_CAP: u64 = 1024 * 1024;

/// One output stream of a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}

impl Stream {
    /// The stream's name, also the extension of its file in the sandbox.
    pub fn name(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

/// How much of a stream file to fetch for a character cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FetchPlan {
    /// Bytes fetched from each end of a file longer than [`Self::whole`].
    pub end: u64,
}

/// Longest UTF-8 encoding of one character.
const MAX_CHAR_BYTES: u64 = 4;

impl FetchPlan {
    /// The plan for keeping at most `cap` characters: each end holds the
    /// larger half of the budget even if every character takes four bytes.
    pub fn for_cap(cap: usize) -> Self {
        let tail_chars = (cap - cap / 2) as u64;
        Self {
            end: tail_chars
                .saturating_mul(MAX_CHAR_BYTES)
                .min(MEMORY_CAP / 2),
        }
    }

    /// A file at most this long is fetched whole. Longer files are fetched
    /// as two ends that do not overlap.
    pub fn whole(self) -> u64 {
        self.end * 2
    }
}

/// What was fetched of a stream file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetched {
    /// The whole file.
    Whole(Vec<u8>),
    /// The first and last [`FetchPlan::end`] bytes of a longer file.
    Ends {
        /// The file's first bytes.
        head: Vec<u8>,
        /// The file's last bytes.
        tail: Vec<u8>,
    },
}

/// One stream as the model and the client see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    /// The whole stream, or its ends around a marker line.
    pub text: String,
    /// Whether the cap cut the stream.
    pub truncated: bool,
}

/// How much an operation wrote, as the audit trail records it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutputSize {
    /// Bytes written to stdout, or of the text an edit returned.
    pub stdout_bytes: u64,
    /// Bytes written to stderr, or of an edit's failure message.
    pub stderr_bytes: u64,
    /// Whether the result the model reads leaves part of the output out.
    pub truncated: bool,
}

/// Render one stream for the model and the client. `total` is the file's
/// length in bytes and `path` its location inside the sandbox.
///
/// Output is read as UTF-8, with invalid bytes replaced. Within `cap`
/// characters it is returned whole. Otherwise the first `cap / 2` and the last
/// `cap - cap / 2` characters are kept around a marker line. The omitted size
/// is counted in bytes, exactly for valid UTF-8.
pub fn render(fetched: &Fetched, total: u64, cap: usize, path: &str) -> Rendered {
    let (head_chars, tail_chars) = (cap / 2, cap - cap / 2);
    let (head, tail) = match fetched {
        Fetched::Whole(bytes) => {
            let text = String::from_utf8_lossy(bytes);
            if text.chars().count() <= cap {
                return Rendered {
                    text: text.into_owned(),
                    truncated: false,
                };
            }
            (
                first_chars(&text, head_chars).to_owned(),
                last_chars(&text, tail_chars).to_owned(),
            )
        }
        Fetched::Ends { head, tail } => (
            first_chars(&String::from_utf8_lossy(complete_prefix(head)), head_chars).to_owned(),
            last_chars(&String::from_utf8_lossy(complete_suffix(tail)), tail_chars).to_owned(),
        ),
    };
    let omitted = total.saturating_sub((head.len() + tail.len()) as u64);
    Rendered {
        text: format!("{head}\n[... {omitted} bytes omitted; full output in {path} ...]\n{tail}"),
        truncated: true,
    }
}

/// The first `count` characters of `text`.
fn first_chars(text: &str, count: usize) -> &str {
    match text.char_indices().nth(count) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// The last `count` characters of `text`.
fn last_chars(text: &str, count: usize) -> &str {
    let skip = text.chars().count().saturating_sub(count);
    match text.char_indices().nth(skip) {
        Some((start, _)) => &text[start..],
        None => "",
    }
}

/// `bytes` without a character the cut left incomplete at its end.
fn complete_prefix(bytes: &[u8]) -> &[u8] {
    match std::str::from_utf8(bytes) {
        Err(error) if error.error_len().is_none() => &bytes[..error.valid_up_to()],
        _ => bytes,
    }
}

/// `bytes` without the continuation bytes the cut left at its start.
fn complete_suffix(bytes: &[u8]) -> &[u8] {
    let skip = bytes
        .iter()
        .take(3)
        .take_while(|&&byte| byte & 0xC0 == 0x80)
        .count();
    &bytes[skip..]
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATH: &str = "/tmp/.bitrouter/out/call_1.stdout";

    fn marker(omitted: u64) -> String {
        format!("\n[... {omitted} bytes omitted; full output in {PATH} ...]\n")
    }

    #[test]
    fn output_within_the_cap_is_kept_whole() {
        let fetched = Fetched::Whole(b"hello\n".to_vec());
        assert_eq!(render(&fetched, 6, 10, PATH).text, "hello\n");
    }

    #[test]
    fn characters_not_bytes_decide_truncation() {
        let text = "é".repeat(10);
        let fetched = Fetched::Whole(text.clone().into_bytes());
        assert_eq!(
            render(&fetched, 20, 10, PATH),
            Rendered {
                text,
                truncated: false
            }
        );
    }

    #[test]
    fn output_over_the_cap_keeps_the_head_and_tail_halves() {
        let fetched = Fetched::Whole(b"abcdefghij".to_vec());
        assert_eq!(
            render(&fetched, 10, 4, PATH),
            Rendered {
                text: format!("ab{}ij", marker(6)),
                truncated: true
            }
        );
    }

    #[test]
    fn an_odd_cap_gives_the_extra_character_to_the_tail() {
        let fetched = Fetched::Whole(b"abcdefghij".to_vec());
        assert_eq!(
            render(&fetched, 10, 5, PATH).text,
            format!("ab{}hij", marker(5))
        );
    }

    #[test]
    fn fetched_ends_drop_characters_split_by_the_cut() {
        let e_acute = "é".as_bytes();
        let mut head = b"ab".to_vec();
        head.push(e_acute[0]);
        let mut tail = vec![e_acute[1]];
        tail.extend_from_slice(b"yz");
        let fetched = Fetched::Ends { head, tail };
        assert_eq!(
            render(&fetched, 100, 4, PATH).text,
            format!("ab{}yz", marker(96))
        );
    }

    #[test]
    fn fetched_ends_keep_at_most_the_cap() {
        let fetched = Fetched::Ends {
            head: b"0123456789".to_vec(),
            tail: b"abcdefghij".to_vec(),
        };
        assert_eq!(
            render(&fetched, 1_000, 6, PATH).text,
            format!("012{}hij", marker(994))
        );
    }

    #[test]
    fn a_zero_cap_keeps_only_the_marker() {
        let fetched = Fetched::Ends {
            head: Vec::new(),
            tail: Vec::new(),
        };
        assert_eq!(render(&fetched, 7, 0, PATH).text, marker(7));
    }

    #[test]
    fn the_fetch_plan_covers_the_cap_within_the_memory_cap() {
        let plan = FetchPlan::for_cap(30_000);
        assert_eq!(plan.end, 60_000);
        assert_eq!(plan.whole(), 120_000);

        let plan = FetchPlan::for_cap(10_000_000);
        assert_eq!(plan.end, MEMORY_CAP / 2);
        assert_eq!(plan.whole(), MEMORY_CAP);
    }
}
