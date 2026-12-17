mod common;

use common::{TestServer, sample_job, wait_for_finished, wait_for_running};
use reqwest::StatusCode;
use reqwest::redirect::Policy;
use rustkins::{BuildStatus, NewJob, ParameterDef};

fn no_redirect_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .expect("build client")
}

fn encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn form_body(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(key, value)| format!("{}={}", encode(key), encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

async fn post_form(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    fields: &[(&str, &str)],
) -> reqwest::Response {
    client
        .post(format!("{base}{path}"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form_body(fields))
        .send()
        .await
        .expect("POST form")
}

fn sample_yaml(output: &str) -> String {
    format!("stages:\n  - name: Build\n    steps:\n      - sh: echo {output}\n")
}

#[tokio::test]
async fn home_and_job_pages_render_and_escape_user_text() {
    let server = TestServer::start(1).await;
    let base = server.base_url();
    let client = no_redirect_client();

    let response = client.get(format!("{base}/")).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let home = response.text().await.unwrap();
    assert!(home.contains("No jobs yet"), "{home}");
    assert!(home.contains("action=\"/ui/jobs\""), "{home}");

    let response = client
        .post(format!("{base}/api/jobs"))
        .json(&NewJob {
            name: "ui-demo".to_owned(),
            description: Some("<script>alert(1)</script> & \"quotes\"".to_owned()),
            pipeline: common::sample_pipeline(&[("Build", &["echo hello"])]),
            max_concurrent: None,
            parameters: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    let home = client
        .get(format!("{base}/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(home.contains("href=\"/jobs/ui-demo\""), "{home}");
    assert!(
        home.contains("action=\"/ui/jobs/ui-demo/builds\""),
        "{home}"
    );
    assert!(
        home.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{home}"
    );
    assert!(!home.contains("<script>alert(1)</script>"), "{home}");

    let response = client
        .get(format!("{base}/jobs/ui-demo"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let job_page = response.text().await.unwrap();
    assert!(job_page.contains("Job: ui-demo"), "{job_page}");
    assert!(job_page.contains("Build now"), "{job_page}");
    assert!(job_page.contains("Delete job"), "{job_page}");
    assert!(job_page.contains("No builds yet"), "{job_page}");
    assert!(
        job_page.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{job_page}"
    );
    assert!(
        !job_page.contains("<script>alert(1)</script>"),
        "{job_page}"
    );

    let response = client
        .get(format!("{base}/jobs/missing"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = response.text().await.unwrap();
    assert!(body.contains("Request failed"), "{body}");
    assert!(body.contains("not found"), "{body}");
}

#[tokio::test]
async fn forms_create_trigger_read_and_delete_a_job() {
    let server = TestServer::start(1).await;
    let base = server.base_url();
    let client = no_redirect_client();

    let response = post_form(
        &client,
        &base,
        "/ui/jobs",
        &[
            ("name", "ui-job"),
            ("description", "Hello <UI>"),
            ("pipeline", &sample_yaml("ui-output")),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers().get("location").unwrap(), "/jobs/ui-job");

    let page = client
        .get(format!("{base}/jobs/ui-job"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(page.contains("Hello &lt;UI&gt;"), "{page}");
    assert!(page.contains("<code>sh: echo ui-output</code>"), "{page}");

    let response = post_form(&client, &base, "/ui/jobs/ui-job/builds", &[]).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers().get("location").unwrap(),
        "/jobs/ui-job/builds/1"
    );

    let finished = wait_for_finished(&client, &base, "ui-job", 1).await;
    assert_eq!(finished.status, BuildStatus::Success);

    let build_page = client
        .get(format!("{base}/jobs/ui-job/builds/1"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(build_page.contains("Build #1"), "{build_page}");
    assert!(build_page.contains("success"), "{build_page}");
    assert!(build_page.contains("View console log"), "{build_page}");
    assert!(
        !build_page.contains("http-equiv=\"refresh\""),
        "{build_page}"
    );

    let log_page = client
        .get(format!("{base}/jobs/ui-job/builds/1/log"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(log_page.contains("ui-output"), "{log_page}");
    assert!(log_page.contains("Finished: SUCCESS"), "{log_page}");

    let job_page = client
        .get(format!("{base}/jobs/ui-job"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        job_page.contains("href=\"/jobs/ui-job/builds/1\""),
        "{job_page}"
    );
    assert!(job_page.contains("success"), "{job_page}");

    let response = post_form(&client, &base, "/ui/jobs/ui-job/delete", &[]).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers().get("location").unwrap(), "/");

    let home = client
        .get(format!("{base}/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!home.contains("ui-job"), "{home}");
}

#[tokio::test]
async fn active_build_pages_refresh_and_stop_button_works() {
    let server = TestServer::start(1).await;
    let base = server.base_url();
    let client = no_redirect_client();
    server
        .client
        .post(server.endpoint("/api/jobs"))
        .json(&sample_job(
            "long-ui",
            &[("Work", &["sleep 30; echo done"])],
        ))
        .send()
        .await
        .unwrap();

    post_form(&client, &base, "/ui/jobs/long-ui/builds", &[]).await;
    wait_for_running(&client, &base, "long-ui", 1).await;

    let queue_page = client
        .get(format!("{base}/queue"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(queue_page.contains("Build Executor Status"), "{queue_page}");
    assert!(queue_page.contains("long-ui"), "{queue_page}");
    assert!(queue_page.contains("running"), "{queue_page}");
    assert!(queue_page.contains("Stop"), "{queue_page}");

    let build_page = client
        .get(format!("{base}/jobs/long-ui/builds/1"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        build_page.contains("http-equiv=\"refresh\" content=\"2\""),
        "{build_page}"
    );
    assert!(build_page.contains("Stop build"), "{build_page}");
    assert!(build_page.contains("running"), "{build_page}");

    let log_page = client
        .get(format!("{base}/jobs/long-ui/builds/1/log"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        log_page.contains("http-equiv=\"refresh\" content=\"2\""),
        "{log_page}"
    );
    assert!(log_page.contains("Raw log"), "{log_page}");

    let response = post_form(&client, &base, "/ui/jobs/long-ui/builds/1/stop", &[]).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers().get("location").unwrap(),
        "/jobs/long-ui/builds/1"
    );

    let finished = wait_for_finished(&client, &base, "long-ui", 1).await;
    assert_eq!(finished.status, BuildStatus::Cancelled);

    let build_page = client
        .get(format!("{base}/jobs/long-ui/builds/1"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(build_page.contains("cancelled"), "{build_page}");
    assert!(
        !build_page.contains("http-equiv=\"refresh\""),
        "{build_page}"
    );

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let log_page = client
            .get(format!("{base}/jobs/long-ui/builds/1/log"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        if log_page.contains("Finished: CANCELLED") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "log page did not show cancelled log: {log_page}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn ui_forms_check_origin_and_report_errors_as_html() {
    let server = TestServer::start(1).await;
    let base = server.base_url();
    let client = no_redirect_client();

    let response = client
        .post(format!("{base}/ui/jobs"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("origin", "http://evil.example")
        .body(form_body(&[
            ("name", "evil"),
            ("description", ""),
            ("pipeline", &sample_yaml("nope")),
        ]))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = response.text().await.unwrap();
    assert!(
        body.contains("must come from this Rustkins server"),
        "{body}"
    );

    let response = client
        .post(format!("{base}/ui/jobs"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("sec-fetch-site", "cross-site")
        .body(form_body(&[
            ("name", "evil2"),
            ("description", ""),
            ("pipeline", &sample_yaml("nope")),
        ]))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // A matching Origin header is allowed.
    let response = client
        .post(format!("{base}/ui/jobs"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("origin", &base)
        .body(form_body(&[
            ("name", "good"),
            ("description", ""),
            ("pipeline", &sample_yaml("ok")),
        ]))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    // Invalid pipeline renders an HTML error page.
    let response = post_form(
        &client,
        &base,
        "/ui/jobs",
        &[
            ("name", "broken"),
            ("description", ""),
            ("pipeline", "stages: []\n"),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(content_type.starts_with("text/html"), "{content_type}");
    let body = response.text().await.unwrap();
    assert!(body.contains("at least one stage"), "{body}");

    // Deleting a job with an active build is a conflict HTML page.
    server
        .client
        .post(server.endpoint("/api/jobs"))
        .json(&sample_job("busy-ui", &[("Work", &["sleep 30"])]))
        .send()
        .await
        .unwrap();
    server
        .client
        .post(server.endpoint("/api/jobs/busy-ui/builds"))
        .send()
        .await
        .unwrap();
    wait_for_running(&client, &base, "busy-ui", 1).await;
    let response = post_form(&client, &base, "/ui/jobs/busy-ui/delete", &[]).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = response.text().await.unwrap();
    assert!(body.contains("active builds"), "{body}");
}

#[tokio::test]
async fn ui_rejects_a_pipeline_command_that_is_not_a_string() {
    // Sanity check that a YAML type error becomes a 400 page, not a panic.
    let server = TestServer::start(1).await;
    let base = server.base_url();
    let client = no_redirect_client();
    let response = post_form(
        &client,
        &base,
        "/ui/jobs",
        &[
            ("name", "bad-yaml"),
            ("description", ""),
            ("pipeline", "stages: not-a-list\n"),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.text().await.unwrap();
    assert!(body.contains("Request failed"), "{body}");
}

#[tokio::test]
async fn web_ui_pages_search_and_configure_flow_work() {
    let server = TestServer::start(1).await;
    let base = server.base_url();
    let client = no_redirect_client();

    let home = client
        .get(format!("{base}/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(home.contains("class=\"topbar\""), "{home}");
    assert!(home.contains("Dashboard"), "{home}");
    assert!(home.contains("New Item"), "{home}");
    assert!(home.contains("Manage Rustkins"), "{home}");
    assert!(home.contains("Build History"), "{home}");
    assert!(home.contains("href=\"/queue\""), "{home}");
    assert!(home.contains("Search jobs"), "{home}");

    let queue = client
        .get(format!("{base}/queue"))
        .send()
        .await
        .unwrap();
    assert_eq!(queue.status(), StatusCode::OK);
    let queue = queue.text().await.unwrap();
    assert!(queue.contains("Build Queue"), "{queue}");
    assert!(queue.contains("No builds in the queue."), "{queue}");
    assert!(queue.contains("No builds are running."), "{queue}");

    let new_item = client
        .get(format!("{base}/newJob"))
        .send()
        .await
        .unwrap();
    assert_eq!(new_item.status(), StatusCode::OK);
    let new_item = new_item.text().await.unwrap();
    assert!(new_item.contains("New Item"), "{new_item}");
    assert!(new_item.contains("Pipeline"), "{new_item}");
    assert!(new_item.contains("action=\"/ui/jobs\""), "{new_item}");
    assert!(new_item.contains("name=\"item_type\""), "{new_item}");

    let manage = client
        .get(format!("{base}/manage"))
        .send()
        .await
        .unwrap();
    assert_eq!(manage.status(), StatusCode::OK);
    let manage = manage.text().await.unwrap();
    assert!(manage.contains("Manage Rustkins"), "{manage}");
    assert!(manage.contains("System Information"), "{manage}");
    assert!(manage.contains("Authentication is off"), "{manage}");

    // The New Item form accepts the extra item_type field.
    let response = post_form(
        &client,
        &base,
        "/ui/jobs",
        &[
            ("name", "web-ui"),
            ("item_type", "pipeline"),
            ("description", "first description"),
            ("pipeline", &sample_yaml("v1")),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers().get("location").unwrap(), "/jobs/web-ui");

    let job_page = client
        .get(format!("{base}/jobs/web-ui"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(job_page.contains("Job: web-ui"), "{job_page}");
    assert!(job_page.contains("class=\"tabs\""), "{job_page}");
    assert!(job_page.contains("Configure"), "{job_page}");
    assert!(job_page.contains("first description"), "{job_page}");

    let configure = client
        .get(format!("{base}/jobs/web-ui/configure"))
        .send()
        .await
        .unwrap();
    assert_eq!(configure.status(), StatusCode::OK);
    let configure = configure.text().await.unwrap();
    assert!(configure.contains("Configure web-ui"), "{configure}");
    assert!(configure.contains("action=\"/ui/jobs/web-ui/configure\""), "{configure}");
    assert!(configure.contains("echo v1"), "{configure}");

    let response = post_form(
        &client,
        &base,
        "/ui/jobs/web-ui/configure",
        &[
            ("description", "second description"),
            ("max_concurrent", "2"),
            ("pipeline", &sample_yaml("v2")),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers().get("location").unwrap(), "/jobs/web-ui");

    let job_page = client
        .get(format!("{base}/jobs/web-ui"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(job_page.contains("second description"), "{job_page}");
    assert!(job_page.contains("At most 2 build(s)"), "{job_page}");
    assert!(job_page.contains("echo v2"), "{job_page}");

    let job_json: serde_json::Value = client
        .get(format!("{base}/api/jobs/web-ui"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(job_json["description"], "second description");
    assert_eq!(job_json["max_concurrent"], 2);
    assert_eq!(job_json["pipeline"]["stages"][0]["steps"][0]["sh"], "echo v2");

    let response = post_form(
        &client,
        &base,
        "/ui/jobs/web-ui/configure",
        &[
            ("description", "bad limit"),
            ("max_concurrent", "0"),
            ("pipeline", &sample_yaml("v3")),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.text().await.unwrap();
    assert!(body.contains("at least 1"), "{body}");

    // Search filters the dashboard.
    let search = client
        .get(format!("{base}/?q=web"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(search.contains("href=\"/jobs/web-ui\""), "{search}");
    let no_match = client
        .get(format!("{base}/?q=does-not-exist"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(no_match.contains("No jobs match"), "{no_match}");

    // A finished build shows status and weather icons.
    post_form(&client, &base, "/ui/jobs/web-ui/builds", &[]).await;
    let finished = wait_for_finished(&client, &base, "web-ui", 1).await;
    assert_eq!(finished.status, BuildStatus::Success);
    let home = client
        .get(format!("{base}/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(home.contains("ball success"), "{home}");
    assert!(home.contains("weather sunny"), "{home}");
    assert!(home.contains("Last Success"), "{home}");

    let log_page = client
        .get(format!("{base}/jobs/web-ui/builds/1/log"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(log_page.contains("Console Output"), "{log_page}");
    assert!(log_page.contains("Raw log"), "{log_page}");
    assert!(log_page.contains("v2"), "{log_page}");
}

#[tokio::test]
async fn configure_form_preserves_build_parameters() {
    let server = TestServer::start(1).await;
    let base = server.base_url();
    let client = no_redirect_client();

    let response = server
        .client
        .post(server.endpoint("/api/jobs"))
        .json(&NewJob {
            name: "param-ui".to_owned(),
            description: Some("has parameters".to_owned()),
            pipeline: common::sample_pipeline(&[("Build", &["echo param"])]),
            max_concurrent: None,
            parameters: vec![
                ParameterDef {
                    name: "version".to_owned(),
                    description: Some("Release version".to_owned()),
                    default: Some("1.0".to_owned()),
                    required: true,
                },
                ParameterDef {
                    name: "dry_run".to_owned(),
                    description: None,
                    default: None,
                    required: false,
                },
            ],
        })
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    let configure = client
        .get(format!("{base}/jobs/param-ui/configure"))
        .send()
        .await
        .unwrap();
    assert_eq!(configure.status(), StatusCode::OK);
    let configure = configure.text().await.unwrap();
    assert!(configure.contains("Build parameters are preserved"), "{configure}");

    let response = post_form(
        &client,
        &base,
        "/ui/jobs/param-ui/configure",
        &[
            ("description", "updated description"),
            ("max_concurrent", ""),
            ("pipeline", &sample_yaml("after-configure")),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers().get("location").unwrap(), "/jobs/param-ui");

    let job_json: serde_json::Value = client
        .get(format!("{base}/api/jobs/param-ui"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(job_json["description"], "updated description");
    let params = job_json["parameters"].as_array().unwrap();
    assert_eq!(params.len(), 2);
    assert_eq!(params[0]["name"], "version");
    assert_eq!(params[0]["description"], "Release version");
    assert_eq!(params[0]["default"], "1.0");
    assert_eq!(params[0]["required"], true);
    assert_eq!(params[1]["name"], "dry_run");
    assert_eq!(params[1]["required"], false);
}
