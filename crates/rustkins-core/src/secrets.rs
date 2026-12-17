//! Secret values injected into builds as environment variables.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Result, RustkinsError};
use crate::pipeline::validate_env_name;
use crate::store::write_json_atomic;

#[derive(Debug, Default, Serialize, Deserialize)]
struct SecretFile {
    #[serde(default)]
    secrets: BTreeMap<String, String>,
}

/// Persistent secret map stored in `<data-dir>/secrets.json` (mode 600 on Unix).
#[derive(Debug, Clone)]
pub struct SecretStore {
    path: PathBuf,
}

impl SecretStore {
    /// Point at the secret file under `data_dir`.
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self {
            path: data_dir.as_ref().join("secrets.json"),
        }
    }

    /// List secret names (never values).
    pub fn list(&self) -> Result<Vec<String>> {
        Ok(self.load()?.into_keys().collect())
    }

    /// Set a secret value, replacing an existing secret with the same name.
    pub fn set(&self, name: &str, value: &str) -> Result<()> {
        validate_env_name(name)?;
        let value = value.trim_end_matches(['\r', '\n']);
        if value.is_empty() {
            return Err(RustkinsError::Validation(
                "secret value must not be empty".to_owned(),
            ));
        }
        if value.len() > 65_536 {
            return Err(RustkinsError::Validation(
                "secret value must be at most 65536 bytes".to_owned(),
            ));
        }
        if value.contains('\0') {
            return Err(RustkinsError::Validation(
                "secret value must not contain NUL bytes".to_owned(),
            ));
        }
        let mut secrets = self.load()?;
        secrets.insert(name.to_owned(), value.to_owned());
        self.save(&secrets)
    }

    /// Remove a secret. Returns false when it does not exist.
    pub fn remove(&self, name: &str) -> Result<bool> {
        let mut secrets = self.load()?;
        if secrets.remove(name).is_none() {
            return Ok(false);
        }
        self.save(&secrets)?;
        Ok(true)
    }

    /// Resolve a list of secret names. Fails on the first missing secret.
    pub fn resolve(&self, names: &[String]) -> Result<BTreeMap<String, String>> {
        let secrets = self.load()?;
        let mut resolved = BTreeMap::new();
        for name in names {
            let value = secrets
                .get(name)
                .ok_or_else(|| RustkinsError::SecretNotFound(name.clone()))?;
            resolved.insert(name.clone(), value.clone());
        }
        Ok(resolved)
    }

    fn load(&self) -> Result<BTreeMap<String, String>> {
        match std::fs::read_to_string(&self.path) {
            Ok(raw) => {
                let file: SecretFile = serde_json::from_str(&raw)?;
                Ok(file.secrets)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(error) => Err(error.into()),
        }
    }

    fn save(&self, secrets: &BTreeMap<String, String>) -> Result<()> {
        let file = SecretFile {
            secrets: secrets.clone(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_lists_resolves_and_removes_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::new(dir.path());
        assert!(store.list().unwrap().is_empty());
        store.set("API_KEY", "s3cret\n").unwrap();
        store.set("OTHER", "value").unwrap();
        store.set("API_KEY", "rotated").unwrap();
        assert_eq!(store.list().unwrap(), ["API_KEY", "OTHER"]);
        let resolved = store
            .resolve(&["API_KEY".to_owned(), "OTHER".to_owned()])
            .unwrap();
        assert_eq!(resolved["API_KEY"], "rotated");
        assert_eq!(resolved["OTHER"], "value");
        assert!(store.remove("OTHER").unwrap());
        assert!(!store.remove("OTHER").unwrap());
        let error = store.resolve(&["OTHER".to_owned()]).unwrap_err();
        assert!(matches!(error, RustkinsError::SecretNotFound(name) if name == "OTHER"));
    }

    #[test]
    fn rejects_invalid_secret_names_and_values() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::new(dir.path());
        assert!(store.set("bad-name", "x").is_err());
        assert!(store.set("RUSTKINS_JOB", "x").is_err());
        assert!(store.set("OK", "\n\n").is_err());
        assert!(store.set("OK", "a\0b").is_err());
    }
}
