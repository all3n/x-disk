use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use utoipa::ToSchema;

/// Canonical result alias for VFS and storage driver operations.
pub type VfsResult<T> = Result<T, VfsError>;

/// Unified error taxonomy shared across all storage drivers, VFS routers, and protocol gateways.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VfsError {
    #[error("entry not found: {0}")]
    NotFound(String),
    #[error("entry already exists: {0}")]
    AlreadyExists(String),
    #[error("path is a directory: {0}")]
    IsADirectory(String),
    #[error("path is not a directory: {0}")]
    NotADirectory(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("invalid path: {0}")]
    InvalidPath(String),
    #[error("invalid byte range: offset={offset}, size={size}")]
    InvalidRange { offset: u64, size: u64 },
    #[error("upstream rate limited")]
    RateLimited { retry_after_secs: Option<u64> },
    /// The gateway's own check of the caller did not pass (section 9 of `vfs-semantics.md`).
    #[error("authentication expired: {0}")]
    AuthExpired(String),
    /// The drive would not take the credentials it was given any more: the mount has to be
    /// authorized again. It is the drive's answer, so it is not the caller's `401`.
    #[error("drive credentials expired: {0}")]
    CredentialExpired(String),
    #[error("unsupported operation: {0}")]
    Unsupported(String),
    #[error("storage backend error: {0}")]
    Backend(String),
    #[error("internal VFS error: {0}")]
    Internal(String),
}

impl VfsError {
    /// Stable machine-readable error code aligned with `specs/contracts/vfs-semantics.md`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "VFS_NOT_FOUND",
            Self::AlreadyExists(_) => "VFS_ALREADY_EXISTS",
            Self::IsADirectory(_) => "VFS_IS_A_DIRECTORY",
            Self::NotADirectory(_) => "VFS_NOT_A_DIRECTORY",
            Self::PermissionDenied(_) => "VFS_PERMISSION_DENIED",
            Self::InvalidPath(_) => "VFS_INVALID_PATH",
            Self::InvalidRange { .. } => "VFS_INVALID_RANGE",
            Self::RateLimited { .. } => "VFS_RATE_LIMITED",
            Self::AuthExpired(_) => "VFS_AUTH_EXPIRED",
            Self::CredentialExpired(_) => "VFS_CREDENTIAL_EXPIRED",
            Self::Unsupported(_) => "VFS_UNSUPPORTED",
            Self::Backend(_) => "VFS_BACKEND_ERROR",
            Self::Internal(_) => "VFS_INTERNAL_ERROR",
        }
    }

    /// Maps each VFS error variant to an HTTP / WebDAV status code.
    pub fn http_status_code(&self) -> u16 {
        match self {
            Self::NotFound(_) => 404,
            Self::AlreadyExists(_) | Self::IsADirectory(_) | Self::NotADirectory(_) => 409,
            Self::PermissionDenied(_) => 403,
            Self::InvalidPath(_) => 400,
            Self::InvalidRange { .. } => 416,
            Self::RateLimited { .. } => 429,
            Self::AuthExpired(_) => 401,
            Self::CredentialExpired(_) => 502,
            Self::Unsupported(_) => 501,
            Self::Backend(_) => 502,
            Self::Internal(_) => 500,
        }
    }

    /// Converts this error into an API response body payload.
    pub fn to_api_error(&self, trace_id: Option<String>) -> ApiError {
        ApiError {
            code: self.code().to_string(),
            message: self.to_string(),
            trace_id,
        }
    }
}

/// Control-plane JSON error response payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, JsonSchema)]
pub struct ApiError {
    pub code: String,
    pub message: String,
    pub trace_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The gateway's own check and the drive's are told apart, by code and by status: a client
    /// that is shown `401` asks for a password, and no password of the gateway's would help.
    #[test]
    fn an_expired_drive_credential_is_not_the_caller_s_401() {
        let drive = VfsError::CredentialExpired("baidu errno 110".to_string());
        assert_eq!(drive.code(), "VFS_CREDENTIAL_EXPIRED");
        assert_eq!(drive.http_status_code(), 502);
        let caller = VfsError::AuthExpired("invalid API token".to_string());
        assert_eq!(caller.code(), "VFS_AUTH_EXPIRED");
        assert_eq!(caller.http_status_code(), 401);

        let body = drive.to_api_error(Some("trace-1".to_string()));
        assert_eq!(body.code, "VFS_CREDENTIAL_EXPIRED");
        assert_eq!(body.message, "drive credentials expired: baidu errno 110");
    }
}
