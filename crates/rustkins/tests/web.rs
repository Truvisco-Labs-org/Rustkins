mod common;

use common::{TestServer, wait_for_finished};
use reqwest::StatusCode;
use rustkins::{BuildRecord, BuildStatus, Job, JobSummary};

fn header(response: &reqwest::Response, name: &str) -> String {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn web_frontend_serves_dashboard_and_assets() {
    let server = TestServer::start_with_web(1).await;

    let response = server
        .client
        .get(server.web_endpoint("/"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = header(&response, "content-type");
    assert!(
        content_type.starts_with("text/html"),
        "content-type was {content_type}"
    );
    let html = response.text().await.unwrap();
    assert!(html.contains("Rustkins"), "index page is missing the name");
    assert!(html.contains("/assets/app.js"));
    assert!(html.contains("/assets/styles.css"));
    assert!(html.contains("id=\"job-dialog\""));

    for (path, expected_type, needle) in [
        ("/assets/app.js", "text/javascript", "fetch("),
        ("/assets/styles.css", "text/css", "--ink"),
        ("/favicon.svg", "image/svg+xml", "<svg"),
    ] {
        let response = server
            .client
            .get(server.web_endpoint(path))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "GET {path}");
        let content_type = header(&response, "content-type");
        assert!(
            content_type.starts_with(expected_type),
            "{path}: content-type was {content_type}"
        );
        let body = response.text().await.unwrap();
        assert!(body.contains(needle), "{path} does not contain {needle}");
    }
}

#[tokio::test]
async fn proxy_forwards_api_requests_through_the_web_port() {
    let server = TestServer::start_with_web(1).await;

    // Health and version.
    let health: serde_json::Value = server
        .client
        .get(server.web_endpoint("/healthz"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "ok");
    let version: serde_json::Value = server
        .client
        .get(server.web_endpoint("/api/version"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(version["name"], "rustkins");

    // Create a job from YAML through the proxy (method, query string, headers and body).
    let yaml = "stages:\n  - name: Build\n    steps:\n      - sh: echo proxied-output\n";
    let response = server
        .client
        .post(server.web_endpoint("/api/jobs/yaml?name=via-web"))
        .header("content-type", "application/yaml")
        .body(yaml)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let job: Job = response.json().await.unwrap();
    assert_eq!(job.name, "via-web");

    // List jobs through the proxy.
    let jobs: Vec<JobSummary> = server
        .client
        .get(server.web_endpoint("/api/jobs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].name, "via-web");

    // Trigger a build through the proxy; status and Location header must pass through.
    let response = server
        .client
        .post(server.web_endpoint("/api/jobs/via-web/builds"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(header(&response, "location"), "/api/jobs/via-web/builds/1");
    let build: BuildRecord = response.json().await.unwrap();
    assert_eq!(build.number, 1);

    let finished = wait_for_finished(&server.client, &server.web_url(), "via-web", 1).await;
    assert_eq!(finished.status, BuildStatus::Success);

    // The console log is plain text through the proxy.
    let response = server
        .client
        .get(server.web_endpoint("/api/jobs/via-web/builds/1/log"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        header(&response, "content-type").starts_with("text/plain"),
        "log content-type was {}",
        header(&response, "content-type")
    );
    let log = response.text().await.unwrap();
    assert!(log.contains("proxied-output"), "{log}");
    assert!(log.contains("Finished: SUCCESS"), "{log}");

    // API errors keep their status code and JSON content type.
    let response = server
        .client
        .get(server.web_endpoint("/api/jobs/missing"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(
        header(&response, "content-type").starts_with("application/json"),
        "error content-type was {}",
        header(&response, "content-type")
    );
    let error: serde_json::Value = response.json().await.unwrap();
    assert!(
        error["error"].as_str().unwrap().contains("not found"),
        "{error}"
    );

    let response = server
        .client
        .post(server.web_endpoint("/api/jobs"))
        .header("content-type", "application/json")
        .body("{broken")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error: serde_json::Value = response.json().await.unwrap();
    assert!(error["error"].is_string(), "{error}");

    // Delete through the proxy (204 with no body).
    let response = server
        .client
        .delete(server.web_endpoint("/api/jobs/via-web"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn proxy_returns_502_when_api_is_not_reachable() {
    // Reserve a free port, then close it so the proxy target refuses connections.
    let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind closed port");
    let closed_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);

    let web = rustkins::spawn_web_server(format!("http://{closed_addr}"))
        .await
        .expect("start web server");
    let client = reqwest::Client::new();

    let response = client
        .get(format!("{}/api/jobs", web.url()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(
        header(&response, "content-type").starts_with("application/json"),
        "content-type was {}",
        header(&response, "content-type")
    );
    let error: serde_json::Value = response.json().await.unwrap();
    assert!(
        error["error"].as_str().unwrap().contains("not reachable"),
        "{error}"
    );

    // The frontend itself still loads without the API.
    let response = client.get(format!("{}/", web.url())).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    web.shutdown().await;
}

#[tokio::test]
async fn cross_origin_posts_through_web_port_are_rejected_and_same_origin_posts_work() {
    let server = TestServer::start_with_web(1).await;
    let yaml = "stages:\n  - name: Build\n    steps:\n      - sh: echo web-guard\n";

    // A form-like cross-origin POST through the web port is rejected before proxying.
    let response = server
        .client
        .post(server.web_endpoint("/api/jobs/yaml?name=evil"))
        .header("origin", "http://evil.example")
        .header("content-type", "text/plain")
        .body(yaml)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let error: serde_json::Value = response.json().await.unwrap();
    assert!(
        error["error"].as_str().unwrap().contains("cross-origin"),
        "{error}"
    );

    // Browser-style same-origin POSTs through the web port work: the frontend
    // checks the origin and strips it before proxying to the API port.
    let response = server
        .client
        .post(server.web_endpoint("/api/jobs/yaml?name=same-origin"))
        .header("origin", server.web_url())
        .header("sec-fetch-site", "same-origin")
        .header("content-type", "application/yaml")
        .body(yaml)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let job: Job = response.json().await.unwrap();
    assert_eq!(job.name, "same-origin");

    let response = server
        .client
        .post(server.web_endpoint("/api/jobs/same-origin/builds"))
        .header("origin", server.web_url())
        .header("sec-fetch-site", "same-origin")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let finished = wait_for_finished(&server.client, &server.web_url(), "same-origin", 1).await;
    assert_eq!(finished.status, BuildStatus::Success);
}
