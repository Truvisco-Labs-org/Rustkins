//! API tokens with read and write roles.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Result, RustkinsError};
use crate::store::write_json_atomic;

const MAX_TOKEN_NAME_LEN: usize = 64;

/// Access role of an API token or browser session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Read,
    Write,
}

impl Role {
    /// True when the role may change state.
    pub fn can_write(self) -> bool {
        matches!(self, Self::Write)
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Read => "read",
            Self::Write => "write",
        })
    }
}

impl FromStr for Role {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "read" => Ok(Self::Read),
            "write" => Ok(Self::Write),
            other => Err(format!("invalid role '{other}': use 'read' or 'write'")),
        }
    }
}

/// A token as stored on disk. Only the hash is kept, never the token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredToken {
    pub name: String,
    pub role: Role,
    pub token_hash: String,
}

/// Public token metadata returned by list operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenSummary {
    pub name: String,
    pub role: Role,
}

/// Result of creating a token. The plaintext token is shown only once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedToken {
    pub name: String,
    pub role: Role,
    pub token: String,
}

/// Identity proven by a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenIdentity {
    pub name: String,
    pub role: Role,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TokenFile {
    #[serde(default)]
    tokens: Vec<StoredToken>,
}

/// Persistent token list stored in `<data-dir>/tokens.json`.
#[derive(Debug, Clone)]
pub struct TokenStore {
    path: PathBuf,
}

impl TokenStore {
    /// Point at the token file under `data_dir`.
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self {
            path: data_dir.as_ref().join("tokens.json"),
        }
    }

    /// True when no tokens exist, so authentication is off.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.load()?.is_empty())
    }

    /// List token names and roles (never hashes or plaintext values).
    pub fn list(&self) -> Result<Vec<TokenSummary>> {
        Ok(self
            .load()?
            .into_iter()
            .map(|token| TokenSummary {
                name: token.name,
                role: token.role,
            })
            .collect())
    }

    /// Create a token. Fails when the name is already used.
    pub fn create(&self, name: &str, role: Role) -> Result<CreatedToken> {
        validate_token_name(name)?;
        let mut tokens = self.load()?;
        if tokens.iter().any(|token| token.name == name) {
            return Err(RustkinsError::TokenExists(name.to_owned()));
        }
        let token = format!("rk_{}", generate_random_hex(32)?);
        tokens.push(StoredToken {
            name: name.to_owned(),
            role,
            token_hash: hash_token(&token),
        });
        self.save(&tokens)?;
        Ok(CreatedToken {
            name: name.to_owned(),
            role,
            token,
        })
    }

    /// Remove a token by name. Returns false when no token has that name.
    pub fn revoke(&self, name: &str) -> Result<bool> {
        let mut tokens = self.load()?;
        let before = tokens.len();
        tokens.retain(|token| token.name != name);
        if tokens.len() == before {
            return Ok(false);
        }
        self.save(&tokens)?;
        Ok(true)
    }

    /// Hash of the stored token with this name, or `None` when it does not exist.
    pub fn token_fingerprint(&self, name: &str) -> Result<Option<String>> {
        Ok(self
            .load()?
            .into_iter()
            .find(|token| token.name == name)
            .map(|token| token.token_hash))
    }

    /// Check a bearer token and return its identity when it matches.
    pub fn authenticate(&self, token: &str) -> Result<Option<TokenIdentity>> {
        if token.is_empty() || token.len() > 512 {
            return Ok(None);
        }
        let candidate = hash_token(token);
        for stored in self.load()? {
            if constant_time_eq(candidate.as_bytes(), stored.token_hash.as_bytes()) {
                return Ok(Some(TokenIdentity {
                    name: stored.name,
                    role: stored.role,
                }));
            }
        }
        Ok(None)
    }

    fn load(&self) -> Result<Vec<StoredToken>> {
        match std::fs::read_to_string(&self.path) {
            Ok(raw) => {
                let file: TokenFile = serde_json::from_str(&raw)?;
                Ok(file.tokens)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error.into()),
        }
    }

    fn save(&self, tokens: &[StoredToken]) -> Result<()> {
        let file = TokenFile {
            tokens: tokens.to_vec(),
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

fn webhook_secret_path(data_dir: &Path) -> PathBuf {
    data_dir.join("webhook_secret")
}

/// Store the shared secret used to authenticate Git webhook requests.
pub fn set_webhook_secret(data_dir: &Path, secret: &str) -> Result<()> {
    let secret = secret.trim_end_matches(['\r', '\n']);
    if secret.trim().is_empty() {
        return Err(RustkinsError::Validation(
            "webhook secret must not be empty".to_owned(),
        ));
    }
    if secret.len() > 512 {
        return Err(RustkinsError::Validation(
            "webhook secret must be at most 512 characters".to_owned(),
        ));
    }
    std::fs::create_dir_all(data_dir)?;
    let path = webhook_secret_path(data_dir);
    std::fs::write(&path, secret)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Remove the webhook secret. Returns false when it was not set.
pub fn clear_webhook_secret(data_dir: &Path) -> Result<bool> {
    match std::fs::remove_file(webhook_secret_path(data_dir)) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Check a webhook secret header against the stored secret.
pub fn verify_webhook_secret(data_dir: &Path, candidate: &str) -> Result<bool> {
    if candidate.is_empty() {
        return Ok(false);
    }
    let raw = match std::fs::read_to_string(webhook_secret_path(data_dir)) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let secret = raw.trim_end_matches(['\r', '\n']);
    if secret.is_empty() {
        return Ok(false);
    }
    Ok(constant_time_eq(secret.as_bytes(), candidate.as_bytes()))
}

fn validate_token_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(RustkinsError::Validation(
            "token name must not be empty".to_owned(),
        ));
    }
    if name.len() > MAX_TOKEN_NAME_LEN {
        return Err(RustkinsError::Validation(format!(
            "token name must be at most {MAX_TOKEN_NAME_LEN} characters"
        )));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(RustkinsError::Validation(format!(
            "token name '{name}' may only contain letters, digits, '-', '_' and '.'"
        )));
    }
    Ok(())
}

/// SHA-256 hex digest of a token.
pub fn hash_token(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Random lowercase hex string with `bytes` bytes of entropy.
pub fn generate_random_hex(bytes: usize) -> Result<String> {
    let mut buffer = vec![0_u8; bytes];
    getrandom::fill(&mut buffer).map_err(|error| {
        RustkinsError::Io(std::io::Error::other(format!(
            "random number generator failed: {error}"
        )))
    })?;
    let mut out = String::with_capacity(bytes * 2);
    for byte in buffer {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut difference = 0_u8;
    for (left, right) in a.iter().zip(b) {
        difference |= left ^ right;
    }
    difference == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_authenticates_lists_and_revokes_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let store = TokenStore::new(dir.path());
        assert!(store.is_empty().unwrap());

        let created = store.create("alice", Role::Write).unwrap();
        assert!(created.token.starts_with("rk_"), "{}", created.token);
        assert_eq!(created.role, Role::Write);
        assert!(!store.is_empty().unwrap());

        let identity = store.authenticate(&created.token).unwrap().unwrap();
        assert_eq!(identity.name, "alice");
        assert_eq!(identity.role, Role::Write);
        assert!(store.authenticate("rk_wrong").unwrap().is_none());
        assert!(store.authenticate("").unwrap().is_none());

        let listed = store.list().unwrap();
        assert_eq!(
            listed,
            vec![TokenSummary {
                name: "alice".to_owned(),
                role: Role::Write
            }]
        );

        let raw = std::fs::read_to_string(dir.path().join("tokens.json")).unwrap();
        assert!(
            !raw.contains(&created.token),
            "plaintext token stored: {raw}"
        );
        assert!(raw.contains(&hash_token(&created.token)));

        assert!(store.revoke("alice").unwrap());
        assert!(!store.revoke("alice").unwrap());
        assert!(store.is_empty().unwrap());
        assert!(store.authenticate(&created.token).unwrap().is_none());
    }

    #[test]
    fn duplicate_and_invalid_names_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let store = TokenStore::new(dir.path());
        store.create("ci", Role::Read).unwrap();
        assert!(matches!(
            store.create("ci", Role::Read),
            Err(RustkinsError::TokenExists(_))
        ));
        for name in ["", "has space", "slash/name"] {
            assert!(
                matches!(
                    store.create(name, Role::Read),
                    Err(RustkinsError::Validation(_))
                ),
                "{name:?} should be rejected"
            );
        }
    }

    #[test]
    fn webhook_secret_is_verified_and_cleared() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!verify_webhook_secret(dir.path(), "anything").unwrap());
        assert!(!clear_webhook_secret(dir.path()).unwrap());
        set_webhook_secret(dir.path(), "s3cret\n").unwrap();
        assert!(verify_webhook_secret(dir.path(), "s3cret").unwrap());
        assert!(!verify_webhook_secret(dir.path(), "wrong").unwrap());
        assert!(!verify_webhook_secret(dir.path(), "").unwrap());
        assert!(clear_webhook_secret(dir.path()).unwrap());
        assert!(!verify_webhook_secret(dir.path(), "s3cret").unwrap());
        assert!(matches!(
            set_webhook_secret(dir.path(), "  \n"),
            Err(RustkinsError::Validation(_))
        ));
    }

    #[test]
    fn roles_parse_and_display() {
        assert_eq!("read".parse::<Role>().unwrap(), Role::Read);
        assert_eq!("WRITE".parse::<Role>().unwrap(), Role::Write);
        assert!("admin".parse::<Role>().is_err());
        assert_eq!(Role::Read.to_string(), "read");
        assert_eq!(Role::Write.to_string(), "write");
        assert!(!Role::Read.can_write());
        assert!(Role::Write.can_write());
    }
}
