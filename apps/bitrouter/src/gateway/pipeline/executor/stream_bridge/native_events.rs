//! Native SSE fields before EventSource assigns a default event or inherited ID.
//! <https://html.spec.whatwg.org/multipage/server-sent-events.html#event-stream-interpretation>
use futures::{Stream, StreamExt};

use crate::gateway::error::{BitrouterError, Result};

#[derive(Default, Debug, PartialEq, Eq)]
pub(super) struct Frame {
    pub(super) event: Option<String>,
    pub(super) id: Option<String>,
    pub(super) data: String,
}

struct Parser {
    first_line: bool,
    after_cr: bool,
    line: Vec<u8>,
    frame: Frame,
}

impl Parser {
    fn new() -> Self {
        Self {
            first_line: true,
            after_cr: false,
            line: Vec::new(),
            frame: Frame::default(),
        }
    }

    fn line_end(&mut self) -> Result<Option<Frame>> {
        let line = std::str::from_utf8(&self.line).map_err(|_| {
            BitrouterError::UpstreamInvalidResponse {
                usage: None,
                message: "upstream SSE uses invalid UTF-8".into(),
            }
        })?;
        let line = if std::mem::take(&mut self.first_line) {
            line.strip_prefix('\u{feff}').unwrap_or(line)
        } else {
            line
        };
        let result = if line.is_empty() {
            let mut frame = std::mem::take(&mut self.frame);
            frame.data.pop().map(|_| frame)
        } else {
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "data" => {
                    self.frame.data.push_str(value);
                    self.frame.data.push('\n');
                }
                "event" => self.frame.event = Some(value.into()),
                "id" if !value.contains('\0') => self.frame.id = Some(value.into()),
                _ => {}
            }
            None
        };
        self.line.clear();
        Ok(result)
    }
}

/// Consume the response body already bounded by managed ingress. An incomplete
/// final frame is never a protocol event. Frames are yielded as they complete.
pub(super) fn stream<S, B>(source: S) -> impl Stream<Item = Result<Frame>>
where
    S: Stream<Item = Result<B>>,
    B: AsRef<[u8]>,
{
    async_stream::try_stream! {
        let mut parser = Parser::new();
        futures::pin_mut!(source);
        while let Some(chunk) = source.next().await {
            let chunk = chunk?;
            for &byte in chunk.as_ref() {
                if std::mem::take(&mut parser.after_cr) && byte == b'\n' {
                    continue;
                }
                match byte {
                    b'\r' | b'\n' => {
                        parser.after_cr = byte == b'\r';
                        if let Some(frame) = parser.line_end()? {
                            yield frame;
                        }
                    }
                    byte => parser.line.push(byte),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn preserves_explicit_fields_and_original_data_across_chunk_boundaries()
    -> anyhow::Result<()> {
        let chunks: [&[u8]; 5] = [
            b"\xef\xbb",
            b"\xbf: ping\r\nid: previous\r\nevent: message\r\ndata: one\r",
            b"\ndata: two\r\n\r",
            b"\ndata: next\n\nid:\revent:\rdata: empty\r\r",
            b"id: skip\0id\ndata: valid\n\ndata: partial",
        ];
        let frames: Vec<_> = stream(futures::stream::iter(chunks.into_iter().map(Ok)))
            .collect()
            .await;
        let frames: Result<Vec<_>> = frames.into_iter().collect();
        assert_eq!(
            frames?,
            [
                Frame {
                    id: Some("previous".into()),
                    event: Some("message".into()),
                    data: "one\ntwo".into()
                },
                Frame {
                    data: "next".into(),
                    ..Frame::default()
                },
                Frame {
                    id: Some(String::new()),
                    event: Some(String::new()),
                    data: "empty".into()
                },
                Frame {
                    data: "valid".into(),
                    ..Frame::default()
                },
            ]
        );
        Ok(())
    }
}
