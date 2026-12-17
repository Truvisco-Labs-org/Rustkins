use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Extension;

use crate::AppState;

use super::*;

pub(super) async fn build_page(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    path: Result<Path<(String, u64)>, PathRejection>,
) -> UiResult {
    let can_write = identity.role.can_write();
    let Path((name, number)) =
        path.map_err(|rejection| UiError::new(StatusCode::BAD_REQUEST, rejection.body_text()))?;
    let build = state.controller.get_build(&name, number)?;
    let url = url_segment(&name);
    let name_html = escape_html(&name);
    let active = build.status.is_active();
    let error = build
        .error
        .as_deref()
        .map(|text| format!("<p class=\"error\">{}</p>", escape_html(text)))
        .unwrap_or_default();
    let stop = if active && can_write {
        format!(
            "<form class=\"inline\" method=\"post\" action=\"/ui/jobs/{url}/builds/{number}/stop\"><button class=\"btn danger\" type=\"submit\">Stop build</button></form>"
        )
    } else {
        String::new()
    };
    let refreshing = if active {
        "<p class=\"notice\">This build is still active. This page refreshes every 2 seconds.</p>"
    } else {
        ""
    };
    let branch = build
        .branch
        .as_deref()
        .map(|value| {
            format!(
                "<dt>Branch</dt><dd><code>{}</code></dd>",
                escape_html(value)
            )
        })
        .unwrap_or_default();
    let commit = build
        .commit
        .as_deref()
        .map(|value| {
            format!(
                "<dt>Commit</dt><dd><code>{}</code></dd>",
                escape_html(value)
            )
        })
        .unwrap_or_default();
    let cause = build
        .caused_by
        .as_deref()
        .map(|value| format!("<dt>Triggered by</dt><dd>{}</dd>", escape_html(value)))
        .unwrap_or_default();
    let parameters: String = build
        .parameters
        .iter()
        .map(|(key, value)| {
            format!(
                "<dt>Parameter <code>{}</code></dt><dd><code>{}</code></dd>",
                escape_html(key),
                escape_html(value)
            )
        })
        .collect();
    let artifacts = state
        .controller
        .list_artifacts(&name, number)
        .unwrap_or_default();
    let artifacts_section = if artifacts.is_empty() {
        String::new()
    } else {
        let items: String = artifacts
            .iter()
            .map(|artifact| {
                format!(
                    "<li><a href=\"/api/jobs/{url}/builds/{number}/artifacts/{}\">{}</a> <span class=\"muted small\">({} bytes)</span></li>",
                    encode_artifact_path(&artifact.path),
                    escape_html(&artifact.path),
                    artifact.size
                )
            })
            .collect();
        format!(
            "<section class=\"panel\"><div class=\"panel-head\"><h2>Artifacts</h2></div>\
             <div class=\"panel-body\"><ul class=\"artifact-list\">{items}</ul></div></section>"
        )
    };
    let body = format!(
        "<div class=\"page-head\"><div><h1>{} Build #{number}</h1>\
         <p class=\"page-subtitle\">{name_html}</p></div>\
         <div class=\"page-actions\"><a class=\"btn\" href=\"/jobs/{url}\">&larr; Job {name_html}</a></div></div>\
         {refreshing}\
         <section class=\"panel\"><div class=\"panel-head\"><h2>Build #{number}</h2>{}</div>\
         <div class=\"panel-body\"><p class=\"status-line\">Status: {}</p>{error}\
         <dl class=\"meta\">\
         <dt>Queued</dt><dd>{}</dd>\
         <dt>Started</dt><dd>{}</dd>\
         <dt>Finished</dt><dd>{}</dd>\
         <dt>Duration</dt><dd>{}</dd>\
         {branch}{commit}{cause}{parameters}\
         </dl>\
         <div class=\"actions\">\
         <a class=\"btn primary\" href=\"/jobs/{url}/builds/{number}/log\">View console log</a>\
         <a class=\"btn\" href=\"/api/jobs/{url}/builds/{number}\">Build JSON</a>\
         <a class=\"btn\" href=\"/api/jobs/{url}/builds/{number}/log\">Raw log</a>\
         {stop}</div></div></section>{artifacts_section}",
        status_ball(Some(build.status)),
        status_badge(build.status),
        status_badge(build.status),
        format_time(Some(build.queued_at)),
        format_time(build.started_at),
        format_time(build.finished_at),
        format_duration(build.duration_ms),
    );
    let sidebar = sidebar_for(&identity, &state, Some(&name));
    let job_href = format!("/jobs/{url}");
    let build_label = format!("#{number}");
    let build_crumb = breadcrumbs(&[
        ("All", Some("/")),
        (name.as_str(), Some(job_href.as_str())),
        (build_label.as_str(), None),
    ]);
    Ok(render_shell(
        StatusCode::OK,
        &format!("Job {name_html} build #{number}"),
        active.then_some(2),
        Some(&identity),
        &build_crumb,
        &sidebar,
        &body,
    ))
}

pub(super) async fn log_page(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    path: Result<Path<(String, u64)>, PathRejection>,
) -> UiResult {
    let can_write = identity.role.can_write();
    let Path((name, number)) =
        path.map_err(|rejection| UiError::new(StatusCode::BAD_REQUEST, rejection.body_text()))?;
    let build = state.controller.get_build(&name, number)?;
    let log = state.controller.read_log(&name, number)?;
    let url = url_segment(&name);
    let name_html = escape_html(&name);
    let active = build.status.is_active();
    let refreshing = if active {
        "<p class=\"notice\">This build is still active. This page refreshes every 2 seconds.</p>"
    } else {
        ""
    };
    let stop = if active && can_write {
        format!(
            "<form class=\"inline\" method=\"post\" action=\"/ui/jobs/{url}/builds/{number}/stop\"><button class=\"btn danger\" type=\"submit\">Stop build</button></form>"
        )
    } else {
        String::new()
    };
    let empty = if log.is_empty() {
        "<p class=\"muted\">No output yet.</p>"
    } else {
        ""
    };
    let body = format!(
        "<div class=\"page-head\"><div><h1>{} Console Output</h1>\
         <p class=\"page-subtitle\">{name_html} #{number} {}</p></div>\
         <div class=\"page-actions\"><a class=\"btn\" href=\"/jobs/{url}/builds/{number}\">&larr; Build #{number}</a></div></div>\
         {refreshing}\
         <section class=\"panel\"><div class=\"panel-head\"><h2>Console log &mdash; {name_html} #{number}</h2></div>\
         <div class=\"panel-body\"><div class=\"console-toolbar\">\
         <a class=\"btn\" href=\"/api/jobs/{url}/builds/{number}/log\">Raw log</a>{stop}</div>\
         {empty}<pre class=\"log\">{}</pre></div></section>",
        status_ball(Some(build.status)),
        status_badge(build.status),
        escape_html(&log),
    );
    let sidebar = sidebar_for(&identity, &state, Some(&name));
    let job_href = format!("/jobs/{url}");
    let build_href = format!("/jobs/{url}/builds/{number}");
    let build_label = format!("#{number}");
    let log_crumb = breadcrumbs(&[
        ("All", Some("/")),
        (name.as_str(), Some(job_href.as_str())),
        (build_label.as_str(), Some(build_href.as_str())),
        ("Console Output", None),
    ]);
    Ok(render_shell(
        StatusCode::OK,
        &format!("Log for {name_html} #{number}"),
        active.then_some(2),
        Some(&identity),
        &log_crumb,
        &sidebar,
        &body,
    ))
}
