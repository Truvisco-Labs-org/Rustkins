use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use reqwest::redirect::Policy;
use rustkins::{
    ALLOWED_GOOGLE_EMAIL, Config, GoogleOAuthConfig, RunningServer, spawn_server_with_google_oauth,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

#[derive(Default)]
struct MockState {
    challenge: Option<String>,
    verifier: Option<String>,
    email: String,
    email_verified: bool,
    token_fail: bool,
    userinfo_fail: bool,
    token_requests: usize,
    userinfo_requests: usize,
    expected_redirect: String,
}

type Shared = Arc<Mutex<MockState>>;

struct MockGoogle {
    base: String,
    state: Shared,
    handle: JoinHandle<()>,
}

impl Drop for MockGoogle {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn authorize() -> &'static str {
    "mock google authorize"
}

async fn token(State(state): State<Shared>, body: Bytes) -> impl IntoResponse {
    let fields = parse_form(&String::from_utf8_lossy(&body));
    let mut state = state.lock().unwrap();
    state.token_requests += 1;
    state.verifier = fields.get("code_verifier").cloned();
    if state.token_fail {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant"})),
        );
    }
    let expected = [
        ("code", "good-code"),
        ("client_id", "test-client-id"),
        ("client_secret", "test-client-secret"),
        ("grant_type", "authorization_code"),
    ];
    for (key, value) in expected {
        if fields.get(key).map(String::as_str) != Some(value) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("bad {key}")})),
            );
        }
    }
    if fields.get("redirect_uri").map(String::as_str) != Some(state.expected_redirect.as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "bad redirect_uri"})),
        );
    }
    if fields
        .get("code_verifier")
        .is_none_or(|verifier| verifier.len() < 43)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "missing code_verifier"})),
        );
    }
    (
        StatusCode::OK,
        Json(json!({
            "access_token": "test-access-token",
            "token_type": "Bearer",
            "expires_in": 3600
        })),
    )
}

async fn userinfo(State(state): State<Shared>, headers: HeaderMap) -> impl IntoResponse {
    let mut state = state.lock().unwrap();
    state.userinfo_requests += 1;
    if state.userinfo_fail {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "provider failure"})),
        );
    }
    if headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        != Some("Bearer test-access-token")
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "bad bearer token"})),
        );
    }
    (
        StatusCode::OK,
        Json(json!({
            "sub": "1234567890",
            "email": state.email.clone(),
            "email_verified": state.email_verified
        })),
    )
}

async fn start_mock_google() -> MockGoogle {
    let state: Shared = Arc::new(Mutex::new(MockState {
        email: ALLOWED_GOOGLE_EMAIL.to_owned(),
        email_verified: true,
        expected_redirect: "http://127.0.0.1/auth/google/callback".to_owned(),
        ..Default::default()
    }));
    let app = Router::new()
        .route("/authorize", get(authorize))
        .route("/token", post(token))
        .route("/userinfo", get(userinfo))
        .with_state(state.clone());
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    MockGoogle {
        base: format!("http://{addr}"),
        state,
        handle,
    }
}

async fn start_oauth_server(mock: &MockGoogle) -> (RunningServer, tempfile::TempDir) {
    start_oauth_server_with_redirect(mock, "http://127.0.0.1/auth/google/callback").await
}

async fn start_oauth_server_with_redirect(
    mock: &MockGoogle,
    redirect_url: &str,
) -> (RunningServer, tempfile::TempDir) {
    mock.state.lock().unwrap().expected_redirect = redirect_url.to_owned();
    let tmp = tempfile::tempdir().unwrap();
    let oauth = GoogleOAuthConfig::new("test-client-id", "test-client-secret", redirect_url)
        .unwrap()
        .with_endpoints(
            format!("{}/authorize", mock.base),
            format!("{}/token", mock.base),
            format!("{}/userinfo", mock.base),
        )
        .unwrap();
    let server = spawn_server_with_google_oauth(Config::new(tmp.path()).with_executors(1), Some(oauth))
        .await
        .unwrap();
    (server, tmp)
}

fn no_redirect_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .expect("build client")
}

fn encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn form_body(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(key, value)| format!("{}={}", encode(key), encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn parse_form(body: &str) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    for pair in body.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        values.insert(percent_decode(key), percent_decode(value));
    }
    values
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap();
                out.push(u8::from_str_radix(hex, 16).unwrap());
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).unwrap()
}

fn base64_url_no_pad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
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

fn pkce_challenge(verifier: &str) -> String {
    base64_url_no_pad(&Sha256::digest(verifier.as_bytes()))
}

fn set_cookies(response: &reqwest::Response) -> Vec<String> {
    response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::to_owned)
        .collect()
}

fn session_cookie_from(response: &reqwest::Response) -> Option<String> {
    set_cookies(response)
        .into_iter()
        .find(|cookie| cookie.starts_with("rustkins_session="))
        .map(|cookie| cookie.split(';').next().unwrap().to_owned())
}

struct StartedLogin {
    state: String,
    state_cookie: String,
    state_cookie_header: String,
    authorize_url: reqwest::Url,
}

async fn begin_login(client: &reqwest::Client, base: &str, next: &str) -> StartedLogin {
    let response = client
        .get(format!("{base}/auth/google?next={}", encode(next)))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FOUND);
    let location = response
        .headers()
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let cookies = set_cookies(&response);
    let state_cookie_header = cookies
        .iter()
        .find(|cookie| cookie.starts_with("rustkins_oauth_state="))
        .expect("state cookie");
    assert!(state_cookie_header.contains("HttpOnly"), "{state_cookie_header}");
    assert!(state_cookie_header.contains("SameSite=Lax"), "{state_cookie_header}");
    assert!(state_cookie_header.contains("Max-Age=600"), "{state_cookie_header}");
    let state_cookie = state_cookie_header.split(';').next().unwrap().to_owned();
    let authorize_url = reqwest::Url::parse(&location).unwrap();
    let state = authorize_url
        .query_pairs()
        .find(|(key, _)| key == "state")
        .map(|(_, value)| value.into_owned())
        .expect("state query parameter");
    assert_eq!(state_cookie, format!("rustkins_oauth_state={state}"));
    StartedLogin {
        state,
        state_cookie,
        state_cookie_header: state_cookie_header.clone(),
        authorize_url,
    }
}

async fn callback(
    client: &reqwest::Client,
    base: &str,
    code: &str,
    state: &str,
    state_cookie: Option<&str>,
) -> reqwest::Response {
    let mut request = client.get(format!(
        "{base}/auth/google/callback?code={}&state={}",
        encode(code),
        encode(state)
    ));
    if let Some(cookie) = state_cookie {
        request = request.header("cookie", cookie);
    }
    request.send().await.unwrap()
}

#[tokio::test]
async fn google_oauth_restricts_login_to_allowlisted_verified_email() {
    let mock = start_mock_google().await;
    let (server, _tmp) = start_oauth_server(&mock).await;
    let base = server.url();
    let client = no_redirect_client();

    // Google OAuth alone turns authentication on, even with no API tokens.
    let response = client.get(format!("{base}/")).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers().get("location").unwrap(),
        "/login?next=%2F"
    );
    let response = client.get(format!("{base}/api/jobs")).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: Value = response.json().await.unwrap();
    assert!(body["error"].as_str().unwrap().contains("authentication required"));

    let login = client
        .get(format!("{base}/login"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(login.contains("Sign in with Google"), "{login}");
    assert!(!login.contains(ALLOWED_GOOGLE_EMAIL), "{login}");
    assert!(
        login.contains("Only an approved Google account can sign in."),
        "{login}"
    );
    assert!(login.contains("href=\"/auth/google?next=%2F\""), "{login}");
    assert!(!login.contains("type=\"password\""), "{login}");

    // Start a login and check the authorization request.
    let started = begin_login(&client, &base, "/jobs/demo").await;
    let params: BTreeMap<String, String> = started
        .authorize_url
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    assert_eq!(params.get("client_id").map(String::as_str), Some("test-client-id"));
    assert_eq!(
        params.get("redirect_uri").map(String::as_str),
        Some("http://127.0.0.1/auth/google/callback")
    );
    assert_eq!(params.get("response_type").map(String::as_str), Some("code"));
    assert_eq!(params.get("code_challenge_method").map(String::as_str), Some("S256"));
    assert_eq!(params.get("prompt").map(String::as_str), Some("select_account"));
    assert!(params.get("scope").unwrap().contains("openid"));
    assert!(params.get("scope").unwrap().contains("email"));
    let challenge = params.get("code_challenge").cloned().expect("PKCE challenge");
    assert!(challenge.len() >= 43, "{challenge}");
    mock.state.lock().unwrap().challenge = Some(challenge);

    // Missing or wrong state cookie is rejected before any token exchange.
    let response = callback(&client, &base, "good-code", &started.state, None).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = callback(
        &client,
        &base,
        "good-code",
        &started.state,
        Some("rustkins_oauth_state=wrong"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(mock.state.lock().unwrap().token_requests, 0);

    // The valid callback exchanges the code with PKCE and creates a session.
    let response = callback(
        &client,
        &base,
        "good-code",
        &started.state,
        Some(&started.state_cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers().get("location").unwrap(), "/jobs/demo");
    let cookies = set_cookies(&response);
    assert!(
        cookies
            .iter()
            .any(|cookie| cookie.starts_with("rustkins_oauth_state=;") && cookie.contains("Max-Age=0")),
        "{cookies:?}"
    );
    let session_cookie = session_cookie_from(&response).expect("session cookie");
    let session_header = cookies
        .iter()
        .find(|cookie| cookie.starts_with("rustkins_session="))
        .unwrap();
    assert!(session_header.contains("HttpOnly"), "{session_header}");
    assert!(session_header.contains("SameSite=Lax"), "{session_header}");
    assert!(session_header.contains("Max-Age=14400"), "{session_header}");
    {
        let state = mock.state.lock().unwrap();
        assert_eq!(state.token_requests, 1);
        assert_eq!(state.userinfo_requests, 1);
        let verifier = state.verifier.as_deref().expect("code_verifier");
        assert_eq!(pkce_challenge(verifier), state.challenge.clone().unwrap());
    }

    // The session has write access, and pages do not expose the email.
    let home = client
        .get(format!("{base}/"))
        .header("cookie", &session_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(home.status(), StatusCode::OK);
    let home = home.text().await.unwrap();
    assert!(
        home.contains("Signed in as <strong>Google user</strong> (write)"),
        "{home}"
    );
    assert!(!home.contains(ALLOWED_GOOGLE_EMAIL), "{home}");
    assert!(home.contains("New Item"), "{home}");
    assert!(home.contains("Manage Rustkins"), "{home}");
    assert!(home.contains("Build History"), "{home}");

    let manage = client
        .get(format!("{base}/manage"))
        .header("cookie", &session_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(manage.status(), StatusCode::OK);
    let manage = manage.text().await.unwrap();
    assert!(manage.contains("Google sign-in: enabled"), "{manage}");
    assert!(!manage.contains(ALLOWED_GOOGLE_EMAIL), "{manage}");

    let response = client
        .post(format!("{base}/ui/jobs"))
        .header("cookie", &session_cookie)
        .header("origin", &base)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form_body(&[
            ("name", "oauth-job"),
            ("description", "created through Google sign-in"),
            (
                "pipeline",
                "stages:\n  - name: Build\n    steps:\n      - sh: echo oauth\n",
            ),
        ]))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers().get("location").unwrap(), "/jobs/oauth-job");

    // A state value is one-time use.
    let response = callback(
        &client,
        &base,
        "good-code",
        &started.state,
        Some(&started.state_cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(mock.state.lock().unwrap().token_requests, 1);

    // Logout removes the session.
    let response = client
        .post(format!("{base}/logout"))
        .header("cookie", &session_cookie)
        .header("origin", &base)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers().get("location").unwrap(), "/login");
    let response = client
        .get(format!("{base}/"))
        .header("cookie", &session_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers().get("location").unwrap(),
        "/login?next=%2F"
    );

    server.shutdown().await;
}

#[tokio::test]
async fn google_oauth_rejects_other_accounts_unverified_email_and_provider_failures() {
    let mock = start_mock_google().await;
    let (server, _tmp) = start_oauth_server(&mock).await;
    let base = server.url();
    let client = no_redirect_client();

    // Another verified Google account is rejected.
    {
        let mut state = mock.state.lock().unwrap();
        state.email = "attacker@gmail.com".to_owned();
        state.email_verified = true;
    }
    let started = begin_login(&client, &base, "/").await;
    let response = callback(
        &client,
        &base,
        "good-code",
        &started.state,
        Some(&started.state_cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(session_cookie_from(&response).is_none());
    let body = response.text().await.unwrap();
    assert!(body.contains("not allowed"), "{body}");

    // The allowlisted email must be verified.
    {
        let mut state = mock.state.lock().unwrap();
        state.email = ALLOWED_GOOGLE_EMAIL.to_owned();
        state.email_verified = false;
    }
    let started = begin_login(&client, &base, "/").await;
    let response = callback(
        &client,
        &base,
        "good-code",
        &started.state,
        Some(&started.state_cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(session_cookie_from(&response).is_none());
    let body = response.text().await.unwrap();
    assert!(body.contains("not allowed"), "{body}");

    // A token endpoint failure returns an error page and no session.
    {
        let mut state = mock.state.lock().unwrap();
        state.email_verified = true;
        state.token_fail = true;
    }
    let started = begin_login(&client, &base, "/").await;
    let response = callback(
        &client,
        &base,
        "good-code",
        &started.state,
        Some(&started.state_cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(session_cookie_from(&response).is_none());
    let body = response.text().await.unwrap();
    assert!(body.contains("Google sign-in failed"), "{body}");

    // A userinfo endpoint failure also returns an error page and no session.
    {
        let mut state = mock.state.lock().unwrap();
        state.token_fail = false;
        state.userinfo_fail = true;
    }
    let started = begin_login(&client, &base, "/").await;
    let response = callback(
        &client,
        &base,
        "good-code",
        &started.state,
        Some(&started.state_cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(session_cookie_from(&response).is_none());

    // A provider error parameter is handled without a session.
    {
        let mut state = mock.state.lock().unwrap();
        state.userinfo_fail = false;
    }
    let started = begin_login(&client, &base, "/").await;
    let response = client
        .get(format!(
            "{base}/auth/google/callback?error=access_denied&state={}",
            encode(&started.state)
        ))
        .header("cookie", &started.state_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(session_cookie_from(&response).is_none());
    let body = response.text().await.unwrap();
    assert!(body.contains("cancelled"), "{body}");

    // A bad authorization code is rejected by the token endpoint.
    let started = begin_login(&client, &base, "/").await;
    let response = callback(
        &client,
        &base,
        "wrong-code",
        &started.state,
        Some(&started.state_cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(session_cookie_from(&response).is_none());

    server.shutdown().await;
}

#[tokio::test]
async fn https_redirect_url_marks_state_and_session_cookies_secure() {
    let mock = start_mock_google().await;
    let redirect_url = "https://ci.example/auth/google/callback";
    let (server, _tmp) = start_oauth_server_with_redirect(&mock, redirect_url).await;
    let base = server.url();
    let client = no_redirect_client();

    let started = begin_login(&client, &base, "/jobs/demo").await;
    assert!(
        started.state_cookie_header.contains("; Secure"),
        "{}",
        started.state_cookie_header
    );
    let params: BTreeMap<String, String> = started
        .authorize_url
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    assert_eq!(
        params.get("redirect_uri").map(String::as_str),
        Some(redirect_url)
    );

    let response = callback(
        &client,
        &base,
        "good-code",
        &started.state,
        Some(&started.state_cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let cookies = set_cookies(&response);
    let session_header = cookies
        .iter()
        .find(|cookie| cookie.starts_with("rustkins_session="))
        .expect("session cookie");
    assert!(session_header.contains("; Secure"), "{session_header}");
    assert!(session_header.contains("HttpOnly"), "{session_header}");
    let clear_state = cookies
        .iter()
        .find(|cookie| cookie.starts_with("rustkins_oauth_state=;"))
        .expect("cleared state cookie");
    assert!(clear_state.contains("Max-Age=0"), "{clear_state}");
    assert!(clear_state.contains("; Secure"), "{clear_state}");
    assert!(session_cookie_from(&response).is_some());

    server.shutdown().await;
}

#[tokio::test]
async fn google_oauth_can_restrict_login_to_configured_email() {
    let mock = start_mock_google().await;
    let configured_email = "mauricio@portnumber53.com";
    {
        let mut state = mock.state.lock().unwrap();
        state.email = configured_email.to_owned();
        state.email_verified = true;
        state.expected_redirect = "http://127.0.0.1/auth/google/callback".to_owned();
    }
    let tmp = tempfile::tempdir().unwrap();
    let oauth = GoogleOAuthConfig::new(
        "test-client-id",
        "test-client-secret",
        "http://127.0.0.1/auth/google/callback",
    )
    .unwrap()
    .with_allowed_email(configured_email)
    .unwrap()
    .with_endpoints(
        format!("{}/authorize", mock.base),
        format!("{}/token", mock.base),
        format!("{}/userinfo", mock.base),
    )
    .unwrap();
    let server = spawn_server_with_google_oauth(Config::new(tmp.path()).with_executors(1), Some(oauth))
        .await
        .unwrap();
    let base = server.url();
    let client = no_redirect_client();

    // The configured email signs in with a session.
    let started = begin_login(&client, &base, "/").await;
    let response = callback(
        &client,
        &base,
        "good-code",
        &started.state,
        Some(&started.state_cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(session_cookie_from(&response).is_some());

    // The previous default email is rejected on this server.
    {
        let mut state = mock.state.lock().unwrap();
        state.email = ALLOWED_GOOGLE_EMAIL.to_owned();
        state.email_verified = true;
    }
    let started = begin_login(&client, &base, "/").await;
    let response = callback(
        &client,
        &base,
        "good-code",
        &started.state,
        Some(&started.state_cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(session_cookie_from(&response).is_none());

    server.shutdown().await;
}

#[test]
fn oauth_config_validation_rejects_invalid_values() {
    let redirect = "https://ci.example/auth/google/callback";
    assert!(GoogleOAuthConfig::new("", "secret", redirect).is_err());
    assert!(GoogleOAuthConfig::new("id", "secret", "https://ci.example/other").is_err());
    assert!(
        GoogleOAuthConfig::new("id", "secret", "http://ci.example/auth/google/callback?x=1")
            .is_err()
    );
    let valid = GoogleOAuthConfig::new("id", "secret", redirect).unwrap();
    assert_eq!(valid.client_id(), "id");
    assert_eq!(valid.redirect_url(), redirect);
    assert!(
        valid
            .with_endpoints("ftp://x.test/auth", "https://x.test/token", "https://x.test/userinfo")
            .is_err()
    );
}
