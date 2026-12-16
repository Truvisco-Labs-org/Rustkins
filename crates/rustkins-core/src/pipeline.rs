//! Pipeline definition and validation.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::error::{Result, RustkinsError};

/// A declarative pipeline: an ordered list of stages, each with ordered steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pipeline {
    pub stages: Vec<Stage>,
}

/// A named group of steps. Stages run in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stage {
    pub name: String,
    pub steps: Vec<Step>,
}

/// One build step. Today the only step kind is `sh`, a shell command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub sh: String,
}

impl Pipeline {
    /// Parse and validate a pipeline from YAML.
    pub fn from_yaml_str(yaml: &str) -> Result<Self> {
        let pipeline: Pipeline = serde_yaml::from_str(yaml)?;
        pipeline.validate()?;
        Ok(pipeline)
    }

    /// Check that the pipeline is structurally valid.
    pub fn validate(&self) -> Result<()> {
        if self.stages.is_empty() {
            return Err(RustkinsError::Validation(
                "pipeline must contain at least one stage".to_owned(),
            ));
        }

        let mut stage_names = HashSet::new();
        for (stage_index, stage) in self.stages.iter().enumerate() {
            let name = stage.name.trim();
            if name.is_empty() {
                return Err(RustkinsError::Validation(format!(
                    "stage {} must have a non-empty name",
                    stage_index + 1
                )));
            }
            if name.chars().count() > 128 {
                return Err(RustkinsError::Validation(format!(
                    "stage name '{name}' is too long (maximum 128 characters)"
                )));
            }
            if !stage_names.insert(name.to_owned()) {
                return Err(RustkinsError::Validation(format!(
                    "duplicate stage name '{name}'"
                )));
            }
            if stage.steps.is_empty() {
                return Err(RustkinsError::Validation(format!(
                    "stage '{name}' must contain at least one step"
                )));
            }
            for (step_index, step) in stage.steps.iter().enumerate() {
                if step.sh.trim().is_empty() {
                    return Err(RustkinsError::Validation(format!(
                        "step {} in stage '{name}' has an empty command",
                        step_index + 1
                    )));
                }
                if let Some(step_name) = &step.name
                    && step_name.trim().is_empty()
                {
                    return Err(RustkinsError::Validation(format!(
                        "step {} in stage '{name}' has an empty name",
                        step_index + 1
                    )));
                }
            }
        }
        Ok(())
    }

    /// Number of stages in the pipeline.
    pub fn stage_count(&self) -> usize {
        self.stages.len()
    }

    /// Total number of steps in the pipeline.
    pub fn step_count(&self) -> usize {
        self.stages.iter().map(|stage| stage.steps.len()).sum()
    }
}

impl Step {
    /// Human-readable label used in logs and error messages.
    pub fn label(&self) -> String {
        if let Some(name) = &self.name {
            return name.trim().to_owned();
        }
        let first_line = self.sh.lines().next().unwrap_or("").trim();
        let mut short: String = first_line.chars().take(48).collect();
        if first_line.chars().count() > 48 {
            short.push_str("...");
        }
        format!("sh: {short}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_YAML: &str = r#"
stages:
  - name: Build
    steps:
      - sh: echo build
      - name: unit tests
        sh: echo test
  - name: Package
    steps:
      - name: archive
        sh: echo package
"#;

    #[test]
    fn parses_valid_yaml_pipeline() {
        let pipeline = Pipeline::from_yaml_str(VALID_YAML).expect("valid pipeline");
        assert_eq!(pipeline.stage_count(), 2);
        assert_eq!(pipeline.step_count(), 3);
        assert_eq!(pipeline.stages[0].name, "Build");
        assert_eq!(pipeline.stages[0].steps[0].name, None);
        assert_eq!(pipeline.stages[0].steps[0].sh, "echo build");
        assert_eq!(
            pipeline.stages[0].steps[1].name.as_deref(),
            Some("unit tests")
        );
    }

    #[test]
    fn step_labels_prefer_name_and_truncate_long_commands() {
        let named = Step {
            name: Some(" compile ".to_owned()),
            sh: "cargo build".to_owned(),
        };
        assert_eq!(named.label(), "compile");

        let unnamed = Step {
            name: None,
            sh: "echo build".to_owned(),
        };
        assert_eq!(unnamed.label(), "sh: echo build");

        let long = Step {
            name: None,
            sh: format!("echo {}", "x".repeat(80)),
        };
        let label = long.label();
        assert!(label.ends_with("..."), "label was {label}");
        assert!(label.chars().count() <= 56, "label was {label}");
    }

    #[test]
    fn rejects_empty_pipeline() {
        let error = Pipeline::from_yaml_str("stages: []\n").unwrap_err();
        assert!(error.to_string().contains("at least one stage"), "{error}");
    }

    #[test]
    fn rejects_empty_stage_name() {
        let yaml = "stages:\n  - name: '  '\n    steps:\n      - sh: echo hi\n";
        let error = Pipeline::from_yaml_str(yaml).unwrap_err();
        assert!(error.to_string().contains("non-empty name"), "{error}");
    }

    #[test]
    fn rejects_duplicate_stage_names() {
        let yaml = "stages:\n  - name: Build\n    steps:\n      - sh: echo a\n  - name: Build\n    steps:\n      - sh: echo b\n";
        let error = Pipeline::from_yaml_str(yaml).unwrap_err();
        assert!(error.to_string().contains("duplicate stage"), "{error}");
    }

    #[test]
    fn rejects_stage_without_steps() {
        let yaml = "stages:\n  - name: Build\n    steps: []\n";
        let error = Pipeline::from_yaml_str(yaml).unwrap_err();
        assert!(error.to_string().contains("at least one step"), "{error}");
    }

    #[test]
    fn rejects_empty_command() {
        let yaml = "stages:\n  - name: Build\n    steps:\n      - sh: '   '\n";
        let error = Pipeline::from_yaml_str(yaml).unwrap_err();
        assert!(error.to_string().contains("empty command"), "{error}");
    }

    #[test]
    fn rejects_unknown_fields() {
        let yaml = "stages:\n  - name: Build\n    stepz:\n      - sh: echo hi\n";
        assert!(Pipeline::from_yaml_str(yaml).is_err());
    }

    #[test]
    fn json_round_trip_preserves_pipeline() {
        let pipeline = Pipeline::from_yaml_str(VALID_YAML).unwrap();
        let json = serde_json::to_string(&pipeline).unwrap();
        let decoded: Pipeline = serde_json::from_str(&json).unwrap();
        assert_eq!(pipeline, decoded);
    }
}
