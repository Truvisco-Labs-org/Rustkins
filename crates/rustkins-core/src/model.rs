//! Core data types: jobs, builds and their states.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{Result, RustkinsError};
use crate::pipeline::Pipeline;

const MAX_JOB_NAME_LEN: usize = 128;
const MAX_DESCRIPTION_LEN: usize = 1024;

/// A configured job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub pipeline: Pipeline,
}

/// Input used to create a job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewJob {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub pipeline: Pipeline,
}

/// Short job view used by list endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSummary {
    pub name: String,
    pub description: Option<String>,
    pub stages: usize,
    pub steps: usize,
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
        })
    }

    /// Build the short view of this job.
    pub fn summary(&self) -> JobSummary {
        JobSummary {
            name: self.name.clone(),
            description: self.description.clone(),
            stages: self.pipeline.stage_count(),
            steps: self.pipeline.step_count(),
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
}

impl BuildStatus {
    /// True when the build reached a final state.
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Success | Self::Failed)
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
                }],
            }],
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
        let empty = Pipeline { stages: vec![] };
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
    }
}
