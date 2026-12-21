//! File system storage for jobs, builds and logs.
//!
//! Layout under the data directory:
//!
//! ```text
//! jobs/<job>.json
//! builds/<job>/<number>.json
//! logs/<job>/<number>.log
//! workspaces/<job>/<number>/
//! artifacts/<job>/<number>/
//! ```

use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::error::{Result, RustkinsError};
use crate::model::{ArtifactInfo, BuildRecord, Job};
use crate::pipeline::validate_artifact_path;

/// File system backed store. Writes are atomic (write to a temp file, then rename).
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    /// Open or create a store rooted at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join("jobs"))?;
        fs::create_dir_all(root.join("builds"))?;
        fs::create_dir_all(root.join("logs"))?;
        fs::create_dir_all(root.join("workspaces"))?;
        fs::create_dir_all(root.join("artifacts"))?;
        Ok(Self { root })
    }

    /// Root directory of the store.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Path of a job definition file.
    pub fn job_path(&self, name: &str) -> PathBuf {
        self.root.join("jobs").join(format!("{name}.json"))
    }

    /// Directory holding the builds of a job.
    pub fn builds_dir(&self, job: &str) -> PathBuf {
        self.root.join("builds").join(job)
    }

    /// Path of a build record file.
    pub fn build_path(&self, job: &str, number: u64) -> PathBuf {
        self.builds_dir(job).join(format!("{number}.json"))
    }

    /// Path of the console log of a build.
    pub fn log_path(&self, job: &str, number: u64) -> PathBuf {
        self.root
            .join("logs")
            .join(job)
            .join(format!("{number}.log"))
    }

    /// Workspace directory of a build.
    pub fn workspace_path(&self, job: &str, number: u64) -> PathBuf {
        self.root
            .join("workspaces")
            .join(job)
            .join(number.to_string())
    }

    /// Directory holding the artifacts of a build.
    pub fn artifacts_dir(&self, job: &str, number: u64) -> PathBuf {
        self.root
            .join("artifacts")
            .join(job)
            .join(number.to_string())
    }

    /// Save a job definition.
    pub fn save_job(&self, job: &Job) -> Result<()> {
        write_json_atomic(&self.job_path(&job.name), job)
    }

    /// Remove a job definition and all of its builds, logs and workspaces.
    pub fn delete_job(&self, job: &str) -> Result<()> {
        let job_file = self.job_path(job);
        if job_file.exists() {
            fs::remove_file(job_file)?;
        }
        for dir in [
            self.builds_dir(job),
            self.root.join("logs").join(job),
            self.root.join("workspaces").join(job),
            self.root.join("artifacts").join(job),
        ] {
            if dir.exists() {
                fs::remove_dir_all(dir)?;
            }
        }
        Ok(())
    }

    /// Load all jobs, sorted by name.
    pub fn load_jobs(&self) -> Result<Vec<Job>> {
        let mut jobs = Vec::new();
        for entry in fs::read_dir(self.root.join("jobs"))? {
            let path = entry?.path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
                let raw = fs::read_to_string(&path)?;
                jobs.push(serde_json::from_str::<Job>(&raw)?);
            }
        }
        jobs.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(jobs)
    }

    /// Save a build record.
    pub fn save_build(&self, build: &BuildRecord) -> Result<()> {
        let dir = self.builds_dir(&build.job);
        fs::create_dir_all(&dir)?;
        write_json_atomic(&dir.join(format!("{}.json", build.number)), build)
    }

    /// Load all builds of a job, sorted by build number.
    pub fn load_builds(&self, job: &str) -> Result<Vec<BuildRecord>> {
        let dir = self.builds_dir(job);
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut builds = Vec::new();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
                let raw = fs::read_to_string(&path)?;
                builds.push(serde_json::from_str::<BuildRecord>(&raw)?);
            }
        }
        builds.sort_by_key(|build| build.number);
        Ok(builds)
    }

    /// Create (or truncate) the log file of a build and return its path.
    pub fn create_log_file(&self, job: &str, number: u64) -> Result<PathBuf> {
        let path = self.log_path(job, number);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, b"")?;
        Ok(path)
    }

    /// Read the console log of a build.
    pub fn read_log(&self, job: &str, number: u64) -> Result<String> {
        Ok(fs::read_to_string(self.log_path(job, number))?)
    }

    /// Remove a build record, log, workspace and artifacts.
    pub fn delete_build(&self, job: &str, number: u64) -> Result<()> {
        for file in [self.build_path(job, number), self.log_path(job, number)] {
            if file.exists() {
                fs::remove_file(file)?;
            }
        }
        for dir in [
            self.workspace_path(job, number),
            self.artifacts_dir(job, number),
        ] {
            if dir.exists() {
                fs::remove_dir_all(dir)?;
            }
        }
        Ok(())
    }

    /// Copy declared artifact paths from `workspace` into the build artifact directory.
    pub fn archive_artifacts(
        &self,
        job: &str,
        number: u64,
        workspace: &Path,
        paths: &[String],
    ) -> Result<()> {
        let dest_root = self.artifacts_dir(job, number);
        if dest_root.exists() {
            fs::remove_dir_all(&dest_root)?;
        }
        for raw in paths {
            validate_artifact_path(raw)?;
            if raw.contains(['*', '?']) {
                archive_glob(workspace, &dest_root, raw)?;
                continue;
            }
            let source = workspace.join(raw);
            if !source.exists() {
                continue;
            }
            copy_artifact(&source, &dest_root.join(raw))?;
        }
        Ok(())
    }

    /// List archived artifact files of a build.
    pub fn list_artifacts(&self, job: &str, number: u64) -> Result<Vec<ArtifactInfo>> {
        let root = self.artifacts_dir(job, number);
        let mut files = Vec::new();
        collect_artifacts(&root, &root, &mut files)?;
        files.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(files)
    }

    /// Read one archived artifact file. Returns `None` when the file does not exist.
    pub fn read_artifact(&self, job: &str, number: u64, relative: &str) -> Result<Option<Vec<u8>>> {
        validate_artifact_path(relative)?;
        if relative.contains(['*', '?']) {
            return Err(RustkinsError::Validation(
                "artifact path must not contain wildcards".to_owned(),
            ));
        }
        let candidate = self.artifacts_dir(job, number).join(relative);
        match fs::symlink_metadata(&candidate) {
            Ok(metadata) if metadata.is_file() => match fs::read(&candidate) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(RustkinsError::Io(error)),
            },
            Ok(_) => Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(RustkinsError::Io(error)),
        }
    }
}

/// Copy every workspace file that matches an artifact glob pattern.
fn archive_glob(workspace: &Path, dest_root: &Path, pattern: &str) -> Result<()> {
    let segments: Vec<&str> = pattern.split('/').collect();
    let mut files = Vec::new();
    collect_relative_files(workspace, workspace, &mut files)?;
    for relative in files {
        let path_segments: Vec<&str> = relative.split('/').collect();
        if path_matches(&segments, &path_segments) {
            copy_artifact(&workspace.join(&relative), &dest_root.join(&relative))?;
        }
    }
    Ok(())
}

fn collect_relative_files(root: &Path, dir: &Path, files: &mut Vec<String>) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(RustkinsError::Io(error)),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            collect_relative_files(root, &path, files)?;
        } else if metadata.is_file() {
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            files.push(relative);
        }
    }
    Ok(())
}

fn path_matches(patterns: &[&str], segments: &[&str]) -> bool {
    match (patterns.first(), segments.first()) {
        (None, None) => true,
        (Some(&"**"), _) => {
            path_matches(&patterns[1..], segments)
                || (!segments.is_empty() && path_matches(patterns, &segments[1..]))
        }
        (Some(pattern), Some(segment)) => {
            segment_matches(pattern, segment) && path_matches(&patterns[1..], &segments[1..])
        }
        _ => false,
    }
}

fn segment_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut memo = vec![vec![None; text.len() + 1]; pattern.len() + 1];
    fn go(
        pattern: &[char],
        text: &[char],
        pi: usize,
        ti: usize,
        memo: &mut Vec<Vec<Option<bool>>>,
    ) -> bool {
        if let Some(cached) = memo[pi][ti] {
            return cached;
        }
        let result = if pi == pattern.len() {
            ti == text.len()
        } else if pattern[pi] == '*' {
            go(pattern, text, pi + 1, ti, memo) || (ti < text.len() && go(pattern, text, pi, ti + 1, memo))
        } else if ti < text.len() && (pattern[pi] == '?' || pattern[pi] == text[ti]) {
            go(pattern, text, pi + 1, ti + 1, memo)
        } else {
            false
        };
        memo[pi][ti] = Some(result);
        result
    }
    go(&pattern, &text, 0, 0, &mut memo)
}

fn copy_artifact(source: &Path, dest: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    if metadata.is_dir() {
        fs::create_dir_all(dest)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_artifact(&entry.path(), &dest.join(entry.file_name()))?;
        }
    } else if metadata.is_file() {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(source, dest)?;
    }
    Ok(())
}

fn collect_artifacts(root: &Path, dir: &Path, files: &mut Vec<ArtifactInfo>) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(RustkinsError::Io(error)),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            collect_artifacts(root, &path, files)?;
        } else if metadata.is_file() {
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            files.push(ArtifactInfo {
                path: relative,
                size: metadata.len(),
            });
        }
    }
    Ok(())
}

/// Write JSON to a temp file next to `path`, then rename it into place.
pub(crate) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_path = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(value)?;
    fs::write(&tmp_path, data)?;
    fs::rename(&tmp_path, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::BuildStatus;
    use crate::pipeline::{Pipeline, Stage, Step};

    fn sample_job(name: &str) -> Job {
        Job::new(
            name,
            None,
            Pipeline {
                stages: vec![Stage {
                    name: "Build".to_owned(),
                    steps: vec![Step {
                        name: None,
                        sh: "echo hi".to_owned(),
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
             },
        )
        .unwrap()
    }

    #[test]
    fn saves_and_loads_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path()).unwrap();
        assert!(store.load_jobs().unwrap().is_empty());

        store.save_job(&sample_job("zeta")).unwrap();
        store.save_job(&sample_job("alpha")).unwrap();

        let jobs = store.load_jobs().unwrap();
        let names: Vec<_> = jobs.iter().map(|job| job.name.as_str()).collect();
        assert_eq!(names, ["alpha", "zeta"]);
        assert!(!dir.path().join("jobs").join("alpha.json.tmp").exists());
    }

    #[test]
    fn saves_and_loads_builds_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path()).unwrap();

        let mut second = BuildRecord::new_queued("demo", 2);
        second.mark_running();
        second.mark_finished(true, None);
        let first = BuildRecord::new_queued("demo", 1);
        store.save_build(&second).unwrap();
        store.save_build(&first).unwrap();

        let builds = store.load_builds("demo").unwrap();
        assert_eq!(builds.len(), 2);
        assert_eq!(builds[0].number, 1);
        assert_eq!(builds[0].status, BuildStatus::Queued);
        assert_eq!(builds[1].number, 2);
        assert_eq!(builds[1].status, BuildStatus::Success);
        assert!(store.load_builds("missing").unwrap().is_empty());
    }

    #[test]
    fn creates_and_reads_logs() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path()).unwrap();
        let path = store.create_log_file("demo", 1).unwrap();
        assert!(path.exists());
        fs::write(&path, "hello log\n").unwrap();
        assert_eq!(store.read_log("demo", 1).unwrap(), "hello log\n");
    }

    #[test]
    fn archives_artifact_globs_and_rejects_glob_reads() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path()).unwrap();
        let workspace = dir.path().join("ws");
        fs::create_dir_all(workspace.join("bin/sub")).unwrap();
        fs::write(workspace.join("bin/facebook-import-linux-amd64"), b"a").unwrap();
        fs::write(workspace.join("bin/other"), b"b").unwrap();
        fs::write(workspace.join("bin/sub/nested.txt"), b"c").unwrap();
        store
            .archive_artifacts(
                "demo",
                1,
                &workspace,
                &[
                    "bin/facebook-import-*".to_owned(),
                    "bin/**/*.txt".to_owned(),
                ],
            )
            .unwrap();
        let files: Vec<_> = store
            .list_artifacts("demo", 1)
            .unwrap()
            .into_iter()
            .map(|artifact| artifact.path)
            .collect();
        assert_eq!(files, ["bin/facebook-import-linux-amd64", "bin/sub/nested.txt"]);
        assert!(
            store
                .read_artifact("demo", 1, "bin/facebook-import-*")
                .is_err()
        );
    }

    #[test]
    fn delete_job_removes_related_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path()).unwrap();
        store.save_job(&sample_job("demo")).unwrap();
        store
            .save_build(&BuildRecord::new_queued("demo", 1))
            .unwrap();
        let log_path = store.create_log_file("demo", 1).unwrap();
        let workspace = store.workspace_path("demo", 1);
        fs::create_dir_all(&workspace).unwrap();

        store.delete_job("demo").unwrap();

        assert!(!store.job_path("demo").exists());
        assert!(!store.builds_dir("demo").exists());
        assert!(!log_path.exists());
        assert!(!workspace.exists());
    }
}
