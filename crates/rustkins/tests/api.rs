mod common;

use common::{
    TestServer, fetch_build, sample_job, sample_pipeline, wait_for_finished, wait_for_running,
};
use reqwest::StatusCode;
use rustkins::{BuildRecord, BuildStatus, Config, Job, JobSummary, NewJob, Pipeline};
use serde_json::json;

async fn create_job(server: &TestServer, job: &NewJob) -> Job {
    let response = server
        .client
        .post(server.endpoint("/api/jobs"))
        .json(job)
        .send()
        .await
        .expect("POST job");
    assert_eq!(response.status(), StatusCode::CREATED);
    response.json::<Job>().await.expect("parse job")
}

async fn trigger(server: &TestServer, name: &str) -> (BuildRecord, Option<String>) {
    let response = server
        .client
        .post(server.endpoint(&format!("/api/jobs/{name}/builds")))
        .send()
        .await
        .expect("trigger build");
    assert_eq!(response.status(), StatusCode::CREATED);
    let location = response
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let record = response.json::<BuildRecord>().await.expect("parse build");
    (record, location)
}

async fn fetch_log(server: &TestServer, job: &str, number: u64) -> String {
    server
        .client
        .get(server.endpoint(&format!("/api/jobs/{job}/builds/{number}/log")))
        .send()
        .await
        .expect("GET log")
        .text()
        .await
        .expect("read log")
}

#[tokio::test]
async fn health_and_version_endpoints_work() {
    let server = TestServer::start(1).await;

    let health: serde_json::Value = server
        .client
        .get(server.endpoint("/healthz"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "ok");

    let version: serde_json::Value = server
        .client
        .get(server.endpoint("/api/version"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(version["name"], "rustkins");
    assert!(
        version["version"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );
}

#[tokio::test]
async fn job_crud_lifecycle_works() {
    let server = TestServer::start(1).await;
    let job_input = NewJob {
        name: "demo".to_owned(),
        description: Some("Demo pipeline".to_owned()),
        pipeline: sample_pipeline(&[("Build", &["echo hello"]), ("Test", &["echo test"])]),
    };

    let created = create_job(&server, &job_input).await;
    assert_eq!(created.name, "demo");
    assert_eq!(created.description.as_deref(), Some("Demo pipeline"));
    assert_eq!(created.pipeline.stages.len(), 2);

    // Duplicate name is a conflict.
    let response = server
        .client
        .post(server.endpoint("/api/jobs"))
        .json(&job_input)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(
        body["error"].as_str().unwrap().contains("already exists"),
        "{body}"
    );

    // List jobs.
    let jobs: Vec<JobSummary> = server
        .client
        .get(server.endpoint("/api/jobs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].name, "demo");
    assert_eq!(jobs[0].stages, 2);
    assert_eq!(jobs[0].steps, 2);

    // Get one job.
    let fetched: Job = server
        .client
        .get(server.endpoint("/api/jobs/demo"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fetched, created);

    // Delete the job.
    let response = server
        .client
        .delete(server.endpoint("/api/jobs/demo"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let response = server
        .client
        .get(server.endpoint("/api/jobs/demo"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let jobs: Vec<JobSummary> = server
        .client
        .get(server.endpoint("/api/jobs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(jobs.is_empty());
}

#[tokio::test]
async fn invalid_jobs_are_rejected_with_400() {
    let server = TestServer::start(1).await;

    let invalid_name = sample_job("bad name", &[("Build", &["echo hi"])]);
    let response = server
        .client
        .post(server.endpoint("/api/jobs"))
        .json(&invalid_name)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(
        body["error"].as_str().unwrap().contains("may only contain"),
        "{body}"
    );

    let empty_pipeline = NewJob {
        name: "empty".to_owned(),
        description: None,
        pipeline: Pipeline { stages: vec![] },
    };
    let response = server
        .client
        .post(server.endpoint("/api/jobs"))
        .json(&empty_pipeline)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("at least one stage"),
        "{body}"
    );
}

#[tokio::test]
async fn yaml_endpoint_creates_and_runs_a_job() {
    let server = TestServer::start(1).await;
    let yaml = "stages:\n  - name: Build\n    steps:\n      - sh: echo from-yaml\n";

    let response = server
        .client
        .post(server.endpoint("/api/jobs/yaml?name=yaml-job"))
        .header("content-type", "application/yaml")
        .body(yaml)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let created: Job = response.json().await.unwrap();
    assert_eq!(created.name, "yaml-job");
    assert_eq!(created.pipeline.stages[0].name, "Build");

    // Malformed YAML is rejected.
    let response = server
        .client
        .post(server.endpoint("/api/jobs/yaml?name=broken"))
        .body("stages: [")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // Semantically invalid pipeline is rejected.
    let response = server
        .client
        .post(server.endpoint("/api/jobs/yaml?name=empty"))
        .body("stages: []\n")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("at least one stage"),
        "{body}"
    );

    // The job created from YAML runs.
    let (build, _location) = trigger(&server, "yaml-job").await;
    assert_eq!(build.number, 1);
    let finished = wait_for_finished(&server.client, &server.base_url(), "yaml-job", 1).await;
    assert_eq!(finished.status, BuildStatus::Success);
    assert!(
        fetch_log(&server, "yaml-job", 1)
            .await
            .contains("from-yaml")
    );
}

#[tokio::test]
async fn build_runs_pipeline_and_exposes_console_log() {
    let server = TestServer::start(1).await;
    let job = sample_job(
        "greet",
        &[
            (
                "Build",
                &[
                    "echo hello-$RUSTKINS_BUILD_NUMBER",
                    "echo building > result.txt",
                ],
            ),
            ("Verify", &["cat result.txt"]),
        ],
    );
    create_job(&server, &job).await;

    let (triggered, location) = trigger(&server, "greet").await;
    assert_eq!(location.as_deref(), Some("/api/jobs/greet/builds/1"));
    assert_eq!(triggered.number, 1);
    assert_eq!(triggered.status, BuildStatus::Queued);

    let finished = wait_for_finished(&server.client, &server.base_url(), "greet", 1).await;
    assert_eq!(finished.status, BuildStatus::Success);
    assert!(finished.started_at.is_some());
    assert!(finished.finished_at.is_some());
    assert!(finished.duration_ms.is_some());
    assert!(finished.error.is_none());

    let log = fetch_log(&server, "greet", 1).await;
    assert!(log.contains("=== Stage: Build ==="), "{log}");
    assert!(log.contains("hello-1"), "{log}");
    assert!(log.contains("=== Stage: Verify ==="), "{log}");
    assert!(log.contains("building"), "{log}");
    assert!(log.contains("Finished: SUCCESS"), "{log}");

    // The step ran inside the build workspace.
    let artifact = server
        .data_dir()
        .join("workspaces")
        .join("greet")
        .join("1")
        .join("result.txt");
    assert!(
        artifact.exists(),
        "expected workspace file at {}",
        artifact.display()
    );

    // Build history.
    let builds: Vec<BuildRecord> = server
        .client
        .get(server.endpoint("/api/jobs/greet/builds"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(builds.len(), 1);
    assert_eq!(builds[0].number, 1);
    assert_eq!(builds[0].status, BuildStatus::Success);

    // Second build gets the next number and sees it in the environment.
    let (second, _) = trigger(&server, "greet").await;
    assert_eq!(second.number, 2);
    let finished = wait_for_finished(&server.client, &server.base_url(), "greet", 2).await;
    assert_eq!(finished.status, BuildStatus::Success);
    assert!(fetch_log(&server, "greet", 2).await.contains("hello-2"));
}

#[tokio::test]
async fn failing_step_marks_build_failed_and_stops_later_steps() {
    let server = TestServer::start(1).await;
    create_job(
        &server,
        &sample_job(
            "fail",
            &[(
                "Check",
                &["echo before", "echo boom >&2; exit 7", "echo after"],
            )],
        ),
    )
    .await;

    trigger(&server, "fail").await;
    let finished = wait_for_finished(&server.client, &server.base_url(), "fail", 1).await;
    assert_eq!(finished.status, BuildStatus::Failed);
    let error = finished.error.as_deref().expect("error message");
    assert!(error.contains("stage 'Check'"), "{error}");
    assert!(error.contains("exited with code 7"), "{error}");

    let log = fetch_log(&server, "fail", 1).await;
    assert!(log.contains("before"), "{log}");
    assert!(log.contains("boom"), "{log}");
    assert!(!log.contains("after"), "{log}");
    assert!(log.contains("Finished: FAILURE"), "{log}");
}

#[tokio::test]
async fn single_executor_keeps_second_build_queued_until_first_finishes() {
    let server = TestServer::start(1).await;
    create_job(
        &server,
        &sample_job("slow", &[("Work", &["sleep 0.8; echo slow"])]),
    )
    .await;
    create_job(&server, &sample_job("fast", &[("Work", &["echo fast"])])).await;

    trigger(&server, "slow").await;
    trigger(&server, "fast").await;

    let running = wait_for_running(&server.client, &server.base_url(), "slow", 1).await;
    assert_eq!(running.status, BuildStatus::Running);

    let queued = fetch_build(&server.client, &server.base_url(), "fast", 1).await;
    assert_eq!(
        queued.status,
        BuildStatus::Queued,
        "second build must wait for the only executor"
    );

    let slow = wait_for_finished(&server.client, &server.base_url(), "slow", 1).await;
    let fast = wait_for_finished(&server.client, &server.base_url(), "fast", 1).await;
    assert_eq!(slow.status, BuildStatus::Success);
    assert_eq!(fast.status, BuildStatus::Success);
    assert!(
        fast.started_at.unwrap() >= slow.finished_at.unwrap(),
        "fast build started before slow build finished"
    );
}

#[tokio::test]
async fn jobs_builds_and_logs_survive_a_restart() {
    let server = TestServer::start(1).await;
    create_job(
        &server,
        &sample_job("persisted", &[("Build", &["echo stored-output"])]),
    )
    .await;
    trigger(&server, "persisted").await;
    let finished = wait_for_finished(&server.client, &server.base_url(), "persisted", 1).await;
    assert_eq!(finished.status, BuildStatus::Success);

    let dir = server.stop().await;

    let restarted = rustkins::spawn_server(Config::new(dir.path()).with_executors(1))
        .await
        .expect("restart server");
    let client = reqwest::Client::new();
    let base = restarted.url();

    let job: Job = client
        .get(format!("{base}/api/jobs/persisted"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(job.name, "persisted");

    let build = fetch_build(&client, &base, "persisted", 1).await;
    assert_eq!(build.status, BuildStatus::Success);
    let log = client
        .get(format!("{base}/api/jobs/persisted/builds/1/log"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(log.contains("stored-output"), "{log}");

    let response = client
        .post(format!("{base}/api/jobs/persisted/builds"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let next: BuildRecord = response.json().await.unwrap();
    assert_eq!(next.number, 2);
    let finished = wait_for_finished(&client, &base, "persisted", 2).await;
    assert_eq!(finished.status, BuildStatus::Success);

    restarted.abort();
}

#[tokio::test]
async fn missing_resources_return_404() {
    let server = TestServer::start(1).await;

    let response = server
        .client
        .get(server.endpoint("/api/jobs/nope"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(
        body["error"].as_str().unwrap().contains("not found"),
        "{body}"
    );

    let response = server
        .client
        .post(server.endpoint("/api/jobs/nope/builds"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    create_job(&server, &sample_job("demo", &[("Build", &["echo hi"])])).await;

    let response = server
        .client
        .get(server.endpoint("/api/jobs/demo/builds/9"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = server
        .client
        .get(server.endpoint("/api/jobs/demo/builds/9/log"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = server
        .client
        .delete(server.endpoint("/api/jobs/demo"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn deleting_a_job_with_an_active_build_is_rejected() {
    let server = TestServer::start(1).await;
    create_job(
        &server,
        &sample_job("busy", &[("Work", &["sleep 1.0; echo done"])]),
    )
    .await;

    trigger(&server, "busy").await;
    wait_for_running(&server.client, &server.base_url(), "busy", 1).await;

    let response = server
        .client
        .delete(server.endpoint("/api/jobs/busy"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(
        body["error"].as_str().unwrap().contains("active builds"),
        "{body}"
    );

    let finished = wait_for_finished(&server.client, &server.base_url(), "busy", 1).await;
    assert_eq!(finished.status, BuildStatus::Success);

    let response = server
        .client
        .delete(server.endpoint("/api/jobs/busy"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

async fn assert_json_error(response: reqwest::Response) {
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(
        content_type.starts_with("application/json"),
        "content-type was {content_type}"
    );
    let body: serde_json::Value = response.json().await.expect("JSON error body");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "{body}"
    );
}

#[tokio::test]
async fn invalid_requests_return_json_errors() {
    let server = TestServer::start(1).await;

    // Malformed JSON body.
    let response = server
        .client
        .post(server.endpoint("/api/jobs"))
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_json_error(response).await;

    // Missing required JSON field.
    let response = server
        .client
        .post(server.endpoint("/api/jobs"))
        .json(&json!({ "name": "no-pipeline" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_json_error(response).await;

    // Missing query parameter.
    let response = server
        .client
        .post(server.endpoint("/api/jobs/yaml"))
        .body("stages: []\n")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_json_error(response).await;

    // Build number is not a number.
    create_job(&server, &sample_job("demo", &[("Build", &["echo hi"])])).await;
    let response = server
        .client
        .get(server.endpoint("/api/jobs/demo/builds/not-a-number"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_json_error(response).await;
}

#[tokio::test]
async fn log_can_be_polled_while_multibyte_output_is_written() {
    let server = TestServer::start(1).await;
    let job = sample_job(
        "utf8",
        &[(
            "Speak",
            &[
                "i=0; while [ $i -lt 40 ]; do printf 'héllo € %s\\n' \"$i\"; i=$((i+1)); sleep 0.02; done",
            ],
        )],
    );
    create_job(&server, &job).await;
    trigger(&server, "utf8").await;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut saw_content = false;
    loop {
        let response = server
            .client
            .get(server.endpoint("/api/jobs/utf8/builds/1/log"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "log polling must not fail while the build runs"
        );
        let text = response.text().await.unwrap();
        if text.contains("héllo €") {
            saw_content = true;
        }

        let build = fetch_build(&server.client, &server.base_url(), "utf8", 1).await;
        if build.status.is_finished() {
            assert_eq!(build.status, BuildStatus::Success);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "utf8 build did not finish in time"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    assert!(
        saw_content,
        "log should contain multibyte output while polling"
    );
    let final_log = fetch_log(&server, "utf8", 1).await;
    assert!(final_log.contains("héllo € 39"), "{final_log}");
}

#[tokio::test]
async fn cross_origin_state_changing_requests_are_rejected() {
    let server = TestServer::start(1).await;
    create_job(
        &server,
        &sample_job("guarded", &[("Build", &["echo safe"])]),
    )
    .await;

    // A form-like cross-origin POST to the YAML endpoint must not create a job.
    let response = server
        .client
        .post(server.endpoint("/api/jobs/yaml?name=csrf"))
        .header("origin", "http://evil.example")
        .header("content-type", "text/plain")
        .body("stages:\n  - name: Build\n    steps:\n      - sh: echo csrf\n")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_json_error(response).await;

    // A cross-origin trigger must not queue a build.
    let response = server
        .client
        .post(server.endpoint("/api/jobs/guarded/builds"))
        .header("origin", "http://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_json_error(response).await;

    // `Sec-Fetch-Site: cross-site` without an Origin header is also rejected.
    let response = server
        .client
        .post(server.endpoint("/api/jobs/guarded/builds"))
        .header("sec-fetch-site", "cross-site")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_json_error(response).await;

    // Nothing was created or queued by the rejected requests.
    let response = server
        .client
        .get(server.endpoint("/api/jobs/csrf"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let builds: Vec<BuildRecord> = server
        .client
        .get(server.endpoint("/api/jobs/guarded/builds"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        builds.is_empty(),
        "rejected trigger queued a build: {builds:?}"
    );

    // Same-origin state-changing requests (Origin matches Host) are allowed.
    let origin = server.base_url();
    let response = server
        .client
        .post(server.endpoint("/api/jobs/guarded/builds"))
        .header("origin", origin)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let finished = wait_for_finished(&server.client, &server.base_url(), "guarded", 1).await;
    assert_eq!(finished.status, BuildStatus::Success);
}
