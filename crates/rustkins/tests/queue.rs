mod common;

use common::{
    TestServer, fetch_build, sample_job, sample_pipeline, wait_for_finished, wait_for_running,
};
use reqwest::StatusCode;
use rustkins::{
    BuildRecord, BuildStatus, Config, ExecutorState, NewJob, ParameterDef, QueueState,
    set_webhook_secret, spawn_server,
};
use serde_json::json;

async fn create_job(server: &TestServer, job: &NewJob) {
    let response = server
        .client
        .post(server.endpoint("/api/jobs"))
        .json(job)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "create job failed: {}",
        response.text().await.unwrap()
    );
}

#[tokio::test]
async fn queue_endpoint_reports_executors_running_and_queued_builds() {
    let server = TestServer::start(1).await;
    create_job(
        &server,
        &sample_job("slow", &[("Work", &["sleep 0.8; echo slow"])]),
    )
    .await;
    create_job(&server, &sample_job("fast", &[("Work", &["echo fast"])])).await;

    server
        .client
        .post(server.endpoint("/api/jobs/slow/builds"))
        .send()
        .await
        .unwrap();
    wait_for_running(&server.client, &server.base_url(), "slow", 1).await;
    server
        .client
        .post(server.endpoint("/api/jobs/fast/builds"))
        .send()
        .await
        .unwrap();

    let state: QueueState = server
        .client
        .get(server.endpoint("/api/queue"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        state.executors,
        ExecutorState {
            total: 1,
            busy: 1,
            idle: 0
        }
    );
    assert_eq!(state.running.len(), 1);
    assert_eq!(state.running[0].job, "slow");
    assert_eq!(state.running[0].number, 1);
    assert_eq!(state.running[0].status, BuildStatus::Running);
    assert_eq!(state.queued.len(), 1);
    assert_eq!(state.queued[0].job, "fast");
    assert_eq!(state.queued[0].number, 1);
    assert_eq!(state.queued[0].status, BuildStatus::Queued);

    let slow = wait_for_finished(&server.client, &server.base_url(), "slow", 1).await;
    let fast = wait_for_finished(&server.client, &server.base_url(), "fast", 1).await;
    assert_eq!(slow.status, BuildStatus::Success);
    assert_eq!(fast.status, BuildStatus::Success);

    let state: QueueState = server
        .client
        .get(server.endpoint("/api/queue"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        state.executors,
        ExecutorState {
            total: 1,
            busy: 0,
            idle: 1
        }
    );
    assert!(state.running.is_empty());
    assert!(state.queued.is_empty());
}

#[tokio::test]
async fn queued_builds_survive_restart_with_parameters_and_run() {
    let server = TestServer::start(1).await;
    create_job(
        &server,
        &sample_job("slow", &[("Work", &["sleep 1.0; echo slow-done"])]),
    )
    .await;
    create_job(
        &server,
        &NewJob {
            name: "waiting".to_owned(),
            description: None,
            pipeline: sample_pipeline(&[("Work", &["echo restarted-$RUSTKINS_PARAM_WHO"])]),
            max_concurrent: None,
            parameters: vec![ParameterDef {
                name: "WHO".to_owned(),
                required: true,
                default: None,
                description: None,
            }],
        },
    )
    .await;

    server
        .client
        .post(server.endpoint("/api/jobs/slow/builds"))
        .send()
        .await
        .unwrap();
    wait_for_running(&server.client, &server.base_url(), "slow", 1).await;
    let response = server
        .client
        .post(server.endpoint("/api/jobs/waiting/builds"))
        .json(&json!({"parameters": {"WHO": "bob"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let queued = fetch_build(&server.client, &server.base_url(), "waiting", 1).await;
    assert_eq!(queued.status, BuildStatus::Queued);

    let dir = server.stop().await;

    let restarted = spawn_server(Config::new(dir.path()).with_executors(1))
        .await
        .expect("restart server");
    let base = restarted.url();
    let client = reqwest::Client::new();

    let finished = wait_for_finished(&client, &base, "waiting", 1).await;
    assert_eq!(finished.status, BuildStatus::Success, "{finished:?}");
    assert_eq!(
        finished.parameters.get("WHO").map(String::as_str),
        Some("bob")
    );
    let log = client
        .get(format!("{base}/api/jobs/waiting/builds/1/log"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(log.contains("restarted-bob"), "{log}");

    let slow = fetch_build(&client, &base, "slow", 1).await;
    assert_eq!(slow.status, BuildStatus::Failed);
    assert!(
        slow.error
            .as_deref()
            .is_some_and(|message| message.contains("shutdown")),
        "{slow:?}"
    );

    restarted.shutdown().await;
}

#[tokio::test]
async fn per_job_concurrency_limit_keeps_second_build_queued_while_other_job_runs() {
    let server = TestServer::start(2).await;
    create_job(
        &server,
        &NewJob {
            name: "limited".to_owned(),
            description: None,
            pipeline: sample_pipeline(&[("Work", &["sleep 1.2; echo limited-done"])]),
            max_concurrent: Some(1),
            parameters: Vec::new(),
        },
    )
    .await;
    create_job(
        &server,
        &sample_job("other", &[("Work", &["echo other-done"])]),
    )
    .await;

    server
        .client
        .post(server.endpoint("/api/jobs/limited/builds"))
        .send()
        .await
        .unwrap();
    wait_for_running(&server.client, &server.base_url(), "limited", 1).await;
    server
        .client
        .post(server.endpoint("/api/jobs/limited/builds"))
        .send()
        .await
        .unwrap();
    server
        .client
        .post(server.endpoint("/api/jobs/other/builds"))
        .send()
        .await
        .unwrap();

    let other = wait_for_finished(&server.client, &server.base_url(), "other", 1).await;
    assert_eq!(other.status, BuildStatus::Success);

    let limited_second = fetch_build(&server.client, &server.base_url(), "limited", 2).await;
    assert_eq!(
        limited_second.status,
        BuildStatus::Queued,
        "second build of the limited job must wait: {limited_second:?}"
    );
    let state: QueueState = server
        .client
        .get(server.endpoint("/api/queue"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(state.executors.total, 2);
    assert_eq!(state.executors.busy, 1);
    assert_eq!(state.executors.idle, 1);
    assert_eq!(state.queued.len(), 1);
    assert_eq!(state.queued[0].job, "limited");
    assert_eq!(state.queued[0].number, 2);

    let limited_first = wait_for_finished(&server.client, &server.base_url(), "limited", 1).await;
    let limited_second = wait_for_finished(&server.client, &server.base_url(), "limited", 2).await;
    assert_eq!(limited_first.status, BuildStatus::Success);
    assert_eq!(limited_second.status, BuildStatus::Success);
    assert!(
        limited_second.started_at.unwrap() >= limited_first.finished_at.unwrap(),
        "limited builds overlapped"
    );

    // Zero is rejected.
    let response = server
        .client
        .post(server.endpoint("/api/jobs"))
        .json(&NewJob {
            name: "bad-limit".to_owned(),
            description: None,
            pipeline: sample_pipeline(&[("Work", &["echo hi"])]),
            max_concurrent: Some(0),
            parameters: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(
        body["error"].as_str().unwrap().contains("max_concurrent"),
        "{body}"
    );
}

#[tokio::test]
async fn build_parameters_fill_defaults_require_values_and_inject_env() {
    let server = TestServer::start(1).await;
    let job = NewJob {
        name: "param-job".to_owned(),
        description: Some("Parameter test".to_owned()),
        pipeline: sample_pipeline(&[(
            "Work",
            &[
                "echo \"name=$RUSTKINS_PARAM_NAME mode=$RUSTKINS_PARAM_MODE optional=$RUSTKINS_PARAM_OPTIONAL\"",
            ],
        )]),
        max_concurrent: None,
        parameters: vec![
            ParameterDef {
                name: "NAME".to_owned(),
                required: true,
                default: None,
                description: Some("Who to greet".to_owned()),
            },
            ParameterDef {
                name: "mode".to_owned(),
                required: false,
                default: Some("fast".to_owned()),
                description: None,
            },
            ParameterDef {
                name: "optional".to_owned(),
                required: false,
                default: None,
                description: None,
            },
        ],
    };
    create_job(&server, &job).await;

    // Job page shows parameter inputs.
    let page = server
        .client
        .get(server.endpoint("/jobs/param-job"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(page.contains("name=\"NAME\""), "{page}");
    assert!(page.contains("value=\"fast\""), "{page}");
    assert!(page.contains("Who to greet"), "{page}");

    // The home page links to the job page instead of a quick Build button
    // that would fail for a required parameter.
    let home = server
        .client
        .get(server.endpoint("/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        !home.contains("action=\"/ui/jobs/param-job/builds\""),
        "{home}"
    );
    assert!(
        home.contains("<a href=\"/jobs/param-job\">Set parameters</a>"),
        "{home}"
    );

    // Missing required parameter fails before a build is created.
    let response = server
        .client
        .post(server.endpoint("/api/jobs/param-job/builds"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("missing required parameter 'NAME'"),
        "{body}"
    );
    assert!(
        server
            .client
            .get(server.endpoint("/api/jobs/param-job/builds"))
            .send()
            .await
            .unwrap()
            .json::<Vec<BuildRecord>>()
            .await
            .unwrap()
            .is_empty()
    );

    // Required value plus default.
    let response = server
        .client
        .post(server.endpoint("/api/jobs/param-job/builds"))
        .json(&json!({"parameters": {"NAME": "Alice"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let triggered: BuildRecord = response.json().await.unwrap();
    assert_eq!(triggered.number, 1);
    assert_eq!(
        triggered.parameters.get("NAME").map(String::as_str),
        Some("Alice")
    );
    assert_eq!(
        triggered.parameters.get("mode").map(String::as_str),
        Some("fast")
    );
    assert!(!triggered.parameters.contains_key("optional"));
    let finished = wait_for_finished(&server.client, &server.base_url(), "param-job", 1).await;
    assert_eq!(finished.status, BuildStatus::Success);
    let log = server
        .client
        .get(server.endpoint("/api/jobs/param-job/builds/1/log"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(log.contains("name=Alice mode=fast optional="), "{log}");

    // Explicit value overrides the default and optional value is passed.
    let response = server
        .client
        .post(server.endpoint("/api/jobs/param-job/builds"))
        .json(&json!({"parameters": {"NAME": "Bob", "mode": "slow", "optional": "yes"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let finished = wait_for_finished(&server.client, &server.base_url(), "param-job", 2).await;
    assert_eq!(finished.status, BuildStatus::Success);
    let log = server
        .client
        .get(server.endpoint("/api/jobs/param-job/builds/2/log"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(log.contains("name=Bob mode=slow optional=yes"), "{log}");

    // Unknown parameters and invalid values are rejected.
    for payload in [
        json!({"parameters": {"other": "x"}}),
        json!({"parameters": {"BAD-NAME": "x"}}),
        json!({"parameters": {"NAME": "x".repeat(5000)}}),
    ] {
        let response = server
            .client
            .post(server.endpoint("/api/jobs/param-job/builds"))
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "payload {payload}"
        );
    }

    // UI form supplies parameters too.
    let no_redirect = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let response = no_redirect
        .post(server.endpoint("/ui/jobs/param-job/builds"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body("NAME=Web&mode=fast")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let finished = wait_for_finished(&server.client, &server.base_url(), "param-job", 3).await;
    assert_eq!(finished.status, BuildStatus::Success);
    let log = server
        .client
        .get(server.endpoint("/api/jobs/param-job/builds/3/log"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(log.contains("name=Web mode=fast"), "{log}");

    // Webhook can pass parameters.
    set_webhook_secret(server.data_dir(), "hook-secret").unwrap();
    let response = server
        .client
        .post(server.endpoint("/webhooks/git"))
        .header("x-rustkins-secret", "hook-secret")
        .json(&json!({"job": "param-job", "parameters": {"NAME": "Hook"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let finished = wait_for_finished(&server.client, &server.base_url(), "param-job", 4).await;
    assert_eq!(finished.status, BuildStatus::Success);
    let log = server
        .client
        .get(server.endpoint("/api/jobs/param-job/builds/4/log"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(log.contains("name=Hook mode=fast"), "{log}");

    // Duplicate parameter definitions are rejected.
    let response = server
        .client
        .post(server.endpoint("/api/jobs"))
        .json(&NewJob {
            name: "dup-param".to_owned(),
            description: None,
            pipeline: sample_pipeline(&[("Work", &["echo hi"])]),
            max_concurrent: None,
            parameters: vec![
                ParameterDef {
                    name: "X".to_owned(),
                    required: false,
                    default: None,
                    description: None,
                },
                ParameterDef {
                    name: "X".to_owned(),
                    required: false,
                    default: None,
                    description: None,
                },
            ],
        })
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}
