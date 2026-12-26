//! Request authentication, sessions, roles and Google sign-in state.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use rustkins_core::auth::hash_token;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::google::{self, GoogleAuthError, GoogleOAuthConfig};
use crate::{AppState, Role, TokenStore, generate_random_hex};

pub(crate) const SESSION_COOKIE: &str = "rustkins_session";
pub(crate) const OAUTH_STATE_COOKIE: &str = "rustkins_oauth_state";
const GOOGLE_SESSION_NAME: &str = "Google user";

const OAUTH_STATE_TTL: Duration = Duration::from_secs(600);
pub(crate) const SESSION_TTL_SECS: u64 = 4 * 60 * 60;
const MAX_PENDING_OAUTH: usize = 1024;

/// Authenticated caller for one request.
#[derive(Debug, Clone)]
pub(crate) struct Identity {
    pub name: String,
    pub role: Role,
    pub authenticated: bool,
    pub via_cookie: bool,
}

#[derive(Clone)]
pub(crate) struct Auth {
    inner: Option<Arc<AuthInner>>,
}

struct AuthInner {
    store: TokenStore,
    google_oauth: Option<GoogleOAuthConfig>,
    sessions_path: PathBuf,
    sessions: Mutex<HashMap<String, Session>>,
    oauth_states: Mutex<HashMap<String, PendingOAuth>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Session {
    name: String,
    role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token_hash: Option<String>,
    expires_at: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SessionFile {
    #[serde(default)]
    sessions: HashMap<String, Session>,
}

pub(crate) struct PendingOAuth {
    pub(crate) verifier: String,
    pub(crate) next: String,
    pub(crate) expires_at: Instant,
}

/// Why a Google OAuth callback state was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GoogleStateError {
    /// The browser did not send the state cookie.
    MissingCookie,
    /// The state parameter is malformed or differs from the cookie.
    Mismatch,
    /// No pending sign-in matches this state (unknown or already used).
    Unknown,
    /// The pending sign-in is older than the state lifetime.
    Expired,
}

/// True when API tokens or Google OAuth turn authentication on.
/// A token read error fails closed.
pub(crate) fn auth_ready(data_dir: &Path, google_oauth: Option<&GoogleOAuthConfig>) -> bool {
    google_oauth.is_some() || !matches!(TokenStore::new(data_dir).is_empty(), Ok(true))
}

impl Auth {
    /// Load auth state. Authentication is enabled by tokens or Google OAuth.
    pub fn load(data_dir: &Path, google_oauth: Option<GoogleOAuthConfig>) -> Self {
        if !auth_ready(data_dir, google_oauth.as_ref()) {
            return Self { inner: None };
        }
        let store = TokenStore::new(data_dir);
        if let Err(error) = store.is_empty() {
            // Fail closed for token login if tokens cannot be read.
            eprintln!("rustkins: could not read tokens, token access is locked: {error}");
        }
        let sessions_path = data_dir.join("sessions.json");
        let sessions = load_sessions(&sessions_path);
        Self {
            inner: Some(Arc::new(AuthInner {
                store,
                google_oauth,
                sessions_path,
                sessions: Mutex::new(sessions),
                oauth_states: Mutex::new(HashMap::new()),
            })),
        }
    }

    pub fn enabled(&self) -> bool {
        self.inner.is_some()
    }

    pub fn google_enabled(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|inner| inner.google_oauth.is_some())
    }

    pub fn token_login_enabled(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|inner| matches!(inner.store.is_empty(), Ok(false)))
    }

    pub(crate) fn google_uses_https(&self) -> bool {
        self.inner.as_ref().is_some_and(|inner| {
            inner
                .google_oauth
                .as_ref()
                .is_some_and(GoogleOAuthConfig::redirect_uses_https)
        })
    }

    /// Check a token. When auth is off, every caller is anonymous with write access.
    pub fn authenticate(&self, token: &str) -> Option<(String, Role)> {
        match &self.inner {
            None => Some(("anonymous".to_owned(), Role::Write)),
            Some(inner) => inner
                .store
                .authenticate(token)
                .ok()
                .flatten()
                .map(|identity| (identity.name, identity.role)),
        }
    }

    /// Authenticate a raw token and return its identity plus the stored hash.
    /// The hash ties the browser session to this exact token.
    pub fn authenticate_with_fingerprint(&self, token: &str) -> Option<(String, Role, String)> {
        let inner = self.inner.as_ref()?;
        let identity = inner.store.authenticate(token).ok().flatten()?;
        let hash = inner
            .store
            .token_fingerprint(&identity.name)
            .ok()
            .flatten()?;
        Some((identity.name, identity.role, hash))
    }

    pub fn create_session(&self, name: &str, role: Role, token_hash: String) -> Option<String> {
        self.insert_session(name, role, Some(token_hash))
    }

    /// Create a write-role browser session for an allowlisted Google account.
    fn create_google_session(&self) -> Option<String> {
        self.inner.as_ref()?.google_oauth.as_ref()?;
        self.insert_session(GOOGLE_SESSION_NAME, Role::Write, None)
    }

    fn insert_session(&self, name: &str, role: Role, token_hash: Option<String>) -> Option<String> {
        let inner = self.inner.as_ref()?;
        let id = generate_random_hex(32).ok()?;
        let session = Session {
            name: name.to_owned(),
            role,
            token_hash,
            expires_at: unix_now().saturating_add(SESSION_TTL_SECS),
        };
        inner
            .sessions
            .lock()
            .expect("sessions lock poisoned")
            .insert(hash_token(&id), session);
        self.save_sessions(inner);
        Some(id)
    }

    pub fn session(&self, id: &str) -> Option<(String, Role)> {
        let inner = self.inner.as_ref()?;
        let key = hash_token(id);
        let (session, expired) = {
            let mut sessions = inner.sessions.lock().expect("sessions lock poisoned");
            match sessions.get(&key).cloned() {
                Some(session) if session.expires_at > unix_now() => (Some(session), false),
                Some(_) => {
                    sessions.remove(&key);
                    (None, true)
                }
                None => (None, false),
            }
        };
        if expired {
            self.save_sessions(inner);
        }
        let session = session?;
        if let Some(token_hash) = &session.token_hash {
            let current_hash = inner.store.token_fingerprint(&session.name).ok().flatten();
            if current_hash.as_deref() != Some(token_hash.as_str()) {
                self.remove_session(id);
                return None;
            }
        }
        Some((session.name, session.role))
    }

    pub fn remove_session(&self, id: &str) {
        if let Some(inner) = &self.inner {
            let removed = inner
                .sessions
                .lock()
                .expect("sessions lock poisoned")
                .remove(&hash_token(id))
                .is_some();
            if removed {
                self.save_sessions(inner);
            }
        }
    }

    fn save_sessions(&self, inner: &AuthInner) {
        let sessions = inner.sessions.lock().expect("sessions lock poisoned");
        if let Err(error) = write_sessions(&inner.sessions_path, &sessions) {
            eprintln!("rustkins: could not save sessions: {error}");
        }
    }

    /// Start a Google OAuth flow and return the state plus authorization URL.
    pub(crate) fn begin_google_login(&self, next: &str) -> Option<(String, String)> {
        let inner = self.inner.as_ref()?;
        let config = inner.google_oauth.as_ref()?;
        let state = generate_random_hex(32).ok()?;
        let verifier = generate_random_hex(32).ok()?;
        let challenge = google::pkce_s256(&verifier);
        let now = Instant::now();
        {
            let mut states = inner.oauth_states.lock().expect("oauth state lock poisoned");
            states.retain(|_, pending| pending.expires_at > now);
            while states.len() >= MAX_PENDING_OAUTH {
                let oldest = states
                    .iter()
                    .min_by_key(|(_, pending)| pending.expires_at)
                    .map(|(key, _)| key.clone());
                match oldest {
                    Some(key) => {
                        states.remove(&key);
                    }
                    None => break,
                }
            }
            states.insert(
                state.clone(),
                PendingOAuth {
                    verifier,
                    next: next.to_owned(),
                    expires_at: now + OAUTH_STATE_TTL,
                },
            );
        }
        let url = google::build_google_authorize_url(config, &state, &challenge);
        Some((state, url))
    }

    /// Validate and consume a pending Google OAuth state.
    pub(crate) fn take_google_state(
        &self,
        state: &str,
        state_cookie: Option<&str>,
    ) -> Result<PendingOAuth, GoogleStateError> {
        let Some(inner) = self.inner.as_ref() else {
            return Err(GoogleStateError::Unknown);
        };
        if inner.google_oauth.is_none() {
            return Err(GoogleStateError::Unknown);
        }
        let Some(cookie) = state_cookie else {
            return Err(GoogleStateError::MissingCookie);
        };
        if state.is_empty()
            || state.len() > 128
            || !constant_time_eq(state.as_bytes(), cookie.as_bytes())
        {
            return Err(GoogleStateError::Mismatch);
        }
        let Some(pending) = ({
            let mut states = inner
                .oauth_states
                .lock()
                .expect("oauth state lock poisoned");
            states.remove(state)
        }) else {
            return Err(GoogleStateError::Unknown);
        };
        if pending.expires_at <= Instant::now() {
            return Err(GoogleStateError::Expired);
        }
        Ok(pending)
    }

    /// Exchange the code, check the allowlisted email, and create a session.
    pub(crate) async fn finish_google_login(
        &self,
        code: &str,
        pending: &PendingOAuth,
    ) -> Result<(String, String), GoogleAuthError> {
        let inner = self
            .inner
            .as_ref()
            .ok_or_else(|| GoogleAuthError::Failed("authentication is disabled".to_owned()))?;
        let config = inner
            .google_oauth
            .clone()
            .ok_or_else(|| GoogleAuthError::Failed("Google OAuth is not configured".to_owned()))?;
        if code.is_empty()
            || code.len() > 4096
            || !code.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(GoogleAuthError::Failed(
                "invalid authorization code".to_owned(),
            ));
        }
        let client = google::oauth_http_client()
            .map_err(|error| GoogleAuthError::Failed(error.to_string()))?;
        let access_token = google::exchange_google_code(&client, &config, code, &pending.verifier)
            .await
            .map_err(GoogleAuthError::Failed)?;
        google::verify_google_account(&client, &config, &access_token).await?;
        let session = self
            .create_google_session()
            .ok_or_else(|| GoogleAuthError::Failed("could not create a login session".to_owned()))?;
        Ok((session, pending.next.clone()))
    }
}

pub(crate) fn cookie_value(headers: &HeaderMap, cookie_name: &str) -> Option<String> {
    for value in headers.get_all(header::COOKIE) {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for part in text.split(';') {
            let mut pair = part.trim().splitn(2, '=');
            if pair.next() == Some(cookie_name) {
                return pair.next().map(str::to_owned);
            }
        }
    }
    None
}

pub(crate) fn session_cookie(headers: &HeaderMap) -> Option<String> {
    cookie_value(headers, SESSION_COOKIE)
}

/// True when a browser form post comes from this same host.
pub(crate) fn origin_ok(headers: &HeaderMap) -> bool {
    if let Some(origin) = headers.get(header::ORIGIN) {
        let Ok(origin) = origin.to_str() else {
            return false;
        };
        let origin_host = origin.split_once("://").map_or("", |(_, rest)| rest);
        let host = headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if origin_host.is_empty() || !origin_host.eq_ignore_ascii_case(host) {
            return false;
        }
    }
    if let Some(site) = headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        && site != "same-origin"
        && site != "none"
    {
        return false;
    }
    true
}

pub(crate) async fn middleware(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    if !state.auth.enabled() {
        request.extensions_mut().insert(Identity {
            name: "anonymous".to_owned(),
            role: Role::Write,
            authenticated: false,
            via_cookie: false,
        });
        return next.run(request).await;
    }

    let path = request.uri().path().to_owned();
    if matches!(
        path.as_str(),
        "/healthz"
            | "/login"
            | "/logout"
            | "/auth/google"
            | "/auth/google/callback"
            | "/webhooks/git"
    ) {
        return next.run(request).await;
    }

    let bearer = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_owned);
    let cookie = session_cookie(request.headers());

    let mut identity = None;
    let mut reason = "authentication required";
    if let Some(token) = bearer {
        match state.auth.authenticate(&token) {
            Some((name, role)) => {
                identity = Some(Identity {
                    name,
                    role,
                    authenticated: true,
                    via_cookie: false,
                });
            }
            None => reason = "invalid API token",
        }
    } else if let Some(session_id) = cookie {
        match state.auth.session(&session_id) {
            Some((name, role)) => {
                identity = Some(Identity {
                    name,
                    role,
                    authenticated: true,
                    via_cookie: true,
                });
            }
            None => reason = "session is invalid or expired",
        }
    }

    let Some(identity) = identity else {
        return unauthenticated(&request, reason);
    };

    let safe = matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    if !safe && !identity.role.can_write() {
        return forbidden(&request, "write role required");
    }
    if !safe && identity.via_cookie && !origin_ok(request.headers()) {
        return forbidden(
            &request,
            "cross-site requests with a session cookie are not allowed",
        );
    }

    request.extensions_mut().insert(identity);
    next.run(request).await
}

fn unauthenticated(request: &Request, message: &str) -> Response {
    if request.uri().path().starts_with("/api/") || request.uri().path() == "/metrics" {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            Json(json!({ "error": message })),
        )
            .into_response();
    }
    let method = request.method();
    if *method == Method::GET || *method == Method::HEAD {
        let next = request
            .uri()
            .path_and_query()
            .map_or("/", |value| value.as_str());
        let location = format!("/login?next={}", percent_encode(next));
        return (StatusCode::SEE_OTHER, [(header::LOCATION, location)]).into_response();
    }
    html_error(StatusCode::UNAUTHORIZED, message)
}

fn forbidden(request: &Request, message: &str) -> Response {
    if request.uri().path().starts_with("/api/") {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": message }))).into_response();
    }
    html_error(StatusCode::FORBIDDEN, message)
}

pub(crate) fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn load_sessions(path: &Path) -> HashMap<String, Session> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return HashMap::new(),
        Err(error) => {
            eprintln!("rustkins: could not read sessions: {error}");
            return HashMap::new();
        }
    };
    let file: SessionFile = match serde_json::from_str(&raw) {
        Ok(file) => file,
        Err(error) => {
            eprintln!("rustkins: could not parse sessions: {error}");
            return HashMap::new();
        }
    };
    let now = unix_now();
    let before = file.sessions.len();
    let sessions: HashMap<String, Session> = file
        .sessions
        .into_iter()
        .filter(|(id_hash, session)| !id_hash.is_empty() && session.expires_at > now)
        .collect();
    if sessions.len() != before
        && let Err(error) = write_sessions(path, &sessions)
    {
        eprintln!("rustkins: could not save sessions: {error}");
    }
    sessions
}

fn write_sessions(path: &Path, sessions: &HashMap<String, Session>) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = SessionFile {
        sessions: sessions.clone(),
    };
    let data = serde_json::to_vec_pretty(&file).map_err(std::io::Error::other)?;
    let tmp_path = path.with_extension(format!("json.tmp-{}", std::process::id()));
    std::fs::write(&tmp_path, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    difference == 0
}

fn html_error(status: StatusCode, message: &str) -> Response {
    let mut escaped = String::new();
    for c in message.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(c),
        }
    }
    let body = format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>Rustkins</title>\
         <style>body{{font-family:system-ui,sans-serif;max-width:48rem;margin:2rem auto;padding:0 1rem;line-height:1.5}}a{{color:inherit}}</style>\
         </head><body><h1>Rustkins</h1><p>{escaped}</p>\
         <p><a href=\"/login\">Log in</a> &middot; <a href=\"/\">Back to jobs</a></p>\
         </body></html>\n"
    );
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token_hash(store: &TokenStore, name: &str) -> String {
        store.token_fingerprint(name).unwrap().expect("token hash")
    }

    #[test]
    fn token_sessions_are_saved_hashed_restored_and_expire() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = TokenStore::new(dir.path());
        tokens.create("alice", Role::Write).unwrap();
        let hash = token_hash(&tokens, "alice");
        let auth = Auth::load(dir.path(), None);
        let id = auth.create_session("alice", Role::Write, hash.clone()).unwrap();
        assert_eq!(
            auth.session(&id),
            Some(("alice".to_owned(), Role::Write))
        );

        let raw = std::fs::read_to_string(dir.path().join("sessions.json")).unwrap();
        assert!(!raw.contains(&id), "plaintext session id stored: {raw}");
        assert!(raw.contains(&hash_token(&id)), "{raw}");

        // A reload keeps the session until it expires.
        let reloaded = Auth::load(dir.path(), None);
        assert_eq!(
            reloaded.session(&id),
            Some(("alice".to_owned(), Role::Write))
        );

        // An expired session is rejected and removed from disk.
        {
            let inner = reloaded.inner.as_ref().unwrap();
            let mut sessions = inner.sessions.lock().unwrap();
            sessions.get_mut(&hash_token(&id)).unwrap().expires_at = unix_now() - 1;
        }
        assert_eq!(reloaded.session(&id), None);
        let raw = std::fs::read_to_string(dir.path().join("sessions.json")).unwrap();
        assert!(!raw.contains(&hash_token(&id)), "{raw}");

        // Logout removes the session from disk.
        let id2 = reloaded.create_session("alice", Role::Write, hash.clone()).unwrap();
        reloaded.remove_session(&id2);
        assert_eq!(Auth::load(dir.path(), None).session(&id2), None);

        // Revoking the token ends the session.
        let id3 = reloaded.create_session("alice", Role::Write, hash).unwrap();
        assert!(tokens.revoke("alice").unwrap());
        assert_eq!(reloaded.session(&id3), None);
    }

    #[test]
    fn google_sessions_survive_reload() {
        let dir = tempfile::tempdir().unwrap();
        let google = GoogleOAuthConfig::new(
            "client-id".to_owned(),
            "client-secret".to_owned(),
            "https://ci.example.test/auth/google/callback".to_owned(),
        )
        .unwrap();
        let auth = Auth::load(dir.path(), Some(google.clone()));
        let id = auth.create_google_session().unwrap();
        let reloaded = Auth::load(dir.path(), Some(google));
        assert_eq!(
            reloaded.session(&id),
            Some((GOOGLE_SESSION_NAME.to_owned(), Role::Write))
        );
    }

    #[test]
    fn google_state_errors_report_the_failed_step() {
        let dir = tempfile::tempdir().unwrap();
        let google = GoogleOAuthConfig::new(
            "client-id",
            "client-secret",
            "https://ci.example.test/auth/google/callback",
        )
        .unwrap();
        let auth = Auth::load(dir.path(), Some(google));

        let (state, _) = auth.begin_google_login("/").unwrap();
        assert_eq!(
            auth.take_google_state(&state, None).err(),
            Some(GoogleStateError::MissingCookie)
        );
        assert_eq!(
            auth.take_google_state(&state, Some("wrong")).err(),
            Some(GoogleStateError::Mismatch)
        );
        assert_eq!(
            auth.take_google_state(&state, Some("")).err(),
            Some(GoogleStateError::Mismatch)
        );
        assert!(auth.take_google_state(&state, Some(&state)).is_ok());
        // A state works only once.
        assert_eq!(
            auth.take_google_state(&state, Some(&state)).err(),
            Some(GoogleStateError::Unknown)
        );
        assert_eq!(
            auth.take_google_state("unknown-state", Some("unknown-state"))
                .err(),
            Some(GoogleStateError::Unknown)
        );

        // An expired state is reported as expired and is still consumed.
        let (state, _) = auth.begin_google_login("/").unwrap();
        {
            let inner = auth.inner.as_ref().unwrap();
            let mut states = inner.oauth_states.lock().unwrap();
            states.get_mut(&state).unwrap().expires_at = Instant::now() - Duration::from_secs(1);
        }
        assert_eq!(
            auth.take_google_state(&state, Some(&state)).err(),
            Some(GoogleStateError::Expired)
        );
        assert_eq!(
            auth.take_google_state(&state, Some(&state)).err(),
            Some(GoogleStateError::Unknown)
        );
    }

    #[test]
    fn expired_sessions_are_pruned_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = TokenStore::new(dir.path());
        tokens.create("alice", Role::Write).unwrap();
        let hash = token_hash(&tokens, "alice");
        let auth = Auth::load(dir.path(), None);
        let id = auth.create_session("alice", Role::Write, hash).unwrap();
        let path = dir.path().join("sessions.json");
        let key = hash_token(&id);
        let mut value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        value["sessions"][key.as_str()]["expires_at"] = serde_json::json!(unix_now() - 1);
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();

        let reloaded = Auth::load(dir.path(), None);
        assert_eq!(reloaded.session(&id), None);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains(&key), "{raw}");
    }

    #[test]
    fn corrupt_sessions_file_is_ignored_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = TokenStore::new(dir.path());
        tokens.create("alice", Role::Write).unwrap();
        let hash = token_hash(&tokens, "alice");
        std::fs::write(dir.path().join("sessions.json"), "{ broken").unwrap();
        let auth = Auth::load(dir.path(), None);
        let id = auth.create_session("alice", Role::Write, hash).unwrap();
        let reloaded = Auth::load(dir.path(), None);
        assert_eq!(
            reloaded.session(&id),
            Some(("alice".to_owned(), Role::Write))
        );
    }

    #[cfg(unix)]
    #[test]
    fn sessions_file_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let tokens = TokenStore::new(dir.path());
        tokens.create("alice", Role::Write).unwrap();
        let auth = Auth::load(dir.path(), None);
        auth.create_session("alice", Role::Write, token_hash(&tokens, "alice"))
            .unwrap();
        let mode = std::fs::metadata(dir.path().join("sessions.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn concurrent_sessions_are_all_saved() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = TokenStore::new(dir.path());
        tokens.create("alice", Role::Write).unwrap();
        let hash = token_hash(&tokens, "alice");
        let auth = Auth::load(dir.path(), None);
        let handles: Vec<_> = (0..20)
            .map(|_| {
                let auth = auth.clone();
                let hash = hash.clone();
                std::thread::spawn(move || {
                    auth.create_session("alice", Role::Write, hash).unwrap()
                })
            })
            .collect();
        let ids: Vec<String> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        let reloaded = Auth::load(dir.path(), None);
        for id in ids {
            assert_eq!(
                reloaded.session(&id),
                Some(("alice".to_owned(), Role::Write))
            );
        }
    }
}
