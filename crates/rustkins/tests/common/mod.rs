#![allow(dead_code)]

use std::path::Path;
use std::time::Duration;

use reqwest::Client;
use rustkins::{
    BuildRecord, BuildStatus, Config, Controller, NewJob, Pipeline, RunningServer, Stage, Step,
    spawn_server,
};
use tempfile::TempDir;

/// A Rustkins server on an ephemeral port with its own temporary data directory.
pub struct TestServer {
    tmp: Option<TempDir>,
    server: Option<RunningServer>,
    pub client: Client,
}

impl TestServer {
    pub async fn start(executors: usize) -> Self {
        Self::start_with(executors, |config| config).await
    }

    pub async fn start_with(executors: usize, configure: impl FnOnce(Config) -> Config) -> Self {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let config = configure(Config::new(tmp.path()).with_executors(executors));
        let server = spawn_server(config).await.expect("start Rustkins server");
        Self {
            tmp: Some(tmp),
            server: Some(server),
            client: Client::new(),
        }
    }

    pub fn base_url(&self) -> String {
        self.server.as_ref().expect("server is running").url()
    }

    pub fn endpoint(&self, path: &str) -> String {
        format!("{}{}", self.base_url(), path)
    }

    pub fn controller(&self) -> &Controller {
        &self.server.as_ref().expect("server is running").controller
    }

    pub fn data_dir(&self) -> &Path {
        self.tmp.as_ref().expect("data dir exists").path()
    }

    /// Stop the HTTP server and controller, and keep the data directory alive (for restart tests).
    pub async fn stop(mut self) -> TempDir {
        if let Some(server) = self.server.take() {
            server.shutdown().await;
        }
        self.tmp.take().expect("data dir exists")
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(server) = self.server.take() {
            server.abort();
        }
    }
}

pub fn sample_pipeline(stages: &[(&str, &[&str])]) -> Pipeline {
    Pipeline {
        stages: stages
            .iter()
            .map(|(name, commands)| Stage {
                name: (*name).to_owned(),
                steps: commands
                    .iter()
                    .map(|command| Step {
                        name: None,
                        sh: (*command).to_owned(),
                        git: None,
                        timeout_secs: None,
                        retries: 0,
                        when: None,
                          ..Default::default()
                      })
                    .collect(),
                parallel: Vec::new(),
                   ..Default::default()
               })
            .collect(),
        artifacts: Vec::new(),
        env: Default::default(),
        secrets: Vec::new(),
        post: Default::default(),
         ..Default::default()
     }
}

pub fn sample_job(name: &str, stages: &[(&str, &[&str])]) -> NewJob {
    NewJob {
        name: name.to_owned(),
        description: None,
        pipeline: sample_pipeline(stages),
        max_concurrent: None,
        parameters: Vec::new(),
    }
}

/// Build a pipeline from Gherkin table rows shaped `[stage, command]`.
/// The first row is the header and is skipped.
pub fn pipeline_from_stage_rows(rows: &[Vec<String>]) -> Pipeline {
    let mut stages: Vec<Stage> = Vec::new();
    for row in rows.iter().skip(1) {
        assert!(
            row.len() >= 2,
            "stage table row must have two columns: {row:?}"
        );
        let stage_name = &row[0];
        let command = &row[1];
        match stages.iter_mut().find(|stage| &stage.name == stage_name) {
            Some(stage) => stage.steps.push(Step {
                name: None,
                sh: command.clone(),
                git: None,
                timeout_secs: None,
                retries: 0,
                when: None,
                   ..Default::default()
               }),
            None => stages.push(Stage {
                name: stage_name.clone(),
                steps: vec![Step {
                    name: None,
                    sh: command.clone(),
                    git: None,
                    timeout_secs: None,
                    retries: 0,
                    when: None,
                      ..Default::default()
                  }],
                parallel: Vec::new(),
                   ..Default::default()
               }),
        }
    }
    Pipeline {
        stages,
        artifacts: Vec::new(),
        env: Default::default(),
        secrets: Vec::new(),
        post: Default::default(),
         ..Default::default()
     }
}

/// Build a single-stage pipeline from Gherkin table rows shaped `[command]`.
/// The first row is the header and is skipped.
pub fn pipeline_from_command_rows(stage_name: &str, rows: &[Vec<String>]) -> Pipeline {
    let steps = rows
        .iter()
        .skip(1)
        .map(|row| {
            assert!(!row.is_empty(), "command table row must have a column");
            Step {
                name: None,
                sh: row[0].clone(),
                git: None,
                timeout_secs: None,
                retries: 0,
                when: None,
                 ..Default::default()
             }
        })
        .collect();
    Pipeline {
        stages: vec![Stage {
            name: stage_name.to_owned(),
            steps,
            parallel: Vec::new(),
              ..Default::default()
          }],
        artifacts: Vec::new(),
        env: Default::default(),
        secrets: Vec::new(),
        post: Default::default(),
         ..Default::default()
     }
}

pub async fn fetch_build(client: &Client, base_url: &str, job: &str, number: u64) -> BuildRecord {
    let response = client
        .get(format!("{base_url}/api/jobs/{job}/builds/{number}"))
        .send()
        .await
        .expect("GET build");
    assert!(
        response.status().is_success(),
        "GET build failed with {}",
        response.status()
    );
    response
        .json::<BuildRecord>()
        .await
        .expect("parse build record")
}

pub async fn wait_for_finished(
    client: &Client,
    base_url: &str,
    job: &str,
    number: u64,
) -> BuildRecord {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let build = fetch_build(client, base_url, job, number).await;
        if build.status.is_finished() {
            return build;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "build {job}#{number} did not finish in time: {build:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

pub async fn wait_for_running(
    client: &Client,
    base_url: &str,
    job: &str,
    number: u64,
) -> BuildRecord {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let build = fetch_build(client, base_url, job, number).await;
        if build.status != BuildStatus::Queued {
            return build;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "build {job}#{number} did not start in time: {build:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
