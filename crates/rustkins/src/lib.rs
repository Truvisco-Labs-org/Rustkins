//! HTTP API and server for Rustkins.

use std::future::IntoFuture;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;

pub use rustkins_core::{
    BuildRecord, BuildStatus, Config, Controller, Job, JobSummary, NewJob, Pipeline, RustkinsError,
    Stage, Step,
};

mod web;
pub use web::web_app;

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
        .layer(middleware::from_fn(reject_cross_origin))
}

/// Reject state-changing requests that come from another origin.
///
/// Non-browser clients such as `curl` send no `Origin` header and are allowed.
/// Browsers send `Origin` (or `Sec-Fetch-Site: cross-site`) on cross-site form
/// and fetch requests; those are rejected so that another web page cannot
/// create jobs or trigger builds on a reachable Rustkins instance.
pub(crate) async fn reject_cross_origin(request: Request, next: Next) -> Response {
    if matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) {
        return next.run(request).await;
    }

    if let Some(origin) = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    {
        let host = request
            .headers()
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if !origin_matches_host(origin, host) {
            return cross_origin_error();
        }
        return next.run(request).await;
    }

    let cross_site = request
        .headers()
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|site| site.eq_ignore_ascii_case("cross-site"));
    if cross_site {
        return cross_origin_error();
    }
    next.run(request).await
}

fn cross_origin_error() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": "cross-origin request rejected" })),
    )
        .into_response()
}

/// True when the authority in an `Origin` header matches the request `Host`.
fn origin_matches_host(origin: &str, host: &str) -> bool {
    let Some((scheme, authority)) = origin.split_once("://") else {
        return false;
    };
    let scheme = scheme.to_ascii_lowercase();
    let authority = authority
        .split('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let host = host.trim().to_ascii_lowercase();
    if authority.is_empty() || host.is_empty() {
        return false;
    }
    if authority == host {
        return true;
    }
    // Browsers omit default ports in `Origin`; `Host` may include them.
    match scheme.as_str() {
        "http" => {
            host.strip_suffix(":80") == Some(authority.as_str())
                || authority.strip_suffix(":80") == Some(host.as_str())
        }
        "https" => {
            host.strip_suffix(":443") == Some(authority.as_str())
                || authority.strip_suffix(":443") == Some(host.as_str())
        }
        _ => false,
    }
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

/// A web frontend server running on a background Tokio task.
pub struct RunningWebServer {
    /// Address the web frontend listens on.
    pub addr: SocketAddr,
    handle: JoinHandle<()>,
}

impl RunningWebServer {
    /// Base URL of the web frontend.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Stop the web listener task.
    pub fn abort(&self) {
        self.handle.abort();
    }

    /// Stop the web listener and wait for the task to end.
    pub async fn shutdown(self) {
        self.handle.abort();
        let _ = self.handle.await;
    }
}

/// Start the web frontend on an ephemeral local port.
///
/// `/api/*` and `/healthz` on the frontend are proxied to `api_base_url`.
pub async fn spawn_web_server(
    api_base_url: impl Into<String>,
) -> Result<RunningWebServer, RustkinsError> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    let router = web_app(api_base_url);
    let handle = tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, router).await {
            eprintln!("rustkins: web server error: {error}");
        }
    });
    Ok(RunningWebServer { addr, handle })
}

/// Start a controller, the API server on `api_addr`, and the web frontend on
/// `web_addr`. The frontend proxies `/api/*` and `/healthz` to the API.
/// Runs until Ctrl-C or SIGTERM.
pub async fn serve(
    config: Config,
    web_addr: SocketAddr,
    api_addr: SocketAddr,
) -> Result<(), RustkinsError> {
    if addresses_overlap(web_addr, api_addr) {
        return Err(RustkinsError::Validation(format!(
            "web address {web_addr} and API address {api_addr} must use different ports"
        )));
    }

    // Bind both listeners before starting workers or printing the banner, so
    // a port conflict is reported against the address that failed.
    let web_listener = bind_listener(web_addr, "web frontend").await?;
    let api_listener = bind_listener(api_addr, "API").await?;
    let controller = Controller::start(config).await?;
    let api_base_url = proxy_base_url(api_addr);
    let (shutdown_tx, _) = watch::channel(false);

    println!("Rustkins web UI: http://{web_addr}");
    if web_addr.ip().is_unspecified() {
        let port = web_addr.port();
        println!(
            "Open http://<this-machine-ip>:{port} from another device, for example http://<tailscale-ip>:{port}"
        );
    }
    println!("Rustkins API:    http://{api_addr} (proxied by the web UI at /api and /healthz)");
    println!("Data dir:        {}", controller.data_dir().display());

    let api_server = axum::serve(api_listener, app(controller.clone()))
        .with_graceful_shutdown(wait_for_shutdown(shutdown_tx.subscribe()))
        .into_future();
    let web_server = axum::serve(web_listener, web_app(api_base_url))
        .with_graceful_shutdown(wait_for_shutdown(shutdown_tx.subscribe()))
        .into_future();
    tokio::pin!(api_server);
    tokio::pin!(web_server);

    let mut result: Result<(), RustkinsError> = Ok(());
    let mut api_stopped = false;
    let mut web_stopped = false;
    tokio::select! {
        _ = shutdown_signal() => {}
        outcome = &mut api_server => {
            api_stopped = true;
            if let Err(error) = outcome {
                result = Err(RustkinsError::Io(error));
            }
        }
        outcome = &mut web_server => {
            web_stopped = true;
            if let Err(error) = outcome {
                result = Err(RustkinsError::Io(error));
            }
        }
    }

    let _ = shutdown_tx.send(true);
    if !api_stopped
        && let Err(error) = api_server.await
        && result.is_ok()
    {
        result = Err(RustkinsError::Io(error));
    }
    if !web_stopped
        && let Err(error) = web_server.await
        && result.is_ok()
    {
        result = Err(RustkinsError::Io(error));
    }
    controller.shutdown().await;
    result
}

async fn wait_for_shutdown(mut shutdown: watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|requested| *requested).await;
}

async fn bind_listener(addr: SocketAddr, label: &str) -> Result<TcpListener, RustkinsError> {
    TcpListener::bind(addr).await.map_err(|error| {
        RustkinsError::Io(std::io::Error::new(
            error.kind(),
            format!("cannot listen for the {label} on {addr}: {error}"),
        ))
    })
}

/// True when the web and API addresses would compete for the same port.
fn addresses_overlap(web_addr: SocketAddr, api_addr: SocketAddr) -> bool {
    web_addr.port() == api_addr.port()
        && (web_addr.ip() == api_addr.ip()
            || web_addr.ip().is_unspecified()
            || api_addr.ip().is_unspecified())
}

/// Base URL the frontend uses to reach the API.
///
/// An unspecified listen address (0.0.0.0 or ::) is replaced with loopback.
fn proxy_base_url(api_addr: SocketAddr) -> String {
    let connect_addr = match api_addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), api_addr.port())
        }
        IpAddr::V6(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), api_addr.port())
        }
        _ => api_addr,
    };
    format!("http://{connect_addr}")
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

#[cfg(test)]
mod tests {
    use super::{addresses_overlap, origin_matches_host, proxy_base_url};
    use std::net::SocketAddr;

    #[test]
    fn proxy_base_url_uses_loopback_for_unspecified_hosts() {
        let cases = [
            ("127.0.0.1:18021", "http://127.0.0.1:18021"),
            ("0.0.0.0:18021", "http://127.0.0.1:18021"),
            ("192.168.1.20:18021", "http://192.168.1.20:18021"),
            ("[::1]:18021", "http://[::1]:18021"),
            ("[::]:18021", "http://[::1]:18021"),
        ];
        for (input, expected) in cases {
            let addr: SocketAddr = input.parse().expect("valid socket address");
            assert_eq!(proxy_base_url(addr), expected, "input {input}");
        }
    }

    #[test]
    fn origin_must_match_host_for_state_changing_requests() {
        let matching = [
            ("http://127.0.0.1:18020", "127.0.0.1:18020"),
            ("http://100.72.122.46:18020", "100.72.122.46:18020"),
            ("https://ci.example.test", "ci.example.test"),
            ("https://ci.example.test", "ci.example.test:443"),
            ("http://ci.example.test:80", "ci.example.test"),
            ("HTTP://Example.Test:18020", "example.test:18020"),
            ("http://[::1]:18020", "[::1]:18020"),
        ];
        for (origin, host) in matching {
            assert!(
                origin_matches_host(origin, host),
                "{origin} should match host {host}"
            );
        }

        let mismatched = [
            ("http://evil.example", "127.0.0.1:18020"),
            ("http://127.0.0.1:18021", "127.0.0.1:18020"),
            ("https://ci.example.test", "ci.example.test:80"),
            ("null", "127.0.0.1:18020"),
            ("", "127.0.0.1:18020"),
            ("http://127.0.0.1:18020", ""),
        ];
        for (origin, host) in mismatched {
            assert!(
                !origin_matches_host(origin, host),
                "{origin} should not match host {host}"
            );
        }
    }

    #[test]
    fn overlapping_web_and_api_addresses_are_detected() {
        let addr = |text: &str| text.parse::<SocketAddr>().expect("valid socket address");
        assert!(addresses_overlap(
            addr("0.0.0.0:18021"),
            addr("127.0.0.1:18021")
        ));
        assert!(addresses_overlap(
            addr("127.0.0.1:18020"),
            addr("127.0.0.1:18020")
        ));
        assert!(addresses_overlap(addr("[::]:18021"), addr("0.0.0.0:18021")));
        assert!(!addresses_overlap(
            addr("0.0.0.0:18020"),
            addr("127.0.0.1:18021")
        ));
        assert!(!addresses_overlap(
            addr("127.0.0.1:18020"),
            addr("127.0.0.2:18020")
        ));
    }
}
