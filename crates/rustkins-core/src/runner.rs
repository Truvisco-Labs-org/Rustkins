//! Pipeline step execution and console log capture.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::condition::{evaluate_condition, parse_condition};
use crate::pipeline::{Pipeline, Stage, Step, redact_git_url};

/// Everything a pipeline run needs besides the pipeline itself.
#[derive(Debug, Clone)]
pub struct RunContext {
    pub job: String,
    pub build_number: u64,
    pub workspace: PathBuf,
    pub log_path: PathBuf,
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub parameters: BTreeMap<String, String>,
    /// Console output beyond this many bytes is dropped.
    pub max_log_bytes: u64,
    /// Static job environment variables and resolved secret values.
    pub env: BTreeMap<String, String>,
}

/// Why a pipeline did not succeed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunFailure {
    Failed(String),
    Cancelled,
}

/// Execute all stages and steps of `pipeline`.
///
/// Output goes to the build log at `ctx.log_path`. Steps run in `ctx.workspace`
/// with the `RUSTKINS_JOB`, `RUSTKINS_BUILD_NUMBER` and `RUSTKINS_WORKSPACE`
/// environment variables set. `RUSTKINS_BRANCH` and `RUSTKINS_COMMIT` are also
/// set when the build was triggered with a branch or commit.
///
/// Returns `Ok(())` when every step exits with code 0. On the first failing
/// step, later steps do not run and an error message is returned.
pub async fn run_pipeline(pipeline: &Pipeline, ctx: &RunContext) -> Result<(), String> {
    match run_pipeline_cancellable(pipeline, ctx, None).await {
        Ok(()) => Ok(()),
        Err(RunFailure::Failed(message)) => Err(message),
        Err(RunFailure::Cancelled) => Err("build was cancelled".to_owned()),
    }
}

/// Execute a pipeline and stop it when `cancel` changes to `true`.
///
/// The step process tree is killed on cancellation. The log ends with
/// `Finished: CANCELLED` in that case.
pub async fn run_pipeline_cancellable(
    pipeline: &Pipeline,
    ctx: &RunContext,
    cancel: Option<watch::Receiver<bool>>,
) -> Result<(), RunFailure> {
    let log_sink = match LogSink::open(&ctx.log_path, ctx.max_log_bytes).await {
        Ok(log) => log,
        Err(error) => {
            return Err(RunFailure::Failed(format!(
                "could not open build log: {error}"
            )));
        }
    };
    let log = log_sink.handle();

    let result = async {
        tokio::fs::create_dir_all(&ctx.workspace)
            .await
            .map_err(|error| RunFailure::Failed(format!("could not create workspace: {error}")))?;

        log.line(&format!(
            "Rustkins build #{} of '{}'",
            ctx.build_number, ctx.job
        ));
        let result = run_stages(pipeline, ctx, &log, &cancel).await;
        if matches!(result, Err(RunFailure::Cancelled)) {
            result
        } else {
            run_post_actions(pipeline, result, ctx, &log, &cancel).await
        }
    }
    .await;

    match &result {
        Ok(()) => log.line("Finished: SUCCESS"),
        Err(RunFailure::Failed(_)) => log.line("Finished: FAILURE"),
        Err(RunFailure::Cancelled) => log.line("Finished: CANCELLED"),
    }

    drop(log);
    log_sink.finish().await;
    result
}

async fn run_stages(
    pipeline: &Pipeline,
    ctx: &RunContext,
    log: &LogHandle,
    cancel: &Option<watch::Receiver<bool>>,
) -> Result<(), RunFailure> {
    for stage in &pipeline.stages {
        if is_cancelled(cancel) {
            log.line("Build cancelled");
            return Err(RunFailure::Cancelled);
        }
        if stage.parallel.is_empty() {
            log.line(&format!("=== Stage: {} ===", stage.name));
            match run_single_stage(stage, ctx, log, cancel).await {
                Ok(()) => {}
                Err(RunFailure::Cancelled) => {
                    log.line("Build cancelled");
                    return Err(RunFailure::Cancelled);
                }
                Err(failure) => return Err(failure),
            }
        } else {
            log.line(&format!("=== Parallel group: {} ===", stage.name));
            let mut tasks = JoinSet::new();
            for child in &stage.parallel {
                let child = child.clone();
                let ctx = ctx.clone();
                let log = log.clone();
                let cancel = cancel.clone();
                tasks.spawn(async move {
                    log.line(&format!("=== Stage: {} ===", child.name));
                    run_single_stage(&child, &ctx, &log, &cancel).await
                });
            }
            let mut failed: Option<RunFailure> = None;
            let mut cancelled = false;
            while let Some(joined) = tasks.join_next().await {
                let outcome = match joined {
                    Ok(result) => result,
                    Err(error) => Err(RunFailure::Failed(format!(
                        "parallel stage task failed: {error}"
                    ))),
                };
                match outcome {
                    Ok(()) => {}
                    Err(RunFailure::Cancelled) => cancelled = true,
                    Err(failure @ RunFailure::Failed(_)) => {
                        if failed.is_none() {
                            failed = Some(failure);
                        }
                    }
                }
            }
            if cancelled {
                log.line("Build cancelled");
                return Err(RunFailure::Cancelled);
            }
            if let Some(failure) = failed {
                return Err(failure);
            }
        }
    }
    Ok(())
}

async fn run_single_stage(
    stage: &Stage,
    ctx: &RunContext,
    log: &LogHandle,
    cancel: &Option<watch::Receiver<bool>>,
) -> Result<(), RunFailure> {
    for step in &stage.steps {
        if is_cancelled(cancel) {
            return Err(RunFailure::Cancelled);
        }
        let label = step.label();
        match run_step_with_retries(step, ctx, log, cancel).await {
            Ok(()) => {}
            Err(RunFailure::Cancelled) => return Err(RunFailure::Cancelled),
            Err(RunFailure::Failed(reason)) => {
                let message = format!(
                    "stage '{}', step '{}' failed: {}",
                    stage.name, label, reason
                );
                log.line(&format!("ERROR: {message}"));
                return Err(RunFailure::Failed(message));
            }
        }
    }
    Ok(())
}

async fn run_post_actions(
    pipeline: &Pipeline,
    result: Result<(), RunFailure>,
    ctx: &RunContext,
    log: &LogHandle,
    cancel: &Option<watch::Receiver<bool>>,
) -> Result<(), RunFailure> {
    let mut result = result;
    let post = &pipeline.post;
    let lists: Vec<(&str, &[Step])> = match &result {
        Ok(()) => vec![
            ("success", post.success.as_slice()),
            ("always", post.always.as_slice()),
        ],
        Err(RunFailure::Failed(_)) => vec![
            ("failure", post.failure.as_slice()),
            ("always", post.always.as_slice()),
        ],
        Err(RunFailure::Cancelled) => return Err(RunFailure::Cancelled),
    };
    for (kind, steps) in lists {
        if steps.is_empty() {
            continue;
        }
        log.line(&format!("=== Post: {kind} ==="));
        for step in steps {
            if is_cancelled(cancel) {
                log.line("Build cancelled");
                return Err(RunFailure::Cancelled);
            }
            let label = step.label();
            match run_step_with_retries(step, ctx, log, cancel).await {
                Ok(()) => {}
                Err(RunFailure::Cancelled) => {
                    log.line("Build cancelled");
                    return Err(RunFailure::Cancelled);
                }
                Err(RunFailure::Failed(reason)) => {
                    let message = format!("post '{kind}', step '{label}' failed: {reason}");
                    log.line(&format!("ERROR: {message}"));
                    if result.is_ok() {
                        result = Err(RunFailure::Failed(message));
                    }
                    break;
                }
            }
        }
    }
    result
}

async fn run_step_with_retries(
    step: &Step,
    ctx: &RunContext,
    log: &LogHandle,
    cancel: &Option<watch::Receiver<bool>>,
) -> Result<(), RunFailure> {
    let label = step.label();
    if let Some(condition) = &step.when {
        let parsed = parse_condition(condition)
            .map_err(|error| RunFailure::Failed(format!("invalid condition: {error}")))?;
        let should_run = evaluate_condition(&parsed, &|name| condition_variable(name, ctx));
        if !should_run {
            log.line(&format!("[step] {label} skipped (when {condition})"));
            return Ok(());
        }
    }
    let total = step.retries.saturating_add(1);
    for attempt in 1..=total {
        if is_cancelled(cancel) {
            return Err(RunFailure::Cancelled);
        }
        if step.retries > 0 {
            log.line(&format!("Attempt {attempt} of {total}"));
        }
        let mut cancel_local = cancel.clone();
        match run_step(step, ctx, log, cancel_local.as_mut()).await {
            Ok(()) => return Ok(()),
            Err(RunFailure::Cancelled) => return Err(RunFailure::Cancelled),
            Err(RunFailure::Failed(reason)) => {
                if attempt >= total {
                    let reason = if step.retries > 0 {
                        format!("{reason} (after {total} attempts)")
                    } else {
                        reason
                    };
                    return Err(RunFailure::Failed(reason));
                }
                log.line(&format!("Attempt {attempt} failed: {reason}; retrying"));
            }
        }
    }
    unreachable!("at least one attempt runs")
}

fn condition_variable(name: &str, ctx: &RunContext) -> Option<String> {
    match name {
        "branch" => Some(ctx.branch.clone().unwrap_or_default()),
        "commit" => Some(ctx.commit.clone().unwrap_or_default()),
        "job" => Some(ctx.job.clone()),
        "build_number" => Some(ctx.build_number.to_string()),
        _ => name
            .strip_prefix("param.")
            .or_else(|| name.strip_prefix("params."))
            .map(|rest| ctx.parameters.get(rest).cloned().unwrap_or_default())
            .or_else(|| {
                name.strip_prefix("env.")
                    .map(|rest| ctx.env.get(rest).cloned().unwrap_or_default())
            }),
    }
}

/// Run one step and wait for it to finish, time out, or be cancelled.
async fn run_step(
    step: &Step,
    ctx: &RunContext,
    log: &LogHandle,
    cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<(), RunFailure> {
    let label = step.label();
    log.line(&format!("[step] {label}"));
    let mut cancel = cancel;

    if let Some(git) = &step.git {
        let branch = ctx.branch.clone().or_else(|| git.branch.clone());
        let branch_note = branch
            .as_deref()
            .map(|name| format!(" (branch {name})"))
            .unwrap_or_default();
        log.line(&format!(
            "+ git clone {}{branch_note}",
            redact_git_url(&git.url)
        ));
        let mut clone = Command::new("git");
        clone.arg("clone");
        if let Some(depth) = git.depth {
            clone.arg("--depth").arg(depth.to_string());
        }
        if let Some(branch) = &branch {
            clone.arg("--branch").arg(branch);
        }
        clone.arg("--").arg(&git.url).arg(".");
        configure_step_command(&mut clone, ctx);
        run_process(&mut clone, step.timeout_secs, cancel.as_deref_mut(), log).await?;

        if let Some(commit) = &ctx.commit {
            log.line(&format!("+ git checkout {commit}"));
            let mut checkout = Command::new("git");
            checkout.arg("checkout").arg("--detach").arg(commit);
            configure_step_command(&mut checkout, ctx);
            run_process(&mut checkout, step.timeout_secs, cancel.as_deref_mut(), log).await?;
        }
        return Ok(());
    }

    log.line(&format!("+ {}", step.sh));
    let mut command = shell_command(&step.sh);
    configure_step_command(&mut command, ctx);
    run_process(&mut command, step.timeout_secs, cancel, log).await
}

/// Set the working directory, build environment variables and pipes for one command.
fn configure_step_command(command: &mut Command, ctx: &RunContext) {
    command
        .current_dir(&ctx.workspace)
        .env("RUSTKINS_JOB", &ctx.job)
        .env("RUSTKINS_BUILD_NUMBER", ctx.build_number.to_string())
        .env("RUSTKINS_WORKSPACE", &ctx.workspace);
    if let Some(branch) = &ctx.branch {
        command.env("RUSTKINS_BRANCH", branch);
    }
    if let Some(commit) = &ctx.commit {
        command.env("RUSTKINS_COMMIT", commit);
    }
    for (name, value) in &ctx.env {
        command.env(name, value);
    }
    for (name, value) in &ctx.parameters {
        command.env(
            format!("RUSTKINS_PARAM_{}", name.to_ascii_uppercase()),
            value,
        );
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        // Give the command its own process group so cancellation can kill its whole process tree.
        command.process_group(0);
    }
}

/// Run a prepared command, capture its output, and enforce timeout and cancellation.
async fn run_process(
    command: &mut Command,
    timeout_secs: Option<u64>,
    mut cancel: Option<&mut watch::Receiver<bool>>,
    log: &LogHandle,
) -> Result<(), RunFailure> {
    let child: Child = command
        .spawn()
        .map_err(|error| RunFailure::Failed(format!("could not start command: {error}")))?;
    let mut guard = ChildGuard::new(child);

    let stdout = guard
        .child
        .stdout
        .take()
        .ok_or_else(|| RunFailure::Failed("stdout pipe was not captured".to_owned()))?;
    let stderr = guard
        .child
        .stderr
        .take()
        .ok_or_else(|| RunFailure::Failed("stderr pipe was not captured".to_owned()))?;

    let stdout_task = tokio::spawn(pump(stdout, log.sender()));
    let stderr_task = tokio::spawn(pump(stderr, log.sender()));

    enum StepEnd {
        Done(std::io::Result<std::process::ExitStatus>),
        Cancelled,
        TimedOut,
    }

    let end = {
        let wait = guard.child.wait();
        tokio::pin!(wait);
        tokio::select! {
            result = &mut wait => StepEnd::Done(result),
            _ = wait_for_cancel(&mut cancel) => StepEnd::Cancelled,
            _ = wait_for_timeout(timeout_secs) => StepEnd::TimedOut,
        }
    };

    match end {
        StepEnd::Done(status) => {
            let status = status.map_err(|error| {
                RunFailure::Failed(format!("could not wait for command: {error}"))
            })?;
            guard.disarm();
            let _ = stdout_task.await;
            let _ = stderr_task.await;
            if status.success() {
                Ok(())
            } else {
                Err(RunFailure::Failed(match status.code() {
                    Some(code) => format!("exited with code {code}"),
                    None => "was terminated by a signal".to_owned(),
                }))
            }
        }
        StepEnd::Cancelled => {
            guard.kill_tree();
            let _ = guard.child.wait().await;
            let _ = stdout_task.await;
            let _ = stderr_task.await;
            Err(RunFailure::Cancelled)
        }
        StepEnd::TimedOut => {
            guard.kill_tree();
            let _ = guard.child.wait().await;
            let _ = stdout_task.await;
            let _ = stderr_task.await;
            let secs = timeout_secs.unwrap_or_default();
            Err(RunFailure::Failed(format!(
                "timed out after {secs} seconds"
            )))
        }
    }
}

fn is_cancelled(cancel: &Option<watch::Receiver<bool>>) -> bool {
    cancel.as_ref().is_some_and(|receiver| *receiver.borrow())
}

async fn wait_for_cancel(cancel: &mut Option<&mut watch::Receiver<bool>>) {
    match cancel.as_deref_mut() {
        Some(receiver) => loop {
            if *receiver.borrow() {
                return;
            }
            if receiver.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        },
        None => std::future::pending::<()>().await,
    }
}

async fn wait_for_timeout(timeout_secs: Option<u64>) {
    match timeout_secs {
        Some(secs) => tokio::time::sleep(Duration::from_secs(secs)).await,
        None => std::future::pending::<()>().await,
    }
}

fn shell_command(script: &str) -> Command {
    if cfg!(windows) {
        let mut command = Command::new("cmd");
        command.arg("/C").arg(script);
        command
    } else {
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        command
    }
}

/// Kills the step process tree when the runner future is dropped (cancel, shutdown, panic).
struct ChildGuard {
    child: Child,
    #[cfg(unix)]
    pgid: Option<i32>,
    armed: bool,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        #[cfg(unix)]
        let pgid = child.id().map(|id| id as i32);
        Self {
            child,
            #[cfg(unix)]
            pgid,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    /// Kill the whole step process tree, then disarm the drop guard.
    fn kill_tree(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            // SAFETY: `kill` has no memory safety requirements.
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
        let _ = self.child.start_kill();
        self.armed = false;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            // The child leads its own process group (`process_group(0)`), so a negative
            // pid kills the shell and every process it started.
            // SAFETY: `kill` has no memory safety requirements.
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
        let _ = self.child.start_kill();
    }
}

/// Copy bytes from a child pipe into the log channel until end of file.
async fn pump<R: AsyncRead + Unpin>(mut reader: R, tx: mpsc::UnboundedSender<Vec<u8>>) {
    let mut buffer = [0_u8; 4096];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => break,
            Ok(count) => {
                if tx.send(buffer[..count].to_vec()).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

/// Cloneable handle used to write lines and obtain the byte channel.
#[derive(Clone)]
struct LogHandle {
    tx: mpsc::UnboundedSender<Vec<u8>>,
}

impl LogHandle {
    fn sender(&self) -> mpsc::UnboundedSender<Vec<u8>> {
        self.tx.clone()
    }

    fn line(&self, text: &str) {
        let _ = self.tx.send(format!("{text}\n").into_bytes());
    }
}

/// Single-writer append-only log sink.
struct LogSink {
    handle: LogHandle,
    writer: JoinHandle<()>,
}

impl LogSink {
    async fn open(path: &std::path::Path, max_log_bytes: u64) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .await?;
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let marker: &'static [u8] = b"\n[log truncated]\n";
        let writer = tokio::spawn(async move {
            let (data_cap, marker_enabled) = if max_log_bytes >= marker.len() as u64 {
                (max_log_bytes - marker.len() as u64, true)
            } else {
                (max_log_bytes, false)
            };
            let mut written: u64 = 0;
            let mut full = false;
            let mut marker_written = false;
            while let Some(chunk) = rx.recv().await {
                if full {
                    continue;
                }
                let remaining = data_cap.saturating_sub(written);
                let overflow = chunk.len() as u64 > remaining;
                if remaining == 0 || overflow {
                    if remaining > 0 {
                        if file.write_all(&chunk[..remaining as usize]).await.is_err() {
                            break;
                        }
                        written += remaining;
                    }
                    full = true;
                    if marker_enabled && !marker_written {
                        if file.write_all(marker).await.is_err() {
                            break;
                        }
                        marker_written = true;
                    }
                    let _ = file.flush().await;
                    continue;
                }
                if file.write_all(&chunk).await.is_err() {
                    break;
                }
                written += chunk.len() as u64;
                let _ = file.flush().await;
            }
        });
        Ok(Self {
            handle: LogHandle { tx },
            writer,
        })
    }

    fn handle(&self) -> LogHandle {
        self.handle.clone()
    }

    async fn finish(self) {
        let LogSink { handle, writer } = self;
        drop(handle);
        let _ = writer.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{Stage, Step};

    fn pipeline(stages: &[(&str, &[&str])]) -> Pipeline {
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
                        })
                        .collect(),
                    parallel: Vec::new(),
                })
                .collect(),
            artifacts: Vec::new(),
            env: Default::default(),
            secrets: Vec::new(),
            post: Default::default(),
        }
    }

    fn context(dir: &std::path::Path, number: u64) -> RunContext {
        RunContext {
            job: "demo".to_owned(),
            build_number: number,
            workspace: dir.join("workspace"),
            log_path: dir.join("build.log"),
            branch: None,
            commit: None,
            parameters: BTreeMap::new(),
            max_log_bytes: 10 * 1024 * 1024,
            env: BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn runs_stages_in_order_and_captures_log() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path(), 7);
        let spec = pipeline(&[
            ("Build", &["echo hello", "echo building > artifact.txt"]),
            (
                "Test",
                &[
                    "cat artifact.txt",
                    "echo \"num=$RUSTKINS_BUILD_NUMBER job=$RUSTKINS_JOB\"",
                ],
            ),
        ]);

        run_pipeline(&spec, &ctx)
            .await
            .expect("pipeline should pass");

        let log = std::fs::read_to_string(&ctx.log_path).unwrap();
        assert!(log.contains("Rustkins build #7 of 'demo'"), "{log}");
        assert!(log.contains("=== Stage: Build ==="), "{log}");
        assert!(log.contains("hello"), "{log}");
        assert!(log.contains("=== Stage: Test ==="), "{log}");
        assert!(log.contains("building"), "{log}");
        assert!(log.contains("num=7 job=demo"), "{log}");
        assert!(log.contains("Finished: SUCCESS"), "{log}");
        assert!(
            log.find("=== Stage: Build ===").unwrap() < log.find("=== Stage: Test ===").unwrap()
        );
        assert!(ctx.workspace.join("artifact.txt").exists());
    }

    #[tokio::test]
    async fn failing_step_stops_pipeline_and_records_error() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path(), 1);
        let spec = pipeline(&[(
            "Check",
            &["echo before", "echo oops >&2; exit 3", "echo after"],
        )]);

        let error = run_pipeline(&spec, &ctx).await.unwrap_err();
        assert!(error.contains("stage 'Check'"), "{error}");
        assert!(error.contains("exited with code 3"), "{error}");

        let log = std::fs::read_to_string(&ctx.log_path).unwrap();
        assert!(log.contains("before"), "{log}");
        assert!(log.contains("oops"), "stderr should be captured: {log}");
        assert!(!log.contains("after"), "later steps must not run: {log}");
        assert!(log.contains("Finished: FAILURE"), "{log}");
    }

    #[tokio::test]
    async fn captures_stderr_of_successful_step() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path(), 2);
        let spec = pipeline(&[("Warn", &["echo warning-on-stderr >&2"])]);

        run_pipeline(&spec, &ctx)
            .await
            .expect("pipeline should pass");
        let log = std::fs::read_to_string(&ctx.log_path).unwrap();
        assert!(log.contains("warning-on-stderr"), "{log}");
        assert!(log.contains("Finished: SUCCESS"), "{log}");
    }

    #[tokio::test]
    async fn uses_named_step_label_in_log() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path(), 3);
        let spec = Pipeline {
            stages: vec![Stage {
                name: "Build".to_owned(),
                steps: vec![Step {
                    name: Some("compile".to_owned()),
                    sh: "echo compiling".to_owned(),
                    git: None,
                    timeout_secs: None,
                    retries: 0,
                    when: None,
                }],
                parallel: Vec::new(),
            }],
            artifacts: Vec::new(),
            env: Default::default(),
            secrets: Vec::new(),
            post: Default::default(),
        };

        run_pipeline(&spec, &ctx)
            .await
            .expect("pipeline should pass");
        let log = std::fs::read_to_string(&ctx.log_path).unwrap();
        assert!(log.contains("[step] compile"), "{log}");
    }

    #[tokio::test]
    async fn step_timeout_kills_command_and_fails() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path(), 4);
        let spec = Pipeline {
            stages: vec![Stage {
                name: "Slow".to_owned(),
                steps: vec![Step {
                    name: None,
                    sh: "sleep 30".to_owned(),
                    git: None,
                    timeout_secs: Some(1),
                    retries: 0,
                    when: None,
                }],
                parallel: Vec::new(),
            }],
            artifacts: Vec::new(),
            env: Default::default(),
            secrets: Vec::new(),
            post: Default::default(),
        };

        let started = std::time::Instant::now();
        let error = run_pipeline(&spec, &ctx).await.unwrap_err();
        assert!(error.contains("timed out after 1 seconds"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timeout took too long: {:?}",
            started.elapsed()
        );
        let log = std::fs::read_to_string(&ctx.log_path).unwrap();
        assert!(log.contains("Finished: FAILURE"), "{log}");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn runs_commands_with_cmd_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path(), 5);
        let spec = Pipeline {
            stages: vec![Stage {
                name: "Build".to_owned(),
                steps: vec![Step {
                    name: None,
                    sh: "echo hello-%RUSTKINS_JOB%-%RUSTKINS_BUILD_NUMBER%".to_owned(),
                    git: None,
                    timeout_secs: None,
                    retries: 0,
                    when: None,
                }],
                parallel: Vec::new(),
            }],
            artifacts: Vec::new(),
            env: Default::default(),
            secrets: Vec::new(),
            post: Default::default(),
        };
        run_pipeline(&spec, &ctx)
            .await
            .expect("cmd step should pass");
        let log = std::fs::read_to_string(&ctx.log_path).unwrap();
        assert!(log.contains("hello-demo-5"), "{log}");

        let failing = Pipeline {
            stages: vec![Stage {
                name: "Fail".to_owned(),
                steps: vec![Step {
                    name: None,
                    sh: "exit /b 3".to_owned(),
                    git: None,
                    timeout_secs: None,
                    retries: 0,
                    when: None,
                }],
                parallel: Vec::new(),
            }],
            artifacts: Vec::new(),
            env: Default::default(),
            secrets: Vec::new(),
            post: Default::default(),
        };
        let error = run_pipeline(&failing, &ctx).await.unwrap_err();
        assert!(error.contains("exited with code 3"), "{error}");
    }
}
