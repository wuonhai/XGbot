use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use pi_agent::PiAgentError;
use pi_ai::PiAiError;
use pi_session::SessionError;
use serde_json::json;
use thiserror::Error;

/// Unified HTTP/server error type for `pi-server`.
#[derive(Debug, Error)]
pub enum ServerError {
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    Conflict(String),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Ai(#[from] PiAiError),
    #[error("{0}")]
    Internal(String),
}

impl IntoResponse for ServerError {
    fn into_response(self) -> Response {
        let status = match &self {
            ServerError::NotFound(_) => StatusCode::NOT_FOUND,
            ServerError::BadRequest(_) => StatusCode::BAD_REQUEST,
            ServerError::Conflict(_) => StatusCode::CONFLICT,
            ServerError::Session(err) => match err {
                SessionError::EntryNotFound(_) => StatusCode::NOT_FOUND,
                SessionError::InvalidSessionId(_) | SessionError::InvalidSessionFile(_) => {
                    StatusCode::BAD_REQUEST
                }
                SessionError::Agent(PiAgentError::InvalidState(_)) => StatusCode::CONFLICT,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            },
            ServerError::Ai(_) | ServerError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let body = Json(json!({ "error": self.to_string() }));
        (status, body).into_response()
    }
}
