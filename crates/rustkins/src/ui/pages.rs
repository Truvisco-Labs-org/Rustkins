use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::Extension;
use serde::Deserialize;

use crate::{AppState, BuildStatus};

use super::*;

#[derive(Debug, Default, Deserialize)]
pub(super) struct HomeQuery {
    #[serde(default)]
    q: Option<String>,
}

pub(super) async fn home(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    query: Result<Query<HomeQuery>, QueryRejection>,
) -> UiResult {
    let can_write = identity.role.can_write();
    let search = query
        .ok()
        .and_then(|Query(query)| query.q)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let all_jobs = state.controller.list_jobs();
    let needle = search.to_ascii_lowercase();
    let jobs: Vec<_> = all_jobs
        .iter()
        .filter(|job| {
            needle.is_empty()
                || job.name.to_ascii_lowercase().contains(&needle)
                || job
                    .description
                    .as_deref()
                    .is_some_and(|text| text.to_ascii_lowercase().contains(&needle))
        })
        .collect();

    let mut job_rows = String::new();
    for job in &jobs {
        let builds = state.controller.list_builds(&job.name).unwrap_or_default();
        let latest = builds.last();
        let last_success = builds
            .iter()
            .rev()
            .find(|build| build.status == BuildStatus::Success);
        let last_failure = builds
            .iter()
            .rev()
            .find(|build| build.status == BuildStatus::Failed);
        let name = escape_html(&job.name);
        let url = url_segment(&job.name);
        let description = job
            .description
            .as_deref()
            .map(|text| format!("<div class=\"job-desc\">{}</div>", escape_html(text)))
            .unwrap_or_default();
        let action = if !can_write {
            String::new()
        } else if job.required_parameters > 0 {
            format!("<a href=\"/jobs/{url}\">Set parameters</a>")
        } else {
            format!(
                "<form class=\"inline\" method=\"post\" action=\"/ui/jobs/{url}/builds\"><button class=\"btn primary\" type=\"submit\">Build</button></form>"
            )
        };
        job_rows.push_str(&format!(
            "<tr>\
             <td class=\"icon-col\">{}</td>\
             <td class=\"icon-col\">{}</td>\
             <td><a class=\"job-link\" href=\"/jobs/{url}\"><strong>{name}</strong></a>{description}<div class=\"job-meta\">{} stages &middot; {} steps</div></td>\
             <td>{}</td>\
             <td>{}</td>\
             <td class=\"num\">{}</td>\
             <td class=\"actions-cell\">{action}</td>\
             </tr>",
            status_ball(latest.map(|build| build.status)),
            weather_icon(&builds),
            job.stages,
            job.steps,
            format_time(last_success.and_then(|build| build.finished_at)),
            format_time(last_failure.and_then(|build| build.finished_at)),
            format_duration(latest.and_then(|build| build.duration_ms)),
        ));
    }

    let jobs_section = if all_jobs.is_empty() {
        "<div class=\"empty-state\"><p>No jobs yet. Create one below, or open <a href=\"/newJob\">New Item</a>.</p></div>".to_owned()
    } else if jobs.is_empty() {
        format!(
            "<div class=\"empty-state\"><p>No jobs match <strong>{}</strong>. <a href=\"/\">Clear search</a>.</p></div>",
            escape_html(&search)
        )
    } else {
        format!(
            "<table class=\"job-table\"><thead><tr>\
             <th class=\"icon-col\" title=\"Latest build status\">S</th>\
             <th class=\"icon-col\" title=\"Build weather\">W</th>\
             <th>Job</th><th>Last Success</th><th>Last Failure</th><th class=\"num\">Last Duration</th><th></th>\
             </tr></thead><tbody>{job_rows}</tbody></table>"
        )
    };

    let heading_subtitle = if search.is_empty() {
        format!(
            "{} job{} on this controller",
            all_jobs.len(),
            if all_jobs.len() == 1 { "" } else { "s" }
        )
    } else {
        format!("{} match(es) for \"{}\"", jobs.len(), escape_html(&search))
    };

    let create_section = if can_write {
        "<section class=\"panel\" id=\"create-job\">\
         <div class=\"panel-head\"><h2>Create a job</h2><span class=\"muted small\">Quick create from pipeline YAML</span></div>\
         <div class=\"panel-body\">\
         <form method=\"post\" action=\"/ui/jobs\" class=\"form-grid\">\
         <div class=\"field\"><label for=\"job-name\">Name</label>\
         <input id=\"job-name\" name=\"name\" type=\"text\" required maxlength=\"128\" placeholder=\"demo\"></div>\
         <div class=\"field\"><label for=\"job-description\">Description (optional)</label>\
         <input id=\"job-description\" name=\"description\" type=\"text\" maxlength=\"1024\"></div>\
         <div class=\"field\"><label for=\"job-pipeline\">Pipeline YAML</label>\
         <textarea id=\"job-pipeline\" name=\"pipeline\" required placeholder=\"stages:&#10;  - name: Build&#10;    steps:&#10;      - sh: echo hello\"></textarea></div>\
         <div class=\"field-row\"><button class=\"btn primary\" type=\"submit\">Create job</button>\
         <a href=\"/newJob\">Open the New Item page</a></div>\
         </form></div></section>"
            .to_owned()
    } else {
        "<section class=\"panel\"><div class=\"panel-head\"><h2>Create a job</h2></div>\
         <div class=\"panel-body\"><p class=\"muted\">Read-only access. Sign in with a write token to change jobs.</p></div></section>"
            .to_owned()
    };

    let body = format!(
        "<div class=\"page-head\"><div><h1>Dashboard</h1><p class=\"page-subtitle\">{heading_subtitle}</p></div>\
         <div class=\"page-actions\">{}</div></div>\
         <section class=\"panel\"><div class=\"panel-head\"><h2>Jobs</h2></div>{jobs_section}</section>\
         {create_section}\
         <section class=\"panel\"><div class=\"panel-head\"><h2>HTTP API</h2><span class=\"muted small\">JSON endpoints for automation</span></div>\
         <div class=\"panel-body\"><ul class=\"api-list\">\
         <li><code>GET /healthz</code> &mdash; liveness check</li>\
         <li><code>GET /api/version</code> &mdash; name and version</li>\
         <li><code>GET /api/jobs</code> &mdash; list jobs</li>\
         <li><code>POST /api/jobs</code> &mdash; create a job from JSON</li>\
         <li><code>POST /api/jobs/yaml?name=&lt;name&gt;</code> &mdash; create a job from YAML</li>\
         <li><code>POST /api/jobs/{{name}}/builds</code> &mdash; queue a build</li>\
         <li><code>POST /api/jobs/{{name}}/builds/{{number}}/stop</code> &mdash; cancel a build</li>\
         <li><code>GET /api/jobs/{{name}}/builds/{{number}}/log</code> &mdash; read a console log</li>\
         </ul></div></section>",
        if can_write {
            "<a class=\"btn primary\" href=\"/newJob\">New Item</a>"
        } else {
            ""
        },
    );
    let sidebar = sidebar_for(&identity, &state, None);
    Ok(render_shell(
        StatusCode::OK,
        "Dashboard",
        None,
        Some(&identity),
        &breadcrumbs(&[("Dashboard", None)]),
        &sidebar,
        &body,
    ))
}

pub(super) async fn new_job_page(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
) -> UiResult {
    let can_write = identity.role.can_write();
    let body = if can_write {
        "<div class=\"page-head\"><div><h1>New Item</h1>\
         <p class=\"page-subtitle\">Enter a name and choose a job type.</p></div></div>\
         <section class=\"panel\"><div class=\"panel-head\"><h2>Create a job</h2></div>\
         <div class=\"panel-body\"><form method=\"post\" action=\"/ui/jobs\" class=\"form-grid\">\
         <div class=\"field\"><label for=\"name\">Enter an item name</label>\
         <input id=\"name\" name=\"name\" type=\"text\" required maxlength=\"128\" placeholder=\"demo\" autofocus></div>\
         <ul class=\"item-types\">\
         <li><label class=\"item-card\"><input type=\"radio\" name=\"item_type\" value=\"pipeline\" checked>\
         <span><strong>Pipeline</strong><span class=\"muted\">Define ordered stages and shell or Git steps in pipeline YAML.</span></span></label></li>\
         </ul>\
         <div class=\"field\"><label for=\"description\">Description (optional)</label>\
         <input id=\"description\" name=\"description\" type=\"text\" maxlength=\"1024\"></div>\
         <div class=\"field\"><label for=\"pipeline\">Pipeline YAML</label>\
         <textarea id=\"pipeline\" name=\"pipeline\" required placeholder=\"stages:&#10;  - name: Build&#10;    steps:&#10;      - sh: echo hello\"></textarea>\
         <p class=\"help\">Jobs use declarative pipeline YAML. You can edit this later on the Configure page.</p></div>\
         <div class=\"field-row\"><button class=\"btn primary\" type=\"submit\">OK</button>\
         <a class=\"btn\" href=\"/\">Cancel</a></div>\
         </form></div></section>"
            .to_owned()
    } else {
        "<div class=\"page-head\"><div><h1>New Item</h1></div></div>\
         <section class=\"panel\"><div class=\"panel-head\"><h2>Create a job</h2></div>\
         <div class=\"panel-body\"><p class=\"muted\">Read-only access. Sign in with a write token to change jobs.</p></div></section>"
            .to_owned()
    };
    let sidebar = sidebar_for(&identity, &state, None);
    Ok(render_shell(
        StatusCode::OK,
        "New Item",
        None,
        Some(&identity),
        &breadcrumbs(&[("New Item", None)]),
        &sidebar,
        &body,
    ))
}

pub(super) async fn manage_page(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
) -> UiResult {
    let jobs = state.controller.list_jobs();
    let queue = state.controller.queue_state();
    let google_enabled = state.auth.google_enabled();
    let token_enabled = state.auth.token_login_enabled();
    let auth_summary = if !state.auth.enabled() {
        "Authentication is off (no API tokens and no Google OAuth configured).".to_owned()
    } else if google_enabled {
        format!(
            "Google sign-in: enabled. Only an approved Google account is allowed. API tokens: {}.",
            if token_enabled { "enabled" } else { "none" }
        )
    } else {
        "API token authentication: enabled.".to_owned()
    };
    let body = format!(
        "<div class=\"page-head\"><div><h1>Manage Rustkins</h1>\
         <p class=\"page-subtitle\">System status and administration links for this Rustkins controller.</p></div></div>\
         <section class=\"panel\"><div class=\"panel-head\"><h2>System Information</h2></div>\
         <div class=\"panel-body\"><dl class=\"meta\">\
         <dt>Version</dt><dd>Rustkins {version}</dd>\
         <dt>Jobs</dt><dd>{jobs}</dd>\
         <dt>Executors</dt><dd>{busy} busy, {idle} idle, {total} total</dd>\
         <dt>Queue</dt><dd>{running} running, {queued} queued</dd>\
         <dt>Authentication</dt><dd>{auth_summary}</dd>\
         </dl></div></section>\
         <section class=\"panel\"><div class=\"panel-head\"><h2>Administration</h2></div>\
         <div class=\"panel-body\"><ul class=\"api-list\">\
         <li><a href=\"/healthz\">Health check</a> (<code>GET /healthz</code>)</li>\
         <li><a href=\"/metrics\">Metrics</a> (<code>GET /metrics</code>, Prometheus text)</li>\
         <li><a href=\"/queue\">Build Queue</a> (queue and executor status)</li>\
         <li><a href=\"/api/queue\">Build queue JSON</a> (<code>GET /api/queue</code>)</li>\
         <li><a href=\"/api/jobs\">Jobs JSON</a> (<code>GET /api/jobs</code>)</li>\
         </ul></div></section>",
        version = env!("CARGO_PKG_VERSION"),
        jobs = jobs.len(),
        busy = queue.executors.busy,
        idle = queue.executors.idle,
        total = queue.executors.total,
        running = queue.running.len(),
        queued = queue.queued.len(),
    );
    let sidebar = sidebar_for(&identity, &state, None);
    Ok(render_shell(
        StatusCode::OK,
        "Manage Rustkins",
        None,
        Some(&identity),
        &breadcrumbs(&[("Manage Rustkins", None)]),
        &sidebar,
        &body,
    ))
}

pub(super) async fn queue_page(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
) -> UiResult {
    let queue = state.controller.queue_state();
    let can_write = identity.role.can_write();

    let mut queued_rows = String::new();
    for build in &queue.queued {
        let url = url_segment(&build.job);
        let cancel = if can_write {
            format!(
                "<form class=\"inline\" method=\"post\" action=\"/ui/jobs/{url}/builds/{}/stop\"><button class=\"btn\" type=\"submit\">Cancel</button></form>",
                build.number
            )
        } else {
            String::new()
        };
        queued_rows.push_str(&format!(
            "<tr><td class=\"icon-col\">{}</td>\
             <td><a href=\"/jobs/{url}\"><strong>{}</strong></a></td>\
             <td><a href=\"/jobs/{url}/builds/{}\">#{}</a></td>\
             <td>{}</td>\
             <td class=\"actions-cell\">{cancel}</td></tr>",
            status_ball(Some(build.status)),
            escape_html(&build.job),
            build.number,
            build.number,
            format_time(Some(build.queued_at)),
        ));
    }
    let queued_section = if queue.queued.is_empty() {
        "<div class=\"empty-state\"><p>No builds in the queue.</p></div>".to_owned()
    } else {
        format!(
            "<table><thead><tr><th class=\"icon-col\">S</th><th>Job</th><th>Build</th><th>Queued</th><th></th></tr></thead><tbody>{queued_rows}</tbody></table>"
        )
    };

    let mut running_rows = String::new();
    for build in &queue.running {
        let url = url_segment(&build.job);
        let elapsed = build.started_at.map(|started| {
            (chrono::Utc::now() - started).num_milliseconds().max(0) as u64
        });
        let stop = if can_write {
            format!(
                "<form class=\"inline\" method=\"post\" action=\"/ui/jobs/{url}/builds/{}/stop\"><button class=\"btn\" type=\"submit\">Stop</button></form>",
                build.number
            )
        } else {
            String::new()
        };
        running_rows.push_str(&format!(
            "<tr><td class=\"icon-col\">{}</td>\
             <td><a href=\"/jobs/{url}\"><strong>{}</strong></a></td>\
             <td><a href=\"/jobs/{url}/builds/{}\">#{}</a></td>\
             <td>{}</td>\
             <td>{}</td>\
             <td class=\"num\">{}</td>\
             <td class=\"actions-cell\"><a href=\"/jobs/{url}/builds/{}/log\">Log</a> {stop}</td></tr>",
            status_ball(Some(build.status)),
            escape_html(&build.job),
            build.number,
            build.number,
            status_badge(build.status),
            format_time(Some(build.started_at.unwrap_or(build.queued_at))),
            format_duration(elapsed),
            build.number,
        ));
    }
    let running_section = if queue.running.is_empty() {
        "<div class=\"empty-state\"><p>No builds are running.</p></div>".to_owned()
    } else {
        format!(
            "<table><thead><tr><th class=\"icon-col\">S</th><th>Job</th><th>Build</th><th>Status</th><th>Started</th><th class=\"num\">Duration</th><th></th></tr></thead><tbody>{running_rows}</tbody></table>"
        )
    };

    let queued_count = queue.queued.len();
    let running_count = queue.running.len();
    let body = format!(
        "<div class=\"page-head\"><div><h1>Build Queue</h1>\
         <p class=\"page-subtitle\">Builds waiting for an executor and builds currently running.</p></div></div>\
         <section class=\"panel\"><div class=\"panel-head\"><h2>Build Queue</h2><span class=\"muted small\">{queued_count} waiting</span></div>{queued_section}</section>\
         <section class=\"panel\"><div class=\"panel-head\"><h2>Build Executor Status</h2><span class=\"muted small\">{busy} busy, {idle} idle, {total} total</span></div>\
         <div class=\"panel-body\"><dl class=\"meta\"><dt>Running builds</dt><dd>{running_count}</dd><dt>Queued builds</dt><dd>{queued_count}</dd></dl></div>{running_section}</section>",
        busy = queue.executors.busy,
        idle = queue.executors.idle,
        total = queue.executors.total,
    );
    let sidebar = sidebar_for(&identity, &state, None);
    Ok(render_shell(
        StatusCode::OK,
        "Build Queue",
        None,
        Some(&identity),
        &breadcrumbs(&[("Build Queue", None)]),
        &sidebar,
        &body,
    ))
}
