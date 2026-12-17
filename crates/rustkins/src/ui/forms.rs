use axum::body::Bytes;
use axum::extract::rejection::{FormRejection, PathRejection};
use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, StatusCode};

use crate::{NewJob, Pipeline, TriggerOptions, UpdateJob};

use super::*;

#[derive(Debug, serde::Deserialize)]
pub(super) struct CreateJobForm {
    name: String,
    #[serde(default)]
    description: String,
    pipeline: String,
}

pub(super) async fn create_job_form(
    State(state): State<AppState>,
    headers: HeaderMap,
    form: Result<Form<CreateJobForm>, FormRejection>,
) -> UiResult {
    check_same_origin(&headers)?;
    let Form(form) =
        form.map_err(|rejection| UiError::new(StatusCode::BAD_REQUEST, rejection.body_text()))?;
    let pipeline = Pipeline::from_yaml_str(&form.pipeline)?;
    let description = if form.description.trim().is_empty() {
        None
    } else {
        Some(form.description)
    };
    let job = state.controller.create_job(NewJob {
        name: form.name,
        description,
        pipeline,
        max_concurrent: None,
        parameters: Vec::new(),
    })?;
    Ok(redirect(&format!("/jobs/{}", url_segment(&job.name))))
}

#[derive(Debug, serde::Deserialize)]
pub(super) struct ConfigureJobForm {
    #[serde(default)]
    description: String,
    #[serde(default)]
    max_concurrent: String,
    pipeline: String,
}

pub(super) async fn configure_job_form(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    form: Result<Form<ConfigureJobForm>, FormRejection>,
) -> UiResult {
    check_same_origin(&headers)?;
    let Form(form) =
        form.map_err(|rejection| UiError::new(StatusCode::BAD_REQUEST, rejection.body_text()))?;
    let existing = state.controller.get_job(&name)?;
    let pipeline = Pipeline::from_yaml_str(&form.pipeline)?;
    let description = if form.description.trim().is_empty() {
        None
    } else {
        Some(form.description)
    };
    let max_concurrent = if form.max_concurrent.trim().is_empty() {
        None
    } else {
        let value: usize = form.max_concurrent.trim().parse().map_err(|_| {
            UiError::new(
                StatusCode::BAD_REQUEST,
                "max_concurrent must be a whole number",
            )
        })?;
        if value == 0 {
            return Err(UiError::new(
                StatusCode::BAD_REQUEST,
                "max_concurrent must be at least 1",
            ));
        }
        Some(value)
    };
    let job = state.controller.update_job(
        &name,
        UpdateJob {
            description,
            pipeline,
            max_concurrent,
            parameters: existing.parameters,
        },
    )?;
    Ok(redirect(&format!("/jobs/{}", url_segment(&job.name))))
}

fn parse_form_body(body: &[u8]) -> Result<std::collections::BTreeMap<String, String>, UiError> {
    let text = std::str::from_utf8(body)
        .map_err(|_| UiError::new(StatusCode::BAD_REQUEST, "Form body must be UTF-8."))?;
    let mut values = std::collections::BTreeMap::new();
    for pair in text.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        values.insert(percent_decode_form(key)?, percent_decode_form(value)?);
    }
    Ok(values)
}

fn percent_decode_form(value: &str) -> Result<String, UiError> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' => {
                if index + 2 >= bytes.len() {
                    return Err(UiError::new(
                        StatusCode::BAD_REQUEST,
                        "Invalid percent encoding in form body.",
                    ));
                }
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).map_err(|_| {
                    UiError::new(
                        StatusCode::BAD_REQUEST,
                        "Invalid percent encoding in form body.",
                    )
                })?;
                let byte = u8::from_str_radix(hex, 16).map_err(|_| {
                    UiError::new(
                        StatusCode::BAD_REQUEST,
                        "Invalid percent encoding in form body.",
                    )
                })?;
                out.push(byte);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out)
        .map_err(|_| UiError::new(StatusCode::BAD_REQUEST, "Form body must be UTF-8."))
}

pub(super) async fn trigger_build_form(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> UiResult {
    check_same_origin(&headers)?;
    let parameters = parse_form_body(&body)?;
    let build = state.controller.trigger_build_with_options(
        &name,
        TriggerOptions {
            parameters,
            ..TriggerOptions::default()
        },
    )?;
    Ok(redirect(&format!(
        "/jobs/{}/builds/{}",
        url_segment(&build.job),
        build.number
    )))
}

pub(super) async fn stop_build_form(
    State(state): State<AppState>,
    path: Result<Path<(String, u64)>, PathRejection>,
    headers: HeaderMap,
) -> UiResult {
    check_same_origin(&headers)?;
    let Path((name, number)) =
        path.map_err(|rejection| UiError::new(StatusCode::BAD_REQUEST, rejection.body_text()))?;
    state.controller.cancel_build(&name, number)?;
    Ok(redirect(&format!(
        "/jobs/{}/builds/{number}",
        url_segment(&name)
    )))
}

pub(super) async fn delete_job_form(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> UiResult {
    check_same_origin(&headers)?;
    state.controller.delete_job(&name)?;
    Ok(redirect("/"))
}
