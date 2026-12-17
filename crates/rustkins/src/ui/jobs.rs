use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Extension;

use crate::AppState;

use super::*;

pub(super) async fn job_page(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    Path(name): Path<String>,
) -> UiResult {
    let can_write = identity.role.can_write();
    let job = state.controller.get_job(&name)?;
    let builds = state.controller.list_builds(&name)?;
    let url = url_segment(&job.name);
    let name_html = escape_html(&job.name);
    let latest_status = builds.last().map(|build| build.status);
    let description = job
        .description
        .as_deref()
        .map(|text| format!("<p class=\"page-subtitle\">{}</p>", escape_html(text)))
        .unwrap_or_default();

    let mut stages = String::new();
    for stage in &job.pipeline.stages {
        stages.push_str(&format!(
            "<div class=\"pipeline-stage\"><h3>{}</h3>",
            escape_html(&stage.name)
        ));
        if stage.parallel.is_empty() {
            stages.push_str(&format!(
                "<ul class=\"steps\">{}</ul>",
                render_step_items(&stage.steps)
            ));
        } else {
            stages.push_str("<p class=\"muted small\">Parallel stages</p><ul>");
            for child in &stage.parallel {
                stages.push_str(&format!(
                    "<li><h4>{}</h4><ul class=\"steps\">{}</ul></li>",
                    escape_html(&child.name),
                    render_step_items(&child.steps)
                ));
            }
            stages.push_str("</ul>");
        }
        stages.push_str("</div>");
    }

    let mut build_rows = String::new();
    for build in builds.iter().rev() {
        let number = build.number;
        let error = build
            .error
            .as_deref()
            .map(|text| format!("<div class=\"muted small\">{}</div>", escape_html(text)))
            .unwrap_or_default();
        let stop = if build.status.is_active() && can_write {
            format!(
                "<form class=\"inline\" method=\"post\" action=\"/ui/jobs/{url}/builds/{number}/stop\"><button class=\"btn\" type=\"submit\">Stop</button></form> "
            )
        } else {
            String::new()
        };
        build_rows.push_str(&format!(
            "<tr>\
             <td>{} <a href=\"/jobs/{url}/builds/{number}\"><strong>#{number}</strong></a></td>\
             <td>{} {error}</td>\
             <td>{}</td>\
             <td class=\"num\">{}</td>\
             <td class=\"actions-cell\">{stop}<a href=\"/jobs/{url}/builds/{number}/log\">Log</a></td>\
             </tr>",
            status_ball(Some(build.status)),
            status_badge(build.status),
            format_time(Some(build.queued_at)),
            format_duration(build.duration_ms),
        ));
    }
    let builds_section = if builds.is_empty() {
        "<div class=\"empty-state\"><p>No builds yet.</p></div>".to_owned()
    } else {
        format!(
            "<table><thead><tr><th>Build</th><th>Status</th><th>Queued</th><th class=\"num\">Duration</th><th></th></tr></thead><tbody>{build_rows}</tbody></table>"
        )
    };

    let mut parameter_fields = String::new();
    if !job.parameters.is_empty() {
        parameter_fields.push_str("<div class=\"params\">\n");
        for parameter in &job.parameters {
            let param_name = escape_html(&parameter.name);
            let required_mark = if parameter.required { " *" } else { "" };
            let value = parameter
                .default
                .as_deref()
                .map(|value| format!(" value=\"{}\"", escape_html(value)))
                .unwrap_or_default();
            let required = if parameter.required { " required" } else { "" };
            let hint = parameter
                .description
                .as_deref()
                .map(|text| format!(" <span class=\"muted small\">{}</span>", escape_html(text)))
                .unwrap_or_default();
            parameter_fields.push_str(&format!(
                "<div class=\"field\"><label for=\"param-{param_name}\"><code>{param_name}</code>{required_mark}{hint}</label>\
                 <input id=\"param-{param_name}\" name=\"{param_name}\" type=\"text\"{value}{required}></div>\n"
            ));
        }
        parameter_fields.push_str("</div>\n");
    }
    let limit_note = job
        .max_concurrent
        .map(|limit| {
            format!(
                "<p class=\"muted small\">At most {limit} build(s) run at the same time.</p>\n"
            )
        })
        .unwrap_or_default();

    let actions = if can_write {
        let build_form = if job.parameters.is_empty() {
            format!(
                "<form class=\"inline\" method=\"post\" action=\"/ui/jobs/{url}/builds\"><button class=\"btn primary\" type=\"submit\">Build now</button></form>"
            )
        } else {
            format!(
                "<form method=\"post\" action=\"/ui/jobs/{url}/builds\" class=\"build-params\">{parameter_fields}<button class=\"btn primary\" type=\"submit\">Build now</button></form>"
            )
        };
        format!(
            "<div class=\"actions\">{build_form}\
             <a class=\"btn\" href=\"/jobs/{url}/configure\">Configure</a>\
             <a class=\"btn\" href=\"/api/jobs/{url}\">Job JSON</a>\
             <form class=\"inline\" method=\"post\" action=\"/ui/jobs/{url}/delete\" onsubmit=\"return confirm('Delete this job and all of its history?')\"><button class=\"btn danger\" type=\"submit\">Delete job</button></form>\
             </div>"
        )
    } else {
        format!(
            "<div class=\"actions\"><a class=\"btn\" href=\"/api/jobs/{url}\">Job JSON</a>\
             <span class=\"muted\">Read-only access.</span></div>"
        )
    };

    let configure_tab = if can_write {
        format!("<a href=\"/jobs/{url}/configure\">Configure</a>")
    } else {
        String::new()
    };
    let tabs = format!(
        "<nav class=\"tabs\" aria-label=\"Job tabs\"><a class=\"active\" href=\"/jobs/{url}\">Overview</a>{configure_tab}<a href=\"/api/jobs/{url}\">Job JSON</a></nav>"
    );

    let body = format!(
        "<div class=\"page-head\"><div><h1>{} Job: {name_html}</h1>{description}{limit_note}</div>\
         <div class=\"page-actions\"><a class=\"btn\" href=\"/\">&larr; All jobs</a></div></div>\
         {tabs}{actions}\
         <section class=\"panel\"><div class=\"panel-head\"><h2>Builds</h2><span class=\"muted small\">{} build(s)</span></div>{builds_section}</section>\
         <section class=\"panel\"><div class=\"panel-head\"><h2>Pipeline</h2><span class=\"muted small\">{} stage(s)</span></div>\
         <div class=\"panel-body pipeline-view\">{stages}</div></section>",
        status_ball(latest_status),
        builds.len(),
        job.pipeline.stages.len(),
    );
    let sidebar = sidebar_for(&identity, &state, Some(&job.name));
    let job_href = format!("/jobs/{url}");
    let job_crumb = breadcrumbs(&[
        ("All", Some("/")),
        (job.name.as_str(), Some(job_href.as_str())),
    ]);
    Ok(render_shell(
        StatusCode::OK,
        &format!("Job {name_html}"),
        None,
        Some(&identity),
        &job_crumb,
        &sidebar,
        &body,
    ))
}

pub(super) async fn configure_page(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    path: Result<Path<String>, PathRejection>,
) -> UiResult {
    if !identity.role.can_write() {
        return Err(UiError::new(StatusCode::FORBIDDEN, "write role required"));
    }
    let Path(name) =
        path.map_err(|rejection| UiError::new(StatusCode::BAD_REQUEST, rejection.body_text()))?;
    let job = state.controller.get_job(&name)?;
    let yaml = job.pipeline.to_yaml_string()?;
    let url = url_segment(&job.name);
    let name_html = escape_html(&job.name);
    let description = escape_html(job.description.as_deref().unwrap_or(""));
    let max_concurrent = job
        .max_concurrent
        .map(|value| value.to_string())
        .unwrap_or_default();
    let body = format!(
        "<div class=\"page-head\"><div><h1>Configure {name_html}</h1>\
         <p class=\"page-subtitle\">Change the description, concurrency limit or pipeline YAML.</p></div></div>\
         <section class=\"panel\"><div class=\"panel-head\"><h2>General</h2></div>\
         <div class=\"panel-body\"><form method=\"post\" action=\"/ui/jobs/{url}/configure\" class=\"form-grid\">\
         <div class=\"field\"><label for=\"job-name\">Name</label>\
         <input id=\"job-name\" type=\"text\" value=\"{name_html}\" readonly></div>\
         <div class=\"field\"><label for=\"description\">Description (optional)</label>\
         <input id=\"description\" name=\"description\" type=\"text\" maxlength=\"1024\" value=\"{description}\"></div>\
         <div class=\"field\"><label for=\"max-concurrent\">Maximum concurrent builds (optional)</label>\
         <input id=\"max-concurrent\" name=\"max_concurrent\" type=\"number\" min=\"1\" step=\"1\" value=\"{max_concurrent}\" placeholder=\"unlimited\">\
         <p class=\"help\">Leave blank for no per-job limit.</p></div>\
         <div class=\"field\"><label for=\"pipeline\">Pipeline YAML</label>\
         <textarea id=\"pipeline\" name=\"pipeline\" required>{yaml_escaped}</textarea>\
         <p class=\"help\">Build parameters are preserved when you save this form.</p></div>\
         <div class=\"field-row\"><button class=\"btn primary\" type=\"submit\">Save</button>\
         <a class=\"btn\" href=\"/jobs/{url}\">Cancel</a></div>\
         </form></div></section>",
        yaml_escaped = escape_html(&yaml),
    );
    let sidebar = sidebar_for(&identity, &state, Some(&job.name));
    let job_href = format!("/jobs/{url}");
    let configure_crumb = breadcrumbs(&[
        ("All", Some("/")),
        (job.name.as_str(), Some(job_href.as_str())),
        ("Configure", None),
    ]);
    Ok(render_shell(
        StatusCode::OK,
        &format!("Configure {name_html}"),
        None,
        Some(&identity),
        &configure_crumb,
        &sidebar,
        &body,
    ))
}
