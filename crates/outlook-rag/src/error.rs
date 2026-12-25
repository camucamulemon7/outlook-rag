//! Strongly-typed errors with sanitized diagnostics that never leak secrets or mail.

use serde_json::{Value, json};
use thiserror::Error;

pub type Result<T> = std::result::Result<T, AppError>;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("{0}")]
    Value(String),

    #[error("Another operation owns the index lock")]
    Busy,

    #[error("Sync cancelled")]
    Cancelled,

    #[error("Embedding request timed out")]
    HttpTimeout(String),

    #[error("Cannot connect to the embedding provider")]
    HttpConnect(String),

    #[error("Embedding provider returned HTTP {status}")]
    HttpStatus { status: u16 },

    #[error("HTTP transport error: {0}")]
    HttpTransport(String),

    #[error("Outlook COM error in {context} (HRESULT {hresult:#010x})")]
    Com { hresult: i32, context: String },

    #[error("Could not start background worker via WMI (code {code})")]
    WmiLaunch { code: i32 },

    #[error("SQLite error ({code_name}): {message}")]
    Sqlite {
        code_name: String,
        message: String,
    },

    #[error("LanceDB error: {0}")]
    Lance(String),

    #[error("Access denied: {0}")]
    Permission(String),

    #[error("Operation timed out: {0}")]
    Timeout(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("{0}")]
    Other(String),
}

impl AppError {
    pub fn value(msg: impl Into<String>) -> Self {
        Self::Value(msg.into())
    }

    /// Python-compatible exception type name for logs and `sync_failures.error_type`.
    pub fn error_type(&self) -> &'static str {
        match self {
            Self::Value(_) => "ValueError",
            Self::Busy => "Timeout",
            Self::Cancelled => "SyncCancelled",
            Self::HttpTimeout(_) => "ReadTimeout",
            Self::HttpConnect(_) => "ConnectError",
            Self::HttpStatus { .. } => "HTTPStatusError",
            Self::HttpTransport(_) => "TransportError",
            Self::Com { .. } => "com_error",
            Self::WmiLaunch { .. } => "WmiLaunchError",
            Self::Sqlite { .. } => "OperationalError",
            Self::Lance(_) => "RuntimeError",
            Self::Permission(_) => "PermissionError",
            Self::Timeout(_) => "TimeoutError",
            Self::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied => "PermissionError",
            Self::Io(_) => "OSError",
            Self::Other(_) => "RuntimeError",
        }
    }

    /// Sanitized human-readable failure reason (matches Python `features.failure_reason`).
    /// Never contains response bodies, request text, URLs, headers, mail, or credentials.
    pub fn failure_reason(&self) -> String {
        match self {
            Self::HttpStatus { status } => {
                let hint = match *status {
                    400 => "Input or API parameters rejected",
                    401 => "API authentication failed",
                    403 => "API access denied",
                    413 => "Embedding input too large",
                    422 => "Invalid embedding input",
                    429 => "API rate limit reached",
                    _ => "Embedding provider returned an error",
                };
                format!("HTTP {status}: {hint}.")
            }
            Self::HttpTimeout(_) => "Embedding request timed out.".to_string(),
            Self::HttpConnect(_) => "Cannot connect to the embedding provider.".to_string(),
            Self::Value(_) => {
                "Invalid mail text, embedding vector, or index configuration.".to_string()
            }
            Self::Com { hresult, .. } => {
                format!("Outlook COM access failed (HRESULT {hresult}).")
            }
            Self::Sqlite { code_name, .. } => {
                format!("Local database error: {code_name}.")
            }
            Self::Permission(_) => "Access denied to mail or local index files.".to_string(),
            Self::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                "Access denied to mail or local index files.".to_string()
            }
            _ => format!("Mail read or index update failed ({}).", self.error_type()),
        }
    }

    /// Sanitized worker diagnostic detail (matches Python `diagnostics.exception_detail`).
    pub fn diagnostic_detail(&self) -> String {
        match self {
            Self::HttpStatus { status } => {
                format!("Embedding provider returned HTTP {status}.")
            }
            Self::WmiLaunch { code } => format!("WMI process creation code {code}."),
            Self::Com { hresult, .. } => format!("Outlook COM HRESULT {hresult}."),
            Self::Sqlite { code_name, .. } if code_name.starts_with("SQLITE_") => {
                format!("Local database error: {code_name}.")
            }
            Self::Io(e) => {
                if let Some(code) = e.raw_os_error() {
                    #[cfg(windows)]
                    return format!("Windows error {code}.");
                    #[cfg(not(windows))]
                    return format!("OS error {code}.");
                }
                format!(
                    "Worker failed ({}); inspect diagnostic stack frames.",
                    self.error_type()
                )
            }
            _ => format!(
                "Worker failed ({}); inspect diagnostic stack frames.",
                self.error_type()
            ),
        }
    }

    /// Sanitized diagnostic object matching Python `diagnostics.exception_info`.
    pub fn diagnostic_info(&self) -> Value {
        json!({
            "error_type": self.error_type(),
            "error_detail": self.diagnostic_detail(),
            "stack": []
        })
    }

    /// Matches Python `indexing.permanent_mail_error`.
    pub fn is_permanent_mail_error(&self) -> bool {
        matches!(
            self,
            Self::Value(_) | Self::HttpStatus { status: 400 | 413 | 422 }
        )
    }

    /// Whether this error represents an HTTP/transport/cancellation failure during embedding.
    pub fn is_http_or_cancel(&self) -> bool {
        matches!(
            self,
            Self::Cancelled
                | Self::HttpTimeout(_)
                | Self::HttpConnect(_)
                | Self::HttpStatus { .. }
                | Self::HttpTransport(_)
        )
    }
}

impl From<rusqlite::Error> for AppError {
    fn from(err: rusqlite::Error) -> Self {
        let code_name = match &err {
            rusqlite::Error::SqliteFailure(ffi_err, _) => {
                format!("SQLITE_{:?}", ffi_err.code).to_uppercase()
            }
            _ => "SQLITE_ERROR".to_string(),
        };
        Self::Sqlite {
            code_name,
            message: err.to_string(),
        }
    }
}

impl From<lancedb::Error> for AppError {
    fn from(err: lancedb::Error) -> Self {
        Self::Lance(err.to_string())
    }
}

impl From<serde_json::Error> for AppError {
    fn from(err: serde_json::Error) -> Self {
        Self::Value(format!("Invalid JSON: {err}"))
    }
}
