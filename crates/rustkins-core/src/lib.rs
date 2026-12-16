//! Core model, storage and pipeline engine for Rustkins.

pub mod controller;
pub mod error;
pub mod model;
pub mod pipeline;
pub mod runner;
pub mod store;

pub use controller::{Config, Controller};
pub use error::{Result, RustkinsError};
pub use model::{BuildRecord, BuildStatus, Job, JobSummary, NewJob};
pub use pipeline::{Pipeline, Stage, Step};
