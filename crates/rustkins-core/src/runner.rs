//! Pipeline step execution and console log capture.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::auth::generate_random_hex;
use crate::condition::{evaluate_condition, parse_condition};
use crate::credentials::{CredentialStore, CredentialValue, resolve_credential_reference};
use crate::error::RustkinsError;
use crate::pipeline::{
    GitSpec, Matrix, Pipeline, PostActions, Stage, Step, redact_git_url, validate_env_name,
};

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
    /// Data directory that holds stored credentials.
    pub data_dir: PathBuf,
    /// Environment variables exported by earlier steps.
    pub runtime_env: Arc<Mutex<BTreeMap<String, String>>>,
}

/// Workspace file that steps can append `KEY=VALUE` lines to so later steps see them.
const RUNTIME_ENV_FILE: &str = ".rustkins-env";

/// Copy the context and fold in variables exported by earlier steps.
fn merged_context(ctx: &RunContext) -> RunContext {
    let mut merged = ctx.clone();
    if let Ok(runtime) = ctx.runtime_env.lock() {
        for (name, value) in runtime.iter() {
            merged.env.insert(name.clone(), value.clone());
        }
    }
    merged
}

/// Read new exported variables from the workspace env file and keep them for later steps.
fn merge_runtime_env_file(ctx: &RunContext) {
    let path = ctx.workspace.join(RUNTIME_ENV_FILE);
    let Ok(content) = std::fs::read_to_string(path) else {
        return;
    };
    let mut updates = BTreeMap::new();
    for line in content.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if validate_env_name(name).is_err() {
            continue;
        }
        updates.insert(name.to_owned(), value.to_owned());
    }
    if !updates.is_empty()
        && let Ok(mut runtime) = ctx.runtime_env.lock()
    {
        runtime.extend(updates);
    }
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
            run_post_actions(&pipeline.post, result, ctx, &log, &cancel).await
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
    run_stage_list(&pipeline.stages, ctx, log, cancel).await
}

fn run_stage_list<'a>(
    stages: &'a [Stage],
    ctx: &'a RunContext,
    log: &'a LogHandle,
    cancel: &'a Option<watch::Receiver<bool>>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), RunFailure>> + Send + 'a>> {
    Box::pin(async move {
    for stage in stages {
        if is_cancelled(cancel) {
            log.line("Build cancelled");
            return Err(RunFailure::Cancelled);
        }
        let effective = merged_context(ctx);
        let ctx = &effective;
        if !stage_condition_met(stage, ctx, log)? {
            continue;
        }
        if let Some(matrix) = &stage.matrix {
            run_matrix_stage(stage, matrix, ctx, log, cancel).await?;
            continue;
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
                    if !stage_condition_met(&child, &ctx, &log)? {
                        return Ok(());
                    }
                    log.line(&format!("=== Stage: {} ===", child.name));
                    run_single_stage(&child, &ctx, &log, &cancel).await
                });
            }
            let outcome = collect_parallel_tasks(tasks, log, "parallel stage task").await;
            if outcome.is_err() {
                return outcome;
            }
        }
    }
    Ok(())
    })
}

fn stage_condition_met(
    stage: &Stage,
    ctx: &RunContext,
    log: &LogHandle,
) -> Result<bool, RunFailure> {
    let Some(condition) = &stage.when else {
        return Ok(true);
    };
    let parsed = parse_condition(condition)
        .map_err(|error| RunFailure::Failed(format!("invalid condition: {error}")))?;
    let should_run = evaluate_condition(&parsed, &|name| condition_variable(name, ctx));
    if !should_run {
        log.line(&format!(
            "=== Stage: {} (skipped: when {}) ===",
            stage.name, condition
        ));
    }
    Ok(should_run)
}

fn matrix_combinations(matrix: &Matrix) -> Vec<BTreeMap<String, String>> {
    let mut combos: Vec<BTreeMap<String, String>> = vec![BTreeMap::new()];
    for axis in &matrix.axes {
        let mut next = Vec::with_capacity(combos.len() * axis.values.len());
        for combo in &combos {
            for value in &axis.values {
                let mut entry = combo.clone();
                entry.insert(axis.name.clone(), value.clone());
                next.push(entry);
            }
        }
        combos = next;
    }
    combos
}

async fn run_matrix_stage(
    stage: &Stage,
    matrix: &Matrix,
    ctx: &RunContext,
    log: &LogHandle,
    cancel: &Option<watch::Receiver<bool>>,
) -> Result<(), RunFailure> {
    let combos = matrix_combinations(matrix);
    log.line(&format!(
        "=== Matrix stage: {} ({} combination{}) ===",
        stage.name,
        combos.len(),
        if combos.len() == 1 { "" } else { "s" }
    ));
    let mut tasks = JoinSet::new();
    for combo in combos {
        let matrix = matrix.clone();
        let ctx = ctx.clone();
        let log = log.clone();
        let cancel = cancel.clone();
        let stage_name = stage.name.clone();
        tasks.spawn(async move {
            let label = combo
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join(", ");
            log.line(&format!("=== Matrix: {} [{label}] ===", stage_name));
            let mut combo_ctx = ctx;
            combo_ctx.env.extend(combo);
            let outcome = run_stage_list(&matrix.stages, &combo_ctx, &log, &cancel).await;
            run_post_actions(&matrix.post, outcome, &combo_ctx, &log, &cancel).await
        });
    }
    collect_parallel_tasks(tasks, log, "matrix task").await
}

async fn collect_parallel_tasks(
    mut tasks: JoinSet<Result<(), RunFailure>>,
    log: &LogHandle,
    kind: &str,
) -> Result<(), RunFailure> {
    let mut failed: Option<RunFailure> = None;
    let mut cancelled = false;
    while let Some(joined) = tasks.join_next().await {
        let outcome = match joined {
            Ok(result) => result,
            Err(error) => Err(RunFailure::Failed(format!("{kind} failed: {error}"))),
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
    post: &PostActions,
    result: Result<(), RunFailure>,
    ctx: &RunContext,
    log: &LogHandle,
    cancel: &Option<watch::Receiver<bool>>,
) -> Result<(), RunFailure> {
    let mut result = result;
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
    let effective = merged_context(ctx);
    let ctx = &effective;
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
                name.strip_prefix("env.").map(|rest| {
                    if let Some(value) = ctx.env.get(rest) {
                        return value.clone();
                    }
                    match rest {
                        "BRANCH_NAME" => ctx.branch.clone().unwrap_or_default(),
                        "GIT_COMMIT" => ctx.commit.clone().unwrap_or_default(),
                        "JOB_NAME" => ctx.job.clone(),
                        "BUILD_NUMBER" => ctx.build_number.to_string(),
                        "WORKSPACE" => ctx.workspace.to_string_lossy().into_owned(),
                        _ => String::new(),
                    }
                })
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
    let effective = merged_context(ctx);
    let ctx = &effective;
    let mut guard = prepare_step_env(step, ctx)?;
    for id in &guard.skipped_optional {
        log.line(&format!(
            "[step] optional credential '{id}' is not stored; skipping"
        ));
    }
    if let Some(git) = &step.git {
        prepare_git_auth(git, ctx, &mut guard)?;
    }
    let workdir = match &step.dir {
        Some(dir) => ctx.workspace.join(dir),
        None => ctx.workspace.clone(),
    };
    tokio::fs::create_dir_all(&workdir).await.map_err(|error| {
        RunFailure::Failed(format!(
            "could not create directory '{}': {error}",
            workdir.display()
        ))
    })?;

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
        configure_step_command(&mut clone, ctx, step, &guard, &workdir);
        run_process(&mut clone, step.timeout_secs, cancel.as_deref_mut(), log).await?;

        if let Some(commit) = &ctx.commit {
            log.line(&format!("+ git checkout {commit}"));
            let mut checkout = Command::new("git");
            checkout.arg("checkout").arg("--detach").arg(commit);
            configure_step_command(&mut checkout, ctx, step, &guard, &workdir);
            run_process(&mut checkout, step.timeout_secs, cancel.as_deref_mut(), log).await?;
        }
        return Ok(());
    }

    log.line(&format!("+ {}", step.sh));
    let mut command = shell_command(&step.sh);
    configure_step_command(&mut command, ctx, step, &guard, &workdir);
    let result = run_process(&mut command, step.timeout_secs, cancel, log).await;
    merge_runtime_env_file(ctx);
    result
}

/// Temporary credentials and SSH agent owned by one step run.
#[derive(Default)]
struct StepEnvGuard {
    extra_env: BTreeMap<String, String>,
    skipped_optional: Vec<String>,
    temp_dir: Option<PathBuf>,
    agent_pid: Option<i32>,
}

impl StepEnvGuard {
    fn ensure_temp_dir(&mut self) -> Result<PathBuf, RunFailure> {
        if let Some(dir) = &self.temp_dir {
            return Ok(dir.clone());
        }
        let suffix = generate_random_hex(8).map_err(|error| {
            RunFailure::Failed(format!("could not create temp credential name: {error}"))
        })?;
        let dir = std::env::temp_dir().join(format!(
            "rustkins-cred-{}-{suffix}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).map_err(|error| {
            RunFailure::Failed(format!("could not create credential temp dir: {error}"))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        self.temp_dir = Some(dir.clone());
        Ok(dir)
    }
}

impl Drop for StepEnvGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.agent_pid.take() {
            // SAFETY: `kill` has no memory safety requirements.
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
        if let Some(dir) = self.temp_dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn sanitize_file_part(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "credential".to_owned()
    } else {
        cleaned
    }
}

fn write_private_file(path: &Path, content: &str) -> Result<(), RunFailure> {
    std::fs::write(path, content)
        .map_err(|error| RunFailure::Failed(format!("could not write credential file: {error}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(
            |error| RunFailure::Failed(format!("could not protect credential file: {error}")),
        )?;
    }
    Ok(())
}

fn key_with_newline(key: &str) -> String {
    if key.ends_with('\n') {
        key.to_owned()
    } else {
        format!("{key}\n")
    }
}

fn resolve_credential_id(
    reference: &str,
    ctx: &RunContext,
    optional: bool,
) -> Result<Option<String>, RunFailure> {
    let id = resolve_credential_reference(reference, &ctx.parameters, &ctx.env);
    if id.trim().is_empty() {
        if optional {
            return Ok(None);
        }
        return Err(RunFailure::Failed(format!(
            "credential reference '{reference}' resolved to an empty id"
        )));
    }
    Ok(Some(id))
}

fn load_credential(store: &CredentialStore, id: &str) -> Result<CredentialValue, RunFailure> {
    store.get(id).map_err(|error| RunFailure::Failed(error.to_string()))
}

fn prepare_step_env(step: &Step, ctx: &RunContext) -> Result<StepEnvGuard, RunFailure> {
    let mut guard = StepEnvGuard::default();
    let store = CredentialStore::new(&ctx.data_dir);
    for binding in &step.credentials {
        let Some(id) = resolve_credential_id(&binding.id, ctx, binding.optional)? else {
            continue;
        };
        let value = match store.get(&id) {
            Ok(value) => value,
            Err(RustkinsError::CredentialNotFound(_)) if binding.optional => {
                guard.skipped_optional.push(id);
                continue;
            }
            Err(error) => return Err(RunFailure::Failed(error.to_string())),
        };
        match value {
            CredentialValue::SecretText(secret) => {
                let variable = binding.env.as_deref().ok_or_else(|| {
                    RunFailure::Failed(format!(
                        "credential '{id}' is secret-text; the binding needs 'env'"
                    ))
                })?;
                guard.extra_env.insert(variable.to_owned(), secret);
            }
            CredentialValue::SecretFile(content) => {
                let variable = binding.env.as_deref().ok_or_else(|| {
                    RunFailure::Failed(format!(
                        "credential '{id}' is a secret file; the binding needs 'env'"
                    ))
                })?;
                let dir = guard.ensure_temp_dir()?;
                let path = dir.join(format!("secret-{}", sanitize_file_part(&id)));
                write_private_file(&path, &content)?;
                guard
                    .extra_env
                    .insert(variable.to_owned(), path.to_string_lossy().into_owned());
            }
            CredentialValue::UsernamePassword { username, password } => {
                let user_var = binding.username_env.as_deref().ok_or_else(|| {
                    RunFailure::Failed(format!(
                        "credential '{id}' is username/password; the binding needs 'username_env'"
                    ))
                })?;
                let pass_var = binding.password_env.as_deref().ok_or_else(|| {
                    RunFailure::Failed(format!(
                        "credential '{id}' is username/password; the binding needs 'password_env'"
                    ))
                })?;
                guard.extra_env.insert(user_var.to_owned(), username);
                guard.extra_env.insert(pass_var.to_owned(), password);
            }
            CredentialValue::SshPrivateKey {
                username,
                private_key,
            } => {
                let key_var = binding.key_file_env.as_deref().ok_or_else(|| {
                    RunFailure::Failed(format!(
                        "credential '{id}' is an SSH key; the binding needs 'key_file_env'"
                    ))
                })?;
                let dir = guard.ensure_temp_dir()?;
                let path = dir.join(format!("key-{}", sanitize_file_part(&id)));
                write_private_file(&path, &key_with_newline(&private_key))?;
                guard
                    .extra_env
                    .insert(key_var.to_owned(), path.to_string_lossy().into_owned());
                if let (Some(user_var), Some(username)) =
                    (binding.username_env.as_deref(), username)
                {
                    guard.extra_env.insert(user_var.to_owned(), username);
                }
            }
        }
    }
    if !step.ssh_agent.is_empty() {
        start_ssh_agent(step, ctx, &store, &mut guard)?;
    }
    Ok(guard)
}

#[cfg(not(unix))]
fn start_ssh_agent(
    _step: &Step,
    _ctx: &RunContext,
    _store: &CredentialStore,
    _guard: &mut StepEnvGuard,
) -> Result<(), RunFailure> {
    Err(RunFailure::Failed(
        "ssh_agent is only supported on Unix hosts".to_owned(),
    ))
}

#[cfg(unix)]
fn start_ssh_agent(
    step: &Step,
    ctx: &RunContext,
    store: &CredentialStore,
    guard: &mut StepEnvGuard,
) -> Result<(), RunFailure> {
    let output = std::process::Command::new("ssh-agent")
        .arg("-s")
        .output()
        .map_err(|error| RunFailure::Failed(format!("could not start ssh-agent: {error}")))?;
    if !output.status.success() {
        return Err(RunFailure::Failed(format!(
            "ssh-agent failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut sock = None;
    let mut pid_raw = None;
    for part in stdout.split([';', '\n']) {
        if let Some((key, value)) = part.trim().split_once('=') {
            match key.trim() {
                "SSH_AUTH_SOCK" => sock = Some(value.trim().to_owned()),
                "SSH_AGENT_PID" => pid_raw = Some(value.trim().to_owned()),
                _ => {}
            }
        }
    }
    let (Some(sock), Some(pid_raw)) = (sock, pid_raw) else {
        return Err(RunFailure::Failed(
            "could not parse ssh-agent output".to_owned(),
        ));
    };
    let pid: i32 = pid_raw
        .parse()
        .map_err(|_| RunFailure::Failed("ssh-agent returned an invalid process id".to_owned()))?;
    guard.agent_pid = Some(pid);
    let dir = guard.ensure_temp_dir()?;
    for reference in &step.ssh_agent {
        let Some(id) = resolve_credential_id(reference, ctx, false)? else {
            continue;
        };
        let private_key = match load_credential(store, &id)? {
            CredentialValue::SshPrivateKey { private_key, .. } => private_key,
            other => {
                return Err(RunFailure::Failed(format!(
                    "ssh_agent credential '{id}' must be ssh-private-key, not {}",
                    other.kind().as_str()
                )));
            }
        };
        let path = dir.join(format!("agent-{}", sanitize_file_part(&id)));
        write_private_file(&path, &key_with_newline(&private_key))?;
        let add = std::process::Command::new("ssh-add")
            .arg(&path)
            .env("SSH_AUTH_SOCK", &sock)
            .env("SSH_AGENT_PID", &pid_raw)
            .output()
            .map_err(|error| RunFailure::Failed(format!("could not run ssh-add: {error}")))?;
        if !add.status.success() {
            return Err(RunFailure::Failed(format!(
                "ssh-add failed for credential '{id}': {}",
                String::from_utf8_lossy(&add.stderr).trim()
            )));
        }
    }
    guard.extra_env.insert("SSH_AUTH_SOCK".to_owned(), sock);
    guard.extra_env.insert("SSH_AGENT_PID".to_owned(), pid_raw);
    Ok(())
}

fn prepare_git_auth(
    git: &GitSpec,
    ctx: &RunContext,
    guard: &mut StepEnvGuard,
) -> Result<(), RunFailure> {
    let Some(reference) = &git.credentials else {
        return Ok(());
    };
    let Some(id) = resolve_credential_id(reference, ctx, false)? else {
        return Ok(());
    };
    let store = CredentialStore::new(&ctx.data_dir);
    let value = load_credential(&store, &id)?;
    let is_http = git.url.starts_with("http://") || git.url.starts_with("https://");
    match value {
        CredentialValue::SshPrivateKey { private_key, .. } => {
            let dir = guard.ensure_temp_dir()?;
            let path = dir.join(format!("git-key-{}", sanitize_file_part(&id)));
            write_private_file(&path, &key_with_newline(&private_key))?;
            guard.extra_env.insert(
                "GIT_SSH_COMMAND".to_owned(),
                format!(
                    "ssh -i '{}' -o IdentitiesOnly=yes -o StrictHostKeyChecking=accept-new",
                    path.display()
                ),
            );
            guard
                .extra_env
                .insert("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());
            Ok(())
        }
        CredentialValue::SecretText(secret) if is_http => {
            let user = if git.url.contains("gitlab") {
                "oauth2"
            } else {
                "x-access-token"
            };
            setup_git_askpass(guard, user, &secret)
        }
        CredentialValue::UsernamePassword { username, password } if is_http => {
            setup_git_askpass(guard, &username, &password)
        }
        CredentialValue::SecretText(_) | CredentialValue::UsernamePassword { .. } => {
            Err(RunFailure::Failed(format!(
                "git credential '{id}' needs an http(s) repository URL"
            )))
        }
        CredentialValue::SecretFile(_) => Err(RunFailure::Failed(format!(
            "git credential '{id}' cannot be a secret file"
        ))),
    }
}

fn setup_git_askpass(
    guard: &mut StepEnvGuard,
    username: &str,
    password: &str,
) -> Result<(), RunFailure> {
    let dir = guard.ensure_temp_dir()?;
    let script = dir.join("git-askpass.sh");
    let body = "#!/bin/sh\ncase \"$1\" in\n  Username*) printf '%s\\n' \"$RUSTKINS_GIT_USERNAME\" ;;\n  *) printf '%s\\n' \"$RUSTKINS_GIT_PASSWORD\" ;;\nesac\n";
    std::fs::write(&script, body)
        .map_err(|error| RunFailure::Failed(format!("could not write git askpass helper: {error}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).map_err(
            |error| RunFailure::Failed(format!("could not protect git askpass helper: {error}")),
        )?;
    }
    guard
        .extra_env
        .insert("GIT_ASKPASS".to_owned(), script.to_string_lossy().into_owned());
    guard
        .extra_env
        .insert("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());
    guard
        .extra_env
        .insert("RUSTKINS_GIT_USERNAME".to_owned(), username.to_owned());
    guard
        .extra_env
        .insert("RUSTKINS_GIT_PASSWORD".to_owned(), password.to_owned());
    Ok(())
}

/// Set the working directory, build environment variables and pipes for one command.
fn configure_step_command(
    command: &mut Command,
    ctx: &RunContext,
    step: &Step,
    guard: &StepEnvGuard,
    workdir: &Path,
) {
    command
        .current_dir(workdir)
        .env("RUSTKINS_JOB", &ctx.job)
        .env("RUSTKINS_BUILD_NUMBER", ctx.build_number.to_string())
        .env("RUSTKINS_WORKSPACE", &ctx.workspace)
        .env("RUSTKINS_ENV_FILE", ctx.workspace.join(RUNTIME_ENV_FILE))
        .env("WORKSPACE", &ctx.workspace)
        .env("JOB_NAME", &ctx.job)
        .env("BUILD_NUMBER", ctx.build_number.to_string())
        .env(
            "BUILD_TAG",
            format!("rustkins-{}-{}", ctx.job, ctx.build_number),
        );
    if let Some(branch) = &ctx.branch {
        command
            .env("RUSTKINS_BRANCH", branch)
            .env("BRANCH_NAME", branch);
    }
    if let Some(commit) = &ctx.commit {
        command.env("RUSTKINS_COMMIT", commit).env("GIT_COMMIT", commit);
    }
    for (name, value) in &ctx.parameters {
        if validate_env_name(name).is_ok() {
            command.env(name, value);
        }
    }
    for (name, value) in &ctx.env {
        command.env(name, value);
    }
    for (name, value) in &step.env {
        command.env(name, value);
    }
    for (name, value) in &guard.extra_env {
        command.env(name, value);
    }
    for (name, value) in &ctx.parameters {
        command.env(format!("RUSTKINS_PARAM_{}", name.to_ascii_uppercase()), value);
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
            data_dir: dir.to_path_buf(),
            runtime_env: Default::default(),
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
                      ..Default::default()
                  }],
                parallel: Vec::new(),
                  ..Default::default()
              }],
            artifacts: Vec::new(),
            env: Default::default(),
            secrets: Vec::new(),
            post: Default::default(),
                ..Default::default()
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
                      ..Default::default()
                  }],
                parallel: Vec::new(),
                  ..Default::default()
              }],
            artifacts: Vec::new(),
            env: Default::default(),
            secrets: Vec::new(),
            post: Default::default(),
                ..Default::default()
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

    #[tokio::test]
    async fn runtime_env_file_exports_variables_to_later_stages() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path(), 6);
        let spec = Pipeline {
            stages: vec![
                Stage {
                    name: "Resolve".to_owned(),
                    steps: vec![
                        Step {
                            name: None,
                            sh: "printf 'DEPLOY_ENV=preview\\nPREVIEW_DATABASE_URL=postgres://example/db\\n' >> \"$RUSTKINS_ENV_FILE\"".to_owned(),
                            ..Default::default()
                        },
                        Step {
                            name: None,
                            when: Some("env.DEPLOY_ENV == 'preview'".to_owned()),
                            sh: "echo same-stage-step-when-ok".to_owned(),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                Stage {
                    name: "Preview only".to_owned(),
                    when: Some("env.DEPLOY_ENV == 'preview'".to_owned()),
                    steps: vec![Step {
                        name: None,
                        sh: "printf 'db=%s env=%s\\n' \"$PREVIEW_DATABASE_URL\" \"$DEPLOY_ENV\"".to_owned(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                Stage {
                    name: "Production only".to_owned(),
                    when: Some("env.DEPLOY_ENV == 'production'".to_owned()),
                    steps: vec![Step {
                        name: None,
                        sh: "echo should-not-run".to_owned(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        run_pipeline(&spec, &ctx)
            .await
            .expect("pipeline should pass");
        let log = std::fs::read_to_string(&ctx.log_path).unwrap();
        assert!(log.contains("db=postgres://example/db env=preview"), "{log}");
        assert!(log.contains("same-stage-step-when-ok"), "{log}");
        assert!(!log.contains("should-not-run"), "{log}");
        assert!(log.contains("skipped: when env.DEPLOY_ENV == 'production'"), "{log}");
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
