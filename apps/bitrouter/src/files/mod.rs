//! Original file resources. Public IDs never identify an upstream object.
pub(crate) mod http;
pub(crate) mod input;
mod media;
pub(crate) mod store;
#[cfg(test)]
mod tests;

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;

#[derive(Debug, thiserror::Error)]
#[error("{code}")]
pub(crate) struct Error {
    pub(crate) status: StatusCode,
    pub(crate) code: &'static str,
}

impl Error {
    pub(crate) fn new(status: StatusCode, code: &'static str) -> Self {
        Self { status, code }
    }
    pub(crate) fn invalid() -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_file_input")
    }
    pub(crate) fn missing() -> Self {
        Self::new(StatusCode::NOT_FOUND, "file_not_found")
    }
    fn capacity() -> Self {
        Self::new(StatusCode::TOO_MANY_REQUESTS, "file_capacity_exceeded")
    }
    fn large() -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "file_too_large")
    }
    pub(crate) fn unavailable() -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "file_unavailable")
    }
    fn response(self, anthropic: bool) -> Response {
        let error = if anthropic {
            json!({"type":"error","error":{"type":match self.status {
                StatusCode::NOT_FOUND => "not_found_error", StatusCode::UNAUTHORIZED => "authentication_error", StatusCode::FORBIDDEN => "permission_error",
                StatusCode::TOO_MANY_REQUESTS => "rate_limit_error", StatusCode::SERVICE_UNAVAILABLE => "api_error",
                _ => "invalid_request_error"
            },"message":self.code}})
        } else {
            json!({"error":{"type":"invalid_request_error","code":self.code,"message":self.code,"param":null}})
        };
        (self.status, Json(error)).into_response()
    }
}

impl From<sea_orm::DbErr> for Error {
    fn from(_: sea_orm::DbErr) -> Self {
        Self::unavailable()
    }
}

impl From<Error> for crate::gateway::error::BitrouterError {
    fn from(error: Error) -> Self {
        Self::FileInput {
            status: error.status.as_u16(),
            code: error.code,
        }
    }
}

pub(crate) type Result<T> = std::result::Result<T, Error>;

impl From<crate::tenancy::error::Failure> for Error {
    fn from(value: crate::tenancy::error::Failure) -> Self {
        use bitrouter_ai::tenancy::operation::ErrorCode;
        match value.0.code {
            ErrorCode::InvalidRequest => Self::invalid(),
            ErrorCode::Unauthorized => {
                Self::new(StatusCode::UNAUTHORIZED, "authentication_required")
            }
            ErrorCode::Forbidden | ErrorCode::TenantInactive => {
                Self::new(StatusCode::FORBIDDEN, "file_access_denied")
            }
            ErrorCode::CapacityExceeded => Self::capacity(),
            _ => Self::unavailable(),
        }
    }
}
