//! Stored credentials for pipelines: secret text, secret files,
//! username/password pairs and SSH private keys.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Result, RustkinsError};
use crate::model::Job;
use crate::pipeline::{CredentialBinding, Pipeline, PostActions, Stage, Step};
use crate::store::write_json_atomic;

/// Maximum length of a credential description.
const MAX_DESCRIPTION_LEN: usize = 1024;
/// Maximum size of a secret, secret file or private key.
const MAX_SECRET_BYTES: usize = 262_144;
/// Maximum size of a username or password.
const MAX_FIELD_BYTES: usize = 65_536;

/// Kind of a stored credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialKind {
    SecretText,
    SecretFile,
    UsernamePassword,
    SshPrivateKey,
}

impl CredentialKind {
    /// Short lowercase name used by the CLI.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SecretText => "secret-text",
            Self::SecretFile => "secret-file",
            Self::UsernamePassword => "username-password",
            Self::SshPrivateKey => "ssh-private-key",
        }
    }

    /// Name used by JSON files such as `credentials.json` and job files.
    pub fn json_name(self) -> &'static str {
        match self {
            Self::SecretText => "secret_text",
            Self::SecretFile => "secret_file",
            Self::UsernamePassword => "username_password",
            Self::SshPrivateKey => "ssh_private_key",
        }
    }
}

impl std::str::FromStr for CredentialKind {
    type Err = RustkinsError;

    fn from_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "secret-text" | "text" | "string" => Ok(Self::SecretText),
            "secret-file" | "file" => Ok(Self::SecretFile),
            "username-password" | "userpass" => Ok(Self::UsernamePassword),
            "ssh-private-key" | "ssh-key" | "ssh" => Ok(Self::SshPrivateKey),
            other => Err(RustkinsError::Validation(format!(
                "unknown credential type '{other}' (use secret-text, secret-file, username-password or ssh-private-key)"
            ))),
        }
    }
}

/// Public credential details. Values are never included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialMeta {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: CredentialKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Secret value of a credential.
#[derive(Clone, PartialEq, Eq)]
pub enum CredentialValue {
    SecretText(String),
    SecretFile(String),
    UsernamePassword { username: String, password: String },
    SshPrivateKey { username: Option<String>, private_key: String },
}

impl CredentialValue {
    /// Kind of this value.
    pub fn kind(&self) -> CredentialKind {
        match self {
            Self::SecretText(_) => CredentialKind::SecretText,
            Self::SecretFile(_) => CredentialKind::SecretFile,
            Self::UsernamePassword { .. } => CredentialKind::UsernamePassword,
            Self::SshPrivateKey { .. } => CredentialKind::SshPrivateKey,
        }
    }
}

impl std::fmt::Debug for CredentialValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SecretText(_) => f.write_str("SecretText(<redacted>)"),
            Self::SecretFile(_) => f.write_str("SecretFile(<redacted>)"),
            Self::UsernamePassword { .. } => f.write_str("UsernamePassword(<redacted>)"),
            Self::SshPrivateKey { .. } => f.write_str("SshPrivateKey(<redacted>)"),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CredentialFile {
    #[serde(default)]
    credentials: BTreeMap<String, StoredCredential>,
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredCredential {
    id: String,
    kind: CredentialKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    /// Secret text or secret file content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    /// Password for username/password credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    password: Option<String>,
    /// Private key for SSH credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    private_key: Option<String>,
}

impl std::fmt::Debug for StoredCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredCredential")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("description", &self.description)
            .finish_non_exhaustive()
    }
}

impl StoredCredential {
    fn into_value(self) -> Result<CredentialValue> {
        match self.kind {
            CredentialKind::SecretText => Ok(CredentialValue::SecretText(
                self.secret.ok_or_else(|| {
                    RustkinsError::Validation(format!(
                        "credential '{}' has no secret value",
                        self.id
                    ))
                })?,
            )),
            CredentialKind::SecretFile => Ok(CredentialValue::SecretFile(
                self.secret.ok_or_else(|| {
                    RustkinsError::Validation(format!(
                        "credential '{}' has no file content",
                        self.id
                    ))
                })?,
            )),
            CredentialKind::UsernamePassword => Ok(CredentialValue::UsernamePassword {
                username: self.username.ok_or_else(|| {
                    RustkinsError::Validation(format!("credential '{}' has no username", self.id))
                })?,
                password: self.password.ok_or_else(|| {
                    RustkinsError::Validation(format!("credential '{}' has no password", self.id))
                })?,
            }),
            CredentialKind::SshPrivateKey => Ok(CredentialValue::SshPrivateKey {
                username: self.username,
                private_key: self.private_key.ok_or_else(|| {
                    RustkinsError::Validation(format!(
                        "credential '{}' has no private key",
                        self.id
                    ))
                })?,
            }),
        }
    }
}

/// Persistent credential map stored in `<data-dir>/credentials.json` (mode 600 on Unix).
#[derive(Debug, Clone)]
pub struct CredentialStore {
    path: PathBuf,
}

impl CredentialStore {
    /// Point at the credential file under `data_dir`.
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self {
            path: data_dir.as_ref().join("credentials.json"),
        }
    }

    /// List credential details (never values), sorted by id.
    pub fn list(&self) -> Result<Vec<CredentialMeta>> {
        let credentials = self.load()?;
        Ok(credentials
            .into_values()
            .map(|credential| CredentialMeta {
                id: credential.id,
                kind: credential.kind,
                description: credential.description,
            })
            .collect())
    }

    /// Get the secret value of one credential.
    pub fn get(&self, id: &str) -> Result<CredentialValue> {
        let credentials = self.load()?;
        credentials
            .get(id)
            .cloned()
            .ok_or_else(|| RustkinsError::CredentialNotFound(id.to_owned()))?
            .into_value()
    }

    /// Create or replace a credential.
    pub fn set(
        &self,
        id: &str,
        description: Option<&str>,
        value: CredentialValue,
    ) -> Result<()> {
        validate_credential_id(id)?;
        let description = normalize_description(description)?;
        let stored = match value {
            CredentialValue::SecretText(secret) => StoredCredential {
                id: id.to_owned(),
                kind: CredentialKind::SecretText,
                description,
                secret: Some(validate_secret(&secret, "secret value")?),
                username: None,
                password: None,
                private_key: None,
            },
            CredentialValue::SecretFile(content) => StoredCredential {
                id: id.to_owned(),
                kind: CredentialKind::SecretFile,
                description,
                secret: Some(validate_secret(&content, "secret file content")?),
                username: None,
                password: None,
                private_key: None,
            },
            CredentialValue::UsernamePassword { username, password } => StoredCredential {
                id: id.to_owned(),
                kind: CredentialKind::UsernamePassword,
                description,
                secret: None,
                username: Some(validate_field(&username, "username")?),
                password: Some(validate_field(&password, "password")?),
                private_key: None,
            },
            CredentialValue::SshPrivateKey {
                username,
                private_key,
            } => StoredCredential {
                id: id.to_owned(),
                kind: CredentialKind::SshPrivateKey,
                description,
                secret: None,
                username: match username {
                    Some(username) => Some(validate_field(&username, "username")?),
                    None => None,
                },
                password: None,
                private_key: Some(validate_secret(&private_key, "private key")?),
            },
        };
        if stored.kind == CredentialKind::SshPrivateKey
            && !stored
                .private_key
                .as_deref()
                .is_some_and(|key| key.contains("PRIVATE KEY"))
        {
            return Err(RustkinsError::Validation(
                "private key must look like a PEM private key".to_owned(),
            ));
        }
        let mut credentials = self.load()?;
        credentials.insert(id.to_owned(), stored);
        self.save(&credentials)
    }

    /// Remove a credential. Returns false when it does not exist.
    pub fn remove(&self, id: &str) -> Result<bool> {
        let mut credentials = self.load()?;
        if credentials.remove(id).is_none() {
            return Ok(false);
        }
        self.save(&credentials)?;
        Ok(true)
    }

    fn load(&self) -> Result<BTreeMap<String, StoredCredential>> {
        match std::fs::read_to_string(&self.path) {
            Ok(raw) => {
                let file: CredentialFile = serde_json::from_str(&raw)?;
                Ok(file.credentials)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(error) => Err(error.into()),
        }
    }

    fn save(&self, credentials: &BTreeMap<String, StoredCredential>) -> Result<()> {
        let file = CredentialFile {
            credentials: credentials.clone(),
        };
        write_json_atomic(&self.path, &file)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
}

fn normalize_description(description: Option<&str>) -> Result<Option<String>> {
    let Some(description) = description else {
        return Ok(None);
    };
    let trimmed = description.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_DESCRIPTION_LEN {
        return Err(RustkinsError::Validation(format!(
            "credential description is too long (maximum {MAX_DESCRIPTION_LEN} characters)"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(RustkinsError::Validation(
            "credential description must not contain control characters".to_owned(),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

/// Check that a credential id is safe to show and to use as a file name.
pub fn validate_credential_id(id: &str) -> Result<()> {
    if id.is_empty() {
        return Err(RustkinsError::Validation(
            "credential id must not be empty".to_owned(),
        ));
    }
    if id.len() > 128 {
        return Err(RustkinsError::Validation(
            "credential id must be at most 128 characters".to_owned(),
        ));
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(RustkinsError::Validation(format!(
            "credential id '{id}' may only contain letters, digits, '-', '_' and '.'"
        )));
    }
    if id == "." || id == ".." {
        return Err(RustkinsError::Validation(format!(
            "credential id '{id}' is not allowed"
        )));
    }
    Ok(())
}

/// Validate a credential id or a runtime reference such as `param.NAME` or `env.NAME`.
pub fn validate_credential_reference(reference: &str) -> Result<()> {
    if let Some(rest) = reference
        .strip_prefix("param.")
        .or_else(|| reference.strip_prefix("params."))
    {
        return crate::model::validate_parameter_name(rest);
    }
    if let Some(rest) = reference.strip_prefix("env.") {
        return crate::pipeline::validate_env_name(rest);
    }
    validate_credential_id(reference)
}

/// Resolve a credential reference against build parameters and environment.
///
/// A literal id is returned unchanged. `param.NAME` and `params.NAME` read the
/// build parameter `NAME`; `env.NAME` reads environment variable `NAME`.
/// Missing values resolve to an empty string.
pub fn resolve_credential_reference(
    reference: &str,
    parameters: &BTreeMap<String, String>,
    env: &BTreeMap<String, String>,
) -> String {
    if let Some(rest) = reference
        .strip_prefix("param.")
        .or_else(|| reference.strip_prefix("params."))
    {
        return parameters.get(rest).cloned().unwrap_or_default();
    }
    if let Some(rest) = reference.strip_prefix("env.") {
        return env.get(rest).cloned().unwrap_or_default();
    }
    reference.to_owned()
}

/// One credential id required by one or more jobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequiredCredential {
    /// Credential id used by the jobs.
    pub id: String,
    /// Expected credential types. More than one entry means the jobs disagree.
    pub types: Vec<CredentialKind>,
    /// Jobs that use this credential id, sorted by name.
    pub jobs: Vec<String>,
}

/// A dynamic credential reference that depends on build parameters or environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicCredentialReference {
    /// Reference text such as `param.SSH_CREDENTIALS` or `env.ENV_DB_CREDENTIAL_ID`.
    pub reference: String,
    /// Jobs that use this reference, sorted by name.
    pub jobs: Vec<String>,
}

/// Result of scanning job definitions for credential references.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CredentialScan {
    /// Literal credential ids required by at least one job, sorted by id.
    pub required: Vec<RequiredCredential>,
    /// Dynamic references such as `param.NAME` or `env.NAME` that depend on a build.
    pub dynamic: Vec<DynamicCredentialReference>,
}

/// Scan all jobs under `<data_dir>/jobs` for required credentials.
///
/// This only reads files; it does not create directories or change the data directory.
pub fn scan_job_credentials(data_dir: impl AsRef<Path>) -> Result<CredentialScan> {
    let data_dir = data_dir.as_ref();
    let jobs_dir = data_dir.join("jobs");
    if !jobs_dir.is_dir() {
        return Err(RustkinsError::Validation(format!(
            "jobs directory '{}' does not exist",
            jobs_dir.display()
        )));
    }
    let mut jobs = Vec::new();
    for entry in std::fs::read_dir(&jobs_dir)? {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let raw = std::fs::read_to_string(&path)?;
        let job: Job = serde_json::from_str(&raw).map_err(|error| {
            RustkinsError::Validation(format!("invalid job file '{}': {error}", path.display()))
        })?;
        job.pipeline.validate()?;
        jobs.push(job);
    }
    jobs.sort_by(|left, right| left.name.cmp(&right.name));

    let mut by_id: BTreeMap<String, BTreeMap<CredentialKind, BTreeSet<String>>> = BTreeMap::new();
    let mut dynamic: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for job in &jobs {
        let mut references = Vec::new();
        let mut dynamic_references = BTreeSet::new();
        collect_pipeline_credentials(
            &job.pipeline,
            &mut references,
            &mut dynamic_references,
        );
        for (reference, kind) in references {
            by_id
                .entry(reference)
                .or_default()
                .entry(kind)
                .or_default()
                .insert(job.name.clone());
        }
        for reference in dynamic_references {
            dynamic
                .entry(reference)
                .or_default()
                .insert(job.name.clone());
        }
    }
    let required = by_id
        .into_iter()
        .map(|(id, kinds)| {
            let types: Vec<CredentialKind> = kinds.keys().copied().collect();
            let jobs: BTreeSet<String> = kinds.into_values().flatten().collect();
            RequiredCredential {
                id,
                types,
                jobs: jobs.into_iter().collect(),
            }
        })
        .collect();
    let dynamic = dynamic
        .into_iter()
        .map(|(reference, jobs)| DynamicCredentialReference {
            reference,
            jobs: jobs.into_iter().collect(),
        })
        .collect();
    Ok(CredentialScan { required, dynamic })
}

fn is_dynamic_credential_reference(reference: &str) -> bool {
    reference.starts_with("param.")
        || reference.starts_with("params.")
        || reference.starts_with("env.")
}

fn collect_pipeline_credentials(
    pipeline: &Pipeline,
    out: &mut Vec<(String, CredentialKind)>,
    dynamic: &mut BTreeSet<String>,
) {
    for reference in pipeline.credentials.values() {
        push_credential_reference(reference, CredentialKind::SecretText, out, dynamic);
    }
    for stage in &pipeline.stages {
        collect_stage_credentials(stage, out, dynamic);
    }
    collect_post_credentials(&pipeline.post, out, dynamic);
}

fn collect_stage_credentials(
    stage: &Stage,
    out: &mut Vec<(String, CredentialKind)>,
    dynamic: &mut BTreeSet<String>,
) {
    for step in &stage.steps {
        collect_step_credentials(step, out, dynamic);
    }
    for child in &stage.parallel {
        collect_stage_credentials(child, out, dynamic);
    }
    if let Some(matrix) = &stage.matrix {
        for child in &matrix.stages {
            collect_stage_credentials(child, out, dynamic);
        }
        collect_post_credentials(&matrix.post, out, dynamic);
    }
}

fn collect_post_credentials(
    post: &PostActions,
    out: &mut Vec<(String, CredentialKind)>,
    dynamic: &mut BTreeSet<String>,
) {
    for steps in [&post.success, &post.failure, &post.always] {
        for step in steps {
            collect_step_credentials(step, out, dynamic);
        }
    }
}

fn collect_step_credentials(
    step: &Step,
    out: &mut Vec<(String, CredentialKind)>,
    dynamic: &mut BTreeSet<String>,
) {
    for binding in &step.credentials {
        let kind = binding.kind.unwrap_or_else(|| inferred_binding_kind(binding));
        push_credential_reference(&binding.id, kind, out, dynamic);
    }
    for reference in &step.ssh_agent {
        push_credential_reference(reference, CredentialKind::SshPrivateKey, out, dynamic);
    }
    if let Some(git) = &step.git
        && let Some(reference) = &git.credentials
    {
        let kind = if git.url.starts_with("http://") || git.url.starts_with("https://") {
            CredentialKind::SecretText
        } else {
            CredentialKind::SshPrivateKey
        };
        push_credential_reference(reference, kind, out, dynamic);
    }
}

fn push_credential_reference(
    reference: &str,
    kind: CredentialKind,
    out: &mut Vec<(String, CredentialKind)>,
    dynamic: &mut BTreeSet<String>,
) {
    if is_dynamic_credential_reference(reference) {
        dynamic.insert(reference.to_owned());
    } else {
        out.push((reference.to_owned(), kind));
    }
}

fn inferred_binding_kind(binding: &CredentialBinding) -> CredentialKind {
    if binding.key_file_env.is_some() {
        CredentialKind::SshPrivateKey
    } else if binding.username_env.is_some() || binding.password_env.is_some() {
        CredentialKind::UsernamePassword
    } else {
        CredentialKind::SecretText
    }
}

fn validate_secret(value: &str, label: &str) -> Result<String> {
    let value = value.trim_end_matches(['\r', '\n']).to_owned();
    if value.trim().is_empty() {
        return Err(RustkinsError::Validation(format!(
            "{label} must not be empty"
        )));
    }
    if value.len() > MAX_SECRET_BYTES {
        return Err(RustkinsError::Validation(format!(
            "{label} must be at most {MAX_SECRET_BYTES} bytes"
        )));
    }
    if value.contains('\0') {
        return Err(RustkinsError::Validation(format!(
            "{label} must not contain NUL bytes"
        )));
    }
    Ok(value)
}

fn validate_field(value: &str, label: &str) -> Result<String> {
    let value = value.trim_end_matches(['\r', '\n']).to_owned();
    if value.trim().is_empty() {
        return Err(RustkinsError::Validation(format!(
            "credential {label} must not be empty"
        )));
    }
    if value.len() > MAX_FIELD_BYTES {
        return Err(RustkinsError::Validation(format!(
            "credential {label} must be at most {MAX_FIELD_BYTES} bytes"
        )));
    }
    if value.contains('\0') {
        return Err(RustkinsError::Validation(format!(
            "credential {label} must not contain NUL bytes"
        )));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_key() -> &'static str {
        "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----"
    }

    #[test]
    fn stores_lists_gets_and_removes_all_credential_types() {
        let dir = tempfile::tempdir().unwrap();
        let store = CredentialStore::new(dir.path());
        assert!(store.list().unwrap().is_empty());

        store
            .set(
                "api-token",
                Some(" API token "),
                CredentialValue::SecretText("s3cret\n".to_owned()),
            )
            .unwrap();
        store
            .set(
                "env-file",
                None,
                CredentialValue::SecretFile("A=1\nB=2".to_owned()),
            )
            .unwrap();
        store
            .set(
                "db-login",
                None,
                CredentialValue::UsernamePassword {
                    username: "alice".to_owned(),
                    password: "pw".to_owned(),
                },
            )
            .unwrap();
        store
            .set(
                "deploy-key",
                Some("deploy key"),
                CredentialValue::SshPrivateKey {
                    username: Some("grimlock".to_owned()),
                    private_key: sample_key().to_owned(),
                },
            )
            .unwrap();

        let list = store.list().unwrap();
        assert_eq!(
            list.iter().map(|meta| meta.id.as_str()).collect::<Vec<_>>(),
            ["api-token", "db-login", "deploy-key", "env-file"]
        );
        assert_eq!(list[0].kind, CredentialKind::SecretText);
        assert_eq!(list[0].description.as_deref(), Some("API token"));
        assert_eq!(list[1].kind, CredentialKind::UsernamePassword);
        assert_eq!(list[2].kind, CredentialKind::SshPrivateKey);
        assert_eq!(list[3].kind, CredentialKind::SecretFile);

        assert_eq!(
            store.get("api-token").unwrap(),
            CredentialValue::SecretText("s3cret".to_owned())
        );
        assert_eq!(
            store.get("env-file").unwrap(),
            CredentialValue::SecretFile("A=1\nB=2".to_owned())
        );
        assert_eq!(
            store.get("db-login").unwrap(),
            CredentialValue::UsernamePassword {
                username: "alice".to_owned(),
                password: "pw".to_owned(),
            }
        );
        assert_eq!(
            store.get("deploy-key").unwrap(),
            CredentialValue::SshPrivateKey {
                username: Some("grimlock".to_owned()),
                private_key: sample_key().to_owned(),
            }
        );
        assert!(matches!(
            store.get("missing").unwrap_err(),
            RustkinsError::CredentialNotFound(id) if id == "missing"
        ));
        assert!(store.remove("api-token").unwrap());
        assert!(!store.remove("api-token").unwrap());
        assert!(matches!(
            store.get("api-token").unwrap_err(),
            RustkinsError::CredentialNotFound(_)
        ));
    }

    #[test]
    fn json_kind_names_match_credentials_file_serialization() {
        for kind in [
            CredentialKind::SecretText,
            CredentialKind::SecretFile,
            CredentialKind::UsernamePassword,
            CredentialKind::SshPrivateKey,
        ] {
            assert_eq!(
                serde_json::to_string(&kind).unwrap(),
                format!("\"{}\"", kind.json_name())
            );
        }
    }

    #[test]
    fn metadata_and_debug_output_never_hold_secret_values() {
        let meta = CredentialMeta {
            id: "api-token".to_owned(),
            kind: CredentialKind::SecretText,
            description: Some("desc".to_owned()),
        };
        let json = serde_json::to_string(&meta).unwrap();
        assert!(json.contains("\"type\":\"secret_text\""));
        assert!(!json.contains("s3cret"));

        let debug = format!(
            "{:?}",
            CredentialValue::SecretText("s3cret".to_owned())
        );
        assert!(!debug.contains("s3cret"), "{debug}");
    }

    #[test]
    fn writes_file_with_mode_600_on_unix() {
        let dir = tempfile::tempdir().unwrap();
        let store = CredentialStore::new(dir.path());
        store
            .set("k", None, CredentialValue::SecretText("v".to_owned()))
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(dir.path().join("credentials.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn rejects_bad_ids_values_and_keys() {
        let dir = tempfile::tempdir().unwrap();
        let store = CredentialStore::new(dir.path());
        assert!(
            store
                .set("bad id", None, CredentialValue::SecretText("v".to_owned()))
                .is_err()
        );
        assert!(
            store
                .set("ok", None, CredentialValue::SecretText("  \n".to_owned()))
                .is_err()
        );
        assert!(
            store
                .set(
                    "ok",
                    None,
                    CredentialValue::UsernamePassword {
                        username: "alice".to_owned(),
                        password: "\n".to_owned(),
                    }
                )
                .is_err()
        );
        assert!(
            store
                .set(
                    "ok",
                    None,
                    CredentialValue::SshPrivateKey {
                        username: None,
                        private_key: "not a key".to_owned(),
                    }
                )
                .is_err()
        );
    }

    fn write_job_file(dir: &Path, job: &Job) {
        std::fs::create_dir_all(dir.join("jobs")).unwrap();
        std::fs::write(
            dir.join("jobs").join(format!("{}.json", job.name)),
            serde_json::to_vec_pretty(job).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn scans_job_credentials_with_types_and_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let pipeline = Pipeline::from_yaml_str(
            r#"
stages:
  - name: Build
    steps:
      - name: use credentials
        sh: echo hi
        credentials:
          - id: text-cred
            env: TOKEN
          - id: file-cred
            env: ENV_FILE
            kind: secret_file
          - id: login-cred
            username_env: USER
            password_env: PASS
            kind: username_password
          - id: deploy-key
            key_file_env: KEY
            username_env: SSH_USER
            kind: ssh_private_key
        ssh_agent:
          - deploy-key
          - param.SSH_CREDENTIALS
      - name: checkout
        git:
          url: git@github.com:org/repo.git
          credentials: git-key
post:
  always:
    - sh: echo done
      credentials:
        - id: text-cred
          env: TOKEN
credentials:
  SHARED: shared-cred
"#,
        )
        .unwrap();
        write_job_file(dir.path(), &Job::new("job-a", None, pipeline).unwrap());
        let second = Pipeline::from_yaml_str(
            r#"
stages:
  - name: Build
    steps:
      - sh: echo second
        credentials:
          - id: text-cred
            env: TOKEN
          - id: deploy-key
            key_file_env: KEY
credentials:
  SHARED: shared-cred
"#,
        )
        .unwrap();
        write_job_file(dir.path(), &Job::new("job-b", None, second).unwrap());

        let scan = scan_job_credentials(dir.path()).unwrap();
        let ids: Vec<&str> = scan.required.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "deploy-key",
                "file-cred",
                "git-key",
                "login-cred",
                "shared-cred",
                "text-cred"
            ]
        );
        let by_id = |id: &str| {
            scan.required
                .iter()
                .find(|item| item.id == id)
                .expect("credential is present")
        };
        assert_eq!(by_id("text-cred").types, [CredentialKind::SecretText]);
        assert_eq!(by_id("text-cred").jobs, ["job-a", "job-b"]);
        assert_eq!(by_id("file-cred").types, [CredentialKind::SecretFile]);
        assert_eq!(by_id("file-cred").jobs, ["job-a"]);
        assert_eq!(
            by_id("login-cred").types,
            [CredentialKind::UsernamePassword]
        );
        assert_eq!(by_id("deploy-key").types, [CredentialKind::SshPrivateKey]);
        assert_eq!(by_id("deploy-key").jobs, ["job-a", "job-b"]);
        assert_eq!(by_id("git-key").types, [CredentialKind::SshPrivateKey]);
        assert_eq!(by_id("shared-cred").types, [CredentialKind::SecretText]);
        assert_eq!(
            scan.dynamic,
            [DynamicCredentialReference {
                reference: "param.SSH_CREDENTIALS".to_owned(),
                jobs: vec!["job-a".to_owned()],
            }]
        );
        assert!(!dir.path().join("builds").exists());
        assert!(!dir.path().join("logs").exists());
        assert!(!dir.path().join("workspaces").exists());
        assert!(!dir.path().join("artifacts").exists());
    }

    #[test]
    fn scans_parallel_matrix_post_and_http_git_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let pipeline = Pipeline::from_yaml_str(
            r#"
stages:
  - name: Fanout
    parallel:
      - name: Left
        steps:
          - sh: echo left
            credentials:
              - id: parallel-cred
                env: TOKEN
      - name: Right
        steps:
          - git:
              url: https://github.com/org/repo.git
              credentials: http-git-cred
  - name: Matrix
    matrix:
      axes:
        - name: TARGET
          values: [one, two]
      stages:
        - name: Deploy
          steps:
            - sh: echo deploy
              credentials:
                - id: matrix-cred
                  env: TOKEN
                - id: env.MATRIX_CRED
                  env: DYN
      post:
        always:
          - sh: echo cleanup
            credentials:
              - id: matrix-post-cred
                env: TOKEN
"#,
        )
        .unwrap();
        write_job_file(dir.path(), &Job::new("matrix-job", None, pipeline).unwrap());

        let scan = scan_job_credentials(dir.path()).unwrap();
        let ids: Vec<&str> = scan.required.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "http-git-cred",
                "matrix-cred",
                "matrix-post-cred",
                "parallel-cred"
            ]
        );
        let by_id = |id: &str| {
            scan.required
                .iter()
                .find(|item| item.id == id)
                .expect("credential is present")
        };
        assert_eq!(by_id("http-git-cred").types, [CredentialKind::SecretText]);
        assert_eq!(by_id("matrix-cred").types, [CredentialKind::SecretText]);
        assert_eq!(by_id("parallel-cred").types, [CredentialKind::SecretText]);
        assert_eq!(
            scan.dynamic,
            [DynamicCredentialReference {
                reference: "env.MATRIX_CRED".to_owned(),
                jobs: vec!["matrix-job".to_owned()],
            }]
        );
    }

    #[test]
    fn reports_conflicting_types_and_requires_jobs_dir() {
        let empty = tempfile::tempdir().unwrap();
        assert!(scan_job_credentials(empty.path()).is_err());

        let dir = tempfile::tempdir().unwrap();
        let text_pipeline = Pipeline::from_yaml_str(
            "stages:\n  - name: Build\n    steps:\n      - sh: echo a\n        credentials:\n          - id: shared\n            env: TOKEN\n",
        )
        .unwrap();
        let key_pipeline = Pipeline::from_yaml_str(
            "stages:\n  - name: Build\n    steps:\n      - sh: echo b\n        credentials:\n          - id: shared\n            key_file_env: KEY\n",
        )
        .unwrap();
        write_job_file(dir.path(), &Job::new("job-a", None, text_pipeline).unwrap());
        write_job_file(dir.path(), &Job::new("job-b", None, key_pipeline).unwrap());

        let scan = scan_job_credentials(dir.path()).unwrap();
        assert_eq!(scan.required.len(), 1);
        assert_eq!(
            scan.required[0].types,
            [CredentialKind::SecretText, CredentialKind::SshPrivateKey]
        );
        assert_eq!(scan.required[0].jobs, ["job-a", "job-b"]);
    }

    #[test]
    fn resolves_literal_param_and_env_references() {
        let params = BTreeMap::from([("SSH".to_owned(), "from-param".to_owned())]);
        let env = BTreeMap::from([("TARGET".to_owned(), "from-env".to_owned())]);
        assert_eq!(
            resolve_credential_reference("literal", &params, &env),
            "literal"
        );
        assert_eq!(
            resolve_credential_reference("params.SSH", &params, &env),
            "from-param"
        );
        assert_eq!(
            resolve_credential_reference("param.SSH", &params, &env),
            "from-param"
        );
        assert_eq!(
            resolve_credential_reference("env.TARGET", &params, &env),
            "from-env"
        );
        assert_eq!(
            resolve_credential_reference("param.MISSING", &params, &env),
            ""
        );
        assert!(validate_credential_reference("param.SSH").is_ok());
        assert!(validate_credential_reference("bad id").is_err());
    }
}
