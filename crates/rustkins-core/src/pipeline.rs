//! Pipeline definition and validation.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Deserializer, Serialize};

use crate::condition::parse_condition;
use crate::credentials::{CredentialKind, validate_credential_reference};
use crate::error::{Result, RustkinsError};

/// A declarative pipeline: an ordered list of stages, each with ordered steps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pipeline {
    pub stages: Vec<Stage>,
    /// Paths relative to the build workspace to archive after the build.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    /// Static environment variables for all steps.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Names of stored secrets to inject as environment variables.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
    /// Environment variable name to secret-text credential id map.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub credentials: BTreeMap<String, String>,
    /// Steps that run after the main stages finish.
    #[serde(default, skip_serializing_if = "PostActions::is_empty")]
    pub post: PostActions,
}

/// A named group of steps. Stages run in order.
///
/// A stage has one of `steps`, `parallel` (child stages that run at the same
/// time) or `matrix` (one run of child stages per axis value combination).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stage {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Step>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parallel: Vec<Stage>,
    /// Optional condition; the stage is skipped when it evaluates to false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    /// Matrix expansion: run `matrix.stages` once per axis value combination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matrix: Option<Matrix>,
}

/// A matrix stage body. Each axis value combination runs `stages` and `post`
/// with environment variables named after the axes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Matrix {
    pub axes: Vec<MatrixAxis>,
    pub stages: Vec<Stage>,
    #[serde(default, skip_serializing_if = "PostActions::is_empty")]
    pub post: PostActions,
}

/// One matrix axis, for example `GOARCH` with values `amd64` and `arm64`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatrixAxis {
    pub name: String,
    pub values: Vec<String>,
}

/// Steps that run after the main stages, based on the build result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostActions {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub success: Vec<Step>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failure: Vec<Step>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub always: Vec<Step>,
}

impl PostActions {
    /// True when no post steps are defined.
    pub fn is_empty(&self) -> bool {
        self.success.is_empty() && self.failure.is_empty() && self.always.is_empty()
    }
}

/// Git checkout settings for a `git` step.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct GitSpec {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
    /// Optional credential id (or `param.NAME` / `env.NAME` reference).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials: Option<String>,
}

impl<'de> Deserialize<'de> for GitSpec {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Detailed {
            url: String,
            #[serde(default)]
            branch: Option<String>,
            #[serde(default)]
            depth: Option<u32>,
            #[serde(default)]
            credentials: Option<String>,
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Url(String),
            Detailed(Detailed),
        }

        Ok(match Repr::deserialize(deserializer)? {
            Repr::Url(url) => Self {
                url,
                branch: None,
                depth: None,
                credentials: None,
            },
            Repr::Detailed(detailed) => Self {
                url: detailed.url,
                branch: detailed.branch,
                depth: detailed.depth,
                credentials: detailed.credentials,
            },
        })
    }
}

/// One build step: either a shell command (`sh`) or a Git checkout (`git`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sh: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<GitSpec>,
    /// Maximum run time for this step, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Number of extra attempts after a failed run (maximum 10).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub retries: u32,
    /// Optional condition; the step is skipped when it evaluates to false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    /// Working directory relative to the build workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Extra environment variables for this step only.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Stored credentials bound to environment variables for this step.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credentials: Vec<CredentialBinding>,
    /// SSH private key credential ids loaded into a temporary ssh-agent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ssh_agent: Vec<String>,
}

/// Bind one stored credential to environment variables for a step.
///
/// - `secret_text`: set `env` to the secret value.
/// - `secret_file`: write the content to a temporary file and set `env` to its path.
/// - `username_password`: set `username_env` and `password_env`.
/// - `ssh_private_key`: write the key to a temporary file and set `key_file_env`
///   (and optional `username_env`).
///
/// `id` is a credential id, or a runtime reference such as `param.NAME` or `env.NAME`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialBinding {
    pub id: String,
    /// Expected stored credential type, when known (for example from Jenkins).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<CredentialKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_file_env: Option<String>,
    /// Skip this binding when its resolved credential id is empty or the
    /// credential is not stored.
    #[serde(default, skip_serializing_if = "is_false")]
    pub optional: bool,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Pipeline {
    /// Parse and validate a pipeline from YAML.
    pub fn from_yaml_str(yaml: &str) -> Result<Self> {
        let pipeline: Pipeline = serde_yaml::from_str(yaml)?;
        pipeline.validate()?;
        Ok(pipeline)
    }

    /// Render this pipeline as YAML.
    pub fn to_yaml_string(&self) -> Result<String> {
        Ok(serde_yaml::to_string(self)?)
    }

    /// Check that the pipeline is structurally valid.
    pub fn validate(&self) -> Result<()> {
        if self.stages.is_empty() {
            return Err(RustkinsError::Validation(
                "pipeline must contain at least one stage".to_owned(),
            ));
        }

        for (index, artifact) in self.artifacts.iter().enumerate() {
            validate_artifact_path(artifact).map_err(|error| {
                RustkinsError::Validation(format!("artifact {}: {error}", index + 1))
            })?;
        }

        for (name, value) in &self.env {
            validate_env_name(name)?;
            if value.len() > 4096 {
                return Err(RustkinsError::Validation(format!(
                    "environment variable '{name}' value is too long (maximum 4096 bytes)"
                )));
            }
            if value.contains('\0') {
                return Err(RustkinsError::Validation(format!(
                    "environment variable '{name}' value must not contain NUL bytes"
                )));
            }
        }
        let mut secret_names = HashSet::new();
        for name in &self.secrets {
            validate_env_name(name)?;
            if !secret_names.insert(name.clone()) {
                return Err(RustkinsError::Validation(format!(
                    "duplicate secret name '{name}'"
                )));
            }
            if self.env.contains_key(name) {
                return Err(RustkinsError::Validation(format!(
                    "secret '{name}' conflicts with an env variable of the same name"
                )));
            }
        }

        for (name, credential_id) in &self.credentials {
            validate_env_name(name)?;
            if !self.env.contains_key(name) && !secret_names.contains(name) {
                validate_credential_reference(credential_id)?;
                continue;
            }
            return Err(RustkinsError::Validation(format!(
                "credential environment variable '{name}' conflicts with an env variable or secret of the same name"
            )));
        }

        let mut stage_names = HashSet::new();
        for (stage_index, stage) in self.stages.iter().enumerate() {
            validate_stage(stage, &mut stage_names, 0, stage_index + 1)?;
        }
        for (kind, steps) in [
            ("success", &self.post.success),
            ("failure", &self.post.failure),
            ("always", &self.post.always),
        ] {
            for (step_index, step) in steps.iter().enumerate() {
                validate_step(step, &format!("post.{kind}"), step_index + 1)?;
            }
        }
        Ok(())
    }

    /// Number of stages in the pipeline, including parallel and matrix child stages.
    pub fn stage_count(&self) -> usize {
        self.stages.iter().map(stage_count).sum()
    }

    /// Total number of steps in the pipeline, including post and matrix steps.
    pub fn step_count(&self) -> usize {
        let stages: usize = self.stages.iter().map(stage_step_count).sum();
        stages + post_step_count(&self.post)
    }
}

impl Step {
    /// Human-readable label used in logs and error messages.
    pub fn label(&self) -> String {
        if let Some(name) = &self.name {
            return name.trim().to_owned();
        }
        if let Some(git) = &self.git {
            let url = redact_git_url(&git.url);
            let mut short: String = url.chars().take(48).collect();
            if url.chars().count() > 48 {
                short.push_str("...");
            }
            return format!("git: {short}");
        }
        let first_line = self.sh.lines().next().unwrap_or("").trim();
        let mut short: String = first_line.chars().take(48).collect();
        if first_line.chars().count() > 48 {
            short.push_str("...");
        }
        format!("sh: {short}")
    }
}

fn stage_count(stage: &Stage) -> usize {
    let children: usize = stage.parallel.iter().map(stage_count).sum();
    let matrix: usize = stage.matrix.as_ref().map_or(0, |matrix| {
        matrix_combos(matrix)
            * matrix
                .stages
                .iter()
                .map(stage_count)
                .sum::<usize>()
    });
    1 + children + matrix
}

fn stage_step_count(stage: &Stage) -> usize {
    let parallel: usize = stage.parallel.iter().map(stage_step_count).sum();
    let matrix: usize = stage.matrix.as_ref().map_or(0, |matrix| {
        matrix_combos(matrix)
            * (matrix
                .stages
                .iter()
                .map(stage_step_count)
                .sum::<usize>()
                + post_step_count(&matrix.post))
    });
    stage.steps.len() + parallel + matrix
}

fn post_step_count(post: &PostActions) -> usize {
    post.success.len() + post.failure.len() + post.always.len()
}

fn matrix_combos(matrix: &Matrix) -> usize {
    matrix
        .axes
        .iter()
        .map(|axis| axis.values.len().max(1))
        .product()
}

fn validate_stage(
    stage: &Stage,
    stage_names: &mut HashSet<String>,
    depth: usize,
    index: usize,
) -> Result<()> {
    let name = stage.name.trim();
    if name.is_empty() {
        return Err(RustkinsError::Validation(format!(
            "stage {index} must have a non-empty name"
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
    if let Some(condition) = &stage.when {
        if let Err(error) = parse_condition(condition) {
            let message = match error {
                RustkinsError::Validation(message) => message,
                other => other.to_string(),
            };
            return Err(RustkinsError::Validation(format!(
                "stage '{name}' has an invalid condition: {message}"
            )));
        }
    }
    let kinds = usize::from(!stage.steps.is_empty())
        + usize::from(!stage.parallel.is_empty())
        + usize::from(stage.matrix.is_some());
    if kinds == 0 {
        return Err(RustkinsError::Validation(format!(
            "stage '{name}' must contain at least one step or stage"
        )));
    }
    if kinds > 1 {
        return Err(RustkinsError::Validation(format!(
            "stage '{name}' must use only one of steps, parallel or matrix"
        )));
    }
    if !stage.parallel.is_empty() {
        if depth > 0 {
            return Err(RustkinsError::Validation(format!(
                "stage '{name}' cannot nest parallel stages"
            )));
        }
        for (child_index, child) in stage.parallel.iter().enumerate() {
            validate_stage(child, stage_names, depth + 1, child_index + 1)?;
        }
        return Ok(());
    }
    if let Some(matrix) = &stage.matrix {
        if depth > 0 {
            return Err(RustkinsError::Validation(format!(
                "stage '{name}' cannot nest a matrix stage"
            )));
        }
        validate_matrix(name, matrix, stage_names)?;
        return Ok(());
    }
    for (step_index, step) in stage.steps.iter().enumerate() {
        validate_step(step, name, step_index + 1)?;
    }
    Ok(())
}

fn validate_matrix(
    stage_name: &str,
    matrix: &Matrix,
    stage_names: &mut HashSet<String>,
) -> Result<()> {
    if matrix.axes.is_empty() {
        return Err(RustkinsError::Validation(format!(
            "matrix stage '{stage_name}' needs at least one axis"
        )));
    }
    if matrix.axes.len() > 8 {
        return Err(RustkinsError::Validation(format!(
            "matrix stage '{stage_name}' has too many axes (maximum 8)"
        )));
    }
    let mut axis_names = HashSet::new();
    let mut combos: usize = 1;
    for axis in &matrix.axes {
        validate_env_name(&axis.name).map_err(|error| {
            RustkinsError::Validation(format!("matrix stage '{stage_name}': {error}"))
        })?;
        if !axis_names.insert(axis.name.clone()) {
            return Err(RustkinsError::Validation(format!(
                "matrix stage '{stage_name}' has duplicate axis '{}'",
                axis.name
            )));
        }
        if axis.values.is_empty() {
            return Err(RustkinsError::Validation(format!(
                "matrix axis '{}' in stage '{stage_name}' needs at least one value",
                axis.name
            )));
        }
        if axis.values.len() > 64 {
            return Err(RustkinsError::Validation(format!(
                "matrix axis '{}' in stage '{stage_name}' has too many values (maximum 64)",
                axis.name
            )));
        }
        let mut seen = HashSet::new();
        for value in &axis.values {
            if value.trim().is_empty() || value.len() > 128 {
                return Err(RustkinsError::Validation(format!(
                    "matrix axis '{}' in stage '{stage_name}' has an invalid value",
                    axis.name
                )));
            }
            if value.chars().any(|c| c.is_control() || c == '\0') {
                return Err(RustkinsError::Validation(format!(
                    "matrix axis '{}' in stage '{stage_name}' value must not contain control characters",
                    axis.name
                )));
            }
            if !seen.insert(value.clone()) {
                return Err(RustkinsError::Validation(format!(
                    "matrix axis '{}' in stage '{stage_name}' has duplicate value '{value}'",
                    axis.name
                )));
            }
        }
        combos = combos.checked_mul(axis.values.len()).ok_or_else(|| {
            RustkinsError::Validation(format!(
                "matrix stage '{stage_name}' has too many combinations"
            ))
        })?;
    }
    if combos > 64 {
        return Err(RustkinsError::Validation(format!(
            "matrix stage '{stage_name}' has too many combinations (maximum 64)"
        )));
    }
    if matrix.stages.is_empty() {
        return Err(RustkinsError::Validation(format!(
            "matrix stage '{stage_name}' needs at least one stage"
        )));
    }
    for (child_index, child) in matrix.stages.iter().enumerate() {
        validate_stage(child, stage_names, 1, child_index + 1)?;
    }
    for (kind, steps) in [
        ("success", &matrix.post.success),
        ("failure", &matrix.post.failure),
        ("always", &matrix.post.always),
    ] {
        for (step_index, step) in steps.iter().enumerate() {
            validate_step(step, &format!("matrix.post.{kind}"), step_index + 1)?;
        }
    }
    Ok(())
}

fn validate_step(step: &Step, stage: &str, step_number: usize) -> Result<()> {
    let has_sh = !step.sh.trim().is_empty();
    if let Some(git) = &step.git {
        if has_sh {
            return Err(RustkinsError::Validation(format!(
                "step {step_number} in stage '{stage}' must use either sh or git, not both"
            )));
        }
        let url = git.url.trim();
        if url.is_empty() {
            return Err(RustkinsError::Validation(format!(
                "step {step_number} in stage '{stage}' has an empty git url"
            )));
        }
        if url.len() > 2048 {
            return Err(RustkinsError::Validation(format!(
                "step {step_number} in stage '{stage}' has a git url that is too long"
            )));
        }
        if let Some(branch) = &git.branch {
            let branch = branch.trim();
            if branch.is_empty() {
                return Err(RustkinsError::Validation(format!(
                    "step {step_number} in stage '{stage}' has an empty git branch"
                )));
            }
            if branch.len() > 256 || branch.chars().any(|c| c.is_control() || c.is_whitespace()) {
                return Err(RustkinsError::Validation(format!(
                    "step {step_number} in stage '{stage}' has an invalid git branch"
                )));
            }
        }
        if git.depth == Some(0) {
            return Err(RustkinsError::Validation(format!(
                "step {step_number} in stage '{stage}' must have a git depth of at least 1"
            )));
        }
    } else if !has_sh {
        return Err(RustkinsError::Validation(format!(
            "step {step_number} in stage '{stage}' has an empty command"
        )));
    }
    if step.timeout_secs == Some(0) {
        return Err(RustkinsError::Validation(format!(
            "step {step_number} in stage '{stage}' must have a timeout of at least 1 second"
        )));
    }
    if step.retries > 10 {
        return Err(RustkinsError::Validation(format!(
            "step {step_number} in stage '{stage}' must have retries of at most 10"
        )));
    }
    if let Some(step_name) = &step.name
        && step_name.trim().is_empty()
    {
        return Err(RustkinsError::Validation(format!(
            "step {step_number} in stage '{stage}' has an empty name"
        )));
    }
    if let Some(condition) = &step.when
        && let Err(error) = parse_condition(condition)
    {
        let message = match error {
            RustkinsError::Validation(message) => message,
            other => other.to_string(),
        };
        return Err(RustkinsError::Validation(format!(
            "step {step_number} in stage '{stage}' has an invalid condition: {message}"
        )));
    }
    if let Some(dir) = &step.dir {
        validate_step_dir(dir).map_err(|error| {
            RustkinsError::Validation(format!(
                "step {step_number} in stage '{stage}' has an invalid dir: {error}"
            ))
        })?;
    }
    for (name, value) in &step.env {
        validate_env_name(name)?;
        if value.len() > 4096 {
            return Err(RustkinsError::Validation(format!(
                "step {step_number} in stage '{stage}' env '{name}' value is too long (maximum 4096 bytes)"
            )));
        }
        if value.contains('\0') {
            return Err(RustkinsError::Validation(format!(
                "step {step_number} in stage '{stage}' env '{name}' value must not contain NUL bytes"
            )));
        }
    }
    for (binding_index, binding) in step.credentials.iter().enumerate() {
        validate_credential_reference(&binding.id).map_err(|error| {
            RustkinsError::Validation(format!(
                "step {step_number} in stage '{stage}' credential binding {} has an invalid id: {error}",
                binding_index + 1
            ))
        })?;
        for variable in [
            &binding.env,
            &binding.username_env,
            &binding.password_env,
            &binding.key_file_env,
        ]
        .into_iter()
        .flatten()
        {
            validate_env_name(variable)?;
        }
        if binding.env.is_none()
            && binding.username_env.is_none()
            && binding.password_env.is_none()
            && binding.key_file_env.is_none()
        {
            return Err(RustkinsError::Validation(format!(
                "step {step_number} in stage '{stage}' credential binding {} must set env, username_env, password_env or key_file_env",
                binding_index + 1
            )));
        }
        if let Some(kind) = binding.kind {
            let matches = match kind {
                CredentialKind::SecretText | CredentialKind::SecretFile => {
                    binding.env.is_some()
                        && binding.username_env.is_none()
                        && binding.password_env.is_none()
                        && binding.key_file_env.is_none()
                }
                CredentialKind::UsernamePassword => {
                    binding.username_env.is_some()
                        && binding.password_env.is_some()
                        && binding.env.is_none()
                        && binding.key_file_env.is_none()
                }
                CredentialKind::SshPrivateKey => {
                    binding.key_file_env.is_some()
                        && binding.env.is_none()
                        && binding.password_env.is_none()
                }
            };
            if !matches {
                return Err(RustkinsError::Validation(format!(
                    "step {step_number} in stage '{stage}' credential binding {} has a type that does not match its variables",
                    binding_index + 1
                )));
            }
        }
    }
    for reference in &step.ssh_agent {
        validate_credential_reference(reference).map_err(|error| {
            RustkinsError::Validation(format!(
                "step {step_number} in stage '{stage}' has an invalid ssh_agent credential: {error}"
            ))
        })?;
    }
    if let Some(git) = &step.git
        && let Some(credentials) = &git.credentials
    {
        validate_credential_reference(credentials).map_err(|error| {
            RustkinsError::Validation(format!(
                "step {step_number} in stage '{stage}' has an invalid git credential: {error}"
            ))
        })?;
    }
    Ok(())
}

/// Check that a step working directory is a safe relative path.
pub fn validate_step_dir(path: &str) -> Result<()> {
    if path.is_empty() {
        return Err(RustkinsError::Validation(
            "directory must not be empty".to_owned(),
        ));
    }
    if path.len() > 512 {
        return Err(RustkinsError::Validation(
            "directory must be at most 512 characters".to_owned(),
        ));
    }
    if path != path.trim() {
        return Err(RustkinsError::Validation(
            "directory must not have leading or trailing spaces".to_owned(),
        ));
    }
    if path.starts_with('/') || path.contains('\\') {
        return Err(RustkinsError::Validation(format!(
            "directory '{path}' must be a relative path with '/' separators"
        )));
    }
    if path.chars().any(|c| c.is_control() || c == '\0') {
        return Err(RustkinsError::Validation(
            "directory must not contain control characters".to_owned(),
        ));
    }
    if path
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(RustkinsError::Validation(format!(
            "directory '{path}' contains an unsafe segment"
        )));
    }
    Ok(())
}

/// Check that an environment variable name is valid and not reserved.
pub fn validate_env_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(RustkinsError::Validation(
            "environment variable name must not be empty".to_owned(),
        ));
    }
    if name.len() > 128 {
        return Err(RustkinsError::Validation(format!(
            "environment variable name '{name}' is too long (maximum 128 characters)"
        )));
    }
    let mut chars = name.chars();
    let first = chars.next().expect("name is not empty");
    if !(first.is_ascii_alphabetic() || first == '_')
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return Err(RustkinsError::Validation(format!(
            "invalid environment variable name '{name}'"
        )));
    }
    if name.starts_with("RUSTKINS_") {
        return Err(RustkinsError::Validation(format!(
            "environment variable name '{name}' must not start with RUSTKINS_"
        )));
    }
    Ok(())
}

/// Check that an artifact path is a safe relative path.
pub fn validate_artifact_path(path: &str) -> Result<()> {
    if path.is_empty() {
        return Err(RustkinsError::Validation(
            "artifact path must not be empty".to_owned(),
        ));
    }
    if path.len() > 512 {
        return Err(RustkinsError::Validation(
            "artifact path must be at most 512 characters".to_owned(),
        ));
    }
    if path != path.trim() {
        return Err(RustkinsError::Validation(
            "artifact path must not have leading or trailing spaces".to_owned(),
        ));
    }
    if !path.chars().all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '*' | '?')
    }) {
        return Err(RustkinsError::Validation(format!(
            "artifact path '{path}' may only contain letters, digits, '.', '_', '-', '/', '*' and '?'"
        )));
    }
    if path.starts_with('/') {
        return Err(RustkinsError::Validation(format!(
            "artifact path '{path}' must be relative"
        )));
    }
    if path
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(RustkinsError::Validation(format!(
            "artifact path '{path}' contains an unsafe segment"
        )));
    }
    Ok(())
}

/// Hide credentials in a Git URL before writing it to a log.
pub fn redact_git_url(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://")
        && let Some((_, host)) = rest.rsplit_once('@')
    {
        return format!("{scheme}://***@{host}");
    }
    url.to_owned()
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
            git: None,
            timeout_secs: None,
            retries: 0,
            when: None,
                ..Default::default()
            };
        assert_eq!(named.label(), "compile");

        let unnamed = Step {
            name: None,
            sh: "echo build".to_owned(),
            git: None,
            timeout_secs: None,
            retries: 0,
            when: None,
                ..Default::default()
            };
        assert_eq!(unnamed.label(), "sh: echo build");

        let long = Step {
            name: None,
            sh: format!("echo {}", "x".repeat(80)),
            git: None,
            timeout_secs: None,
            retries: 0,
            when: None,
                ..Default::default()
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
    fn parses_git_steps_and_rejects_invalid_git_settings() {
        let yaml = "stages:\n  - name: Build\n    steps:\n      - git: https://example.com/repo.git\n      - git:\n          url: https://example.com/repo.git\n          branch: main\n          depth: 1\n";
        let pipeline = Pipeline::from_yaml_str(yaml).unwrap();
        let steps = &pipeline.stages[0].steps;
        assert_eq!(
            steps[0].git.as_ref().unwrap().url,
            "https://example.com/repo.git"
        );
        assert!(steps[0].sh.is_empty());
        let detailed = steps[1].git.as_ref().unwrap();
        assert_eq!(detailed.branch.as_deref(), Some("main"));
        assert_eq!(detailed.depth, Some(1));
        assert!(steps[1].label().starts_with("git: "));

        let both = "stages:\n  - name: Build\n    steps:\n      - sh: echo hi\n        git: https://example.com/repo.git\n";
        let error = Pipeline::from_yaml_str(both).unwrap_err();
        assert!(error.to_string().contains("either sh or git"), "{error}");

        let empty_url = "stages:\n  - name: Build\n    steps:\n      - git: '  '\n";
        assert!(Pipeline::from_yaml_str(empty_url).is_err());

        let zero_depth = "stages:\n  - name: Build\n    steps:\n      - git:\n          url: https://example.com/repo.git\n          depth: 0\n";
        assert!(Pipeline::from_yaml_str(zero_depth).is_err());
    }

    #[test]
    fn validates_credential_binding_kind() {
        let good = "stages:\n  - name: Build\n    steps:\n      - sh: echo hi\n        credentials:\n          - id: f\n            env: ENV_FILE\n            kind: secret_file\n";
        assert!(Pipeline::from_yaml_str(good).is_ok());
        let bad = "stages:\n  - name: Build\n    steps:\n      - sh: echo hi\n        credentials:\n          - id: f\n            env: ENV_FILE\n            kind: ssh_private_key\n";
        let error = Pipeline::from_yaml_str(bad).unwrap_err();
        assert!(
            error.to_string().contains("does not match its variables"),
            "{error}"
        );
    }

    #[test]
    fn git_urls_redact_credentials() {
        assert_eq!(
            redact_git_url("https://user:secret@example.com/repo.git"),
            "https://***@example.com/repo.git"
        );
        assert_eq!(
            redact_git_url("https://example.com/repo.git"),
            "https://example.com/repo.git"
        );
    }

    #[test]
    fn parses_step_timeout_and_rejects_zero() {
        let yaml =
            "stages:\n  - name: Build\n    steps:\n      - sh: echo hi\n        timeout_secs: 30\n";
        let pipeline = Pipeline::from_yaml_str(yaml).unwrap();
        assert_eq!(pipeline.stages[0].steps[0].timeout_secs, Some(30));

        let zero =
            "stages:\n  - name: Build\n    steps:\n      - sh: echo hi\n        timeout_secs: 0\n";
        let error = Pipeline::from_yaml_str(zero).unwrap_err();
        assert!(error.to_string().contains("at least 1 second"), "{error}");
    }

    #[test]
    fn json_round_trip_preserves_pipeline() {
        let pipeline = Pipeline::from_yaml_str(VALID_YAML).unwrap();
        let json = serde_json::to_string(&pipeline).unwrap();
        let decoded: Pipeline = serde_json::from_str(&json).unwrap();
        assert_eq!(pipeline, decoded);
    }
}
