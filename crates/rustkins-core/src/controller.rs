//! Controller: owns jobs, builds, the queue and the executor workers.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::error::{Result, RustkinsError};
use crate::model::{BuildRecord, Job, JobSummary, NewJob};
use crate::runner::{RunContext, run_pipeline};
use crate::store::Store;

/// Controller configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Directory for jobs, builds, logs and workspaces.
    pub data_dir: PathBuf,
    /// Maximum number of builds that run at the same time.
    pub executors: usize,
}

impl Config {
    /// Create a configuration with one executor.
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            executors: 1,
        }
    }

    /// Set the number of executor slots (minimum 1).
    pub fn with_executors(mut self, executors: usize) -> Self {
        self.executors = executors.max(1);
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
    queue_tx: mpsc::UnboundedSender<QueuedBuild>,
    closed: AtomicBool,
    workers: Mutex<Vec<JoinHandle<()>>>,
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

        let mut jobs = HashMap::new();
        for job in store.load_jobs()? {
            jobs.insert(job.name.clone(), job);
        }

        let mut builds: HashMap<String, BTreeMap<u64, BuildRecord>> = HashMap::new();
        for job_name in jobs.keys() {
            let mut map = BTreeMap::new();
            for mut build in store.load_builds(job_name)? {
                if build.status.is_active() {
                    build
                        .mark_finished(false, Some("interrupted by controller restart".to_owned()));
                    store.save_build(&build)?;
                    append_log_note(&store, &build, "interrupted by controller restart")?;
                }
                map.insert(build.number, build);
            }
            builds.insert(job_name.clone(), map);
        }

        let (queue_tx, queue_rx) = mpsc::unbounded_channel::<QueuedBuild>();
        let inner = Arc::new(Inner {
            store,
            jobs: RwLock::new(jobs),
            builds: Mutex::new(builds),
            queue_tx,
            closed: AtomicBool::new(false),
            workers: Mutex::new(Vec::new()),
        });

        let queue_rx = Arc::new(tokio::sync::Mutex::new(queue_rx));
        for _ in 0..config.executors.max(1) {
            let worker_inner = Arc::clone(&inner);
            let worker_rx = Arc::clone(&queue_rx);
            let handle = tokio::spawn(worker_loop(worker_inner, worker_rx));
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
        let job = Job::new(new_job.name, new_job.description, new_job.pipeline)?;
        let mut jobs = self.inner.jobs.write().expect("jobs lock poisoned");
        if jobs.contains_key(&job.name) {
            return Err(RustkinsError::JobExists(job.name));
        }
        self.inner.store.save_job(&job)?;
        jobs.insert(job.name.clone(), job.clone());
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

        let record = {
            let mut builds = self.inner.builds.lock().expect("builds lock poisoned");
            let map = builds.entry(name.to_owned()).or_default();
            let number = map.keys().next_back().copied().unwrap_or(0) + 1;
            let record = BuildRecord::new_queued(name, number);
            map.insert(number, record.clone());
            if let Err(error) = self.inner.store.save_build(&record) {
                map.remove(&number);
                return Err(error);
            }
            record
        };

        let queued = self.inner.queue_tx.send(QueuedBuild {
            job,
            number: record.number,
        });
        drop(jobs);

        if queued.is_err() {
            self.inner.finish_build(
                name,
                record.number,
                false,
                Some("build queue is closed".to_owned()),
            );
            return Err(RustkinsError::QueueClosed);
        }

        Ok(record)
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
            .fail_active_builds("interrupted by controller shutdown");
    }
}

impl Inner {
    fn fail_active_builds(&self, reason: &str) {
        let mut builds = self.builds.lock().expect("builds lock poisoned");
        for (job_name, map) in builds.iter_mut() {
            for build in map.values_mut().filter(|build| build.status.is_active()) {
                build.mark_finished(false, Some(reason.to_owned()));
                if let Err(error) = self.store.save_build(build) {
                    eprintln!(
                        "rustkins: could not persist build {job_name}#{}: {error}",
                        build.number
                    );
                }
                if let Err(error) = append_log_note(&self.store, build, reason) {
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

        {
            let mut builds = self.builds.lock().expect("builds lock poisoned");
            if let Some(record) = builds
                .get_mut(&job_name)
                .and_then(|map| map.get_mut(&number))
            {
                record.mark_running();
                if let Err(error) = self.store.save_build(record) {
                    eprintln!(
                        "rustkins: could not persist running build {job_name}#{number}: {error}"
                    );
                }
            }
        }

        let log_path = match self.store.create_log_file(&job_name, number) {
            Ok(path) => path,
            Err(error) => {
                self.finish_build(
                    &job_name,
                    number,
                    false,
                    Some(format!("could not create log file: {error}")),
                );
                return;
            }
        };

        let context = RunContext {
            job: job_name.clone(),
            build_number: number,
            workspace: self.store.workspace_path(&job_name, number),
            log_path,
        };

        match run_pipeline(&item.job.pipeline, &context).await {
            Ok(()) => self.finish_build(&job_name, number, true, None),
            Err(message) => self.finish_build(&job_name, number, false, Some(message)),
        }
    }

    fn finish_build(&self, job: &str, number: u64, success: bool, error: Option<String>) {
        let mut builds = self.builds.lock().expect("builds lock poisoned");
        if let Some(record) = builds.get_mut(job).and_then(|map| map.get_mut(&number)) {
            record.mark_finished(success, error);
            if let Err(persist_error) = self.store.save_build(record) {
                eprintln!("rustkins: could not persist build {job}#{number}: {persist_error}");
            }
        }
    }
}

async fn worker_loop(
    inner: Arc<Inner>,
    queue_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<QueuedBuild>>>,
) {
    loop {
        let next = {
            let mut receiver = queue_rx.lock().await;
            receiver.recv().await
        };
        match next {
            Some(item) => inner.execute_build(item).await,
            None => break,
        }
    }
}

fn append_log_note(store: &Store, build: &BuildRecord, note: &str) -> Result<()> {
    use std::io::Write as _;

    let path = store.log_path(&build.job, build.number);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{note}")?;
    writeln!(file, "Finished: FAILURE")?;
    Ok(())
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
                        })
                        .collect(),
                })
                .collect(),
        }
    }

    fn new_job(name: &str, stages: &[(&str, &[&str])]) -> NewJob {
        NewJob {
            name: name.to_owned(),
            description: None,
            pipeline: pipeline(stages),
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
            pipeline: Pipeline { stages: vec![] },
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
