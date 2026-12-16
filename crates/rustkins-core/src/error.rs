//! Error types shared by the core engine.

use thiserror::Error;

/// Errors returned by Rustkins core operations.
#[derive(Debug, Error)]
pub enum RustkinsError {
    #[error("job '{0}' not found")]
    JobNotFound(String),

    #[error("build {number} for job '{job}' not found")]
    BuildNotFound { job: String, number: u64 },

    #[error("job '{0}' already exists")]
    JobExists(String),

    #[error("job '{0}' has active builds and cannot be deleted")]
    JobHasActiveBuilds(String),

    #[error("{0}")]
    Validation(String),

    #[error("build queue is closed")]
    QueueClosed,

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("yaml error: {0}")]
    Yaml(#[from] serde_yaml::Error),
}

/// Convenience result type for core operations.
pub type Result<T> = std::result::Result<T, RustkinsError>;
