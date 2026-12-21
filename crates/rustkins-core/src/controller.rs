//! Controller: owns jobs, builds, the queue and the executor workers.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use crate::error::{Result, RustkinsError};
use crate::model::{
    ArtifactInfo, BuildRecord, BuildStatus, ExecutorState, Job, JobSummary, NewJob, ParameterDef,
    QueueState, TriggerOptions, UpdateJob,
};
use crate::credentials::{CredentialStore, CredentialValue, resolve_credential_reference};
use crate::runner::{RunContext, RunFailure, run_pipeline_cancellable};
use crate::secrets::SecretStore;
use crate::store::Store;

/// Controller configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Directory for jobs, builds, logs and workspaces.
    pub data_dir: PathBuf,
    /// Maximum number of builds that run at the same time.
    pub executors: usize,
    /// Allow a non-local listen address when no API tokens are configured.
    pub allow_anonymous: bool,
    /// Keep at most this many finished builds per job (`None` keeps all).
    pub keep_builds: Option<usize>,
    /// Maximum number of console log bytes to write for a build.
    pub max_log_bytes: u64,
}

/// Default number of finished builds kept per job.
pub const DEFAULT_KEEP_BUILDS: usize = 20;
/// Default console log size limit (10 MiB).
pub const DEFAULT_MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

impl Config {
    /// Create a configuration with one executor.
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            executors: 1,
            allow_anonymous: false,
            keep_builds: Some(DEFAULT_KEEP_BUILDS),
            max_log_bytes: DEFAULT_MAX_LOG_BYTES,
        }
    }

    /// Set the number of executor slots (minimum 1).
    pub fn with_executors(mut self, executors: usize) -> Self {
        self.executors = executors.max(1);
        self
    }

    /// Allow a non-local listen address when authentication is off.
    pub fn with_allow_anonymous(mut self, allow: bool) -> Self {
        self.allow_anonymous = allow;
        self
    }

    /// Set how many finished builds each job keeps (minimum 1).
    pub fn with_keep_builds(mut self, keep: usize) -> Self {
        self.keep_builds = Some(keep.max(1));
        self
    }

    /// Set the console log size limit in bytes (minimum 1).
    pub fn with_max_log_bytes(mut self, bytes: u64) -> Self {
        self.max_log_bytes = bytes.max(1);
        self
    }
}

/// Handle to the running controller. Cheap to clone and safe to share.
#[derive(Clone)]
pub struct Controller {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    jobs: RwLock<HashMap<String, Job>>,
    builds: Mutex<HashMap<String, BTreeMap<u64, BuildRecord>>>,
    scheduler: Mutex<SchedulerState>,
    queue_notify: Notify,
    executor_count: usize,
    cancellations: Mutex<HashMap<(String, u64), watch::Sender<bool>>>,
    closed: AtomicBool,
    workers: Mutex<Vec<JoinHandle<()>>>,
    keep_builds: Option<usize>,
    max_log_bytes: u64,
}

#[derive(Default)]
struct SchedulerState {
    queue: VecDeque<QueuedBuild>,
    running: HashMap<String, usize>,
}

struct QueuedBuild {
    job: Job,
    number: u64,
}

impl Controller {
    /// Load state from disk, recover interrupted builds and start executor workers.
    ///
    /// Must be called inside a Tokio runtime.
    pub async fn start(config: Config) -> Result<Self> {
        let store = Store::new(&config.data_dir)?;
        let max_log_bytes = config.max_log_bytes.max(1);

        let mut jobs = HashMap::new();
        for job in store.load_jobs()? {
            jobs.insert(job.name.clone(), job);
        }

        let mut builds: HashMap<String, BTreeMap<u64, BuildRecord>> = HashMap::new();
        let mut requeue = Vec::new();
        for job_name in jobs.keys() {
            let mut map = BTreeMap::new();
            for mut build in store.load_builds(job_name)? {
                match build.status {
                    BuildStatus::Running => {
                        build.mark_finished(
                            false,
                            Some("interrupted by controller restart".to_owned()),
                        );
                        store.save_build(&build)?;
                        append_log_note(
                            &store,
                            &build,
                            "interrupted by controller restart",
                            "Finished: FAILURE",
                            max_log_bytes,
                        )?;
                    }
                    BuildStatus::Queued => {
                        requeue.push((build.queued_at, job_name.clone(), build.number));
                    }
                    _ => {}
                }
                map.insert(build.number, build);
            }
            builds.insert(job_name.clone(), map);
        }

        let executor_count = config.executors.max(1);
        let inner = Arc::new(Inner {
            store,
            jobs: RwLock::new(jobs),
            builds: Mutex::new(builds),
            scheduler: Mutex::new(SchedulerState::default()),
            queue_notify: Notify::new(),
            executor_count,
            cancellations: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            workers: Mutex::new(Vec::new()),
            keep_builds: config.keep_builds,
            max_log_bytes,
        });

        // Put builds that were queued before the restart back in the queue in
        // their original queue order.
        requeue.sort_by_key(|(queued_at, _, _)| *queued_at);
        {
            let jobs = inner.jobs.read().expect("jobs lock poisoned");
            let mut scheduler = inner.scheduler.lock().expect("scheduler lock poisoned");
            for (_, job_name, number) in requeue {
                if let Some(job) = jobs.get(&job_name) {
                    scheduler.queue.push_back(QueuedBuild {
                        job: job.clone(),
                        number,
                    });
                }
            }
        }

        for _ in 0..executor_count {
            let worker_inner = Arc::clone(&inner);
            let handle = tokio::spawn(worker_loop(worker_inner));
            inner
                .workers
                .lock()
                .expect("workers lock poisoned")
                .push(handle);
        }

        Ok(Self { inner })
    }

    /// Data directory used by this controller.
    pub fn data_dir(&self) -> &std::path::Path {
        self.inner.store.root()
    }

    /// List all jobs, sorted by name.
    pub fn list_jobs(&self) -> Vec<JobSummary> {
        let jobs = self.inner.jobs.read().expect("jobs lock poisoned");
        let mut summaries: Vec<JobSummary> = jobs.values().map(Job::summary).collect();
        summaries.sort_by(|a, b| a.name.cmp(&b.name));
        summaries
    }

    /// Get one job by name.
    pub fn get_job(&self, name: &str) -> Result<Job> {
        self.inner
            .jobs
            .read()
            .expect("jobs lock poisoned")
            .get(name)
            .cloned()
            .ok_or_else(|| RustkinsError::JobNotFound(name.to_owned()))
    }

    /// Create and persist a job.
    pub fn create_job(&self, new_job: NewJob) -> Result<Job> {
        let job = Job::new(new_job.name, new_job.description, new_job.pipeline)?
            .with_max_concurrent(new_job.max_concurrent)?
            .with_parameters(new_job.parameters)?;
        let mut jobs = self.inner.jobs.write().expect("jobs lock poisoned");
        if jobs.contains_key(&job.name) {
            return Err(RustkinsError::JobExists(job.name));
        }
        self.inner.store.save_job(&job)?;
        jobs.insert(job.name.clone(), job.clone());
        Ok(job)
    }

    /// Replace the mutable fields of an existing job.
    ///
    /// Builds already queued or running keep the definition they captured.
    pub fn update_job(&self, name: &str, update: UpdateJob) -> Result<Job> {
        let job = Job::new(name, update.description, update.pipeline)?
            .with_max_concurrent(update.max_concurrent)?
            .with_parameters(update.parameters)?;
        let mut jobs = self.inner.jobs.write().expect("jobs lock poisoned");
        if !jobs.contains_key(name) {
            return Err(RustkinsError::JobNotFound(name.to_owned()));
        }
        self.inner.store.save_job(&job)?;
        jobs.insert(name.to_owned(), job.clone());
        Ok(job)
    }

    /// Delete a job and its history. Fails while the job has active builds.
    pub fn delete_job(&self, name: &str) -> Result<()> {
        let mut jobs = self.inner.jobs.write().expect("jobs lock poisoned");
        if !jobs.contains_key(name) {
            return Err(RustkinsError::JobNotFound(name.to_owned()));
        }

        let mut builds = self.inner.builds.lock().expect("builds lock poisoned");
        let has_active = builds
            .get(name)
            .is_some_and(|map| map.values().any(|build| build.status.is_active()));
        if has_active {
            return Err(RustkinsError::JobHasActiveBuilds(name.to_owned()));
        }

        self.inner.store.delete_job(name)?;
        builds.remove(name);
        jobs.remove(name);
        Ok(())
    }

    /// Queue a new build of `name` and return its queued record.
    pub fn trigger_build(&self, name: &str) -> Result<BuildRecord> {
        self.trigger_build_with_options(name, TriggerOptions::default())
    }

    /// Queue a build with an optional branch, commit and cause.
    pub fn trigger_build_with_options(
        &self,
        name: &str,
        options: TriggerOptions,
    ) -> Result<BuildRecord> {
        let options = options.normalized()?;
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(RustkinsError::QueueClosed);
        }

        // Hold the jobs read lock until the build is queued so a concurrent
        // `delete_job` cannot remove the job between the lookup and the insert.
        let jobs = self.inner.jobs.read().expect("jobs lock poisoned");
        let job = jobs
            .get(name)
            .cloned()
            .ok_or_else(|| RustkinsError::JobNotFound(name.to_owned()))?;

        let parameters = resolve_parameters(&job.parameters, &options.parameters)?;

        let record = {
            let mut builds = self.inner.builds.lock().expect("builds lock poisoned");
            let map = builds.entry(name.to_owned()).or_default();
            let number = map.keys().next_back().copied().unwrap_or(0) + 1;
            let mut record = BuildRecord::new_queued(name, number);
            record.branch = options.branch.clone();
            record.commit = options.commit.clone();
            record.caused_by = options.cause.clone();
            record.parameters = parameters;
            map.insert(number, record.clone());
            if let Err(error) = self.inner.store.save_build(&record) {
                map.remove(&number);
                return Err(error);
            }
            record
        };

        let accepted = {
            let mut scheduler = self
                .inner
                .scheduler
                .lock()
                .expect("scheduler lock poisoned");
            if self.inner.closed.load(Ordering::SeqCst) {
                false
            } else {
                scheduler.queue.push_back(QueuedBuild {
                    job,
                    number: record.number,
                });
                true
            }
        };
        drop(jobs);

        if !accepted {
            self.inner.finish_build(
                name,
                record.number,
                BuildStatus::Failed,
                Some("build queue is closed".to_owned()),
            );
            return Err(RustkinsError::QueueClosed);
        }
        self.inner.queue_notify.notify_waiters();

        Ok(record)
    }

    /// Snapshot of executor slots, running builds and queued builds.
    pub fn queue_state(&self) -> QueueState {
        let builds = self.inner.builds.lock().expect("builds lock poisoned");
        let scheduler = self
            .inner
            .scheduler
            .lock()
            .expect("scheduler lock poisoned");

        let mut running: Vec<BuildRecord> = builds
            .values()
            .flat_map(|map| map.values())
            .filter(|build| build.status == BuildStatus::Running)
            .cloned()
            .collect();
        running.sort_by(|a, b| a.job.cmp(&b.job).then(a.number.cmp(&b.number)));

        let queued: Vec<BuildRecord> = scheduler
            .queue
            .iter()
            .filter_map(|item| {
                builds
                    .get(&item.job.name)
                    .and_then(|map| map.get(&item.number))
                    .cloned()
            })
            .collect();

        let total = self.inner.executor_count;
        let busy = scheduler.running.values().sum::<usize>().min(total);
        QueueState {
            executors: ExecutorState {
                total,
                busy,
                idle: total.saturating_sub(busy),
            },
            running,
            queued,
        }
    }

    /// Cancel a queued or running build. Returns the updated record.
    ///
    /// A queued build is marked cancelled immediately and never starts.
    /// A running build is marked cancelled at once, and its step process tree
    /// is killed by the executor worker.
    pub fn cancel_build(&self, name: &str, number: u64) -> Result<BuildRecord> {
        let jobs = self.inner.jobs.read().expect("jobs lock poisoned");
        if !jobs.contains_key(name) {
            return Err(RustkinsError::JobNotFound(name.to_owned()));
        }

        let (cancelled, sender, was_queued) = {
            let mut builds = self.inner.builds.lock().expect("builds lock poisoned");
            let record = builds
                .get_mut(name)
                .and_then(|map| map.get_mut(&number))
                .ok_or_else(|| RustkinsError::BuildNotFound {
                    job: name.to_owned(),
                    number,
                })?;
            match record.status {
                BuildStatus::Queued | BuildStatus::Running => {
                    let was_queued = record.status == BuildStatus::Queued;
                    record.mark_cancelled(Some("cancelled by user".to_owned()));
                    let cancelled = record.clone();
                    let sender = if was_queued {
                        None
                    } else {
                        self.inner
                            .cancellations
                            .lock()
                            .expect("cancellations lock poisoned")
                            .get(&(name.to_owned(), number))
                            .cloned()
                    };
                    (cancelled, sender, was_queued)
                }
                _ => {
                    return Err(RustkinsError::BuildNotActive {
                        job: name.to_owned(),
                        number,
                    });
                }
            }
        };
        drop(jobs);

        self.inner.store.save_build(&cancelled)?;
        if was_queued {
            append_log_note(
                &self.inner.store,
                &cancelled,
                "cancelled by user before the build started",
                "Finished: CANCELLED",
                self.inner.max_log_bytes,
            )?;
        } else if let Some(sender) = sender {
            let _ = sender.send(true);
        }
        Ok(cancelled)
    }

    /// List builds of a job, oldest first.
    pub fn list_builds(&self, name: &str) -> Result<Vec<BuildRecord>> {
        if !self
            .inner
            .jobs
            .read()
            .expect("jobs lock poisoned")
            .contains_key(name)
        {
            return Err(RustkinsError::JobNotFound(name.to_owned()));
        }
        let builds = self.inner.builds.lock().expect("builds lock poisoned");
        Ok(builds
            .get(name)
            .map(|map| map.values().cloned().collect())
            .unwrap_or_default())
    }

    /// Get one build of a job.
    pub fn get_build(&self, name: &str, number: u64) -> Result<BuildRecord> {
        if !self
            .inner
            .jobs
            .read()
            .expect("jobs lock poisoned")
            .contains_key(name)
        {
            return Err(RustkinsError::JobNotFound(name.to_owned()));
        }
        let builds = self.inner.builds.lock().expect("builds lock poisoned");
        builds
            .get(name)
            .and_then(|map| map.get(&number))
            .cloned()
            .ok_or_else(|| RustkinsError::BuildNotFound {
                job: name.to_owned(),
                number,
            })
    }

    /// Read the console log of a build. Queued builds have an empty log.
    ///
    /// The log may be written while it is read, so bytes are decoded lossily:
    /// a multi-byte character split across writes becomes U+FFFD instead of an error.
    pub fn read_log(&self, name: &str, number: u64) -> Result<String> {
        self.get_build(name, number)?;
        let path = self.inner.store.log_path(name, number);
        match std::fs::read(&path) {
            Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(error) => Err(error.into()),
        }
    }

    /// List archived artifacts of a build.
    pub fn list_artifacts(&self, name: &str, number: u64) -> Result<Vec<ArtifactInfo>> {
        self.get_build(name, number)?;
        self.inner.store.list_artifacts(name, number)
    }

    /// Read one archived artifact file of a build.
    pub fn read_artifact(&self, name: &str, number: u64, path: &str) -> Result<Vec<u8>> {
        self.get_build(name, number)?;
        match self.inner.store.read_artifact(name, number, path)? {
            Some(bytes) => Ok(bytes),
            None => Err(RustkinsError::ArtifactNotFound {
                job: name.to_owned(),
                number,
                path: path.to_owned(),
            }),
        }
    }

    /// Stop executor workers, terminate running step process groups, and mark active builds failed.
    ///
    /// After shutdown, [`Controller::trigger_build`] returns [`RustkinsError::QueueClosed`].
    pub async fn shutdown(&self) {
        if self.inner.closed.swap(true, Ordering::SeqCst) {
            return;
        }

        let workers: Vec<JoinHandle<()>> = {
            let mut guard = self.inner.workers.lock().expect("workers lock poisoned");
            guard.drain(..).collect()
        };
        for worker in &workers {
            worker.abort();
        }
        for worker in workers {
            let _ = worker.await;
        }

        self.inner
            .fail_running_builds("interrupted by controller shutdown");
        self.inner
            .cancellations
            .lock()
            .expect("cancellations lock poisoned")
            .clear();
    }
}

impl Inner {
    /// Resolve job-level secrets and credential environment variables.
    fn resolve_pipeline_env(
        root: &std::path::Path,
        pipeline: &crate::pipeline::Pipeline,
        parameters: &BTreeMap<String, String>,
        env: &mut BTreeMap<String, String>,
    ) -> Result<()> {
        if !pipeline.secrets.is_empty() {
            env.extend(SecretStore::new(root).resolve(&pipeline.secrets)?);
        }
        if !pipeline.credentials.is_empty() {
            let store = CredentialStore::new(root);
            for (variable, reference) in &pipeline.credentials {
                let id = resolve_credential_reference(reference, parameters, env);
                if id.is_empty() {
                    return Err(RustkinsError::Validation(format!(
                        "credential reference for '{variable}' is empty"
                    )));
                }
                match store.get(&id)? {
                    CredentialValue::SecretText(value) => {
                        env.insert(variable.clone(), value);
                    }
                    other => {
                        return Err(RustkinsError::Validation(format!(
                            "credential '{id}' for '{variable}' must be secret-text, not {}",
                            other.kind().as_str()
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    fn fail_running_builds(&self, reason: &str) {
        let mut builds = self.builds.lock().expect("builds lock poisoned");
        for (job_name, map) in builds.iter_mut() {
            for build in map
                .values_mut()
                .filter(|build| build.status == BuildStatus::Running)
            {
                build.mark_finished(false, Some(reason.to_owned()));
                if let Err(error) = self.store.save_build(build) {
                    eprintln!(
                        "rustkins: could not persist build {job_name}#{}: {error}",
                        build.number
                    );
                }
                if let Err(error) = append_log_note(
                    &self.store,
                    build,
                    reason,
                    "Finished: FAILURE",
                    self.max_log_bytes,
                ) {
                    eprintln!(
                        "rustkins: could not write log note for {job_name}#{}: {error}",
                        build.number
                    );
                }
            }
        }
    }

    async fn execute_build(self: &Arc<Self>, item: QueuedBuild) {
        let job_name = item.job.name.clone();
        let number = item.number;

        let (cancel_rx, branch, commit, parameters) = {
            let mut builds = self.builds.lock().expect("builds lock poisoned");
            let Some(record) = builds
                .get_mut(&job_name)
                .and_then(|map| map.get_mut(&number))
            else {
                return;
            };
            // A build cancelled while queued must not start.
            if record.status != BuildStatus::Queued {
                return;
            }
            record.mark_running();
            let branch = record.branch.clone();
            let commit = record.commit.clone();
            let parameters = record.parameters.clone();
            if let Err(error) = self.store.save_build(record) {
                eprintln!("rustkins: could not persist running build {job_name}#{number}: {error}");
            }
            let (cancel_tx, cancel_rx) = watch::channel(false);
            self.cancellations
                .lock()
                .expect("cancellations lock poisoned")
                .insert((job_name.clone(), number), cancel_tx);
            (cancel_rx, branch, commit, parameters)
        };

        let log_path = match self.store.create_log_file(&job_name, number) {
            Ok(path) => path,
            Err(error) => {
                self.cancellations
                    .lock()
                    .expect("cancellations lock poisoned")
                    .remove(&(job_name.clone(), number));
                self.finish_build(
                    &job_name,
                    number,
                    BuildStatus::Failed,
                    Some(format!("could not create log file: {error}")),
                );
                return;
            }
        };

        let mut env = item.job.pipeline.env.clone();
        if let Err(error) = Inner::resolve_pipeline_env(
            self.store.root(),
            &item.job.pipeline,
            &parameters,
            &mut env,
        ) {
            self.cancellations
                .lock()
                .expect("cancellations lock poisoned")
                .remove(&(job_name.clone(), number));
            append_log_line(
                &self.store,
                &job_name,
                number,
                &format!("ERROR: {error}"),
                self.max_log_bytes,
            );
            append_log_line(
                &self.store,
                &job_name,
                number,
                "Finished: FAILURE",
                self.max_log_bytes,
            );
            self.finish_build(
                &job_name,
                number,
                BuildStatus::Failed,
                Some(error.to_string()),
            );
            return;
        }
        let workspace = self.store.workspace_path(&job_name, number);
        let context = RunContext {
            job: job_name.clone(),
            build_number: number,
            workspace: workspace.clone(),
            log_path,
            branch,
            commit,
            parameters,
            max_log_bytes: self.max_log_bytes,
            env,
            data_dir: self.store.root().to_path_buf(),
            runtime_env: Default::default(),
        };

        let outcome = run_pipeline_cancellable(&item.job.pipeline, &context, Some(cancel_rx)).await;
        self.cancellations
            .lock()
            .expect("cancellations lock poisoned")
            .remove(&(job_name.clone(), number));

        if !matches!(outcome, Err(RunFailure::Cancelled)) && !item.job.pipeline.artifacts.is_empty()
        {
            self.archive_artifacts(&job_name, number, &workspace, &item.job.pipeline.artifacts);
        }

        match outcome {
            Ok(()) => self.finish_build(&job_name, number, BuildStatus::Success, None),
            Err(RunFailure::Cancelled) => self.finish_build(
                &job_name,
                number,
                BuildStatus::Cancelled,
                Some("cancelled by user".to_owned()),
            ),
            Err(RunFailure::Failed(message)) => {
                self.finish_build(&job_name, number, BuildStatus::Failed, Some(message))
            }
        }
    }

    fn finish_build(&self, job: &str, number: u64, status: BuildStatus, error: Option<String>) {
        let should_prune = {
            let mut builds = self.builds.lock().expect("builds lock poisoned");
            match builds.get_mut(job).and_then(|map| map.get_mut(&number)) {
                Some(record) => {
                    // A user cancel already updated and saved the record; keep it.
                    if record.status != BuildStatus::Cancelled {
                        match status {
                            BuildStatus::Success => record.mark_finished(true, None),
                            BuildStatus::Failed => record.mark_finished(false, error),
                            BuildStatus::Cancelled => record.mark_cancelled(error),
                            BuildStatus::Queued | BuildStatus::Running => return,
                        }
                        if let Err(persist_error) = self.store.save_build(record) {
                            eprintln!(
                                "rustkins: could not persist build {job}#{number}: {persist_error}"
                            );
                        }
                    }
                    true
                }
                None => false,
            }
        };
        if should_prune {
            self.prune_builds(job);
        }
    }

    fn archive_artifacts(
        &self,
        job: &str,
        number: u64,
        workspace: &std::path::Path,
        paths: &[String],
    ) {
        for path in paths {
            if !path.contains(['*', '?']) && !workspace.join(path).exists() {
                append_log_line(
                    &self.store,
                    job,
                    number,
                    &format!("WARN: artifact not found: {path}"),
                    self.max_log_bytes,
                );
            }
        }
        if let Err(error) = self.store.archive_artifacts(job, number, workspace, paths) {
            append_log_line(
                &self.store,
                job,
                number,
                &format!("WARN: could not archive artifacts: {error}"),
                self.max_log_bytes,
            );
        }
    }

    /// Remove the oldest finished builds above the retention limit.
    fn prune_builds(&self, job: &str) {
        let Some(keep) = self.keep_builds else {
            return;
        };
        let candidates = {
            let builds = self.builds.lock().expect("builds lock poisoned");
            let Some(map) = builds.get(job) else {
                return;
            };
            let cancellations = self
                .cancellations
                .lock()
                .expect("cancellations lock poisoned");
            let finished: Vec<u64> = map
                .values()
                .filter(|build| {
                    build.status.is_finished()
                        && !cancellations.contains_key(&(job.to_owned(), build.number))
                })
                .map(|build| build.number)
                .collect();
            if finished.len() <= keep {
                return;
            }
            finished[..finished.len() - keep].to_vec()
        };
        for number in candidates {
            match self.store.delete_build(job, number) {
                Ok(()) => {
                    let mut builds = self.builds.lock().expect("builds lock poisoned");
                    if let Some(map) = builds.get_mut(job) {
                        map.remove(&number);
                    }
                }
                Err(error) => {
                    eprintln!("rustkins: could not prune build {job}#{number}: {error}");
                }
            }
        }
    }
}

impl Inner {
    /// Wait for the next queued build whose job is below its concurrency limit.
    async fn next_queued(&self) -> Option<QueuedBuild> {
        loop {
            let notified = self.queue_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let selected = {
                let mut scheduler = self.scheduler.lock().expect("scheduler lock poisoned");
                if self.closed.load(Ordering::SeqCst) {
                    return None;
                }
                let position = {
                    let running = &scheduler.running;
                    scheduler.queue.iter().position(|item| {
                        item.job.max_concurrent.is_none_or(|limit| {
                            running.get(&item.job.name).copied().unwrap_or(0) < limit
                        })
                    })
                };
                position.map(|index| {
                    let item = scheduler.queue.remove(index).expect("queue index exists");
                    *scheduler.running.entry(item.job.name.clone()).or_insert(0) += 1;
                    item
                })
            };

            if selected.is_some() {
                return selected;
            }
            notified.await;
        }
    }

    fn release_slot(&self, job: &str) {
        {
            let mut scheduler = self.scheduler.lock().expect("scheduler lock poisoned");
            if let Some(count) = scheduler.running.get_mut(job) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    scheduler.running.remove(job);
                }
            }
        }
        self.queue_notify.notify_waiters();
    }
}

async fn worker_loop(inner: Arc<Inner>) {
    while let Some(item) = inner.next_queued().await {
        let job_name = item.job.name.clone();
        inner.execute_build(item).await;
        inner.release_slot(&job_name);
    }
}

/// Fill defaults, check required values and reject unknown parameter names.
fn resolve_parameters(
    definitions: &[ParameterDef],
    supplied: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    for name in supplied.keys() {
        if !definitions
            .iter()
            .any(|definition| definition.name == *name)
        {
            return Err(RustkinsError::Validation(format!(
                "unknown parameter '{name}'"
            )));
        }
    }
    let mut resolved = BTreeMap::new();
    for definition in definitions {
        let value = supplied
            .get(&definition.name)
            .cloned()
            .or_else(|| definition.default.clone());
        match value {
            Some(value) if !value.trim().is_empty() => {
                resolved.insert(definition.name.clone(), value);
            }
            _ if definition.required => {
                return Err(RustkinsError::Validation(format!(
                    "missing required parameter '{}'",
                    definition.name
                )));
            }
            _ => {}
        }
    }
    Ok(resolved)
}

fn append_log_bytes(
    store: &Store,
    job: &str,
    number: u64,
    data: &[u8],
    max_log_bytes: u64,
) -> Result<()> {
    use std::io::Write as _;

    let path = store.log_path(job, number);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let existing = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
    let remaining = max_log_bytes.saturating_sub(existing) as usize;
    if remaining == 0 || data.is_empty() {
        return Ok(());
    }
    let take = data.len().min(remaining);
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(&data[..take])?;
    Ok(())
}

fn append_log_line(store: &Store, job: &str, number: u64, line: &str, max_log_bytes: u64) {
    let text = format!("{line}\n");
    if let Err(error) = append_log_bytes(store, job, number, text.as_bytes(), max_log_bytes) {
        eprintln!("rustkins: could not append log line for {job}#{number}: {error}");
    }
}

fn append_log_note(
    store: &Store,
    build: &BuildRecord,
    note: &str,
    finished: &str,
    max_log_bytes: u64,
) -> Result<()> {
    let text = format!("{note}\n{finished}\n");
    append_log_bytes(
        store,
        &build.job,
        build.number,
        text.as_bytes(),
        max_log_bytes,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::BuildStatus;
    use crate::pipeline::{Pipeline, Stage, Step};
    use std::time::Duration;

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

    fn new_job(name: &str, stages: &[(&str, &[&str])]) -> NewJob {
        NewJob {
            name: name.to_owned(),
            description: None,
            pipeline: pipeline(stages),
            max_concurrent: None,
            parameters: Vec::new(),
        }
    }

    async fn wait_finished(controller: &Controller, job: &str, number: u64) -> BuildRecord {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let build = controller.get_build(job, number).expect("build exists");
            if build.status.is_finished() {
                return build;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "build {job}#{number} did not finish in time: {build:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_status(
        controller: &Controller,
        job: &str,
        number: u64,
        wanted: BuildStatus,
    ) -> BuildRecord {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let build = controller.get_build(job, number).expect("build exists");
            if build.status == wanted {
                return build;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "build {job}#{number} never reached {wanted}: {build:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn job_crud_and_validation() {
        let dir = tempfile::tempdir().unwrap();
        let controller = Controller::start(Config::new(dir.path())).await.unwrap();

        let job = controller
            .create_job(new_job("demo", &[("Build", &["echo hi"])]))
            .unwrap();
        assert_eq!(job.name, "demo");
        assert_eq!(controller.list_jobs().len(), 1);
        assert_eq!(controller.get_job("demo").unwrap(), job);

        let duplicate = controller.create_job(new_job("demo", &[("Build", &["echo hi"])]));
        assert!(matches!(duplicate, Err(RustkinsError::JobExists(_))));

        let invalid = controller.create_job(new_job("bad name", &[("Build", &["echo hi"])]));
        assert!(matches!(invalid, Err(RustkinsError::Validation(_))));

        let empty = controller.create_job(NewJob {
            name: "empty".to_owned(),
            description: None,
            pipeline: Pipeline {
                stages: vec![],
                artifacts: Vec::new(),
                env: Default::default(),
                secrets: Vec::new(),
                post: Default::default(),
                  ..Default::default()
              },
            max_concurrent: None,
            parameters: Vec::new(),
        });
        assert!(matches!(empty, Err(RustkinsError::Validation(_))));

        controller.delete_job("demo").unwrap();
        assert!(controller.list_jobs().is_empty());
        assert!(matches!(
            controller.get_job("demo"),
            Err(RustkinsError::JobNotFound(_))
        ));
        assert!(matches!(
            controller.delete_job("demo"),
            Err(RustkinsError::JobNotFound(_))
        ));
    }

    #[tokio::test]
    async fn runs_build_to_success_and_numbers_builds() {
        let dir = tempfile::tempdir().unwrap();
        let controller = Controller::start(Config::new(dir.path())).await.unwrap();
        controller
            .create_job(new_job(
                "greet",
                &[("Build", &["echo \"hello-$RUSTKINS_BUILD_NUMBER\""])],
            ))
            .unwrap();

        let first = controller.trigger_build("greet").unwrap();
        assert_eq!(first.number, 1);
        assert_eq!(first.status, BuildStatus::Queued);

        let finished = wait_finished(&controller, "greet", 1).await;
        assert_eq!(finished.status, BuildStatus::Success);
        assert!(finished.started_at.is_some());
        assert!(finished.finished_at.is_some());
        assert!(finished.duration_ms.is_some());
        assert!(finished.error.is_none());

        let log = controller.read_log("greet", 1).unwrap();
        assert!(log.contains("hello-1"), "{log}");
        assert!(log.contains("Finished: SUCCESS"), "{log}");

        let builds = controller.list_builds("greet").unwrap();
        assert_eq!(builds.len(), 1);

        let second = controller.trigger_build("greet").unwrap();
        assert_eq!(second.number, 2);
        let finished_second = wait_finished(&controller, "greet", 2).await;
        assert_eq!(finished_second.status, BuildStatus::Success);
        assert!(controller.read_log("greet", 2).unwrap().contains("hello-2"));
    }

    #[tokio::test]
    async fn failing_build_is_marked_failed_with_error() {
        let dir = tempfile::tempdir().unwrap();
        let controller = Controller::start(Config::new(dir.path())).await.unwrap();
        controller
            .create_job(new_job(
                "fail",
                &[("Check", &["echo before", "exit 7", "echo after"])],
            ))
            .unwrap();

        let queued = controller.trigger_build("fail").unwrap();
        let finished = wait_finished(&controller, "fail", queued.number).await;
        assert_eq!(finished.status, BuildStatus::Failed);
        let error = finished.error.expect("error message");
        assert!(error.contains("stage 'Check'"), "{error}");
        assert!(error.contains("exited with code 7"), "{error}");

        let log = controller.read_log("fail", 1).unwrap();
        assert!(log.contains("before"), "{log}");
        assert!(!log.contains("after"), "{log}");
        assert!(log.contains("Finished: FAILURE"), "{log}");
    }

    #[tokio::test]
    async fn unknown_job_and_build_return_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let controller = Controller::start(Config::new(dir.path())).await.unwrap();

        assert!(matches!(
            controller.trigger_build("nope"),
            Err(RustkinsError::JobNotFound(_))
        ));
        assert!(matches!(
            controller.list_builds("nope"),
            Err(RustkinsError::JobNotFound(_))
        ));

        controller
            .create_job(new_job("demo", &[("Build", &["echo hi"])]))
            .unwrap();
        assert!(matches!(
            controller.get_build("demo", 42),
            Err(RustkinsError::BuildNotFound { .. })
        ));
        assert!(matches!(
            controller.read_log("demo", 42),
            Err(RustkinsError::BuildNotFound { .. })
        ));
    }

    #[tokio::test]
    async fn single_executor_runs_builds_in_fifo_order() {
        let dir = tempfile::tempdir().unwrap();
        let controller = Controller::start(Config::new(dir.path()).with_executors(1))
            .await
            .unwrap();
        controller
            .create_job(new_job("slow", &[("Work", &["sleep 0.5; echo slow"])]))
            .unwrap();
        controller
            .create_job(new_job("fast", &[("Work", &["echo fast"])]))
            .unwrap();

        controller.trigger_build("slow").unwrap();
        wait_status(&controller, "slow", 1, BuildStatus::Running).await;
        controller.trigger_build("fast").unwrap();

        let queued = controller.get_build("fast", 1).unwrap();
        assert_eq!(
            queued.status,
            BuildStatus::Queued,
            "second build must wait while the only executor is busy"
        );

        let slow = wait_finished(&controller, "slow", 1).await;
        let fast = wait_finished(&controller, "fast", 1).await;
        assert_eq!(slow.status, BuildStatus::Success);
        assert_eq!(fast.status, BuildStatus::Success);
        assert!(
            fast.started_at.unwrap() >= slow.finished_at.unwrap(),
            "fast build started before slow build finished"
        );
    }

    #[tokio::test]
    async fn two_executors_run_builds_in_parallel() {
        let dir = tempfile::tempdir().unwrap();
        let controller = Controller::start(Config::new(dir.path()).with_executors(2))
            .await
            .unwrap();
        controller
            .create_job(new_job("one", &[("Work", &["sleep 1.0; echo one"])]))
            .unwrap();
        controller
            .create_job(new_job("two", &[("Work", &["sleep 1.0; echo two"])]))
            .unwrap();

        controller.trigger_build("one").unwrap();
        controller.trigger_build("two").unwrap();

        wait_status(&controller, "one", 1, BuildStatus::Running).await;
        wait_status(&controller, "two", 1, BuildStatus::Running).await;

        assert_eq!(
            wait_finished(&controller, "one", 1).await.status,
            BuildStatus::Success
        );
        assert_eq!(
            wait_finished(&controller, "two", 1).await.status,
            BuildStatus::Success
        );
    }

    #[tokio::test]
    async fn cannot_delete_job_with_active_build() {
        let dir = tempfile::tempdir().unwrap();
        let controller = Controller::start(Config::new(dir.path())).await.unwrap();
        controller
            .create_job(new_job("busy", &[("Work", &["sleep 0.4; echo done"])]))
            .unwrap();

        controller.trigger_build("busy").unwrap();
        wait_status(&controller, "busy", 1, BuildStatus::Running).await;

        let result = controller.delete_job("busy");
        assert!(matches!(result, Err(RustkinsError::JobHasActiveBuilds(_))));
        assert!(controller.get_job("busy").is_ok());

        wait_finished(&controller, "busy", 1).await;
        controller.delete_job("busy").unwrap();
        assert!(controller.list_jobs().is_empty());
    }

    #[tokio::test]
    async fn state_survives_controller_restart() {
        let dir = tempfile::tempdir().unwrap();
        {
            let controller = Controller::start(Config::new(dir.path())).await.unwrap();
            controller
                .create_job(new_job("persisted", &[("Build", &["echo stored-output"])]))
                .unwrap();
            controller.trigger_build("persisted").unwrap();
            let finished = wait_finished(&controller, "persisted", 1).await;
            assert_eq!(finished.status, BuildStatus::Success);
        }

        let restarted = Controller::start(Config::new(dir.path())).await.unwrap();
        assert_eq!(restarted.list_jobs().len(), 1);
        let build = restarted.get_build("persisted", 1).unwrap();
        assert_eq!(build.status, BuildStatus::Success);
        assert!(
            restarted
                .read_log("persisted", 1)
                .unwrap()
                .contains("stored-output")
        );

        let next = restarted.trigger_build("persisted").unwrap();
        assert_eq!(next.number, 2);
        let finished = wait_finished(&restarted, "persisted", 2).await;
        assert_eq!(finished.status, BuildStatus::Success);
    }

    #[tokio::test]
    async fn start_marks_interrupted_builds_as_failed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path()).unwrap();
        let job = Job::new("recover", None, pipeline(&[("Build", &["echo again"])])).unwrap();
        store.save_job(&job).unwrap();
        let mut stale = BuildRecord::new_queued("recover", 1);
        stale.mark_running();
        store.save_build(&stale).unwrap();
        store.create_log_file("recover", 1).unwrap();

        let controller = Controller::start(Config::new(dir.path())).await.unwrap();
        let recovered = controller.get_build("recover", 1).unwrap();
        assert_eq!(recovered.status, BuildStatus::Failed);
        let error = recovered.error.expect("error");
        assert!(error.contains("interrupted"), "{error}");
        let log = controller.read_log("recover", 1).unwrap();
        assert!(log.contains("interrupted"), "{log}");

        let next = controller.trigger_build("recover").unwrap();
        assert_eq!(next.number, 2);
        let finished = wait_finished(&controller, "recover", 2).await;
        assert_eq!(finished.status, BuildStatus::Success);
        assert!(controller.read_log("recover", 2).unwrap().contains("again"));
    }

    #[tokio::test]
    async fn read_log_handles_partial_utf8_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let controller = Controller::start(Config::new(dir.path())).await.unwrap();
        controller
            .create_job(new_job("logs", &[("Build", &["echo done"])]))
            .unwrap();
        controller.trigger_build("logs").unwrap();
        wait_finished(&controller, "logs", 1).await;

        // Simulate a read in the middle of a multi-byte UTF-8 character.
        let log_path = controller
            .data_dir()
            .join("logs")
            .join("logs")
            .join("1.log");
        std::fs::write(&log_path, [b'o', b'k', b' ', 0xE2, 0x82]).unwrap();
        let log = controller.read_log("logs", 1).unwrap();
        assert!(log.starts_with("ok "), "{log}");
        assert!(log.contains('\u{FFFD}'), "{log}");
    }

    #[tokio::test]
    async fn shutdown_marks_active_builds_failed_and_rejects_new_triggers() {
        let dir = tempfile::tempdir().unwrap();
        let controller = Controller::start(Config::new(dir.path())).await.unwrap();
        controller
            .create_job(new_job("long", &[("Work", &["sleep 30; echo done"])]))
            .unwrap();
        controller.trigger_build("long").unwrap();
        wait_status(&controller, "long", 1, BuildStatus::Running).await;

        controller.shutdown().await;

        let build = controller.get_build("long", 1).unwrap();
        assert_eq!(build.status, BuildStatus::Failed);
        let error = build.error.expect("error");
        assert!(error.contains("shutdown"), "{error}");
        let log = controller.read_log("long", 1).unwrap();
        assert!(log.contains("shutdown"), "{log}");
        assert!(log.contains("Finished: FAILURE"), "{log}");

        let trigger = controller.trigger_build("long");
        assert!(matches!(trigger, Err(RustkinsError::QueueClosed)));

        // A restarted controller recovers cleanly from the persisted state.
        let restarted = Controller::start(Config::new(dir.path())).await.unwrap();
        let persisted = restarted.get_build("long", 1).unwrap();
        assert_eq!(persisted.status, BuildStatus::Failed);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_kills_step_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let controller = Controller::start(Config::new(dir.path())).await.unwrap();
        controller
            .create_job(new_job(
                "stubborn",
                &[("Work", &["sleep 30 & echo $! > child.pid; wait"])],
            ))
            .unwrap();
        controller.trigger_build("stubborn").unwrap();
        wait_status(&controller, "stubborn", 1, BuildStatus::Running).await;

        let pid_file = controller
            .data_dir()
            .join("workspaces")
            .join("stubborn")
            .join("1")
            .join("child.pid");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let child_pid: i32 = loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = text.trim().parse::<i32>()
            {
                break pid;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "child pid file was not written"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };

        controller.shutdown().await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            // SAFETY: signal 0 only checks whether the process exists.
            let alive = unsafe { libc::kill(child_pid, 0) } == 0;
            if !alive {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "child process {child_pid} survived controller shutdown"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}
