mod common;

use std::process::Command;

use common::{TestServer, sample_job, sample_pipeline, wait_for_finished, wait_for_running};
use reqwest::StatusCode;
use rustkins::{
    BuildStatus, Config, NewJob, ParameterDef, Role, TokenStore, UpdateJob, spawn_server,
};
use serde_json::json;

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
async fn put_updates_job_and_keeps_queued_builds_on_the_old_definition() {
    let server = TestServer::start(1).await;
    let response = server
        .client
        .post(server.endpoint("/api/jobs"))
        .json(&sample_job(
            "mutable",
            &[("Run", &["sleep 0.4; echo old-definition"])],
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        trigger(&server, "mutable", json!({})).await,
        StatusCode::CREATED
    );
    wait_for_running(&server.client, &server.base_url(), "mutable", 1).await;
    assert_eq!(
        trigger(&server, "mutable", json!({})).await,
        StatusCode::CREATED
    );

    let update = UpdateJob {
        description: Some("updated description".to_owned()),
        pipeline: sample_pipeline(&[("Run", &["echo \"updated-$RUSTKINS_PARAM_WHO\""])]),
        max_concurrent: Some(2),
        parameters: vec![ParameterDef {
            name: "WHO".to_owned(),
            required: true,
            default: None,
            description: Some("Name to print".to_owned()),
        }],
    };
    let response = server
        .client
        .put(server.endpoint("/api/jobs/mutable"))
        .json(&update)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let job: rustkins::Job = response.json().await.unwrap();
    assert_eq!(job.name, "mutable");
    assert_eq!(job.description.as_deref(), Some("updated description"));
    assert_eq!(job.max_concurrent, Some(2));
    assert_eq!(job.parameters.len(), 1);

    let first = wait_for_finished(&server.client, &server.base_url(), "mutable", 1).await;
    let second = wait_for_finished(&server.client, &server.base_url(), "mutable", 2).await;
    assert_eq!(first.status, BuildStatus::Success, "{first:?}");
    assert_eq!(second.status, BuildStatus::Success, "{second:?}");
    assert!(
        read_log(&server, "mutable", 1)
            .await
            .contains("old-definition")
    );
    let second_log = read_log(&server, "mutable", 2).await;
    assert!(
        second_log.contains("old-definition"),
        "queued build should keep the old definition: {second_log}"
    );

    // Missing required parameter fails after the update.
    let response = server
        .client
        .post(server.endpoint("/api/jobs/mutable/builds"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    assert_eq!(
        trigger(&server, "mutable", json!({"parameters": {"WHO": "Alice"}})).await,
        StatusCode::CREATED
    );
    let third = wait_for_finished(&server.client, &server.base_url(), "mutable", 3).await;
    assert_eq!(third.status, BuildStatus::Success, "{third:?}");
    let third_log = read_log(&server, "mutable", 3).await;
    assert!(third_log.contains("updated-Alice"), "{third_log}");

    // Missing job, invalid pipeline and unknown fields are rejected.
    let response = server
        .client
        .put(server.endpoint("/api/jobs/nope"))
        .json(&update)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = server
        .client
        .put(server.endpoint("/api/jobs/mutable"))
        .json(&json!({
            "pipeline": {"stages": []}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // NewJob also rejects unknown JSON fields.
    let response = server
        .client
        .post(server.endpoint("/api/jobs"))
        .json(&json!({
            "name": "typo-job",
            "pipeline": {"stages": [{"name": "Run", "steps": [{"sh": "echo hi"}]}]},
            "unknown_field": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let response = server
        .client
        .put(server.endpoint("/api/jobs/mutable"))
        .json(&json!({
            "name": "different",
            "pipeline": {"stages": [{"name": "Run", "steps": [{"sh": "echo hi"}]}]}
        }))
        .send()
        .await
        .unwrap();
    assert!(!response.status().is_success());
    assert_eq!(
        server
            .client
            .get(server.endpoint("/api/jobs/mutable"))
            .send()
            .await
            .unwrap()
            .json::<rustkins::Job>()
            .await
            .unwrap()
            .name,
        "mutable"
    );
}

#[tokio::test]
async fn yaml_export_round_trips_pipeline_features() {
    let server = TestServer::start(1).await;
    let yaml = "env:\n  GREETING: hi\nstages:\n  - name: Build\n    steps:\n      - name: retry me\n        sh: echo hi\n        retries: 2\n  - name: Checks\n    parallel:\n      - name: A\n        steps:\n          - sh: echo a\n      - name: B\n        steps:\n          - sh: echo b\npost:\n  always:\n    - sh: echo bye\n";
    let response = server
        .client
        .post(server.endpoint("/api/jobs/yaml?name=exported"))
        .header("content-type", "application/yaml")
        .body(yaml)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    let response = server
        .client
        .get(server.endpoint("/api/jobs/exported/yaml"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("application/yaml")
    );
    let exported = response.text().await.unwrap();
    assert!(exported.contains("retries: 2"), "{exported}");
    assert!(exported.contains("parallel:"), "{exported}");

    let response = server
        .client
        .post(server.endpoint("/api/jobs/yaml?name=imported"))
        .header("content-type", "application/yaml")
        .body(exported)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let first: rustkins::Job = server
        .client
        .get(server.endpoint("/api/jobs/exported"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let second: rustkins::Job = server
        .client
        .get(server.endpoint("/api/jobs/imported"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(first.pipeline, second.pipeline);

    let response = server
        .client
        .get(server.endpoint("/api/jobs/missing/yaml"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn build_list_paging_and_structured_json_logs() {
    let server = TestServer::start(1).await;
    let response = server
        .client
        .post(server.endpoint("/api/jobs"))
        .json(&sample_job("pager", &[("Run", &["echo hello-json"])]))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    for number in 1..=4_u64 {
        assert_eq!(
            trigger(&server, "pager", json!({})).await,
            StatusCode::CREATED
        );
        let build = wait_for_finished(&server.client, &server.base_url(), "pager", number).await;
        assert_eq!(build.status, BuildStatus::Success);
    }

    let page: Vec<rustkins::BuildRecord> = server
        .client
        .get(server.endpoint("/api/jobs/pager/builds?limit=2"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        page.iter().map(|build| build.number).collect::<Vec<_>>(),
        [1, 2]
    );

    let page: Vec<rustkins::BuildRecord> = server
        .client
        .get(server.endpoint("/api/jobs/pager/builds?limit=2&offset=2"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        page.iter().map(|build| build.number).collect::<Vec<_>>(),
        [3, 4]
    );

    let page: Vec<rustkins::BuildRecord> = server
        .client
        .get(server.endpoint("/api/jobs/pager/builds?offset=10"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(page.is_empty());

    for query in ["limit=0", "limit=501", "limit=abc", "unknown=1"] {
        let response = server
            .client
            .get(server.endpoint(&format!("/api/jobs/pager/builds?{query}")))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
    }

    let response = server
        .client
        .get(server.endpoint("/api/jobs/pager/builds/1/log?format=json"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["job"], "pager");
    assert_eq!(body["number"], 1);
    assert_eq!(body["status"], "success");
    let lines = body["lines"].as_array().unwrap();
    assert!(!lines.is_empty());
    assert_eq!(lines[0]["line"], 1);
    assert!(lines[0]["text"].is_string());
    assert!(lines.iter().any(|line| {
        line["text"]
            .as_str()
            .unwrap_or_default()
            .contains("hello-json")
    }));

    let response = server
        .client
        .get(server.endpoint("/api/jobs/pager/builds/1/log?format=text"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.text().await.unwrap().contains("hello-json"));

    let response = server
        .client
        .get(server.endpoint("/api/jobs/pager/builds/1/log?format=xml"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn metrics_endpoint_reports_jobs_executors_and_build_counts() {
    let server = TestServer::start(1).await;
    for job in ["alpha", "beta"] {
        let response = server
            .client
            .post(server.endpoint("/api/jobs"))
            .json(&sample_job(job, &[("Run", &["echo metrics"])]))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
    }
    for _ in 0..2 {
        assert_eq!(
            trigger(&server, "alpha", json!({})).await,
            StatusCode::CREATED
        );
        wait_for_finished(
            &server.client,
            &server.base_url(),
            "alpha",
            server
                .controller()
                .list_builds("alpha")
                .unwrap()
                .last()
                .unwrap()
                .number,
        )
        .await;
    }

    let response = server
        .client
        .get(server.endpoint("/metrics"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/plain")
    );
    let metrics = response.text().await.unwrap();
    assert!(metrics.contains("rustkins_jobs 2"), "{metrics}");
    assert!(metrics.contains("rustkins_executors_total 1"), "{metrics}");
    assert!(metrics.contains("rustkins_executors_busy 0"), "{metrics}");
    assert!(metrics.contains("rustkins_executors_idle 1"), "{metrics}");
    assert!(metrics.contains("rustkins_running_builds 0"), "{metrics}");
    assert!(metrics.contains("rustkins_queued_builds 0"), "{metrics}");
    assert!(
        metrics.contains("rustkins_builds_total{job=\"alpha\",status=\"success\"} 2"),
        "{metrics}"
    );
    assert!(
        metrics.contains("rustkins_builds_total{job=\"beta\",status=\"failed\"} 0"),
        "{metrics}"
    );
}

#[tokio::test]
async fn update_metrics_and_yaml_require_appropriate_roles_when_auth_is_on() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = TokenStore::new(dir.path());
    let reader = tokens.create("reader", Role::Read).unwrap();
    let writer = tokens.create("writer", Role::Write).unwrap();
    let server = spawn_server(Config::new(dir.path())).await.unwrap();
    let base = server.url();
    let client = reqwest::Client::new();

    let response = client.get(format!("{base}/metrics")).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let response = client
        .get(format!("{base}/metrics"))
        .bearer_auth(&reader.token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let job = NewJob {
        name: "secure".to_owned(),
        description: None,
        pipeline: sample_pipeline(&[("Run", &["echo hi"])]),
        max_concurrent: None,
        parameters: Vec::new(),
    };
    let response = client
        .post(format!("{base}/api/jobs"))
        .bearer_auth(&writer.token)
        .json(&job)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    let update = UpdateJob {
        description: Some("new".to_owned()),
        pipeline: sample_pipeline(&[("Run", &["echo changed"])]),
        max_concurrent: None,
        parameters: Vec::new(),
    };
    let response = client
        .put(format!("{base}/api/jobs/secure"))
        .bearer_auth(&reader.token)
        .json(&update)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let response = client
        .put(format!("{base}/api/jobs/secure"))
        .bearer_auth(&writer.token)
        .json(&update)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let response = client
        .get(format!("{base}/api/jobs/secure/yaml"))
        .bearer_auth(&reader.token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    server.shutdown().await;
}

#[test]
fn cli_rejects_zero_executors_and_bad_config_files() {
    let binary = env!("CARGO_BIN_EXE_rustkins");
    let output = Command::new(binary)
        .args(["serve", "--executors", "0"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--executors must be at least 1"),
        "{stderr}"
    );

    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("bad.json");
    std::fs::write(&bad, "{ broken").unwrap();
    let output = Command::new(binary)
        .args(["serve", "--config"])
        .arg(&bad)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid config file"), "{stderr}");

    let output = Command::new(binary)
        .args(["serve", "--config"])
        .arg(dir.path().join("missing.json"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("could not read config file"), "{stderr}");
}
