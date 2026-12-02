use std::fmt;

/// How a failure maps to the CLI exit code contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// A safety or environment check refused the operation before anything changed (exit 3).
    Precondition,
    /// The operation was cancelled and rolled back (exit 130).
    Cancelled,
    /// The operation failed while running (exit 4).
    Runtime,
}

/// A coded error that callers (and `--json` consumers) can match on.
#[derive(Debug, Clone)]
pub struct AppError {
    pub kind: ErrorKind,
    pub code: &'static str,
    pub message: String,
}

impl AppError {
    pub fn precondition(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Precondition,
            code,
            message: message.into(),
        }
    }

    pub fn runtime(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Runtime,
            code,
            message: message.into(),
        }
    }

    pub fn cancelled() -> Self {
        Self {
            kind: ErrorKind::Cancelled,
            code: codes::CANCELLED,
            message: "cancelled; changes were rolled back".to_owned(),
        }
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AppError {}

/// The first [`AppError`] in an error chain, if any.
pub fn find(error: &anyhow::Error) -> Option<&AppError> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<AppError>())
}

pub mod codes {
    pub const APP_RUNNING: &str = "APP_RUNNING";
    pub const LIVE_HOME_REFUSED: &str = "LIVE_HOME_REFUSED";
    pub const SCHEMA_MISMATCH: &str = "SCHEMA_MISMATCH";
    pub const MISSING_DATA_DB: &str = "MISSING_DATA_DB";
    pub const TARGET_EXISTS: &str = "TARGET_EXISTS";
    pub const SESSION_EXISTS: &str = "SESSION_EXISTS";
    pub const AMBIGUOUS_INSTANCE: &str = "AMBIGUOUS_INSTANCE";
    pub const CONFIRMATION_REQUIRED: &str = "CONFIRMATION_REQUIRED";
    pub const NOT_FOUND: &str = "NOT_FOUND";
    pub const NOT_EXECUTABLE: &str = "NOT_EXECUTABLE";
    pub const READY_TIMEOUT: &str = "READY_TIMEOUT";
    pub const APP_EXITED: &str = "APP_EXITED";
    pub const CANCELLED: &str = "CANCELLED";
}
