//! HTTP API and server for Rustkins.

use std::net::SocketAddr;

use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

pub use rustkins_core::{
    BuildRecord, BuildStatus, Config, Controller, Job, JobSummary, NewJob, Pipeline, RustkinsError,
    Stage, Step,
};

#[derive(Clone)]
struct AppState {
    controller: Controller,
}

/// Build the HTTP router for a controller.
pub fn app(controller: Controller) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/api/version", get(version))
        .route("/api/jobs", get(list_jobs).post(create_job))
        .route("/api/jobs/yaml", post(create_job_from_yaml))
        .route("/api/jobs/{name}", get(get_job).delete(delete_job))
        .route(
            "/api/jobs/{name}/builds",
            get(list_builds).post(trigger_build),
        )
        .route("/api/jobs/{name}/builds/{number}", get(get_build))
        .route("/api/jobs/{name}/builds/{number}/log", get(get_log))
        .with_state(AppState { controller })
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

impl From<RustkinsError> for ApiError {
    fn from(error: RustkinsError) -> Self {
        let status = match &error {
            RustkinsError::JobNotFound(_) | RustkinsError::BuildNotFound { .. } => {
                StatusCode::NOT_FOUND
            }
            RustkinsError::JobExists(_) | RustkinsError::JobHasActiveBuilds(_) => {
                StatusCode::CONFLICT
            }
            RustkinsError::Validation(_) | RustkinsError::Yaml(_) => StatusCode::BAD_REQUEST,
            RustkinsError::Io(_) | RustkinsError::Json(_) | RustkinsError::QueueClosed => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        Self::new(status, error.to_string())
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

async fn delete_job(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.controller.delete_job(&name)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_builds(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<Vec<BuildRecord>>, ApiError> {
    Ok(Json(state.controller.list_builds(&name)?))
}

async fn trigger_build(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let build = state.controller.trigger_build(&name)?;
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

async fn get_log(
    State(state): State<AppState>,
    path: Result<Path<(String, u64)>, PathRejection>,
) -> Result<Response, ApiError> {
    let Path((name, number)) =
        path.map_err(|rejection| ApiError::new(rejection.status(), rejection.body_text()))?;
    let log = state.controller.read_log(&name, number)?;
    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        log,
    )
        .into_response())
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
    let controller = Controller::start(config).await?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    let router = app(controller.clone());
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
    let controller = Controller::start(config).await?;
    let listener = TcpListener::bind(addr).await?;
    axum::serve(listener, app(controller.clone()))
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
