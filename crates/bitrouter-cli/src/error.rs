//! Shared safe diagnostics; hosts choose when and where to render them.

use std::io::Write;

use serde_json::json;

#[derive(thiserror::Error)]
pub enum Error {
    #[error("invalid input: {0}")]
    Input(&'static str),
    #[error("input/output failed")]
    Io(#[from] std::io::Error),
    #[error("JSON does not match the native protocol contract")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Gateway(#[from] bitrouter_sdk::error::Error),
    #[error("generation ended with status {0}")]
    Generation(&'static str),
}

impl std::fmt::Debug for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // serde input errors and filesystem errors can contain caller data.
        f.debug_struct("Error")
            .field("message", &self.to_string())
            .finish_non_exhaustive()
    }
}

impl Error {
    /// JSON on the supplied diagnostic writer. Never prints a bearer, URL,
    /// request body, private service body or arbitrary underlying I/O error.
    pub fn write_json(&self, writer: &mut impl Write) -> std::io::Result<()> {
        let (kind, status) = match self {
            Self::Input(_) | Self::Json(_) => ("input", None),
            Self::Io(_) => ("io", None),
            Self::Generation(_) => ("generation", None),
            Self::Gateway(error) => {
                use bitrouter_sdk::error::Error as SdkError;
                match error {
                    SdkError::Service(failure) | SdkError::Stream(failure) => {
                        ("gateway", Some(failure.status))
                    }
                    SdkError::IncompleteStream => ("incomplete_stream", None),
                    _ => ("gateway", None),
                }
            }
        };
        serde_json::to_writer(
            &mut *writer,
            &json!({
                "error": {"type": kind, "message": self.to_string(), "status": status}
            }),
        )?;
        writeln!(writer)?;
        writer.flush()
    }
}
