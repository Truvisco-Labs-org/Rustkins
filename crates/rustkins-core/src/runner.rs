//! Pipeline step execution and console log capture.

use std::path::PathBuf;
use std::process::Stdio;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::pipeline::{Pipeline, Step};

/// Everything a pipeline run needs besides the pipeline itself.
#[derive(Debug, Clone)]
pub struct RunContext {
    pub job: String,
    pub build_number: u64,
    pub workspace: PathBuf,
    pub log_path: PathBuf,
}

/// Execute all stages and steps of `pipeline`.
///
/// Output goes to the build log at `ctx.log_path`. Steps run in `ctx.workspace`
/// with the `RUSTKINS_JOB`, `RUSTKINS_BUILD_NUMBER` and `RUSTKINS_WORKSPACE`
/// environment variables set.
///
/// Returns `Ok(())` when every step exits with code 0. On the first failing
/// step, later steps do not run and an error message is returned.
pub async fn run_pipeline(pipeline: &Pipeline, ctx: &RunContext) -> Result<(), String> {
    let log = match LogSink::open(&ctx.log_path).await {
        Ok(log) => log,
        Err(error) => return Err(format!("could not open build log: {error}")),
    };

    let result = async {
        tokio::fs::create_dir_all(&ctx.workspace)
            .await
            .map_err(|error| format!("could not create workspace: {error}"))?;

        log.line(&format!(
            "Rustkins build #{} of '{}'",
            ctx.build_number, ctx.job
        ));

        for stage in &pipeline.stages {
            log.line(&format!("=== Stage: {} ===", stage.name));
            for step in &stage.steps {
                let label = step.label();
                if let Err(reason) = run_step(step, ctx, &log).await {
                    let message = format!(
                        "stage '{}', step '{}' failed: {}",
                        stage.name, label, reason
                    );
                    log.line(&format!("ERROR: {message}"));
                    return Err(message);
                }
            }
        }
        Ok(())
    }
    .await;

    match &result {
        Ok(()) => log.line("Finished: SUCCESS"),
        Err(_) => log.line("Finished: FAILURE"),
    }

    log.finish().await;
    result
}

/// Run one step and wait for it to finish.
async fn run_step(step: &Step, ctx: &RunContext, log: &LogSink) -> Result<(), String> {
    let label = step.label();
    log.line(&format!("[step] {label}"));
    log.line(&format!("+ {}", step.sh));

    let mut command = shell_command(&step.sh);
    command
        .current_dir(&ctx.workspace)
        .env("RUSTKINS_JOB", &ctx.job)
        .env("RUSTKINS_BUILD_NUMBER", ctx.build_number.to_string())
        .env("RUSTKINS_WORKSPACE", &ctx.workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        // Give the step its own process group so cancellation can kill its whole process tree.
        command.process_group(0);
    }

    let child: Child = command
        .spawn()
        .map_err(|error| format!("could not start command: {error}"))?;
    let mut guard = ChildGuard::new(child);

    let stdout = guard
        .child
        .stdout
        .take()
        .ok_or_else(|| "stdout pipe was not captured".to_owned())?;
    let stderr = guard
        .child
        .stderr
        .take()
        .ok_or_else(|| "stderr pipe was not captured".to_owned())?;

    let stdout_task = tokio::spawn(pump(stdout, log.sender()));
    let stderr_task = tokio::spawn(pump(stderr, log.sender()));

    let status = guard
        .child
        .wait()
        .await
        .map_err(|error| format!("could not wait for command: {error}"))?;
    guard.disarm();
    let _ = stdout_task.await;
    let _ = stderr_task.await;

    if status.success() {
        Ok(())
    } else {
        Err(match status.code() {
            Some(code) => format!("exited with code {code}"),
            None => "was terminated by a signal".to_owned(),
        })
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

/// Single-writer append-only log sink.
struct LogSink {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    writer: JoinHandle<()>,
}

impl LogSink {
    async fn open(path: &std::path::Path) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .await?;
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let writer = tokio::spawn(async move {
            while let Some(chunk) = rx.recv().await {
                if file.write_all(&chunk).await.is_err() {
                    break;
                }
                let _ = file.flush().await;
            }
        });
        Ok(Self { tx, writer })
    }

    fn sender(&self) -> mpsc::UnboundedSender<Vec<u8>> {
        self.tx.clone()
    }

    fn line(&self, text: &str) {
        let _ = self.tx.send(format!("{text}\n").into_bytes());
    }

    async fn finish(self) {
        drop(self.tx);
        let _ = self.writer.await;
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
                        })
                        .collect(),
                })
                .collect(),
        }
    }

    fn context(dir: &std::path::Path, number: u64) -> RunContext {
        RunContext {
            job: "demo".to_owned(),
            build_number: number,
            workspace: dir.join("workspace"),
            log_path: dir.join("build.log"),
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
                }],
            }],
        };

        run_pipeline(&spec, &ctx)
            .await
            .expect("pipeline should pass");
        let log = std::fs::read_to_string(&ctx.log_path).unwrap();
        assert!(log.contains("[step] compile"), "{log}");
    }
}
