mod common;

use std::fmt;

use common::{
    TestServer, fetch_build, pipeline_from_command_rows, pipeline_from_stage_rows,
    wait_for_finished, wait_for_running,
};
use cucumber::{World as _, gherkin::Step, given, then, when};
use reqwest::StatusCode;
use rustkins::{BuildRecord, BuildStatus, JobSummary, NewJob, Pipeline};

#[derive(cucumber::World)]
pub struct ApiWorld {
    server: Option<TestServer>,
    client: reqwest::Client,
    last_status: Option<u16>,
    last_error: Option<String>,
    last_job: Option<serde_json::Value>,
    last_body: Option<String>,
    last_build: Option<BuildRecord>,
    last_log: Option<String>,
    builds_triggered: Vec<(String, u64)>,
    second_build: Option<BuildRecord>,
}

impl fmt::Debug for ApiWorld {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiWorld")
            .field("last_status", &self.last_status)
            .field("last_error", &self.last_error)
            .field("builds_triggered", &self.builds_triggered)
            .finish_non_exhaustive()
    }
}

impl Default for ApiWorld {
    fn default() -> Self {
        Self {
            server: None,
            client: reqwest::Client::new(),
            last_status: None,
            last_error: None,
            last_job: None,
            last_body: None,
            last_build: None,
            last_log: None,
            builds_triggered: Vec::new(),
            second_build: None,
        }
    }
}

impl ApiWorld {
    fn endpoint(&self, path: &str) -> String {
        self.server
            .as_ref()
            .expect("server is running")
            .endpoint(path)
    }

    fn base_url(&self) -> String {
        self.server.as_ref().expect("server is running").base_url()
    }

    fn web_url(&self) -> String {
        self.server.as_ref().expect("server is running").web_url()
    }

    fn web_endpoint(&self, path: &str) -> String {
        self.server
            .as_ref()
            .expect("server is running")
            .web_endpoint(path)
    }

    async fn post_job(&mut self, name: &str, pipeline: Pipeline) {
        let response = self
            .client
            .post(self.endpoint("/api/jobs"))
            .json(&NewJob {
                name: name.to_owned(),
                description: None,
                pipeline,
            })
            .send()
            .await
            .expect("POST /api/jobs");
        self.record(response).await;
    }

    async fn record(&mut self, response: reqwest::Response) {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        self.last_status = Some(status.as_u16());
        let parsed: Option<serde_json::Value> = serde_json::from_str(&text).ok();
        self.last_error = parsed
            .as_ref()
            .and_then(|value| value.get("error"))
            .and_then(|value| value.as_str())
            .map(str::to_owned);
        self.last_job = parsed;
        self.last_body = Some(text);
    }

    fn last_build_ref(&self) -> (String, u64) {
        let build = self.last_build.as_ref().expect("a build was triggered");
        (build.job.clone(), build.number)
    }
}

fn table_rows(step: &Step) -> Vec<Vec<String>> {
    step.table
        .as_ref()
        .expect("step must have a data table")
        .rows
        .clone()
}

fn reset_world(world: &mut ApiWorld) {
    world.builds_triggered.clear();
    world.second_build = None;
    world.last_build = None;
    world.last_log = None;
    world.last_status = None;
    world.last_error = None;
    world.last_job = None;
    world.last_body = None;
}

async fn start_test_controller(world: &mut ApiWorld) {
    reset_world(world);
    world.server = Some(TestServer::start(1).await);
}

#[given(expr = "a running Rustkins controller")]
async fn start_controller(world: &mut ApiWorld) {
    start_test_controller(world).await;
}

#[given(expr = "a running Rustkins controller with a web frontend")]
async fn start_controller_with_web(world: &mut ApiWorld) {
    reset_world(world);
    world.server = Some(TestServer::start_with_web(1).await);
}

#[given(expr = "a running Rustkins controller with one executor")]
async fn start_controller_with_one_executor(world: &mut ApiWorld) {
    start_test_controller(world).await;
}

#[given(expr = "a job {string} with stages:")]
async fn given_job_with_stages(world: &mut ApiWorld, name: String, step: &Step) {
    let pipeline = pipeline_from_stage_rows(&table_rows(step));
    world.post_job(&name, pipeline).await;
    assert_eq!(
        world.last_status,
        Some(201),
        "job setup failed: {:?}",
        world.last_error
    );
}

#[given(expr = "a job {string} with one stage {string} and commands:")]
async fn given_job_with_one_stage(world: &mut ApiWorld, name: String, stage: String, step: &Step) {
    let pipeline = pipeline_from_command_rows(&stage, &table_rows(step));
    world.post_job(&name, pipeline).await;
    assert_eq!(
        world.last_status,
        Some(201),
        "job setup failed: {:?}",
        world.last_error
    );
}

#[when(expr = "I create a job {string} with stages:")]
async fn create_job_with_stages(world: &mut ApiWorld, name: String, step: &Step) {
    let pipeline = pipeline_from_stage_rows(&table_rows(step));
    world.post_job(&name, pipeline).await;
}

#[when(expr = "I create a job {string} with no stages")]
async fn create_job_with_no_stages(world: &mut ApiWorld, name: String) {
    world.post_job(&name, Pipeline { stages: vec![] }).await;
}

#[then(expr = "the response status is {int}")]
async fn response_status_is(world: &mut ApiWorld, expected: u16) {
    assert_eq!(
        world.last_status,
        Some(expected),
        "unexpected response; error: {:?}",
        world.last_error
    );
}

#[then(expr = "the error message mentions {string}")]
async fn error_message_mentions(world: &mut ApiWorld, needle: String) {
    let error = world
        .last_error
        .as_deref()
        .unwrap_or_else(|| panic!("no error message in response body: {:?}", world.last_job));
    assert!(
        error.contains(&needle),
        "error '{error}' does not mention '{needle}'"
    );
}

#[then(expr = "the job {string} appears in the job list")]
async fn job_appears_in_list(world: &mut ApiWorld, name: String) {
    let response = world
        .client
        .get(world.endpoint("/api/jobs"))
        .send()
        .await
        .expect("GET /api/jobs");
    assert_eq!(response.status(), StatusCode::OK);
    let jobs: Vec<JobSummary> = response.json().await.expect("parse job list");
    assert!(
        jobs.iter().any(|job| job.name == name),
        "job '{name}' missing from {jobs:?}"
    );
}

#[when(expr = "I delete the job {string}")]
async fn delete_job(world: &mut ApiWorld, name: String) {
    let response = world
        .client
        .delete(world.endpoint(&format!("/api/jobs/{name}")))
        .send()
        .await
        .expect("DELETE job");
    world.record(response).await;
}

#[then(expr = "requesting the job {string} returns {int}")]
async fn requesting_job_returns(world: &mut ApiWorld, name: String, expected: u16) {
    let response = world
        .client
        .get(world.endpoint(&format!("/api/jobs/{name}")))
        .send()
        .await
        .expect("GET job");
    assert_eq!(response.status().as_u16(), expected);
}

#[when(expr = "I trigger a build of {string}")]
async fn trigger_build(world: &mut ApiWorld, name: String) {
    let response = world
        .client
        .post(world.endpoint(&format!("/api/jobs/{name}/builds")))
        .send()
        .await
        .expect("POST build");
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "triggering build failed with {status}: {text}"
    );
    let build: BuildRecord = serde_json::from_str(&text).expect("parse build");
    assert_eq!(build.status, BuildStatus::Queued);
    world
        .builds_triggered
        .push((build.job.clone(), build.number));
    world.last_build = Some(build);
}

#[when(expr = "I wait for the build to finish")]
async fn wait_for_build_to_finish(world: &mut ApiWorld) {
    let (job, number) = world.last_build_ref();
    let base = world.base_url();
    let finished = wait_for_finished(&world.client, &base, &job, number).await;
    let log = world
        .client
        .get(world.endpoint(&format!("/api/jobs/{job}/builds/{number}/log")))
        .send()
        .await
        .expect("GET log")
        .text()
        .await
        .expect("read log");
    world.last_log = Some(log);
    world.last_build = Some(finished);
}

#[then(expr = "the build status is {string}")]
async fn build_status_is(world: &mut ApiWorld, expected: String) {
    let build = world.last_build.as_ref().expect("a build was triggered");
    assert_eq!(
        build.status.to_string(),
        expected,
        "unexpected build state: {build:?}"
    );
}

#[then(expr = "the build log contains {string}")]
async fn build_log_contains(world: &mut ApiWorld, needle: String) {
    let log = world.last_log.as_deref().expect("log was fetched");
    assert!(
        log.contains(&needle),
        "log does not contain '{needle}':\n{log}"
    );
}

#[then(expr = "the build log does not contain {string}")]
async fn build_log_does_not_contain(world: &mut ApiWorld, needle: String) {
    let log = world.last_log.as_deref().expect("log was fetched");
    assert!(
        !log.contains(&needle),
        "log unexpectedly contains '{needle}':\n{log}"
    );
}

#[then(expr = "the build error mentions {string}")]
async fn build_error_mentions(world: &mut ApiWorld, needle: String) {
    let build = world.last_build.as_ref().expect("a build was triggered");
    let error = build
        .error
        .as_deref()
        .unwrap_or_else(|| panic!("build has no error: {build:?}"));
    assert!(
        error.contains(&needle),
        "error '{error}' does not mention '{needle}'"
    );
}

#[when(expr = "I wait for the first build to start")]
async fn wait_for_first_build_to_start(world: &mut ApiWorld) {
    let (job, number) = world
        .builds_triggered
        .first()
        .cloned()
        .expect("first build was triggered");
    let base = world.base_url();
    let running = wait_for_running(&world.client, &base, &job, number).await;
    assert_eq!(
        running.status,
        BuildStatus::Running,
        "first build did not reach running state: {running:?}"
    );
}

#[then(expr = "the second build is queued")]
async fn second_build_is_queued(world: &mut ApiWorld) {
    let (job, number) = world
        .builds_triggered
        .get(1)
        .cloned()
        .expect("second build was triggered");
    let base = world.base_url();
    let build = fetch_build(&world.client, &base, &job, number).await;
    assert_eq!(
        build.status,
        BuildStatus::Queued,
        "second build should wait in the queue: {build:?}"
    );
}

#[when(expr = "I wait for the second build to finish")]
async fn wait_for_second_build_to_finish(world: &mut ApiWorld) {
    let (job, number) = world
        .builds_triggered
        .get(1)
        .cloned()
        .expect("second build was triggered");
    let base = world.base_url();
    let finished = wait_for_finished(&world.client, &base, &job, number).await;
    world.second_build = Some(finished);
}

#[then(expr = "the second build status is {string}")]
async fn second_build_status_is(world: &mut ApiWorld, expected: String) {
    let build = world.second_build.as_ref().expect("second build finished");
    assert_eq!(
        build.status.to_string(),
        expected,
        "unexpected second build state: {build:?}"
    );
}

#[then(expr = "the first build finishes before the second build starts")]
async fn first_build_finishes_before_second_starts(world: &mut ApiWorld) {
    let (job, number) = world
        .builds_triggered
        .first()
        .cloned()
        .expect("first build was triggered");
    let base = world.base_url();
    let first = wait_for_finished(&world.client, &base, &job, number).await;
    let second = world.second_build.as_ref().expect("second build finished");
    let first_finished = first.finished_at.expect("first build has finished_at");
    let second_started = second.started_at.expect("second build has started_at");
    assert!(
        first_finished <= second_started,
        "first build finished at {first_finished}, second started at {second_started}"
    );
}

#[when(expr = "I open the web frontend home page")]
async fn open_web_home_page(world: &mut ApiWorld) {
    let response = world
        .client
        .get(world.web_endpoint("/"))
        .send()
        .await
        .expect("GET web frontend home page");
    world.record(response).await;
}

#[then(expr = "the page contains {string}")]
async fn page_contains(world: &mut ApiWorld, needle: String) {
    let body = world
        .last_body
        .as_deref()
        .expect("a page response was recorded");
    assert!(
        body.contains(&needle),
        "page does not contain '{needle}':\n{body}"
    );
}

#[when(expr = "I trigger a build of {string} through the web frontend")]
async fn trigger_build_via_web(world: &mut ApiWorld, name: String) {
    let response = world
        .client
        .post(world.web_endpoint(&format!("/api/jobs/{name}/builds")))
        .send()
        .await
        .expect("POST build through web frontend");
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "triggering build through the web frontend failed with {status}: {text}"
    );
    let build: BuildRecord = serde_json::from_str(&text).expect("parse build");
    world
        .builds_triggered
        .push((build.job.clone(), build.number));
    world.last_build = Some(build);
}

#[when(expr = "I wait for the build to finish through the web frontend")]
async fn wait_for_build_via_web(world: &mut ApiWorld) {
    let (job, number) = world.last_build_ref();
    let base = world.web_url();
    let finished = wait_for_finished(&world.client, &base, &job, number).await;
    let log = world
        .client
        .get(world.web_endpoint(&format!("/api/jobs/{job}/builds/{number}/log")))
        .send()
        .await
        .expect("GET log through web frontend")
        .text()
        .await
        .expect("read log");
    world.last_log = Some(log);
    world.last_build = Some(finished);
}

#[when(expr = "I request the job {string} through the web frontend")]
async fn request_job_via_web(world: &mut ApiWorld, name: String) {
    let response = world
        .client
        .get(world.web_endpoint(&format!("/api/jobs/{name}")))
        .send()
        .await
        .expect("GET job through web frontend");
    world.record(response).await;
}

#[tokio::main]
async fn main() {
    ApiWorld::run("tests/features").await;
}
