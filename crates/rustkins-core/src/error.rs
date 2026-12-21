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

    #[error("build {number} for job '{job}' is not active")]
    BuildNotActive { job: String, number: u64 },

    #[error("token '{0}' already exists")]
    TokenExists(String),

    #[error(
        "refusing to listen on a non-local address without authentication; create an API token with 'rustkins token create', configure Google OAuth, or pass --allow-anonymous"
    )]
    AuthRequired,

    #[error("secret '{0}' not found")]
    SecretNotFound(String),

    #[error("credential '{0}' not found")]
    CredentialNotFound(String),

    #[error("artifact '{path}' not found for build {number} of job '{job}'")]
    ArtifactNotFound {
        job: String,
        number: u64,
        path: String,
    },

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
