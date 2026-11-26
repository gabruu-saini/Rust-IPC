use thiserror::Error;

/// Domain-level errors across OpenIPC Viewer crates.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("entity not found: {0}")]
    NotFound(String),

    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("authentication failed: {0}")]
    Unauthorized(String),

    #[error("device unreachable: {0}")]
    Unreachable(String),

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("io error: {0}")]
    Io(String),
}

pub type CoreResult<T> = Result<T, CoreError>;
