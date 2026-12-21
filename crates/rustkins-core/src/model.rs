//! Core data types: jobs, builds and their states.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{Result, RustkinsError};
use crate::pipeline::Pipeline;

const MAX_JOB_NAME_LEN: usize = 128;
const MAX_DESCRIPTION_LEN: usize = 1024;

/// One build parameter declared by a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParameterDef {
    pub name: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A configured job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub pipeline: Pipeline,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<ParameterDef>,
}

/// Input used to create a job.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewJob {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub pipeline: Pipeline,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<ParameterDef>,
}

/// Input used to replace the mutable fields of an existing job.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateJob {
    #[serde(default)]
    pub description: Option<String>,
    pub pipeline: Pipeline,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<ParameterDef>,
}

/// Short job view used by list endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSummary {
    pub name: String,
    pub description: Option<String>,
    pub stages: usize,
    pub steps: usize,
    /// Number of parameters that must be supplied before a build can start.
    #[serde(default)]
    pub required_parameters: usize,
}

/// Optional trigger data passed by the API or a Git webhook.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub parameters: BTreeMap<String, String>,
}

impl TriggerOptions {
    /// Trim values and reject unsafe or overlong trigger data.
    pub fn normalized(self) -> Result<Self> {
        let mut parameters = BTreeMap::new();
        for (key, value) in self.parameters {
            let key = key.trim().to_owned();
            validate_parameter_name(&key)?;
            if value.chars().count() > 4096 {
                return Err(RustkinsError::Validation(format!(
                    "parameter '{key}' value is too long (maximum 4096 characters)"
                )));
            }
            if value.contains('\0') {
                return Err(RustkinsError::Validation(format!(
                    "parameter '{key}' value must not contain NUL"
                )));
            }
            parameters.insert(key, value);
        }
        Ok(Self {
            branch: normalize_option(self.branch, "branch", 256, false)?,
            commit: normalize_option(self.commit, "commit", 128, false)?,
            cause: normalize_option(self.cause, "cause", 256, true)?,
            parameters,
        })
    }
}

/// Check that a build parameter name is a valid environment variable suffix.
pub fn validate_parameter_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(RustkinsError::Validation(
            "parameter name must not be empty".to_owned(),
        ));
    }
    if name.len() > 64 {
        return Err(RustkinsError::Validation(format!(
            "parameter name '{name}' must be at most 64 characters"
        )));
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap_or('0');
    if !(first.is_ascii_alphabetic() || first == '_')
        || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(RustkinsError::Validation(format!(
            "parameter name '{name}' must start with a letter or '_' and contain only letters, digits and '_'"
        )));
    }
    Ok(())
}

fn normalize_option(
    value: Option<String>,
    field: &str,
    max_len: usize,
    allow_spaces: bool,
) -> Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > max_len {
        return Err(RustkinsError::Validation(format!(
            "{field} must be at most {max_len} characters"
        )));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(RustkinsError::Validation(format!(
            "{field} must not contain control characters"
        )));
    }
    if !allow_spaces && trimmed.chars().any(char::is_whitespace) {
        return Err(RustkinsError::Validation(format!(
            "{field} must not contain spaces"
        )));
    }
    if trimmed.starts_with('-') {
        return Err(RustkinsError::Validation(format!(
            "{field} must not start with '-'"
        )));
    }
    Ok(Some(trimmed.to_owned()))
}

/// Check that a job name is safe to use as a file name and URL segment.
pub fn validate_job_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(RustkinsError::Validation(
            "job name must not be empty".to_owned(),
        ));
    }
    if name.len() > MAX_JOB_NAME_LEN {
        return Err(RustkinsError::Validation(format!(
            "job name must be at most {MAX_JOB_NAME_LEN} characters"
        )));
    }
    if name == "." || name == ".." {
        return Err(RustkinsError::Validation(format!(
            "job name '{name}' is not allowed"
        )));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(RustkinsError::Validation(format!(
            "job name '{name}' may only contain letters, digits, '-', '_' and '.'"
        )));
    }
    if name.ends_with('.') {
        return Err(RustkinsError::Validation(format!(
            "job name '{name}' must not end with '.'"
        )));
    }
    if is_windows_reserved_name(name) {
        return Err(RustkinsError::Validation(format!(
            "job name '{name}' is reserved on Windows"
        )));
    }
    Ok(())
}

/// Windows treats these device names as reserved even with an extension or in mixed case.
fn is_windows_reserved_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    if matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = base.as_bytes();
    bytes.len() == 4
        && (base.starts_with("COM") || base.starts_with("LPT"))
        && matches!(bytes[3], b'1'..=b'9')
}

impl Job {
    /// Create a validated job.
    pub fn new(
        name: impl Into<String>,
        description: Option<String>,
        pipeline: Pipeline,
    ) -> Result<Self> {
        let name = name.into();
        validate_job_name(&name)?;
        pipeline.validate()?;

        let description = description.and_then(|value| {
            let trimmed = value.trim().to_owned();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        });
        if let Some(description) = &description
            && description.chars().count() > MAX_DESCRIPTION_LEN
        {
            return Err(RustkinsError::Validation(format!(
                "description is too long (maximum {MAX_DESCRIPTION_LEN} characters)"
            )));
        }

        Ok(Self {
            name,
            description,
            pipeline,
            max_concurrent: None,
            parameters: Vec::new(),
        })
    }

    /// Set the per-job concurrency limit. Zero is rejected.
    pub fn with_max_concurrent(mut self, max_concurrent: Option<usize>) -> Result<Self> {
        if max_concurrent == Some(0) {
            return Err(RustkinsError::Validation(
                "max_concurrent must be at least 1".to_owned(),
            ));
        }
        self.max_concurrent = max_concurrent;
        Ok(self)
    }

    /// Validate and set build parameter definitions.
    pub fn with_parameters(mut self, parameters: Vec<ParameterDef>) -> Result<Self> {
        let mut names = HashSet::new();
        let mut validated = Vec::with_capacity(parameters.len());
        for mut parameter in parameters {
            parameter.name = parameter.name.trim().to_owned();
            validate_parameter_name(&parameter.name)?;
            if !names.insert(parameter.name.clone()) {
                return Err(RustkinsError::Validation(format!(
                    "duplicate parameter name '{}'",
                    parameter.name
                )));
            }
            if let Some(default) = &parameter.default {
                if default.chars().count() > 4096 {
                    return Err(RustkinsError::Validation(format!(
                        "parameter '{}' default value is too long (maximum 4096 characters)",
                        parameter.name
                    )));
                }
                if default.contains('\0') {
                    return Err(RustkinsError::Validation(format!(
                        "parameter '{}' default value must not contain NUL",
                        parameter.name
                    )));
                }
            }
            if let Some(description) = &parameter.description
                && description.chars().count() > MAX_DESCRIPTION_LEN
            {
                return Err(RustkinsError::Validation(format!(
                    "parameter '{}' description is too long (maximum {MAX_DESCRIPTION_LEN} characters)",
                    parameter.name
                )));
            }
            validated.push(parameter);
        }
        self.parameters = validated;
        Ok(self)
    }

    /// Build the short view of this job.
    pub fn summary(&self) -> JobSummary {
        JobSummary {
            name: self.name.clone(),
            description: self.description.clone(),
            stages: self.pipeline.stage_count(),
            steps: self.pipeline.step_count(),
            required_parameters: self
                .parameters
                .iter()
                .filter(|parameter| parameter.required)
                .count(),
        }
    }
}

/// Lifecycle state of a build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildStatus {
    Queued,
    Running,
    Success,
    Failed,
    Cancelled,
}

impl BuildStatus {
    /// True when the build reached a final state.
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Success | Self::Failed | Self::Cancelled)
    }

    /// True when the build is queued or running.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }
}

impl std::fmt::Display for BuildStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        };
        f.write_str(text)
    }
}

/// Stored state of one build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildRecord {
    pub job: String,
    pub number: u64,
    pub status: BuildStatus,
    pub queued_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caused_by: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub parameters: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl BuildRecord {
    /// Create a new queued build record.
    pub fn new_queued(job: impl Into<String>, number: u64) -> Self {
        Self {
            job: job.into(),
            number,
            status: BuildStatus::Queued,
            queued_at: Utc::now(),
            started_at: None,
            finished_at: None,
            duration_ms: None,
            branch: None,
            commit: None,
            caused_by: None,
            parameters: BTreeMap::new(),
            error: None,
        }
    }

    /// Mark the build as running.
    pub fn mark_running(&mut self) {
        self.status = BuildStatus::Running;
        self.started_at = Some(Utc::now());
        self.finished_at = None;
        self.duration_ms = None;
        self.error = None;
    }

    /// Mark the build as finished. Works from queued or running state.
    pub fn mark_finished(&mut self, success: bool, error: Option<String>) {
        let finished_at = Utc::now();
        self.status = if success {
            BuildStatus::Success
        } else {
            BuildStatus::Failed
        };
        self.finished_at = Some(finished_at);
        self.duration_ms = self.started_at.map(|started_at| {
            let elapsed = finished_at - started_at;
            elapsed.num_milliseconds().max(0) as u64
        });
        self.error = if success { None } else { error };
    }

    /// Mark the build as cancelled by a user.
    pub fn mark_cancelled(&mut self, reason: Option<String>) {
        let finished_at = Utc::now();
        self.status = BuildStatus::Cancelled;
        self.finished_at = Some(finished_at);
        self.duration_ms = self.started_at.map(|started_at| {
            let elapsed = finished_at - started_at;
            elapsed.num_milliseconds().max(0) as u64
        });
        self.error = reason;
    }
}

/// One archived artifact file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactInfo {
    pub path: String,
    pub size: u64,
}

/// Executor slot counts for the queue API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutorState {
    pub total: usize,
    pub busy: usize,
    pub idle: usize,
}

/// Running and queued builds, plus executor slot counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueState {
    pub executors: ExecutorState,
    pub running: Vec<BuildRecord>,
    pub queued: Vec<BuildRecord>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{Stage, Step};

    fn simple_pipeline() -> Pipeline {
        Pipeline {
            stages: vec![Stage {
                name: "Build".to_owned(),
                steps: vec![Step {
                    name: None,
                    sh: "echo hi".to_owned(),
                    git: None,
                    timeout_secs: None,
                    retries: 0,
                    when: None,
                      ..Default::default()
                  }],
                parallel: Vec::new(),
                  ..Default::default()
              }],
            artifacts: Vec::new(),
            env: Default::default(),
            secrets: Vec::new(),
            post: Default::default(),
             ..Default::default()
         }
    }

    #[test]
    fn accepts_common_job_names() {
        for name in [
            "demo",
            "my-job",
            "build_1",
            "release.v2",
            "console",
            "com10",
        ] {
            assert!(validate_job_name(name).is_ok(), "{name} should be valid");
        }
    }

    #[test]
    fn rejects_windows_reserved_and_trailing_dot_names() {
        for name in ["con", "NUL", "Com1", "lpt9.log", "aux", "release."] {
            assert!(
                validate_job_name(name).is_err(),
                "{name:?} should be rejected"
            );
        }
    }

    #[test]
    fn rejects_unsafe_job_names() {
        for name in [
            "",
            "has space",
            "slash/name",
            "..",
            ".",
            "wild*card",
            "a\\b",
        ] {
            assert!(
                validate_job_name(name).is_err(),
                "{name:?} should be rejected"
            );
        }
    }

    #[test]
    fn job_new_validates_name_and_pipeline() {
        assert!(Job::new("demo", None, simple_pipeline()).is_ok());
        assert!(Job::new("bad name", None, simple_pipeline()).is_err());
        let empty = Pipeline {
            stages: vec![],
            artifacts: Vec::new(),
            env: Default::default(),
            secrets: Vec::new(),
            post: Default::default(),
                ..Default::default()
            };
        assert!(Job::new("demo", None, empty).is_err());
    }

    #[test]
    fn job_summary_counts_stages_and_steps() {
        let job = Job::new("demo", Some("  a demo  ".to_owned()), simple_pipeline()).unwrap();
        assert_eq!(job.description.as_deref(), Some("a demo"));
        let summary = job.summary();
        assert_eq!(summary.name, "demo");
        assert_eq!(summary.stages, 1);
        assert_eq!(summary.steps, 1);
    }

    #[test]
    fn blank_description_becomes_none() {
        let job = Job::new("demo", Some("   ".to_owned()), simple_pipeline()).unwrap();
        assert_eq!(job.description, None);
    }

    #[test]
    fn build_record_lifecycle() {
        let mut build = BuildRecord::new_queued("demo", 1);
        assert_eq!(build.status, BuildStatus::Queued);
        assert!(build.status.is_active());
        assert!(!build.status.is_finished());
        assert!(build.started_at.is_none());

        build.mark_running();
        assert_eq!(build.status, BuildStatus::Running);
        assert!(build.started_at.is_some());

        build.mark_finished(true, Some("ignored".to_owned()));
        assert_eq!(build.status, BuildStatus::Success);
        assert!(build.status.is_finished());
        assert!(build.finished_at.is_some());
        assert!(build.duration_ms.is_some());
        assert!(build.error.is_none());

        let mut failed = BuildRecord::new_queued("demo", 2);
        failed.mark_running();
        failed.mark_finished(false, Some("boom".to_owned()));
        assert_eq!(failed.status, BuildStatus::Failed);
        assert_eq!(failed.error.as_deref(), Some("boom"));

        let mut cancelled = BuildRecord::new_queued("demo", 3);
        cancelled.mark_running();
        cancelled.mark_cancelled(Some("cancelled by user".to_owned()));
        assert_eq!(cancelled.status, BuildStatus::Cancelled);
        assert!(cancelled.status.is_finished());
        assert!(cancelled.finished_at.is_some());
        assert_eq!(cancelled.error.as_deref(), Some("cancelled by user"));
    }

    #[test]
    fn trigger_options_validate_and_trim() {
        let options = TriggerOptions {
            branch: Some(" feature/x ".to_owned()),
            commit: Some(" abc123 ".to_owned()),
            cause: Some(" webhook from git ".to_owned()),
            parameters: BTreeMap::from([("name".to_owned(), "world".to_owned())]),
        }
        .normalized()
        .unwrap();
        assert_eq!(options.branch.as_deref(), Some("feature/x"));
        assert_eq!(options.commit.as_deref(), Some("abc123"));
        assert_eq!(options.cause.as_deref(), Some("webhook from git"));

        let blank = TriggerOptions {
            branch: Some("  ".to_owned()),
            ..TriggerOptions::default()
        }
        .normalized()
        .unwrap();
        assert_eq!(blank.branch, None);

        let bad = TriggerOptions {
            branch: Some("bad branch".to_owned()),
            ..TriggerOptions::default()
        };
        assert!(matches!(
            bad.normalized(),
            Err(RustkinsError::Validation(_))
        ));

        let control = TriggerOptions {
            commit: Some("abc\nxyz".to_owned()),
            ..TriggerOptions::default()
        };
        assert!(matches!(
            control.normalized(),
            Err(RustkinsError::Validation(_))
        ));
    }

    #[test]
    fn build_status_serializes_as_snake_case() {
        assert_eq!(
            serde_json::to_string(&BuildStatus::Queued).unwrap(),
            "\"queued\""
        );
        assert_eq!(
            serde_json::to_string(&BuildStatus::Running).unwrap(),
            "\"running\""
        );
        assert_eq!(
            serde_json::to_string(&BuildStatus::Success).unwrap(),
            "\"success\""
        );
        assert_eq!(
            serde_json::to_string(&BuildStatus::Failed).unwrap(),
            "\"failed\""
        );
        assert_eq!(
            serde_json::to_string(&BuildStatus::Cancelled).unwrap(),
            "\"cancelled\""
        );
    }
}
