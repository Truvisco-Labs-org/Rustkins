//! HTTP API and server for Rustkins.

mod auth;
mod google;
mod ui;

use std::net::SocketAddr;

use axum::body::Bytes;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

pub use google::{ALLOWED_GOOGLE_EMAIL, GoogleOAuthConfig};
pub use rustkins_core::{
    ArtifactInfo, BuildRecord, BuildStatus, Config, Controller, CreatedToken, CredentialBinding,
    CredentialKind, CredentialMeta, CredentialScan, CredentialStore, CredentialValue,
    DynamicCredentialReference, ExecutorState, GitSpec, Job, JobSummary, Matrix, MatrixAxis,
    NewJob, ParameterDef, Pipeline, PostActions, QueueState, RequiredCredential, Role,
    RustkinsError, SecretStore, Stage, Step, TokenStore,
    TokenSummary, TriggerOptions, UpdateJob, clear_webhook_secret, generate_random_hex,
    scan_job_credentials, set_webhook_secret, validate_env_name, verify_webhook_secret,
};

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) controller: Controller,
    pub(crate) auth: auth::Auth,
}

/// Build the HTTP router for a controller.
pub fn app(controller: Controller) -> Router {
    app_with_google_oauth(controller, None)
}

/// Build the HTTP router with optional Google OAuth sign-in.
pub fn app_with_google_oauth(
    controller: Controller,
    google_oauth: Option<GoogleOAuthConfig>,
) -> Router {
    let auth = auth::Auth::load(controller.data_dir(), google_oauth);
    let state = AppState { controller, auth };
    Router::new()
        .merge(ui::routes())
        .route("/healthz", get(healthz))
        .route("/api/version", get(version))
        .route("/metrics", get(metrics))
        .route("/api/jobs", get(list_jobs).post(create_job))
        .route("/api/credentials", get(list_credentials))
        .route("/api/queue", get(get_queue))
        .route("/api/jobs/yaml", post(create_job_from_yaml))
        .route(
            "/api/jobs/{name}",
            get(get_job).put(update_job).delete(delete_job),
        )
        .route("/api/jobs/{name}/yaml", get(get_job_yaml))
        .route(
            "/api/jobs/{name}/builds",
            get(list_builds).post(trigger_build),
        )
        .route("/api/jobs/{name}/builds/{number}", get(get_build))
        .route("/api/jobs/{name}/builds/{number}/stop", post(stop_build))
        .route("/api/jobs/{name}/builds/{number}/log", get(get_log))
        .route(
            "/api/jobs/{name}/builds/{number}/artifacts",
            get(list_artifacts),
        )
        .route(
            "/api/jobs/{name}/builds/{number}/artifacts/{*path}",
            get(get_artifact),
        )
        .route("/webhooks/git", post(git_webhook))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::middleware,
        ))
        .with_state(state)
}

/// Error returned by HTTP handlers. Rendered as `{"error": "..."}`.
struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

/// Map a core error to its HTTP status code.
pub(crate) fn status_for_error(error: &RustkinsError) -> StatusCode {
    match error {
        RustkinsError::JobNotFound(_)
        | RustkinsError::BuildNotFound { .. }
        | RustkinsError::ArtifactNotFound { .. } => StatusCode::NOT_FOUND,
        RustkinsError::JobExists(_)
        | RustkinsError::JobHasActiveBuilds(_)
        | RustkinsError::BuildNotActive { .. } => StatusCode::CONFLICT,
        RustkinsError::Validation(_) | RustkinsError::Yaml(_) => StatusCode::BAD_REQUEST,
        RustkinsError::TokenExists(_) => StatusCode::CONFLICT,
        RustkinsError::AuthRequired => StatusCode::BAD_REQUEST,
        RustkinsError::SecretNotFound(_) | RustkinsError::CredentialNotFound(_) => {
            StatusCode::NOT_FOUND
        }
        RustkinsError::Io(_) | RustkinsError::Json(_) | RustkinsError::QueueClosed => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

impl From<RustkinsError> for ApiError {
    fn from(error: RustkinsError) -> Self {
        Self::new(status_for_error(&error), error.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

async fn healthz() -> Json<serde_json::Value> {
    Json(json!({ "status": "ok" }))
}

async fn version() -> Json<serde_json::Value> {
    Json(json!({ "name": "rustkins", "version": env!("CARGO_PKG_VERSION") }))
}

async fn list_jobs(State(state): State<AppState>) -> Json<Vec<JobSummary>> {
    Json(state.controller.list_jobs())
}

async fn get_queue(State(state): State<AppState>) -> Json<QueueState> {
    Json(state.controller.queue_state())
}

async fn list_credentials(
    State(state): State<AppState>,
) -> Result<Json<Vec<CredentialMeta>>, ApiError> {
    let store = CredentialStore::new(state.controller.data_dir());
    Ok(Json(store.list()?))
}

async fn create_job(
    State(state): State<AppState>,
    payload: Result<Json<NewJob>, JsonRejection>,
) -> Result<(StatusCode, Json<Job>), ApiError> {
    let Json(new_job) =
        payload.map_err(|rejection| ApiError::new(rejection.status(), rejection.body_text()))?;
    let job = state.controller.create_job(new_job)?;
    Ok((StatusCode::CREATED, Json(job)))
}

#[derive(Debug, Deserialize)]
struct YamlQuery {
    name: String,
}

async fn create_job_from_yaml(
    State(state): State<AppState>,
    query: Result<Query<YamlQuery>, QueryRejection>,
    body: String,
) -> Result<(StatusCode, Json<Job>), ApiError> {
    let Query(query) =
        query.map_err(|rejection| ApiError::new(rejection.status(), rejection.body_text()))?;
    let pipeline = Pipeline::from_yaml_str(&body)?;
    let new_job = NewJob {
        name: query.name,
        description: None,
        pipeline,
        max_concurrent: None,
        parameters: Vec::new(),
    };
    let job = state.controller.create_job(new_job)?;
    Ok((StatusCode::CREATED, Json(job)))
}

async fn get_job(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<Job>, ApiError> {
    Ok(Json(state.controller.get_job(&name)?))
}

async fn update_job(
    State(state): State<AppState>,
    Path(name): Path<String>,
    payload: Result<Json<UpdateJob>, JsonRejection>,
) -> Result<Json<Job>, ApiError> {
    let Json(update) =
        payload.map_err(|rejection| ApiError::new(rejection.status(), rejection.body_text()))?;
    Ok(Json(state.controller.update_job(&name, update)?))
}

async fn get_job_yaml(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let job = state.controller.get_job(&name)?;
    let yaml = job.pipeline.to_yaml_string()?;
    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/yaml; charset=utf-8")],
        yaml,
    )
        .into_response())
}

async fn delete_job(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.controller.delete_job(&name)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PagingQuery {
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
}

async fn list_builds(
    State(state): State<AppState>,
    Path(name): Path<String>,
    query: Result<Query<PagingQuery>, QueryRejection>,
) -> Result<Json<Vec<BuildRecord>>, ApiError> {
    let Query(query) =
        query.map_err(|rejection| ApiError::new(rejection.status(), rejection.body_text()))?;
    if query.limit == Some(0) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "limit must be at least 1",
        ));
    }
    if let Some(limit) = query.limit
        && limit > 500
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "limit must be at most 500",
        ));
    }
    let builds = state.controller.list_builds(&name)?;
    let offset = query.offset.unwrap_or(0);
    let builds: Vec<BuildRecord> = builds
        .into_iter()
        .skip(offset)
        .take(query.limit.unwrap_or(usize::MAX))
        .collect();
    Ok(Json(builds))
}

async fn trigger_build(
    State(state): State<AppState>,
    Path(name): Path<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let options = if body.is_empty() {
        TriggerOptions::default()
    } else {
        serde_json::from_slice::<TriggerOptions>(&body).map_err(|error| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("invalid trigger options: {error}"),
            )
        })?
    };
    let build = state
        .controller
        .trigger_build_with_options(&name, options)?;
    let location = format!("/api/jobs/{}/builds/{}", name, build.number);
    Ok((
        StatusCode::CREATED,
        [(header::LOCATION, location)],
        Json(build),
    )
        .into_response())
}

async fn get_build(
    State(state): State<AppState>,
    path: Result<Path<(String, u64)>, PathRejection>,
) -> Result<Json<BuildRecord>, ApiError> {
    let Path((name, number)) =
        path.map_err(|rejection| ApiError::new(rejection.status(), rejection.body_text()))?;
    Ok(Json(state.controller.get_build(&name, number)?))
}

#[derive(Debug, Default, Deserialize)]
struct LogQuery {
    #[serde(default)]
    format: Option<String>,
}

async fn get_log(
    State(state): State<AppState>,
    path: Result<Path<(String, u64)>, PathRejection>,
    query: Result<Query<LogQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Path((name, number)) =
        path.map_err(|rejection| ApiError::new(rejection.status(), rejection.body_text()))?;
    let Query(query) =
        query.map_err(|rejection| ApiError::new(rejection.status(), rejection.body_text()))?;
    match query.format.as_deref().unwrap_or("text") {
        "text" => {
            let log = state.controller.read_log(&name, number)?;
            Ok((
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                    (header::CACHE_CONTROL, "no-store"),
                ],
                log,
            )
                .into_response())
        }
        "json" => {
            let build = state.controller.get_build(&name, number)?;
            let log = state.controller.read_log(&name, number)?;
            let lines: Vec<serde_json::Value> = log
                .lines()
                .enumerate()
                .map(|(index, text)| json!({ "line": index + 1, "text": text }))
                .collect();
            Ok(Json(json!({
                "job": name,
                "number": number,
                "status": build.status,
                "lines": lines,
            }))
            .into_response())
        }
        other => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("unsupported log format '{other}' (use 'text' or 'json')"),
        )),
    }
}

async fn metrics(State(state): State<AppState>) -> Response {
    let jobs = state.controller.list_jobs();
    let queue = state.controller.queue_state();
    let mut out = String::new();
    out.push_str("# HELP rustkins_jobs Number of configured jobs.\n");
    out.push_str("# TYPE rustkins_jobs gauge\n");
    out.push_str(&format!("rustkins_jobs {}\n", jobs.len()));
    for (name, value) in [
        ("rustkins_executors_total", queue.executors.total),
        ("rustkins_executors_busy", queue.executors.busy),
        ("rustkins_executors_idle", queue.executors.idle),
        ("rustkins_running_builds", queue.running.len()),
        ("rustkins_queued_builds", queue.queued.len()),
    ] {
        out.push_str(&format!("# TYPE {name} gauge\n{name} {value}\n"));
    }
    out.push_str("# HELP rustkins_builds_total Builds per job and status.\n");
    out.push_str("# TYPE rustkins_builds_total gauge\n");
    for job in &jobs {
        let builds = state.controller.list_builds(&job.name).unwrap_or_default();
        for status in [
            BuildStatus::Queued,
            BuildStatus::Running,
            BuildStatus::Success,
            BuildStatus::Failed,
            BuildStatus::Cancelled,
        ] {
            let count = builds.iter().filter(|build| build.status == status).count();
            out.push_str(&format!(
                "rustkins_builds_total{{job=\"{}\",status=\"{}\"}} {}\n",
                escape_metric_label(&job.name),
                status,
                count
            ));
        }
    }
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        out,
    )
        .into_response()
}

fn escape_metric_label(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            other => escaped.push(other),
        }
    }
    escaped
}

async fn list_artifacts(
    State(state): State<AppState>,
    path: Result<Path<(String, u64)>, PathRejection>,
) -> Result<Json<Vec<ArtifactInfo>>, ApiError> {
    let Path((name, number)) =
        path.map_err(|rejection| ApiError::new(rejection.status(), rejection.body_text()))?;
    Ok(Json(state.controller.list_artifacts(&name, number)?))
}

async fn get_artifact(
    State(state): State<AppState>,
    path: Result<Path<(String, u64, String)>, PathRejection>,
) -> Result<Response, ApiError> {
    let Path((name, number, artifact_path)) =
        path.map_err(|rejection| ApiError::new(rejection.status(), rejection.body_text()))?;
    let bytes = state
        .controller
        .read_artifact(&name, number, &artifact_path)?;
    let filename = artifact_path.rsplit('/').next().unwrap_or("artifact");
    let mut response = Response::new(axum::body::Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    let disposition = format!("attachment; filename=\"{filename}\"");
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }
    Ok(response)
}

async fn stop_build(
    State(state): State<AppState>,
    path: Result<Path<(String, u64)>, PathRejection>,
) -> Result<Json<BuildRecord>, ApiError> {
    let Path((name, number)) =
        path.map_err(|rejection| ApiError::new(rejection.status(), rejection.body_text()))?;
    Ok(Json(state.controller.cancel_build(&name, number)?))
}

#[derive(Debug, Deserialize)]
struct WebhookPayload {
    #[serde(default)]
    job: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(rename = "ref", default)]
    reference: Option<String>,
    #[serde(default)]
    commit: Option<String>,
    #[serde(default)]
    after: Option<String>,
    #[serde(default)]
    parameters: std::collections::BTreeMap<String, String>,
}

async fn git_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let candidate = headers
        .get("x-rustkins-secret")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !verify_webhook_secret(state.controller.data_dir(), candidate)? {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "invalid webhook secret",
        ));
    }

    let payload: WebhookPayload = serde_json::from_slice(&body).map_err(|error| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("invalid webhook JSON: {error}"),
        )
    })?;
    let job = payload.job.ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "webhook payload needs a 'job' field",
        )
    })?;
    let branch = match (payload.branch, payload.reference) {
        (Some(branch), _) => Some(branch),
        (None, Some(reference)) => Some(
            reference
                .strip_prefix("refs/heads/")
                .ok_or_else(|| {
                    ApiError::new(
                        StatusCode::BAD_REQUEST,
                        "webhook only supports branch refs (refs/heads/...)",
                    )
                })?
                .to_owned(),
        ),
        (None, None) => None,
    };
    let options = TriggerOptions {
        branch,
        commit: payload.commit.or(payload.after),
        cause: Some("git webhook".to_owned()),
        parameters: payload.parameters,
    };
    let build = state.controller.trigger_build_with_options(&job, options)?;
    Ok((StatusCode::ACCEPTED, Json(build)).into_response())
}

/// A server running on a background Tokio task.
pub struct RunningServer {
    /// Address the server listens on.
    pub addr: SocketAddr,
    /// Controller owned by the server.
    pub controller: Controller,
    handle: JoinHandle<()>,
}

impl RunningServer {
    /// Base URL of the server.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Stop the HTTP listener task.
    pub fn abort(&self) {
        self.handle.abort();
    }

    /// Stop the HTTP listener, shut down workers, and mark active builds failed.
    pub async fn shutdown(self) {
        self.handle.abort();
        let _ = self.handle.await;
        self.controller.shutdown().await;
    }
}

/// Start a controller and HTTP server on an ephemeral local port.
pub async fn spawn_server(config: Config) -> Result<RunningServer, RustkinsError> {
    spawn_server_with_google_oauth(config, None).await
}

/// Start a controller and HTTP server with optional Google OAuth sign-in.
pub async fn spawn_server_with_google_oauth(
    config: Config,
    google_oauth: Option<GoogleOAuthConfig>,
) -> Result<RunningServer, RustkinsError> {
    let controller = Controller::start(config).await?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    let router = app_with_google_oauth(controller.clone(), google_oauth);
    let handle = tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, router).await {
            eprintln!("rustkins: server error: {error}");
        }
    });
    Ok(RunningServer {
        addr,
        controller,
        handle,
    })
}

/// Start a controller and serve HTTP on `addr` until Ctrl-C or SIGTERM.
pub async fn serve(config: Config, addr: SocketAddr) -> Result<(), RustkinsError> {
    serve_with_google_oauth(config, addr, None).await
}

/// Start a controller and serve HTTP with optional Google OAuth sign-in.
pub async fn serve_with_google_oauth(
    config: Config,
    addr: SocketAddr,
    google_oauth: Option<GoogleOAuthConfig>,
) -> Result<(), RustkinsError> {
    if !addr.ip().is_loopback()
        && !config.allow_anonymous
        && !auth::auth_ready(&config.data_dir, google_oauth.as_ref())
    {
        return Err(RustkinsError::AuthRequired);
    }
    let controller = Controller::start(config).await?;
    let listener = TcpListener::bind(addr).await?;
    axum::serve(
        listener,
        app_with_google_oauth(controller.clone(), google_oauth),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    controller.shutdown().await;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
