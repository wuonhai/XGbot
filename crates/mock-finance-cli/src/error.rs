use agent_protocol::{
    CliExecuteResponse, ConflictPayload, CLI_EXIT_FORBIDDEN, CLI_EXIT_VALIDATION_ERROR,
    CLI_EXIT_VERSION_CONFLICT,
};
use thiserror::Error;

/// Domain & protocol errors produced by `mock-finance-cli`.
#[derive(Debug, Error)]
pub enum CliError {
    #[error("forbidden: {0}")]
    Forbidden(String),

    #[error("validation error: {0}")]
    Validation(String),

    #[error("version conflict: {}", .0.message)]
    Conflict(Box<ConflictPayload>),

    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("internal error: {0}")]
    Internal(String),
}

impl CliError {
    pub fn exit_code(&self) -> i32 {
        match self {
            CliError::Conflict(_) => CLI_EXIT_VERSION_CONFLICT,
            CliError::Forbidden(_) => CLI_EXIT_FORBIDDEN,
            CliError::Validation(_) => CLI_EXIT_VALIDATION_ERROR,
            CliError::Database(_) | CliError::Json(_) | CliError::Internal(_) => 1,
        }
    }

    pub fn to_execute_response(&self) -> CliExecuteResponse {
        match self {
            CliError::Conflict(payload) => CliExecuteResponse::conflict((**payload).clone()),
            CliError::Forbidden(msg) => CliExecuteResponse::error(msg.clone()),
            CliError::Validation(msg) => CliExecuteResponse::error(msg.clone()),
            other => CliExecuteResponse::error(other.to_string()),
        }
    }
}
