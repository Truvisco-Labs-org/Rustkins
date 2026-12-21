mod common;

use common::{TestServer, sample_pipeline, wait_for_finished};
use reqwest::StatusCode;
use rustkins::{BuildStatus, CredentialStore, CredentialValue, NewJob, SecretStore};
use serde_json::json;

async fn create_yaml_job(server: &TestServer, name: &str, yaml: &str) {
    let response = server
        .client
        .post(server.endpoint(&format!("/api/jobs/yaml?name={name}")))
        .header("content-type", "application/yaml")
        .body(yaml.to_owned())
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "create yaml job failed: {}",
        response.text().await.unwrap()
    );
}

async fn trigger(server: &TestServer, job: &str, body: serde_json::Value) -> StatusCode {
    server
        .client
        .post(server.endpoint(&format!("/api/jobs/{job}/builds")))
        .json(&body)
        .send()
        .await
        .unwrap()
        .status()
}

async fn read_log(server: &TestServer, job: &str, number: u64) -> String {
    server
        .client
        .get(server.endpoint(&format!("/api/jobs/{job}/builds/{number}/log")))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
}

#[tokio::test]
async fn step_retries_attempt_again_and_report_final_failure() {
    let server = TestServer::start(1).await;
    create_yaml_job(
        &server,
        "flaky",
        "stages:\n  - name: Test\n    steps:\n      - name: flaky\n        sh: test -f marker && echo recovered || { echo failing; touch marker; exit 1; }\n        retries: 1\n",
    )
    .await;
    assert_eq!(
        trigger(&server, "flaky", json!({})).await,
        StatusCode::CREATED
    );
    let build = wait_for_finished(&server.client, &server.base_url(), "flaky", 1).await;
    assert_eq!(build.status, BuildStatus::Success, "{build:?}");
    let log = read_log(&server, "flaky", 1).await;
    assert!(log.contains("Attempt 1 of 2"), "{log}");
    assert!(log.contains("Attempt 1 failed"), "{log}");
    assert!(log.contains("recovered"), "{log}");

    create_yaml_job(
        &server,
        "always-bad",
        "stages:\n  - name: Test\n    steps:\n      - sh: echo try; exit 4\n        retries: 2\n",
    )
    .await;
    assert_eq!(
        trigger(&server, "always-bad", json!({})).await,
        StatusCode::CREATED
    );
    let build = wait_for_finished(&server.client, &server.base_url(), "always-bad", 1).await;
    assert_eq!(build.status, BuildStatus::Failed);
    assert!(
        build
            .error
            .as_deref()
            .is_some_and(|message| message.contains("exited with code 4 (after 3 attempts)")),
        "{build:?}"
    );
    let log = read_log(&server, "always-bad", 1).await;
    assert_eq!(log.matches("+ echo try; exit 4").count(), 3, "{log}");
    assert!(log.contains("Attempt 3 of 3"), "{log}");

    let bad = server
        .client
        .post(server.endpoint("/api/jobs/yaml?name=too-many-retries"))
        .header("content-type", "application/yaml")
        .body("stages:\n  - name: Test\n    steps:\n      - sh: echo hi\n        retries: 11\n")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = bad.json().await.unwrap();
    assert!(
        body["error"].as_str().unwrap().contains("retries"),
        "{body}"
    );
}

#[tokio::test]
async fn env_and_secrets_are_injected_and_missing_secret_fails() {
    let server = TestServer::start(1).await;
    let secrets = SecretStore::new(server.data_dir());
    secrets.set("API_TOKEN", "top-secret\n").unwrap();
    secrets.set("OTHER", "other-value").unwrap();

    create_yaml_job(
        &server,
        "with-env",
        "stages:\n  - name: Run\n    steps:\n      - sh: echo \"g=$GREETING s=$API_TOKEN\"\nenv:\n  GREETING: hi\nsecrets:\n  - API_TOKEN\n",
    )
    .await;
    let job = server
        .client
        .get(server.endpoint("/api/jobs/with-env"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(job.contains("API_TOKEN"), "{job}");
    assert!(
        !job.contains("top-secret"),
        "secret value leaked in job JSON"
    );
    assert!(
        !job.contains("other-value"),
        "secret value leaked in job JSON"
    );

    assert_eq!(
        trigger(&server, "with-env", json!({})).await,
        StatusCode::CREATED
    );
    let build = wait_for_finished(&server.client, &server.base_url(), "with-env", 1).await;
    assert_eq!(build.status, BuildStatus::Success, "{build:?}");
    let log = read_log(&server, "with-env", 1).await;
    assert!(log.contains("g=hi s=top-secret"), "{log}");

    create_yaml_job(
        &server,
        "missing-secret",
        "stages:\n  - name: Run\n    steps:\n      - sh: echo should-not-start\nsecrets:\n  - NOPE\n",
    )
    .await;
    assert_eq!(
        trigger(&server, "missing-secret", json!({})).await,
        StatusCode::CREATED
    );
    let build = wait_for_finished(&server.client, &server.base_url(), "missing-secret", 1).await;
    assert_eq!(build.status, BuildStatus::Failed);
    assert!(
        build
            .error
            .as_deref()
            .is_some_and(|message| message.contains("secret 'NOPE' not found")),
        "{build:?}"
    );
    let log = read_log(&server, "missing-secret", 1).await;
    assert!(log.contains("ERROR: secret 'NOPE' not found"), "{log}");
    assert!(!log.contains("should-not-start"), "{log}");

    for (name, extra) in [
        (
            "bad-env-name",
            "stages:\n  - name: Run\n    steps:\n      - sh: echo hi\nenv:\n  RUSTKINS_JOB: x\n",
        ),
        (
            "conflict",
            "stages:\n  - name: Run\n    steps:\n      - sh: echo hi\nenv:\n  TOKEN: x\nsecrets:\n  - TOKEN\n",
        ),
        (
            "dup-secret",
            "stages:\n  - name: Run\n    steps:\n      - sh: echo hi\nsecrets:\n  - API_TOKEN\n  - API_TOKEN\n",
        ),
    ] {
        let response = server
            .client
            .post(server.endpoint(&format!("/api/jobs/yaml?name={name}")))
            .header("content-type", "application/yaml")
            .body(extra.to_owned())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{name}");
    }
}

#[tokio::test]
async fn optional_credentials_skip_missing_values_and_required_ones_fail() {
    let server = TestServer::start(1).await;
    CredentialStore::new(server.data_dir())
        .set(
            "present-optional",
            None,
            CredentialValue::SecretText("opt-value".to_owned()),
        )
        .unwrap();
    create_yaml_job(
        &server,
        "optional-creds",
        "stages:\n  - name: Run\n    steps:\n      - sh: echo \"present=${PRESENT} missing=${MISSING:-unset}\"\n        credentials:\n          - id: present-optional\n            env: PRESENT\n            optional: true\n          - id: missing-optional\n            env: MISSING\n            optional: true\n",
    )
    .await;
    assert_eq!(
        trigger(&server, "optional-creds", json!({})).await,
        StatusCode::CREATED
    );
    let build = wait_for_finished(&server.client, &server.base_url(), "optional-creds", 1).await;
    assert_eq!(build.status, BuildStatus::Success, "{build:?}");
    let log = read_log(&server, "optional-creds", 1).await;
    assert!(log.contains("present=opt-value missing=unset"), "{log}");
    assert!(
        log.contains("optional credential 'missing-optional' is not stored; skipping"),
        "{log}"
    );

    create_yaml_job(
        &server,
        "required-creds",
        "stages:\n  - name: Run\n    steps:\n      - sh: echo should-not-run\n        credentials:\n          - id: missing-required\n            env: REQUIRED\n",
    )
    .await;
    assert_eq!(
        trigger(&server, "required-creds", json!({})).await,
        StatusCode::CREATED
    );
    let build = wait_for_finished(&server.client, &server.base_url(), "required-creds", 1).await;
    assert_eq!(build.status, BuildStatus::Failed);
    assert!(
        build
            .error
            .as_deref()
            .is_some_and(|message| message.contains("credential 'missing-required' not found")),
        "{build:?}"
    );
    let log = read_log(&server, "required-creds", 1).await;
    assert!(log.contains("credential 'missing-required' not found"), "{log}");
    assert!(!log.contains("+ echo should-not-run"), "{log}");
}

#[tokio::test]
async fn parallel_stages_run_at_the_same_time_and_fail_on_branch_error() {
    let server = TestServer::start(1).await;
    create_yaml_job(
        &server,
        "parallel-ok",
        "stages:\n  - name: Prepare\n    steps:\n      - sh: echo prep\n  - name: Checks\n    parallel:\n      - name: Slow A\n        steps:\n          - sh: sleep 0.8; echo slow-a-done\n      - name: Slow B\n        steps:\n          - sh: sleep 0.8; echo slow-b-done\n",
    )
    .await;
    let started = std::time::Instant::now();
    assert_eq!(
        trigger(&server, "parallel-ok", json!({})).await,
        StatusCode::CREATED
    );
    let build = wait_for_finished(&server.client, &server.base_url(), "parallel-ok", 1).await;
    let elapsed = started.elapsed();
    assert_eq!(build.status, BuildStatus::Success, "{build:?}");
    assert!(
        elapsed.as_millis() < 1400,
        "parallel stages took {elapsed:?}"
    );
    let log = read_log(&server, "parallel-ok", 1).await;
    assert!(log.contains("=== Parallel group: Checks ==="), "{log}");
    assert!(log.contains("=== Stage: Slow A ==="), "{log}");
    assert!(log.contains("=== Stage: Slow B ==="), "{log}");
    assert!(log.contains("slow-a-done"), "{log}");
    assert!(log.contains("slow-b-done"), "{log}");

    create_yaml_job(
        &server,
        "parallel-fail",
        "stages:\n  - name: Checks\n    parallel:\n      - name: Good\n        steps:\n          - sh: sleep 0.1; echo good-done\n      - name: Bad\n        steps:\n          - sh: sleep 0.2; exit 2\n",
    )
    .await;
    assert_eq!(
        trigger(&server, "parallel-fail", json!({})).await,
        StatusCode::CREATED
    );
    let build = wait_for_finished(&server.client, &server.base_url(), "parallel-fail", 1).await;
    assert_eq!(build.status, BuildStatus::Failed);
    assert!(
        build
            .error
            .as_deref()
            .is_some_and(|message| message.contains("stage 'Bad'") && message.contains("code 2")),
        "{build:?}"
    );
    let log = read_log(&server, "parallel-fail", 1).await;
    assert!(log.contains("good-done"), "{log}");

    for (name, yaml) in [
        (
            "both",
            "stages:\n  - name: Group\n    steps:\n      - sh: echo hi\n    parallel:\n      - name: Child\n        steps:\n          - sh: echo hi\n",
        ),
        (
            "nested",
            "stages:\n  - name: Group\n    parallel:\n      - name: Child\n        parallel:\n          - name: Nested\n            steps:\n              - sh: echo hi\n",
        ),
    ] {
        let response = server
            .client
            .post(server.endpoint(&format!("/api/jobs/yaml?name={name}")))
            .header("content-type", "application/yaml")
            .body(yaml.to_owned())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{name}");
    }
}

#[tokio::test]
async fn conditions_skip_steps_based_on_branch_parameters_and_env() {
    let server = TestServer::start(1).await;
    let job = NewJob {
        name: "conditional".to_owned(),
        description: None,
        pipeline: rustkins::Pipeline {
            stages: vec![rustkins::Stage {
                name: "Deploy".to_owned(),
                steps: vec![
                    rustkins::Step {
                        name: None,
                        sh: "echo main-prod".to_owned(),
                        git: None,
                        timeout_secs: None,
                        retries: 0,
                        when: Some("branch == 'main' && param.TARGET == 'prod'".to_owned()),
                         ..Default::default()
                     },
                    rustkins::Step {
                        name: None,
                        sh: "echo dev-branch".to_owned(),
                        git: None,
                        timeout_secs: None,
                        retries: 0,
                        when: Some("branch == 'dev'".to_owned()),
                         ..Default::default()
                     },
                    rustkins::Step {
                        name: None,
                        sh: "echo deployed".to_owned(),
                        git: None,
                        timeout_secs: None,
                        retries: 0,
                        when: Some("env.DEPLOY == 'yes'".to_owned()),
                         ..Default::default()
                     },
                    rustkins::Step {
                        name: None,
                        sh: "echo not-prod".to_owned(),
                        git: None,
                        timeout_secs: None,
                        retries: 0,
                        when: Some("param.TARGET != 'prod'".to_owned()),
                         ..Default::default()
                     },
                ],
                parallel: Vec::new(),
                  ..Default::default()
              }],
            artifacts: Vec::new(),
            env: [("DEPLOY".to_owned(), "yes".to_owned())]
                .into_iter()
                .collect(),
            secrets: Vec::new(),
            post: Default::default(),
              ..Default::default()
          },
        max_concurrent: None,
        parameters: vec![rustkins::ParameterDef {
            name: "TARGET".to_owned(),
            required: false,
            default: Some("prod".to_owned()),
            description: None,
        }],
    };
    let response = server
        .client
        .post(server.endpoint("/api/jobs"))
        .json(&job)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    assert_eq!(
        trigger(&server, "conditional", json!({"branch": "main"})).await,
        StatusCode::CREATED
    );
    let build = wait_for_finished(&server.client, &server.base_url(), "conditional", 1).await;
    assert_eq!(build.status, BuildStatus::Success, "{build:?}");
    let log = read_log(&server, "conditional", 1).await;
    let lines: Vec<&str> = log.lines().map(str::trim).collect();
    assert!(lines.contains(&"main-prod"), "{log}");
    assert!(lines.contains(&"deployed"), "{log}");
    assert!(!lines.contains(&"dev-branch"), "{log}");
    assert!(!lines.contains(&"not-prod"), "{log}");
    assert!(log.contains("skipped (when branch == 'dev')"), "{log}");

    assert_eq!(
        trigger(
            &server,
            "conditional",
            json!({"branch": "dev", "parameters": {"TARGET": "dev"}})
        )
        .await,
        StatusCode::CREATED
    );
    let build = wait_for_finished(&server.client, &server.base_url(), "conditional", 2).await;
    assert_eq!(build.status, BuildStatus::Success, "{build:?}");
    let log = read_log(&server, "conditional", 2).await;
    let lines: Vec<&str> = log.lines().map(str::trim).collect();
    assert!(lines.contains(&"dev-branch"), "{log}");
    assert!(lines.contains(&"not-prod"), "{log}");
    assert!(lines.contains(&"deployed"), "{log}");
    assert!(!lines.contains(&"main-prod"), "{log}");

    let bad = server
        .client
        .post(server.endpoint("/api/jobs/yaml?name=bad-when"))
        .header("content-type", "application/yaml")
        .body("stages:\n  - name: Run\n    steps:\n      - sh: echo hi\n        when: \"branch ==\"\n")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = bad.json().await.unwrap();
    assert!(
        body["error"].as_str().unwrap().contains("condition"),
        "{body}"
    );
}

#[tokio::test]
async fn post_actions_follow_the_build_result_and_can_fail_it() {
    let server = TestServer::start(1).await;
    create_yaml_job(
        &server,
        "post-ok",
        "stages:\n  - name: Run\n    steps:\n      - sh: echo main-ok\npost:\n  success:\n    - sh: echo on-success\n  failure:\n    - sh: echo on-failure\n  always:\n    - sh: echo on-always\n",
    )
    .await;
    assert_eq!(
        trigger(&server, "post-ok", json!({})).await,
        StatusCode::CREATED
    );
    let build = wait_for_finished(&server.client, &server.base_url(), "post-ok", 1).await;
    assert_eq!(build.status, BuildStatus::Success, "{build:?}");
    let log = read_log(&server, "post-ok", 1).await;
    assert!(log.contains("main-ok"), "{log}");
    assert!(log.contains("=== Post: success ==="), "{log}");
    assert!(log.contains("on-success"), "{log}");
    assert!(log.contains("=== Post: always ==="), "{log}");
    assert!(log.contains("on-always"), "{log}");
    assert!(!log.contains("on-failure"), "{log}");

    create_yaml_job(
        &server,
        "post-fail",
        "stages:\n  - name: Run\n    steps:\n      - sh: echo main-fail; exit 1\npost:\n  success:\n    - sh: echo on-success\n  failure:\n    - sh: echo on-failure\n  always:\n    - sh: echo on-always\n",
    )
    .await;
    assert_eq!(
        trigger(&server, "post-fail", json!({})).await,
        StatusCode::CREATED
    );
    let build = wait_for_finished(&server.client, &server.base_url(), "post-fail", 1).await;
    assert_eq!(build.status, BuildStatus::Failed);
    assert!(
        build
            .error
            .as_deref()
            .is_some_and(|message| message.contains("main-fail") || message.contains("code 1")),
        "{build:?}"
    );
    let log = read_log(&server, "post-fail", 1).await;
    assert!(log.contains("=== Post: failure ==="), "{log}");
    assert!(log.contains("on-failure"), "{log}");
    assert!(log.contains("on-always"), "{log}");
    assert!(!log.contains("on-success"), "{log}");

    create_yaml_job(
        &server,
        "post-breaks",
        "stages:\n  - name: Run\n    steps:\n      - sh: echo main-ok\npost:\n  success:\n    - sh: echo post-start; exit 7\n  always:\n    - sh: echo always-runs\n",
    )
    .await;
    assert_eq!(
        trigger(&server, "post-breaks", json!({})).await,
        StatusCode::CREATED
    );
    let build = wait_for_finished(&server.client, &server.base_url(), "post-breaks", 1).await;
    assert_eq!(build.status, BuildStatus::Failed);
    assert!(
        build
            .error
            .as_deref()
            .is_some_and(|message| message.contains("post 'success'")
                && message.contains("code 7")),
        "{build:?}"
    );
    let log = read_log(&server, "post-breaks", 1).await;
    assert!(log.contains("always-runs"), "{log}");
    assert!(log.contains("Finished: FAILURE"), "{log}");

    let bad = server
        .client
        .post(server.endpoint("/api/jobs/yaml?name=bad-post"))
        .header("content-type", "application/yaml")
        .body("stages:\n  - name: Run\n    steps:\n      - sh: echo hi\npost:\n  sometimes:\n    - sh: echo hi\n")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    // Keep the helper pipeline builder used by other tests valid.
    let _ = sample_pipeline(&[("Run", &["echo hi"])]);
}
