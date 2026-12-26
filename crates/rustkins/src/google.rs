//! Google OAuth configuration, PKCE helpers and provider HTTP calls.

use std::time::Duration;

use axum::http::{HeaderValue, header};
use sha2::{Digest, Sha256};

use crate::auth::percent_encode;

/// Default Google account allowed to sign in through Google OAuth.
pub const ALLOWED_GOOGLE_EMAIL: &str = "mauriciootta@gmail.com";

const GOOGLE_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const GOOGLE_USERINFO_URL: &str = "https://openidconnect.googleapis.com/v1/userinfo";
const OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(15);

/// Settings for Google OAuth browser sign-in.
///
/// Values are validated by [`GoogleOAuthConfig::new`] and
/// [`GoogleOAuthConfig::with_endpoints`], so an instance is always usable.
#[derive(Clone, PartialEq, Eq)]
pub struct GoogleOAuthConfig {
    client_id: String,
    client_secret: String,
    redirect_url: String,
    allowed_email: String,
    auth_url: String,
    token_url: String,
    userinfo_url: String,
}

impl std::fmt::Debug for GoogleOAuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GoogleOAuthConfig")
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .field("redirect_url", &self.redirect_url)
            .field("allowed_email", &self.allowed_email)
            .field("auth_url", &self.auth_url)
            .field("token_url", &self.token_url)
            .field("userinfo_url", &self.userinfo_url)
            .finish()
    }
}

impl GoogleOAuthConfig {
    /// Create a Google OAuth configuration using Google's hosted endpoints.
    pub fn new(
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        redirect_url: impl Into<String>,
    ) -> Result<Self, String> {
        let client_id = client_id.into();
        let client_secret = client_secret.into();
        let redirect_url = redirect_url.into();
        validate_credential("google client ID", &client_id)?;
        validate_credential("google client secret", &client_secret)?;
        validate_redirect_url(&redirect_url)?;
        Ok(Self {
            client_id,
            client_secret,
            redirect_url,
            allowed_email: ALLOWED_GOOGLE_EMAIL.to_owned(),
            auth_url: GOOGLE_AUTH_URL.to_owned(),
            token_url: GOOGLE_TOKEN_URL.to_owned(),
            userinfo_url: GOOGLE_USERINFO_URL.to_owned(),
        })
    }

    /// Override the OAuth endpoint URLs, mainly for tests with a mock provider.
    pub fn with_endpoints(
        mut self,
        auth_url: impl Into<String>,
        token_url: impl Into<String>,
        userinfo_url: impl Into<String>,
    ) -> Result<Self, String> {
        let auth_url = auth_url.into();
        let token_url = token_url.into();
        let userinfo_url = userinfo_url.into();
        validate_endpoint_url("authorization endpoint", &auth_url)?;
        validate_endpoint_url("token endpoint", &token_url)?;
        validate_endpoint_url("userinfo endpoint", &userinfo_url)?;
        self.auth_url = auth_url;
        self.token_url = token_url;
        self.userinfo_url = userinfo_url;
        Ok(self)
    }

    /// Google OAuth client ID.
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// Registered OAuth callback URL.
    pub fn redirect_url(&self) -> &str {
        &self.redirect_url
    }

    /// Restrict Google sign-in to a different verified email address.
    pub fn with_allowed_email(mut self, email: impl Into<String>) -> Result<Self, String> {
        let email = email.into();
        validate_allowed_email(&email)?;
        self.allowed_email = email;
        Ok(self)
    }

    /// The only Google account email allowed to sign in.
    pub fn allowed_email(&self) -> &str {
        &self.allowed_email
    }

    /// True when the configured callback URL uses HTTPS.
    pub(crate) fn redirect_uses_https(&self) -> bool {
        self.redirect_url.starts_with("https://")
    }
}

fn validate_credential(label: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if value
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(format!(
            "{label} must not contain spaces or control characters"
        ));
    }
    Ok(())
}

fn validate_allowed_email(value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err("google allowed email must not be empty".to_owned());
    }
    if value.bytes().any(|byte| {
        byte.is_ascii_control() || byte.is_ascii_whitespace()
    }) {
        return Err("google allowed email must not contain spaces or control characters".to_owned());
    }
    let Some((local, domain)) = value.split_once('@') else {
        return Err("google allowed email must be an email address".to_owned());
    };
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
        return Err("google allowed email must be an email address".to_owned());
    }
    Ok(())
}

fn validate_redirect_url(value: &str) -> Result<(), String> {
    if value
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte == b' ')
    {
        return Err("google redirect URL must not contain spaces or control characters".to_owned());
    }
    if value.contains('?') || value.contains('#') {
        return Err("google redirect URL must not contain a query string or fragment".to_owned());
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        return Err("google redirect URL must start with http:// or https://".to_owned());
    };
    if scheme != "http" && scheme != "https" {
        return Err("google redirect URL must start with http:// or https://".to_owned());
    }
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() {
        return Err("google redirect URL needs a host".to_owned());
    }
    if authority.contains('@') {
        return Err("google redirect URL must not include user information".to_owned());
    }
    if !value.ends_with("/auth/google/callback") {
        return Err("google redirect URL path must end with /auth/google/callback".to_owned());
    }
    Ok(())
}

fn validate_endpoint_url(label: &str, value: &str) -> Result<(), String> {
    if value
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(format!(
            "google {label} must not contain spaces or control characters"
        ));
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        return Err(format!("google {label} must start with http:// or https://"));
    };
    if scheme != "http" && scheme != "https" {
        return Err(format!("google {label} must start with http:// or https://"));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() {
        return Err(format!("google {label} needs a host"));
    }
    Ok(())
}

/// Failure while completing a Google sign-in.
pub(crate) enum GoogleAuthError {
    NotAllowed,
    Failed(String),
}

pub(crate) fn oauth_http_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .timeout(OAUTH_HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

pub(crate) async fn exchange_google_code(
    client: &reqwest::Client,
    config: &GoogleOAuthConfig,
    code: &str,
    verifier: &str,
) -> Result<String, String> {
    let form = [
        ("code", code),
        ("client_id", config.client_id.as_str()),
        ("client_secret", config.client_secret.as_str()),
        ("redirect_uri", config.redirect_url.as_str()),
        ("grant_type", "authorization_code"),
        ("code_verifier", verifier),
    ]
    .iter()
    .map(|(key, value)| format!("{key}={}", percent_encode(value)))
    .collect::<Vec<_>>()
    .join("&");
    let response = client
        .post(&config.token_url)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::ACCEPT, "application/json")
        .body(form)
        .send()
        .await
        .map_err(|error| format!("token request failed: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let provider_error = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|value| value["error"].as_str().map(str::to_owned))
            .filter(|code| !code.is_empty());
        return Err(match provider_error {
            Some(code) => format!("token endpoint returned HTTP {status} (error: {code})"),
            None => format!("token endpoint returned HTTP {status}"),
        });
    }
    let body: serde_json::Value = response
        .json()
        .await
        .map_err(|error| format!("invalid token response: {error}"))?;
    let access_token = body
        .get("access_token")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    if access_token.is_empty()
        || access_token.len() > 8192
        || !access_token.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err("token response did not include a valid access token".to_owned());
    }
    Ok(access_token.to_owned())
}

pub(crate) async fn verify_google_account(
    client: &reqwest::Client,
    config: &GoogleOAuthConfig,
    access_token: &str,
) -> Result<(), GoogleAuthError> {
    let authorization = HeaderValue::from_str(&format!("Bearer {access_token}"))
        .map_err(|_| GoogleAuthError::Failed("invalid access token header".to_owned()))?;
    let response = client
        .get(&config.userinfo_url)
        .header(header::AUTHORIZATION, authorization)
        .header(header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|error| GoogleAuthError::Failed(format!("userinfo request failed: {error}")))?;
    let status = response.status();
    if !status.is_success() {
        return Err(GoogleAuthError::Failed(format!(
            "userinfo endpoint returned HTTP {status}"
        )));
    }
    let info: serde_json::Value = response
        .json()
        .await
        .map_err(|error| GoogleAuthError::Failed(format!("invalid userinfo response: {error}")))?;
    let email = info
        .get("email")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    let verified = info
        .get("email_verified")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    if !google_email_allowed(email, verified, config.allowed_email()) {
        return Err(GoogleAuthError::NotAllowed);
    }
    Ok(())
}

fn google_email_allowed(email: &str, verified: bool, allowed_email: &str) -> bool {
    verified && email.eq_ignore_ascii_case(allowed_email)
}

pub(crate) fn build_google_authorize_url(
    config: &GoogleOAuthConfig,
    state: &str,
    challenge: &str,
) -> String {
    let separator = if config.auth_url.contains('?') {
        '&'
    } else {
        '?'
    };
    let params = [
        ("client_id", config.client_id.as_str()),
        ("redirect_uri", config.redirect_url.as_str()),
        ("response_type", "code"),
        ("scope", "openid email profile"),
        ("state", state),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("prompt", "select_account"),
    ];
    let query = params
        .iter()
        .map(|(key, value)| format!("{key}={}", percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{}{separator}{query}", config.auth_url)
}

pub(crate) fn pkce_s256(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64_url_no_pad(&digest)
}

fn base64_url_no_pad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let value = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((value >> 18) & 63) as usize] as char);
        out.push(TABLE[((value >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((value >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(value & 63) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_matches_rfc_7636_example() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_s256(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn only_verified_allowlisted_email_is_allowed() {
        assert!(google_email_allowed("mauriciootta@gmail.com", true, ALLOWED_GOOGLE_EMAIL));
        assert!(google_email_allowed("MAURICIOOTTA@GMAIL.COM", true, ALLOWED_GOOGLE_EMAIL));
        assert!(!google_email_allowed("mauriciootta@gmail.com", false, ALLOWED_GOOGLE_EMAIL));
        assert!(!google_email_allowed("mauriciootta+test@gmail.com", true, ALLOWED_GOOGLE_EMAIL));
        assert!(!google_email_allowed("mauriciootta@googlemail.com", true, ALLOWED_GOOGLE_EMAIL));
        assert!(!google_email_allowed("attacker@gmail.com", true, ALLOWED_GOOGLE_EMAIL));
        assert!(!google_email_allowed(" mauriciootta@gmail.com", true, ALLOWED_GOOGLE_EMAIL));
    }

    #[test]
    fn allowed_email_can_be_overridden_and_is_validated() {
        let config = GoogleOAuthConfig::new(
            "client-id",
            "client-secret",
            "https://x.test/auth/google/callback",
        )
        .unwrap()
        .with_allowed_email("mauricio@portnumber53.com")
        .unwrap();
        assert_eq!(config.allowed_email(), "mauricio@portnumber53.com");
        assert!(google_email_allowed("mauricio@portnumber53.com", true, config.allowed_email()));
        assert!(google_email_allowed("MAURICIO@PORTNUMBER53.COM", true, config.allowed_email()));
        assert!(!google_email_allowed(ALLOWED_GOOGLE_EMAIL, true, config.allowed_email()));
        assert!(!google_email_allowed("mauricio@portnumber53.com", false, config.allowed_email()));

        for bad in ["", "   ", "mauricio", "@portnumber53.com", "mauricio@", "a@b@c.com", "a b@c.com"] {
            let error = GoogleOAuthConfig::new(
                "client-id",
                "client-secret",
                "https://x.test/auth/google/callback",
            )
            .unwrap()
            .with_allowed_email(bad)
            .unwrap_err();
            assert!(error.contains("google allowed email"), "{bad}: {error}");
        }
    }

    #[test]
    fn config_debug_redacts_client_secret() {
        let config = GoogleOAuthConfig::new(
            "client-id",
            "very-secret-value",
            "https://x.test/auth/google/callback",
        )
        .unwrap();
        let debug = format!("{config:?}");
        assert!(debug.contains("client-id"));
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("very-secret-value"));
    }

    #[test]
    fn config_rejects_invalid_credentials_redirect_and_endpoints() {
        let valid_redirect = "https://ci.example/auth/google/callback";
        assert!(GoogleOAuthConfig::new("", "secret", valid_redirect).is_err());
        assert!(GoogleOAuthConfig::new("id", "   ", valid_redirect).is_err());
        assert!(GoogleOAuthConfig::new("id", "secret", "ftp://ci.example/auth/google/callback").is_err());
        assert!(GoogleOAuthConfig::new("id", "secret", "https://ci.example/other").is_err());
        assert!(GoogleOAuthConfig::new("id", "secret", "https:///auth/google/callback").is_err());
        assert!(
            GoogleOAuthConfig::new("id", "secret", "https://ci.example/auth/google/callback?x=1")
                .is_err()
        );
        assert!(
            GoogleOAuthConfig::new("id", "secret", "https://user@ci.example/auth/google/callback")
                .is_err()
        );

        let valid = GoogleOAuthConfig::new("id", "secret", valid_redirect).unwrap();
        assert!(
            valid
                .clone()
                .with_endpoints("ftp://x.test/auth", "https://x.test/token", "https://x.test/userinfo")
                .is_err()
        );
        assert!(
            valid
                .with_endpoints("https://x.test/auth", "https://x.test/token", "https://x.test/userinfo")
                .is_ok()
        );
    }
}
