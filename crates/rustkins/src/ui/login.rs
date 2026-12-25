use axum::extract::rejection::{FormRejection, QueryRejection};
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use crate::AppState;
use crate::auth::{
    OAUTH_STATE_COOKIE, SESSION_COOKIE, SESSION_TTL_SECS, cookie_value, percent_encode,
    session_cookie,
};
use crate::google::GoogleAuthError;

use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct LoginQuery {
    #[serde(default)]
    next: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct LoginForm {
    token: String,
    #[serde(default)]
    next: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GoogleCallbackQuery {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

fn safe_next(next: Option<&str>) -> String {
    match next {
        Some(value)
            if value.starts_with('/')
                && !value.starts_with("//")
                && !value.contains('\\')
                && value.bytes().all(|byte| byte.is_ascii_graphic()) =>
        {
            value.to_owned()
        }
        _ => "/".to_owned(),
    }
}

/// True when a reverse proxy reports that the browser used HTTPS.
fn forwarded_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("https"))
}

fn login_body(
    next: &str,
    error: Option<&str>,
    google_enabled: bool,
    token_enabled: bool,
) -> String {
    let error = error
        .map(|message| {
            format!(
                "<p class=\"error\" role=\"alert\">{}</p>\n",
                escape_html(message)
            )
        })
        .unwrap_or_default();
    let encoded_next = percent_encode(next);
    let mut methods = String::new();
    if google_enabled {
        methods.push_str(&format!(
            "<a class=\"btn google-btn\" href=\"/auth/google?next={encoded_next}\">\
             <span class=\"google-g\" aria-hidden=\"true\">G</span> Sign in with Google</a>\
             <p class=\"help\">Only an approved Google account can sign in.</p>"
        ));
    }
    if token_enabled {
        if google_enabled {
            methods.push_str("<div class=\"login-divider\"><span>Or use an API token</span></div>");
        }
        methods.push_str(&format!(
            "<form method=\"post\" action=\"/login\" class=\"form-grid\">\
             <input type=\"hidden\" name=\"next\" value=\"{next}\">\
             <div class=\"field\"><label for=\"token\">API token</label>\
             <input id=\"token\" name=\"token\" type=\"password\" required autocomplete=\"off\"></div>\
             <p class=\"help\">API clients send <code>Authorization: Bearer &lt;token&gt;</code>.</p>\
             <div><button class=\"btn primary\" type=\"submit\">Log in</button></div>\
             </form>",
            next = escape_html(next)
        ));
    }
    if !google_enabled && !token_enabled {
        methods.push_str(
            "<p class=\"muted\">Authentication is enabled, but no sign-in method is available. Check the server configuration.</p>",
        );
    }
    format!(
        "<section class=\"panel login-card\"><div class=\"panel-head\"><h2>Sign in</h2></div>\
         <div class=\"panel-body\">{error}{methods}</div></section>"
    )
}

fn render_login_page(
    state: &AppState,
    status: StatusCode,
    next: &str,
    error: Option<&str>,
) -> Response {
    let google_enabled = state.auth.google_enabled();
    let token_enabled = state.auth.token_login_enabled();
    let body = login_body(next, error, google_enabled, token_enabled);
    render_shell(
        status,
        "Log in",
        None,
        None,
        &breadcrumbs(&[("Sign in", None)]),
        "",
        &body,
    )
}

pub(super) async fn login_page(
    State(state): State<AppState>,
    query: Result<Query<LoginQuery>, QueryRejection>,
) -> Response {
    if !state.auth.enabled() {
        return redirect("/");
    }
    let next = safe_next(query.ok().and_then(|Query(query)| query.next).as_deref());
    render_login_page(&state, StatusCode::OK, &next, None)
}

pub(super) async fn login_form(
    State(state): State<AppState>,
    headers: HeaderMap,
    form: Result<Form<LoginForm>, FormRejection>,
) -> Response {
    if let Err(error) = check_same_origin(&headers) {
        return error.into_response();
    }
    if !state.auth.enabled() {
        return redirect("/");
    }
    let Form(form) = match form {
        Ok(form) => form,
        Err(rejection) => {
            return UiError::new(StatusCode::BAD_REQUEST, rejection.body_text()).into_response();
        }
    };
    let next = safe_next(form.next.as_deref());
    let Some((name, role, token_hash)) = state.auth.authenticate_with_fingerprint(&form.token)
    else {
        return render_login_page(
            &state,
            StatusCode::UNAUTHORIZED,
            &next,
            Some("Invalid token. Try again."),
        );
    };
    let Some(session_id) = state.auth.create_session(&name, role, token_hash) else {
        return render_login_page(
            &state,
            StatusCode::INTERNAL_SERVER_ERROR,
            &next,
            Some("Could not create a login session."),
        );
    };
    let secure = if forwarded_https(&headers) {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "{SESSION_COOKIE}={session_id}; HttpOnly; SameSite=Lax; Path=/; Max-Age={SESSION_TTL_SECS}{secure}"
    );
    (
        StatusCode::SEE_OTHER,
        [(header::LOCATION, next), (header::SET_COOKIE, cookie)],
    )
        .into_response()
}

pub(super) async fn google_login(
    State(state): State<AppState>,
    query: Result<Query<LoginQuery>, QueryRejection>,
) -> Response {
    if !state.auth.enabled() {
        return redirect("/");
    }
    let next = safe_next(query.ok().and_then(|Query(query)| query.next).as_deref());
    if !state.auth.google_enabled() {
        return render_login_page(
            &state,
            StatusCode::NOT_FOUND,
            &next,
            Some("Google sign-in is not configured."),
        );
    }
    let Some((state_id, url)) = state.auth.begin_google_login(&next) else {
        return render_login_page(
            &state,
            StatusCode::SERVICE_UNAVAILABLE,
            &next,
            Some("Could not start Google sign-in. Try again."),
        );
    };
    let secure = if state.auth.google_uses_https() {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "{OAUTH_STATE_COOKIE}={state_id}; HttpOnly; SameSite=Lax; Path=/; Max-Age=600{secure}"
    );
    (
        StatusCode::FOUND,
        [(header::LOCATION, url), (header::SET_COOKIE, cookie)],
    )
        .into_response()
}

fn with_set_cookie(mut response: Response, cookie: &str) -> Response {
    if let Ok(value) = HeaderValue::from_str(cookie) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

pub(super) async fn google_callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<GoogleCallbackQuery>, QueryRejection>,
) -> Response {
    if !state.auth.enabled() {
        return redirect("/");
    }
    let secure = if state.auth.google_uses_https() {
        "; Secure"
    } else {
        ""
    };
    let clear_state_cookie = format!(
        "{OAUTH_STATE_COOKIE}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0{secure}"
    );
    if !state.auth.google_enabled() {
        return with_set_cookie(
            render_login_page(
                &state,
                StatusCode::NOT_FOUND,
                "/",
                Some("Google sign-in is not configured."),
            ),
            &clear_state_cookie,
        );
    }
    let Query(query) = match query {
        Ok(query) => query,
        Err(_) => {
            return with_set_cookie(
                render_login_page(
                    &state,
                    StatusCode::BAD_REQUEST,
                    "/",
                    Some("Google sign-in response is invalid."),
                ),
                &clear_state_cookie,
            );
        }
    };
    if let Some(error) = query.error {
        let message = if error == "access_denied" {
            "Google sign-in was cancelled."
        } else {
            "Google sign-in failed. Try again."
        };
        return with_set_cookie(
            render_login_page(&state, StatusCode::BAD_REQUEST, "/", Some(message)),
            &clear_state_cookie,
        );
    }
    let (Some(code), Some(state_id)) = (query.code, query.state) else {
        return with_set_cookie(
            render_login_page(
                &state,
                StatusCode::BAD_REQUEST,
                "/",
                Some("Google sign-in response is incomplete."),
            ),
            &clear_state_cookie,
        );
    };
    let cookie_state = cookie_value(&headers, OAUTH_STATE_COOKIE);
    let Some(pending) = state
        .auth
        .take_google_state(&state_id, cookie_state.as_deref())
    else {
        return with_set_cookie(
            render_login_page(
                &state,
                StatusCode::BAD_REQUEST,
                "/",
                Some("Google sign-in request is invalid or has expired. Try again."),
            ),
            &clear_state_cookie,
        );
    };
    match state.auth.finish_google_login(&code, &pending).await {
        Ok((session_id, next)) => {
            let session_cookie = format!(
                "{SESSION_COOKIE}={session_id}; HttpOnly; SameSite=Lax; Path=/; Max-Age={SESSION_TTL_SECS}{secure}"
            );
            let mut out_headers = HeaderMap::new();
            out_headers.insert(
                header::LOCATION,
                HeaderValue::from_str(&next).unwrap_or_else(|_| HeaderValue::from_static("/")),
            );
            if let Ok(value) = HeaderValue::from_str(&clear_state_cookie) {
                out_headers.append(header::SET_COOKIE, value);
            }
            if let Ok(value) = HeaderValue::from_str(&session_cookie) {
                out_headers.append(header::SET_COOKIE, value);
            }
            (StatusCode::SEE_OTHER, out_headers).into_response()
        }
        Err(GoogleAuthError::NotAllowed) => with_set_cookie(
            render_login_page(
                &state,
                StatusCode::FORBIDDEN,
                &pending.next,
                Some("This Google account is not allowed to sign in."),
            ),
            &clear_state_cookie,
        ),
        Err(GoogleAuthError::Failed(detail)) => {
            eprintln!("rustkins: google sign-in failed: {detail}");
            with_set_cookie(
                render_login_page(
                    &state,
                    StatusCode::BAD_GATEWAY,
                    &pending.next,
                    Some("Google sign-in failed. Try again."),
                ),
                &clear_state_cookie,
            )
        }
    }
}

pub(super) async fn logout_form(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(error) = check_same_origin(&headers) {
        return error.into_response();
    }
    if let Some(session_id) = session_cookie(&headers) {
        state.auth.remove_session(&session_id);
    }
    let target = if state.auth.enabled() { "/login" } else { "/" };
    let secure = if forwarded_https(&headers) {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!("{SESSION_COOKIE}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0{secure}");
    (
        StatusCode::SEE_OTHER,
        [
            (header::LOCATION, target.to_owned()),
            (header::SET_COOKIE, cookie),
        ],
    )
        .into_response()
}
