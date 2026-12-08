//! Wire-form error envelope returned by the BitRouter Cloud `/v1/*`
//! management surface, mirrored here so the CLI can match on the same
//! taxonomy without depending on the server crate.
//!
//! The server response shape is `{ "error": <code>, "error_description":
//! <msg> }`. Codes
//! are: `bad_request | unauthorized | forbidden | not_found | conflict |
//! internal`.

use serde::Deserialize;
use thiserror::Error;

/// Error returned by every [`super::ManagementClient`] call.
///
/// Variants 1:1 with the server's wire error codes, plus the local
/// failure modes (no credentials, network, JSON decode). The CLI maps
/// each onto a user-facing message; [`Error::Forbidden`] retains the
/// missing scope for the CLI's re-login guidance.
#[derive(Debug, Error)]
pub enum Error {
    /// No credentials on disk — the user has not yet run
    /// `bitrouter cloud login`.
    #[error(
        "not signed in — run `{} cloud login` first",
        crate::commands::invocation::name()
    )]
    NotSignedIn,

    /// The stored credential carries no namespace, but the requested
    /// operation is namespace-scoped. The CLI's device-flow tokens are
    /// always namespace-baked, so in practice this means the credential
    /// file predates namespace-scoping — re-running `bitrouter cloud
    /// login` mints a namespace-bound token.
    #[error(
        "credential is not scoped to a namespace — run `{} cloud login` to get a \
         namespace-scoped credential",
        crate::commands::invocation::name()
    )]
    NoNamespace,

    /// OAuth token resolution or refresh failed (e.g. refresh token
    /// expired, AS metadata unreachable). The user should re-run
    /// `bitrouter cloud login`.
    #[error("failed to resolve a BitRouter Cloud access token: {0:#}")]
    Auth(#[source] anyhow::Error),

    /// Server-reported `400 bad_request`. The body's `error_description`
    /// is carried in `message`.
    #[error("bad request: {message}")]
    BadRequest {
        /// Human-facing description from the server.
        message: String,
    },

    /// Server-reported `401 unauthorized` — the bearer was rejected
    /// after we attached it. Usually means the token has been revoked
    /// or the user logged out from another machine.
    #[error("unauthorized: {message}")]
    Unauthorized {
        /// Human-facing description from the server.
        message: String,
    },

    /// Server-reported `403 forbidden` — credential verified but the
    /// principal lacks the required scope. When `missing_scope` is
    /// populated the CLI prints a hint suggesting re-login with the
    /// missing scope appended.
    #[error("forbidden: {message}")]
    Forbidden {
        /// Human-facing description from the server.
        message: String,
        /// Parsed scope name when the description matches the
        /// server's `missing required scope: <scope>` format.
        missing_scope: Option<String>,
    },

    /// `402 Payment Required`: the account cannot pay for the request. The
    /// authorization server's `portal_url` says where to manage billing.
    #[error("payment required: {message}")]
    PaymentRequired {
        /// Human-facing description from the server.
        message: String,
    },

    /// Server-reported `404 not_found`.
    #[error("not found: {message}")]
    NotFound {
        /// Human-facing description from the server.
        message: String,
    },

    /// Server-reported `409 conflict`.
    #[error("conflict: {message}")]
    Conflict {
        /// Human-facing description from the server.
        message: String,
    },

    /// Server-reported `500 internal` or any other unexpected HTTP
    /// status (e.g. 502 from a CDN, 503 during a deploy). `status` is
    /// the raw HTTP code.
    #[error("server error (HTTP {status}): {message}")]
    Server {
        /// Raw HTTP status code.
        status: u16,
        /// Best-effort message — either the server's
        /// `error_description` or the literal response body.
        message: String,
    },

    /// Reqwest-level transport failure (DNS, TLS, timeout, connection
    /// refused). The inner error preserves the original cause.
    #[error("transport error: {0}")]
    Transport(#[from] reqwest::Error),

    /// Response body was not valid JSON or did not match the expected
    /// schema.
    #[error("decoding server response: {0}")]
    Decode(#[from] serde_json::Error),

    /// A BYOK secret could not be sealed: it was empty or the service's
    /// public key was malformed.
    #[error("sealing BYOK secret: {message}")]
    Sealing {
        /// What was wrong.
        message: String,
    },
}

/// Server-side error envelope returned by management endpoints.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct ErrorBody {
    pub error: String,
    pub error_description: String,
}

impl ErrorBody {
    /// Promote a deserialised body + status into an [`Error`].
    pub(super) fn into_error(self, status: u16) -> Error {
        if status == 402 {
            return Error::PaymentRequired {
                message: self.error_description,
            };
        }
        match self.error.as_str() {
            "bad_request" => Error::BadRequest {
                message: self.error_description,
            },
            "unauthorized" => Error::Unauthorized {
                message: self.error_description,
            },
            "forbidden" => {
                let missing_scope = parse_missing_scope(&self.error_description);
                Error::Forbidden {
                    message: self.error_description,
                    missing_scope,
                }
            }
            "not_found" => Error::NotFound {
                message: self.error_description,
            },
            "conflict" => Error::Conflict {
                message: self.error_description,
            },
            _ => Error::Server {
                status,
                message: self.error_description,
            },
        }
    }
}

/// Server-side `require_scope` rejection text is exactly
/// `"missing required scope: <scope>"`.
/// Match that prefix exactly so we never mis-parse a future, broader
/// 403 message into a fake scope hint.
fn parse_missing_scope(description: &str) -> Option<String> {
    let trimmed = description.trim();
    trimmed
        .strip_prefix("missing required scope: ")
        .map(|s| s.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_maps_to_forbidden_with_scope() {
        let body = ErrorBody {
            error: "forbidden".into(),
            error_description: "missing required scope: keys:write".into(),
        };
        let err = body.into_error(403);
        assert!(
            matches!(err, Error::Forbidden { missing_scope: Some(scope), .. } if scope == "keys:write")
        );
    }

    #[test]
    fn body_maps_unknown_code_to_server() -> anyhow::Result<()> {
        let body = ErrorBody {
            error: "something_new".into(),
            error_description: "huh".into(),
        };
        let err = body.into_error(500);
        match err {
            Error::Server { status, message } => {
                assert_eq!(status, 500);
                assert_eq!(message, "huh");
            }
            other => anyhow::bail!("expected Server, got {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn payment_required_is_typed_whatever_the_code() {
        for code in ["payment_required", "insufficient_balance"] {
            let body = ErrorBody {
                error: code.into(),
                error_description: "top up to continue".into(),
            };
            assert!(matches!(
                body.into_error(402),
                Error::PaymentRequired { message } if message == "top up to continue"
            ));
        }
        assert!(matches!(
            super::super::map_error_response(reqwest::StatusCode::PAYMENT_REQUIRED, b"no credit"),
            Error::PaymentRequired { message } if message == "no credit"
        ));
    }

    #[test]
    fn missing_scope_is_none_for_other_403_descriptions() {
        let body = ErrorBody {
            error: "forbidden".into(),
            error_description: "calling principal has no account_id".into(),
        };
        let err = body.into_error(403);
        assert!(matches!(
            err,
            Error::Forbidden {
                missing_scope: None,
                ..
            }
        ));
    }
}
