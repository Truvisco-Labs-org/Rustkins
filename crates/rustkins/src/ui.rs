//! Server-rendered web UI pages, forms and Google sign-in endpoints.

mod builds;
mod forms;
mod jobs;
mod login;
mod pages;

use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use chrono::{DateTime, Utc};

use crate::auth::{Identity, origin_ok, percent_encode};
use crate::{AppState, BuildRecord, BuildStatus, RustkinsError, status_for_error};

pub(super) type UiResult = Result<Response, UiError>;

/// HTML routes. The JSON API lives in `lib.rs`.
pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(pages::home))
        .route("/login", get(login::login_page).post(login::login_form))
        .route("/logout", post(login::logout_form))
        .route("/auth/google", get(login::google_login))
        .route("/auth/google/callback", get(login::google_callback))
        .route("/newJob", get(pages::new_job_page))
        .route("/view/all/newJob", get(pages::new_job_page))
        .route("/manage", get(pages::manage_page))
        .route("/queue", get(pages::queue_page))
        .route("/jobs/{name}", get(jobs::job_page))
        .route("/jobs/{name}/configure", get(jobs::configure_page))
        .route("/jobs/{name}/builds/{number}", get(builds::build_page))
        .route("/jobs/{name}/builds/{number}/log", get(builds::log_page))
        .route("/ui/jobs", post(forms::create_job_form))
        .route("/ui/jobs/{name}/configure", post(forms::configure_job_form))
        .route("/ui/jobs/{name}/builds", post(forms::trigger_build_form))
        .route(
            "/ui/jobs/{name}/builds/{number}/stop",
            post(forms::stop_build_form),
        )
        .route("/ui/jobs/{name}/delete", post(forms::delete_job_form))
}

pub(super) const APP_CSS: &str = include_str!("ui/app.css");
pub(super) const LOGO_SVG: &str = include_str!("ui/logo.svg");

/// Error rendered as an HTML page.
pub(super) struct UiError {
    status: StatusCode,
    message: String,
}

impl UiError {
    pub(super) fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

impl From<RustkinsError> for UiError {
    fn from(error: RustkinsError) -> Self {
        Self::new(status_for_error(&error), error.to_string())
    }
}

impl IntoResponse for UiError {
    fn into_response(self) -> Response {
        let body = format!(
            "<div class=\"panel\"><div class=\"panel-head\"><h2>Request failed</h2></div>\
             <div class=\"panel-body\"><p class=\"error\">{}</p>\
             <p><a class=\"btn\" href=\"/\">Back to jobs</a></p></div></div>",
            escape_html(&self.message)
        );
        render_shell(
            self.status,
            "Error",
            None,
            None,
            &breadcrumbs(&[("Error", None)]),
            "",
            &body,
        )
    }
}

pub(super) fn redirect(location: &str) -> Response {
    (
        StatusCode::SEE_OTHER,
        [(header::LOCATION, location.to_owned())],
    )
        .into_response()
}

pub(super) fn render_shell(
    status: StatusCode,
    title: &str,
    refresh_secs: Option<u64>,
    identity: Option<&Identity>,
    breadcrumbs_html: &str,
    sidebar: &str,
    body: &str,
) -> Response {
    let refresh = refresh_secs
        .map(|secs| format!("<meta http-equiv=\"refresh\" content=\"{secs}\">\n"))
        .unwrap_or_default();
    let version = env!("CARGO_PKG_VERSION");
    let user = user_bar(identity);
    let account = if user.is_empty() {
        String::new()
    } else {
        format!("<div class=\"account\">{user}</div>")
    };
    let layout_class = if sidebar.is_empty() {
        "shell single"
    } else {
        "shell"
    };
    let aside = if sidebar.is_empty() {
        String::new()
    } else {
        format!("<aside class=\"sidebar\">{sidebar}</aside>")
    };
    let html = format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
{refresh}<title>{title} [Rustkins]</title>
<style>{APP_CSS}</style>
</head>
<body>
<header class="topbar">
  <div class="topbar-inner">
    <a class="brand" href="/">{LOGO_SVG}<span>Rustkins</span></a>
    <form class="search" method="get" action="/" role="search">
      <input name="q" type="search" placeholder="Search jobs" aria-label="Search jobs" maxlength="128">
    </form>
    {account}
  </div>
</header>
{breadcrumbs_html}
<main class="{layout_class}">
  <div class="content">{body}</div>
  {aside}
</main>
<footer class="footer">Rustkins {version} &middot; CI server</footer>
</body>
</html>
"#,
        title = escape_html(title),
    );
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        html,
    )
        .into_response()
}

pub(super) fn escape_html(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(c),
        }
    }
    escaped
}

pub(super) fn url_segment(value: &str) -> String {
    percent_encode(value)
}

pub(super) fn encode_artifact_path(path: &str) -> String {
    path.split('/')
        .map(percent_encode)
        .collect::<Vec<_>>()
        .join("/")
}

pub(super) fn status_class(status: BuildStatus) -> &'static str {
    match status {
        BuildStatus::Success => "success",
        BuildStatus::Failed => "failed",
        BuildStatus::Cancelled => "cancelled",
        BuildStatus::Running | BuildStatus::Queued => "active",
    }
}

pub(super) fn status_ball(status: Option<BuildStatus>) -> String {
    match status {
        Some(status) => format!(
            "<span class=\"ball {}\" title=\"{status}\"></span>",
            status_class(status)
        ),
        None => "<span class=\"ball new\" title=\"not built\"></span>".to_owned(),
    }
}

pub(super) fn status_badge(status: BuildStatus) -> String {
    format!(
        "<span class=\"badge {}\">{status}</span>",
        status_class(status)
    )
}

pub(super) fn weather_icon(builds: &[BuildRecord]) -> String {
    let recent: Vec<BuildStatus> = builds
        .iter()
        .rev()
        .take(3)
        .map(|build| build.status)
        .collect();
    let latest = recent.first().copied();
    let kind = match latest {
        None => "new",
        Some(BuildStatus::Success) => {
            if recent.iter().all(|status| *status == BuildStatus::Success) {
                "sunny"
            } else {
                "partly"
            }
        }
        Some(BuildStatus::Failed) => {
            if recent
                .iter()
                .filter(|status| **status == BuildStatus::Failed)
                .count()
                >= 2
            {
                "stormy"
            } else {
                "cloudy"
            }
        }
        Some(BuildStatus::Running | BuildStatus::Queued) => "building",
        Some(BuildStatus::Cancelled) => "cloudy",
    };
    let title = match kind {
        "new" => "Not built yet",
        "sunny" => "Sunny - recent builds passed",
        "partly" => "Partly cloudy - latest build passed",
        "cloudy" => "Cloudy - latest build did not pass",
        "stormy" => "Stormy - several recent builds failed",
        "building" => "Building",
        _ => "Unknown",
    };
    if kind == "new" {
        return format!(
            "<span class=\"weather new\" title=\"{title}\" aria-label=\"{title}\">-</span>"
        );
    }
    let sun = match kind {
        "sunny" => "<g class=\"rays\" stroke=\"#d9a92c\" stroke-width=\"1.5\" stroke-linecap=\"round\"><path d=\"M12 1.5v2M12 20.5v2M1.5 12h2M20.5 12h2M4.6 4.6l1.4 1.4M18 18l1.4 1.4M19.4 4.6L18 6M6 18l-1.4 1.4\"/></g><circle class=\"sun\" cx=\"12\" cy=\"12\" r=\"4\"/>",
        "partly" => "<circle class=\"sun\" cx=\"16\" cy=\"7\" r=\"3.2\"/>",
        _ => "",
    };
    let cloud = if kind == "sunny" {
        ""
    } else {
        "<path class=\"cloud\" d=\"M6 19h11a4 4 0 0 0 .6-7.95A6 6 0 0 0 6.2 10.4 4.5 4.5 0 0 0 6 19z\"/>"
    };
    let bolt = if kind == "stormy" {
        "<path class=\"bolt\" d=\"M12 16l-2 4h2l-1 4 4-6h-2l1.5-2z\"/>"
    } else {
        ""
    };
    format!(
        "<span class=\"weather {kind}\" title=\"{title}\" aria-label=\"{title}\"><svg viewBox=\"0 0 24 24\" aria-hidden=\"true\">{sun}{cloud}{bolt}</svg></span>"
    )
}

pub(super) fn format_time(value: Option<DateTime<Utc>>) -> String {
    match value {
        Some(time) => format!(
            "<span title=\"{}\">{}</span>",
            escape_html(&time.to_rfc3339()),
            escape_html(&time.format("%Y-%m-%d %H:%M UTC").to_string())
        ),
        None => "<span class=\"muted\">-</span>".to_owned(),
    }
}

pub(super) fn format_ago(time: DateTime<Utc>) -> String {
    let seconds = (Utc::now() - time).num_seconds().max(0);
    if seconds < 60 {
        "just now".to_owned()
    } else if seconds < 3600 {
        format!("{} min ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("{} hr ago", seconds / 3600)
    } else {
        format!("{} days ago", seconds / 86_400)
    }
}

pub(super) fn format_duration(duration_ms: Option<u64>) -> String {
    match duration_ms {
        Some(ms) if ms < 1000 => format!("{ms} ms"),
        Some(ms) if ms < 60_000 => format!("{:.2} s", ms as f64 / 1000.0),
        Some(ms) => format!("{} min {} s", ms / 60_000, (ms % 60_000) / 1000),
        None => "-".to_owned(),
    }
}

pub(super) fn check_same_origin(headers: &HeaderMap) -> Result<(), UiError> {
    if origin_ok(headers) {
        Ok(())
    } else {
        Err(UiError::new(
            StatusCode::FORBIDDEN,
            "Form posts must come from this Rustkins server.",
        ))
    }
}

pub(super) fn breadcrumbs(parts: &[(&str, Option<&str>)]) -> String {
    let mut items = String::from("<a href=\"/\">Rustkins</a>");
    for (label, href) in parts {
        items.push_str("<span class=\"sep\">›</span>");
        match href {
            Some(url) => items.push_str(&format!(
                "<a href=\"{}\">{}</a>",
                escape_html(url),
                escape_html(label)
            )),
            None => items.push_str(&format!(
                "<span class=\"current\">{}</span>",
                escape_html(label)
            )),
        }
    }
    format!(
        "<div class=\"breadcrumbs\"><div class=\"shell\"><nav aria-label=\"Breadcrumb\">{items}</nav></div></div>"
    )
}

fn user_bar(identity: Option<&Identity>) -> String {
    let Some(identity) = identity else {
        return String::new();
    };
    if !identity.authenticated {
        return String::new();
    }
    format!(
        "<span class=\"user\">Signed in as <strong>{}</strong> ({})</span>\
         <form class=\"inline\" method=\"post\" action=\"/logout\"><button class=\"link-button\" type=\"submit\">Log out</button></form>",
        escape_html(&identity.name),
        identity.role
    )
}

fn recent_builds(
    state: &AppState,
    job_filter: Option<&str>,
    limit: usize,
) -> Vec<(String, BuildRecord)> {
    let names: Vec<String> = match job_filter {
        Some(name) => vec![name.to_owned()],
        None => state
            .controller
            .list_jobs()
            .into_iter()
            .map(|job| job.name)
            .collect(),
    };
    let mut items = Vec::new();
    for name in names {
        if let Ok(builds) = state.controller.list_builds(&name) {
            for build in builds {
                items.push((name.clone(), build));
            }
        }
    }
    items.sort_by_key(|item| std::cmp::Reverse(item.1.queued_at));
    items.truncate(limit);
    items
}

pub(super) fn sidebar_for(identity: &Identity, state: &AppState, job_filter: Option<&str>) -> String {
    let new_item = if identity.role.can_write() {
        "<li><a href=\"/newJob\">New Item</a></li>".to_owned()
    } else {
        "<li><span class=\"disabled\">New Item</span></li>".to_owned()
    };
    let builds = recent_builds(state, job_filter, 12);
    let history = if builds.is_empty() {
        "<p class=\"muted small\">No builds yet.</p>".to_owned()
    } else {
        let mut out = String::new();
        for (job, build) in builds {
            let job_url = url_segment(&job);
            let label = format!("#{} {}", build.number, job);
            out.push_str(&format!(
                "<li>{} <a href=\"/jobs/{job_url}/builds/{}\">{}</a><span class=\"when\" title=\"{}\">{}</span></li>",
                status_ball(Some(build.status)),
                build.number,
                escape_html(&label),
                escape_html(&build.queued_at.to_rfc3339()),
                escape_html(&format_ago(build.queued_at)),
            ));
        }
        format!("<ul class=\"build-history\">{out}</ul>")
    };
    format!(
        "<div class=\"side-panel\"><h3>Navigate</h3><ul class=\"nav-links\">{new_item}\
         <li><a href=\"/manage\">Manage Rustkins</a></li>\
         <li><a href=\"/\">My Views</a></li>\
         <li><a href=\"/queue\">Build Queue</a></li></ul></div>\
         <div class=\"side-panel\"><h3>Build History</h3><div class=\"panel-body\">{history}</div></div>"
    )
}

pub(super) fn render_step_items(steps: &[crate::Step]) -> String {
    let mut items = String::new();
    for step in steps {
        let mut notes = String::new();
        if let Some(secs) = step.timeout_secs {
            notes.push_str(&format!(" timeout {secs}s"));
        }
        if step.retries > 0 {
            notes.push_str(&format!(" retries {}", step.retries));
        }
        if let Some(condition) = &step.when {
            notes.push_str(&format!(" when {condition}"));
        }
        items.push_str(&format!(
            "<li><code>{}</code><span class=\"muted\">{}</span></li>",
            escape_html(&step.label()),
            escape_html(&notes)
        ));
    }
    items
}
