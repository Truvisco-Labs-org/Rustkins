mod common;

use std::path::Path;
use std::process::Command;

use common::{TestServer, wait_for_finished};
use reqwest::StatusCode;
use rustkins::{
    BuildRecord, BuildStatus, Config, Role, TokenStore, set_webhook_secret, spawn_server,
};
use serde_json::json;

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Rustkins Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Rustkins Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

struct Repo {
    dir: tempfile::TempDir,
    main_commit: String,
    feature_commit: String,
}

fn make_repo() -> Repo {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init"]);
    git(dir.path(), &["checkout", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "Rustkins Test"]);
    git(dir.path(), &["config", "user.email", "test@example.com"]);
    std::fs::write(dir.path().join("version.txt"), "main-content\n").unwrap();
    git(dir.path(), &["add", "version.txt"]);
    git(dir.path(), &["commit", "-m", "main commit"]);
    let main_commit = git(dir.path(), &["rev-parse", "HEAD"]);

    git(dir.path(), &["checkout", "-b", "feature"]);
    std::fs::write(dir.path().join("version.txt"), "feature-content\n").unwrap();
    git(dir.path(), &["add", "version.txt"]);
    git(dir.path(), &["commit", "-m", "feature commit"]);
    let feature_commit = git(dir.path(), &["rev-parse", "HEAD"]);
    git(dir.path(), &["checkout", "main"]);
    Repo {
        dir,
        main_commit,
        feature_commit,
    }
}

fn yaml_job(repo: &Repo) -> String {
    let url = serde_json::to_string(&repo.dir.path().to_string_lossy()).unwrap();
    format!(
        "stages:\n  - name: Build\n    steps:\n      - git:\n          url: {url}\n          branch: main\n      - sh: cat version.txt; echo \"branch=$RUSTKINS_BRANCH commit=$RUSTKINS_COMMIT\"\n"
    )
}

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
        "create job failed: {}",
        response.text().await.unwrap()
    );
}

#[tokio::test]
async fn git_step_clones_and_branch_trigger_overrides_checkout() {
    let repo = make_repo();
    let server = TestServer::start(1).await;
    create_yaml_job(&server, "gitjob", &yaml_job(&repo)).await;

    // Default trigger uses the branch in the git step.
    let response = server
        .client
        .post(server.endpoint("/api/jobs/gitjob/builds"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let queued: BuildRecord = response.json().await.unwrap();
    assert_eq!(queued.status, BuildStatus::Queued);
    let first = wait_for_finished(&server.client, &server.base_url(), "gitjob", 1).await;
    assert_eq!(first.status, BuildStatus::Success, "{first:?}");
    assert_eq!(first.number, 1);
    let log = server
        .client
        .get(server.endpoint("/api/jobs/gitjob/builds/1/log"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(log.contains("main-content"), "{log}");
    assert!(log.contains("+ git clone"), "{log}");
    assert!(server.data_dir().join("workspaces/gitjob/1/.git").exists());

    // A branch and commit on the trigger override the git step branch.
    let response = server
        .client
        .post(server.endpoint("/api/jobs/gitjob/builds"))
        .json(&json!({
            "branch": "feature",
            "commit": repo.feature_commit,
            "cause": "api request"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let triggered: BuildRecord = response.json().await.unwrap();
    assert_eq!(triggered.branch.as_deref(), Some("feature"));
    assert_eq!(
        triggered.commit.as_deref(),
        Some(repo.feature_commit.as_str())
    );
    assert_eq!(triggered.caused_by.as_deref(), Some("api request"));
    assert_eq!(triggered.number, 2);

    let second = wait_for_finished(&server.client, &server.base_url(), "gitjob", 2).await;
    assert_eq!(second.status, BuildStatus::Success, "{second:?}");
    assert_eq!(second.branch.as_deref(), Some("feature"));
    assert_eq!(second.commit.as_deref(), Some(repo.feature_commit.as_str()));
    let log = server
        .client
        .get(server.endpoint("/api/jobs/gitjob/builds/2/log"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(log.contains("feature-content"), "{log}");
    assert!(log.contains("branch=feature"), "{log}");
    assert!(
        log.contains(&format!("commit={}", repo.feature_commit)),
        "{log}"
    );

    // Invalid trigger options are rejected.
    let response = server
        .client
        .post(server.endpoint("/api/jobs/gitjob/builds"))
        .json(&json!({ "branch": "bad branch" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = server
        .client
        .post(server.endpoint("/api/jobs/gitjob/builds"))
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = server
        .client
        .post(server.endpoint("/api/jobs/gitjob/builds"))
        .json(&json!({ "unknown": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let _ = repo.main_commit;
    let _ = first;
}

#[tokio::test]
async fn git_webhook_checks_secret_and_triggers_branch_build() {
    let repo = make_repo();
    let server = TestServer::start(1).await;
    create_yaml_job(&server, "hookjob", &yaml_job(&repo)).await;
    set_webhook_secret(server.data_dir(), "hook-secret").unwrap();

    let payload = json!({
        "job": "hookjob",
        "ref": "refs/heads/feature",
        "after": repo.feature_commit
    });

    // Missing or wrong secret is rejected.
    let response = server
        .client
        .post(server.endpoint("/webhooks/git"))
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(
        body["error"].as_str().unwrap().contains("webhook secret"),
        "{body}"
    );

    let response = server
        .client
        .post(server.endpoint("/webhooks/git"))
        .header("x-rustkins-secret", "wrong")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // Correct secret queues a build with branch and commit.
    let response = server
        .client
        .post(server.endpoint("/webhooks/git"))
        .header("x-rustkins-secret", "hook-secret")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let build: BuildRecord = response.json().await.unwrap();
    assert_eq!(build.branch.as_deref(), Some("feature"));
    assert_eq!(build.commit.as_deref(), Some(repo.feature_commit.as_str()));
    assert_eq!(build.caused_by.as_deref(), Some("git webhook"));

    let finished = wait_for_finished(&server.client, &server.base_url(), "hookjob", 1).await;
    assert_eq!(finished.status, BuildStatus::Success, "{finished:?}");
    let log = server
        .client
        .get(server.endpoint("/api/jobs/hookjob/builds/1/log"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(log.contains("feature-content"), "{log}");
    assert!(log.contains("branch=feature"), "{log}");

    // Explicit branch and commit fields also work.
    let response = server
        .client
        .post(server.endpoint("/webhooks/git"))
        .header("x-rustkins-secret", "hook-secret")
        .json(&json!({
            "job": "hookjob",
            "branch": "main",
            "commit": repo.main_commit
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let finished = wait_for_finished(&server.client, &server.base_url(), "hookjob", 2).await;
    assert_eq!(finished.status, BuildStatus::Success, "{finished:?}");
    let log = server
        .client
        .get(server.endpoint("/api/jobs/hookjob/builds/2/log"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(log.contains("main-content"), "{log}");

    // Error responses for bad payloads.
    for (body, expected) in [
        (json!({"branch": "main"}), StatusCode::BAD_REQUEST),
        (
            json!({"job": "hookjob", "ref": "refs/tags/v1"}),
            StatusCode::BAD_REQUEST,
        ),
        (json!({"job": "missing-job"}), StatusCode::NOT_FOUND),
    ] {
        let response = server
            .client
            .post(server.endpoint("/webhooks/git"))
            .header("x-rustkins-secret", "hook-secret")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "payload {body}");
    }
    let response = server
        .client
        .post(server.endpoint("/webhooks/git"))
        .header("x-rustkins-secret", "hook-secret")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // Clearing the secret disables the webhook.
    assert!(rustkins::clear_webhook_secret(server.data_dir()).unwrap());
    let response = server
        .client
        .post(server.endpoint("/webhooks/git"))
        .header("x-rustkins-secret", "hook-secret")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let _ = repo.main_commit;
}

#[tokio::test]
async fn webhook_uses_its_own_secret_when_api_auth_is_enabled() {
    let repo = make_repo();
    let tmp = tempfile::tempdir().unwrap();
    let token = TokenStore::new(tmp.path())
        .create("writer", Role::Write)
        .unwrap();
    set_webhook_secret(tmp.path(), "hook-secret").unwrap();
    let server = spawn_server(Config::new(tmp.path()).with_executors(1))
        .await
        .unwrap();
    let base = server.url();
    let mut default_headers = reqwest::header::HeaderMap::new();
    default_headers.insert(
        reqwest::header::AUTHORIZATION,
        format!("Bearer {}", token.token).parse().unwrap(),
    );
    let authed = reqwest::Client::builder()
        .default_headers(default_headers)
        .build()
        .unwrap();

    // Create the job with a bearer token.
    let response = authed
        .post(format!("{base}/api/jobs/yaml?name=hookauth"))
        .bearer_auth(&token.token)
        .header("content-type", "application/yaml")
        .body(yaml_job(&repo))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    // Webhook without the secret gets the webhook error, not an auth error.
    let response = reqwest::Client::new()
        .post(format!("{base}/webhooks/git"))
        .json(&json!({"job": "hookauth", "branch": "main"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(
        body["error"].as_str().unwrap().contains("webhook secret"),
        "{body}"
    );

    // With the webhook secret, the build is accepted without an API token.
    let response = reqwest::Client::new()
        .post(format!("{base}/webhooks/git"))
        .header("x-rustkins-secret", "hook-secret")
        .json(&json!({"job": "hookauth", "branch": "main", "commit": repo.main_commit}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let finished = wait_for_finished(&authed, &base, "hookauth", 1).await;
    assert_eq!(finished.status, BuildStatus::Success, "{finished:?}");

    server.shutdown().await;
}
