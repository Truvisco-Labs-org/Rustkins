mod common;

use common::{TestServer, sample_job, wait_for_finished};
use reqwest::StatusCode;
use rustkins::{ArtifactInfo, BuildRecord, BuildStatus, NewJob};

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

#[tokio::test]
async fn declared_artifacts_are_archived_listed_and_downloadable() {
    let server = TestServer::start(1).await;
    create_yaml_job(
        &server,
        "art",
        "stages:\n  - name: Build\n    steps:\n      - sh: mkdir -p dist; printf hello > dist/report.txt; printf top > top.txt\nartifacts:\n  - dist\n  - top.txt\n  - missing.txt\n",
    )
    .await;

    let response = server
        .client
        .post(server.endpoint("/api/jobs/art/builds"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let build = wait_for_finished(&server.client, &server.base_url(), "art", 1).await;
    assert_eq!(build.status, BuildStatus::Success);

    let artifacts: Vec<ArtifactInfo> = server
        .client
        .get(server.endpoint("/api/jobs/art/builds/1/artifacts"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let paths: Vec<&str> = artifacts.iter().map(|item| item.path.as_str()).collect();
    assert_eq!(paths, ["dist/report.txt", "top.txt"]);
    assert_eq!(artifacts[0].size, 5);
    assert_eq!(artifacts[1].size, 3);

    let log = server
        .client
        .get(server.endpoint("/api/jobs/art/builds/1/log"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        log.contains("WARN: artifact not found: missing.txt"),
        "{log}"
    );

    let response = server
        .client
        .get(server.endpoint("/api/jobs/art/builds/1/artifacts/dist/report.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/octet-stream"
    );
    assert!(
        response
            .headers()
            .get("content-disposition")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("filename=\"report.txt\"")
    );
    assert_eq!(response.text().await.unwrap(), "hello");

    let response = server
        .client
        .get(server.endpoint("/api/jobs/art/builds/1/artifacts/top.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.text().await.unwrap(), "top");

    let response = server
        .client
        .get(server.endpoint("/api/jobs/art/builds/1/artifacts/nope.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(
        body["error"].as_str().unwrap().contains("artifact"),
        "{body}"
    );

    let response = server
        .client
        .get(server.endpoint("/api/jobs/art/builds/1/artifacts/bad%20name.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = server
        .client
        .get(server.endpoint("/api/jobs/art/builds/2/artifacts"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let page = server
        .client
        .get(server.endpoint("/jobs/art/builds/1"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(page.contains("Artifacts"), "{page}");
    assert!(
        page.contains("/api/jobs/art/builds/1/artifacts/dist/report.txt"),
        "{page}"
    );

    for bad in ["/etc/passwd", "../outside", "a//b", "a/./b", ""] {
        let yaml = format!(
            "stages:\n  - name: Build\n    steps:\n      - sh: echo hi\nartifacts:\n  - \"{bad}\"\n"
        );
        let response = server
            .client
            .post(server.endpoint("/api/jobs/yaml?name=bad-art"))
            .header("content-type", "application/yaml")
            .body(yaml)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "artifact path {bad:?} must be rejected"
        );
    }
}

#[tokio::test]
async fn failed_builds_still_archive_existing_artifacts() {
    let server = TestServer::start(1).await;
    let mut pipeline = sample_job(
        "partial",
        &[("Build", &["printf partial > top.txt; exit 1"])],
    )
    .pipeline;
    pipeline.artifacts = vec!["top.txt".to_owned()];
    let response = server
        .client
        .post(server.endpoint("/api/jobs"))
        .json(&NewJob {
            name: "partial".to_owned(),
            description: None,
            pipeline,
            max_concurrent: None,
            parameters: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    server
        .client
        .post(server.endpoint("/api/jobs/partial/builds"))
        .send()
        .await
        .unwrap();
    let build = wait_for_finished(&server.client, &server.base_url(), "partial", 1).await;
    assert_eq!(build.status, BuildStatus::Failed);
    let response = server
        .client
        .get(server.endpoint("/api/jobs/partial/builds/1/artifacts/top.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), "partial");
}

#[tokio::test]
async fn retention_keeps_last_n_builds_and_removes_old_files() {
    let server = TestServer::start_with(1, |config| config.with_keep_builds(2)).await;
    create_yaml_job(
        &server,
        "retain",
        "stages:\n  - name: Build\n    steps:\n      - sh: printf data > top.txt; echo built\nartifacts:\n  - top.txt\n",
    )
    .await;
    for number in 1..=3_u64 {
        let response = server
            .client
            .post(server.endpoint("/api/jobs/retain/builds"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let build = wait_for_finished(&server.client, &server.base_url(), "retain", number).await;
        assert_eq!(build.status, BuildStatus::Success);
    }

    let builds: Vec<BuildRecord> = server
        .client
        .get(server.endpoint("/api/jobs/retain/builds"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let numbers: Vec<u64> = builds.iter().map(|build| build.number).collect();
    assert_eq!(numbers, [2, 3]);

    for path in [
        "/api/jobs/retain/builds/1",
        "/api/jobs/retain/builds/1/log",
        "/api/jobs/retain/builds/1/artifacts",
    ] {
        let response = server
            .client
            .get(server.endpoint(path))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }

    let data_dir = server.data_dir();
    assert!(!data_dir.join("builds/retain/1.json").exists());
    assert!(!data_dir.join("logs/retain/1.log").exists());
    assert!(!data_dir.join("workspaces/retain/1").exists());
    assert!(!data_dir.join("artifacts/retain/1").exists());
    assert!(data_dir.join("artifacts/retain/2/top.txt").exists());
    assert!(data_dir.join("artifacts/retain/3/top.txt").exists());

    let response = server
        .client
        .post(server.endpoint("/api/jobs/retain/builds"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let build = wait_for_finished(&server.client, &server.base_url(), "retain", 4).await;
    assert_eq!(build.status, BuildStatus::Success);
    let builds: Vec<BuildRecord> = server
        .client
        .get(server.endpoint("/api/jobs/retain/builds"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let numbers: Vec<u64> = builds.iter().map(|build| build.number).collect();
    assert_eq!(numbers, [3, 4]);
}

#[tokio::test]
async fn max_log_bytes_caps_console_log() {
    let server = TestServer::start_with(1, |config| config.with_max_log_bytes(256)).await;
    let response = server
        .client
        .post(server.endpoint("/api/jobs"))
        .json(&sample_job(
            "cap",
            &[(
                "Spam",
                &[
                    "i=0; while [ $i -lt 50 ]; do echo line-long-output-$i; i=$((i+1)); done; echo LAST-MARKER",
                ],
            )],
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    server
        .client
        .post(server.endpoint("/api/jobs/cap/builds"))
        .send()
        .await
        .unwrap();
    let build = wait_for_finished(&server.client, &server.base_url(), "cap", 1).await;
    assert_eq!(build.status, BuildStatus::Success);

    let log = server
        .client
        .get(server.endpoint("/api/jobs/cap/builds/1/log"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(log.len() <= 256, "log length {} > 256: {log}", log.len());
    assert!(log.contains("line-long-output-0"), "{log}");
    assert!(log.contains("[log truncated]"), "{log}");
    assert!(
        !log.lines().any(|line| line.trim() == "LAST-MARKER"),
        "late output should be dropped: {log}"
    );
    let on_disk = std::fs::metadata(server.data_dir().join("logs/cap/1.log"))
        .unwrap()
        .len();
    assert!(on_disk <= 256, "on-disk log length {on_disk}");
}

#[tokio::test]
async fn log_cap_applies_to_shutdown_and_cancel_notes() {
    let server = TestServer::start_with(1, |config| config.with_max_log_bytes(80)).await;
    let create = |name: &str, command: &str| sample_job(name, &[("Run", &[command])]);
    for job in [
        create("slow-cap", "sleep 5"),
        create("queued-cap", "echo never"),
    ] {
        let response = server
            .client
            .post(server.endpoint("/api/jobs"))
            .json(&job)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
    }
    server
        .client
        .post(server.endpoint("/api/jobs/slow-cap/builds"))
        .send()
        .await
        .unwrap();
    common::wait_for_running(&server.client, &server.base_url(), "slow-cap", 1).await;
    server
        .client
        .post(server.endpoint("/api/jobs/queued-cap/builds"))
        .send()
        .await
        .unwrap();
    let response = server
        .client
        .post(server.endpoint("/api/jobs/queued-cap/builds/1/stop"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let queued_log = std::fs::metadata(server.data_dir().join("logs/queued-cap/1.log"))
        .unwrap()
        .len();
    assert!(queued_log <= 80, "queued cancel log length {queued_log}");

    let dir = server.stop().await;
    let stopped_log = std::fs::metadata(dir.path().join("logs/slow-cap/1.log"))
        .unwrap()
        .len();
    assert!(stopped_log <= 80, "shutdown log length {stopped_log}");
}
