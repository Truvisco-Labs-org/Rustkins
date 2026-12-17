//! Core model, storage and pipeline engine for Rustkins.

pub mod auth;
pub mod condition;
pub mod controller;
pub mod error;
pub mod model;
pub mod pipeline;
pub mod runner;
pub mod secrets;
pub mod store;

pub use auth::{
    CreatedToken, Role, StoredToken, TokenIdentity, TokenStore, TokenSummary, clear_webhook_secret,
    generate_random_hex, set_webhook_secret, verify_webhook_secret,
};
pub use condition::{Condition, evaluate_condition, parse_condition};
pub use controller::{Config, Controller};
pub use error::{Result, RustkinsError};
pub use model::{
    ArtifactInfo, BuildRecord, BuildStatus, ExecutorState, Job, JobSummary, NewJob, ParameterDef,
    QueueState, TriggerOptions, UpdateJob,
};
pub use pipeline::{
    GitSpec, Pipeline, PostActions, Stage, Step, redact_git_url, validate_artifact_path,
    validate_env_name,
};
pub use secrets::SecretStore;
