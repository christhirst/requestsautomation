use config::ConfigError;
use polars::prelude::PolarsError;
use reqwest::{Error as ReqwestError, StatusCode};
use thiserror::Error;
use tonic::{Code, Status};
use tracing::subscriber::SetGlobalDefaultError;

#[derive(Error, Debug)]
pub enum CliError {
    #[error("Entity '{entity}' with id {id} not found")]
    EntityNotFound { entity: &'static str, id: i64 },

    #[error("Invalid argument: {0}")]
    InvalidArgument(String),

    #[error("Invalid action: {0}")]
    InvalidAction(String),

    #[error("Precondition failed: {0}")]
    FailedPrecondition(String),

    #[error("Invalid socket address: {0}")]
    InvalidAddress(#[from] std::net::AddrParseError),

    #[error("Configuration error: {0}")]
    Config(#[from] ConfigError),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Polars error: {0}")]
    Polars(#[from] PolarsError),

    #[error("HTTP request error: {0}")]
    Http(#[from] ReqwestError),

    #[error("Tracing subscriber error: {0}")]
    GlobalDefaultError(#[from] SetGlobalDefaultError),

    #[error("Database error: {0}")]
    Database(#[from] surrealdb::Error),

    #[error("Tonic reflection error: {0}")]
    TonicReflection(#[from] tonic_reflection::server::Error),

    #[error("Tonic transport error: {0}")]
    TonicTransport(#[from] tonic::transport::Error),

    #[error("Internal error: {0}")]
    Internal(String),
}

impl From<CliError> for Status {
    fn from(val: CliError) -> Self {
        match &val {
            CliError::EntityNotFound { .. } => Status::new(Code::NotFound, val.to_string()),
            CliError::InvalidAction(_) | CliError::InvalidArgument(_) | CliError::Polars(_) => {
                Status::new(Code::InvalidArgument, val.to_string())
            }
            CliError::FailedPrecondition(_) => {
                Status::new(Code::FailedPrecondition, val.to_string())
            }
            CliError::Http(err) => {
                let code = match err.status() {
                    Some(StatusCode::UNAUTHORIZED) => Code::Unauthenticated,
                    Some(StatusCode::FORBIDDEN) => Code::PermissionDenied,
                    Some(StatusCode::NOT_FOUND) => Code::NotFound,
                    Some(StatusCode::BAD_REQUEST) => Code::InvalidArgument,
                    _ => Code::Unavailable,
                };
                Status::new(code, val.to_string())
            }
            _ => Status::new(Code::Internal, val.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entity_not_found_maps_to_not_found() {
        let status = Status::from(CliError::EntityNotFound {
            entity: "Task",
            id: 42,
        });
        assert_eq!(status.code(), Code::NotFound);
    }

    #[test]
    fn invalid_argument_maps_to_invalid_argument() {
        let status = Status::from(CliError::InvalidArgument("bad mode".to_string()));
        assert_eq!(status.code(), Code::InvalidArgument);
    }

    #[test]
    fn invalid_action_maps_to_invalid_argument() {
        let status = Status::from(CliError::InvalidAction("unknown".to_string()));
        assert_eq!(status.code(), Code::InvalidArgument);
    }

    #[test]
    fn failed_precondition_maps_to_failed_precondition() {
        let status = Status::from(CliError::FailedPrecondition("db disabled".to_string()));
        assert_eq!(status.code(), Code::FailedPrecondition);
    }

    #[test]
    fn internal_error_maps_to_internal() {
        let status = Status::from(CliError::Internal("boom".to_string()));
        assert_eq!(status.code(), Code::Internal);
    }
}
