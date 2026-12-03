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
    #[error("authentication expired: {0}")]
    AuthExpired(String),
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
