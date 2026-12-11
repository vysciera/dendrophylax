//! Host processes. Only known commands can run: the [`Command`] enum, never a
//! shell string. Today that is `docker build`, which has no practical raw API.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
    time::Duration,
};

use thiserror::Error;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    sync::mpsc,
};

use crate::docker::BoxFuture;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `docker build` of `context` (with a `Dockerfile` at its root) into `tag`.
    Build {
        context: PathBuf,
        tag: String,
        labels: BTreeMap<String, String>,
    },
}

impl Command {
    fn program_and_args(&self, docker: &Path) -> (PathBuf, Vec<String>) {
        match self {
            Self::Build { tag, labels, .. } => {
                let mut args = vec!["build".to_string(), "--tag".into(), tag.clone()];
                for (key, value) in labels {
                    args.push("--label".into());
                    args.push(format!("{key}={value}"));
                }
                args.extend(["--file".into(), "Dockerfile".into(), ".".into()]);
                (docker.to_path_buf(), args)
            }
        }
    }

    fn working_dir(&self) -> &Path {
        match self {
            Self::Build { context, .. } => context,
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProcessError {
    #[error("could not start {program}: {message}")]
    Spawn { program: String, message: String },
    #[error("exited with status {code}{}", tail_suffix(.tail))]
    Failed { code: i32, tail: String },
    #[error("exceeded {0:?}")]
    TimedOut(Duration),
    #[error("cancelled")]
    Cancelled,
}

fn tail_suffix(tail: &str) -> String {
    if tail.is_empty() { String::new() } else { format!(": {tail}") }
}

/// Runs known commands. `output` receives each line of stdout and stderr;
/// `cancel` resolves when the caller wants the process stopped.
pub trait Runner: Send + Sync + 'static {
    fn run<'a>(
        &'a self,
        command: Command,
        timeout: Duration,
        output: mpsc::UnboundedSender<String>,
        cancel: BoxFuture<'a, ()>,
    ) -> BoxFuture<'a, Result<(), ProcessError>>;
}

/// Runs commands as child processes.
pub struct HostRunner {
    docker: PathBuf,
    /// A private, writable directory for the Docker CLI's HOME and config: the
    /// systemd unit protects /root, and build-time state must not leak between builds.
    scratch: PathBuf,
}

impl HostRunner {
    pub fn new(docker: impl Into<PathBuf>, scratch: impl Into<PathBuf>) -> Self {
        Self {
            docker: docker.into(),
            scratch: scratch.into(),
        }
    }
}

/// Keeps the last `limit` bytes of output, for error messages.
struct Tail {
    text: Mutex<String>,
    limit: usize,
}

impl Tail {
    fn push(&self, line: &str) {
        let mut text = self.text.lock().expect("tail poisoned");
        text.push_str(line);
        text.push('\n');
        if text.len() > self.limit {
            let mut cut = text.len() - self.limit;
            while !text.is_char_boundary(cut) {
                cut += 1;
            }
            text.drain(..cut);
        }
    }
}

async fn pump(stream: impl AsyncRead + Unpin, output: mpsc::UnboundedSender<String>, tail: &Tail) {
    let mut lines = BufReader::new(stream).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        // BuildKit redraws progress with carriage returns; keep the last frame.
        let line = line.rsplit('\r').next().unwrap_or("").trim_end().to_string();
        if line.is_empty() {
            continue;
        }
        tail.push(&line);
        let _ = output.send(crate::util::truncate(&line, 2000).to_string());
    }
}

impl Runner for HostRunner {
    fn run<'a>(
        &'a self,
        command: Command,
        timeout: Duration,
        output: mpsc::UnboundedSender<String>,
        cancel: BoxFuture<'a, ()>,
    ) -> BoxFuture<'a, Result<(), ProcessError>> {
        Box::pin(async move {
            let (program, args) = command.program_and_args(&self.docker);
            std::fs::create_dir_all(&self.scratch).map_err(|e| ProcessError::Spawn {
                program: program.display().to_string(),
                message: e.to_string(),
            })?;
            let home = tempdir_in(&self.scratch).map_err(|e| ProcessError::Spawn {
                program: program.display().to_string(),
                message: e.to_string(),
            })?;
            let docker_config = home.join(".docker");
            let _ = std::fs::create_dir_all(&docker_config);

            let mut child = tokio::process::Command::new(&program)
                .args(&args)
                .current_dir(command.working_dir())
                .env("HOME", &home)
                .env("DOCKER_CONFIG", &docker_config)
                .env("TMPDIR", &home)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(|e| ProcessError::Spawn {
                    program: program.display().to_string(),
                    message: e.to_string(),
                })?;

            let tail = Tail {
                text: Mutex::new(String::new()),
                limit: 4000,
            };
            let stdout = child.stdout.take().expect("piped stdout");
            let stderr = child.stderr.take().expect("piped stderr");
            let outputs = async {
                tokio::join!(pump(stdout, output.clone(), &tail), pump(stderr, output.clone(), &tail));
            };

            let result = tokio::select! {
                (status, ()) = async { tokio::join!(child.wait(), outputs) } => match status {
                    Ok(status) if status.success() => Ok(()),
                    Ok(status) => Err(ProcessError::Failed {
                        code: status.code().unwrap_or(-1),
                        tail: tail.text.lock().expect("tail poisoned").trim().to_string(),
                    }),
                    Err(e) => Err(ProcessError::Spawn { program: program.display().to_string(), message: e.to_string() }),
                },
                _ = tokio::time::sleep(timeout) => Err(ProcessError::TimedOut(timeout)),
                _ = cancel => Err(ProcessError::Cancelled),
            };
            if result.is_err() {
                let _ = child.start_kill();
                let _ = child.wait().await;
            }
            let _ = std::fs::remove_dir_all(&home);
            result
        })
    }
}

fn tempdir_in(parent: &Path) -> std::io::Result<PathBuf> {
    let path = parent.join(format!("run-{}", crate::util::token24()));
    std::fs::create_dir(&path)?;
    Ok(path)
}

/// A runner for tests: records commands and succeeds or fails on request.
#[derive(Default)]
pub struct FakeRunner {
    pub commands: Mutex<Vec<Command>>,
    /// When set, every run fails with this output.
    pub fail_with: Mutex<Option<String>>,
    /// Called on success; lets a test simulate the build producing an image.
    #[allow(clippy::type_complexity)]
    pub on_success: Mutex<Option<Box<dyn Fn(&Command) + Send + Sync>>>,
}

impl Runner for FakeRunner {
    fn run<'a>(
        &'a self,
        command: Command,
        _timeout: Duration,
        output: mpsc::UnboundedSender<String>,
        _cancel: BoxFuture<'a, ()>,
    ) -> BoxFuture<'a, Result<(), ProcessError>> {
        Box::pin(async move {
            self.commands.lock().unwrap().push(command.clone());
            let _ = output.send("Step 1/1 : FROM scratch".into());
            if let Some(tail) = self.fail_with.lock().unwrap().clone() {
                return Err(ProcessError::Failed { code: 1, tail });
            }
            if let Some(hook) = self.on_success.lock().unwrap().as_ref() {
                hook(&command);
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake-docker");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dph-proc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn build(context: &Path) -> Command {
        let mut labels = BTreeMap::new();
        labels.insert("io.dendrophylax.managed".into(), "true".into());
        Command::Build { context: context.into(), tag: "local/app:1".into(), labels }
    }

    #[tokio::test]
    async fn captures_output_and_passes_arguments() {
        let dir = scratch();
        let docker = script(&dir, "echo \"args: $*\"; echo \"home=$HOME\" >&2");
        let runner = HostRunner::new(&docker, dir.join("scratch"));
        let (tx, mut rx) = mpsc::unbounded_channel();
        runner
            .run(build(&dir), Duration::from_secs(5), tx, Box::pin(std::future::pending()))
            .await
            .unwrap();
        let mut lines = Vec::new();
        while let Ok(line) = rx.try_recv() {
            lines.push(line);
        }
        assert!(lines.contains(
            &"args: build --tag local/app:1 --label io.dendrophylax.managed=true --file Dockerfile .".to_string()
        ));
        assert!(lines.iter().any(|l| l.starts_with("home=") && l.contains("scratch/run-")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn reports_failure_with_the_output_tail() {
        let dir = scratch();
        let docker = script(&dir, "echo 'step failed' >&2; exit 3");
        let runner = HostRunner::new(&docker, dir.join("scratch"));
        let (tx, _rx) = mpsc::unbounded_channel();
        let error = runner
            .run(build(&dir), Duration::from_secs(5), tx, Box::pin(std::future::pending()))
            .await
            .unwrap_err();
        assert_eq!(error, ProcessError::Failed { code: 3, tail: "step failed".into() });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn times_out_and_cancels() {
        let dir = scratch();
        let docker = script(&dir, "sleep 30");
        let runner = HostRunner::new(&docker, dir.join("scratch"));
        let (tx, _rx) = mpsc::unbounded_channel();
        let error = runner
            .run(build(&dir), Duration::from_millis(100), tx.clone(), Box::pin(std::future::pending()))
            .await
            .unwrap_err();
        assert_eq!(error, ProcessError::TimedOut(Duration::from_millis(100)));

        let cancel = Box::pin(tokio::time::sleep(Duration::from_millis(50)));
        let error = runner.run(build(&dir), Duration::from_secs(30), tx, cancel).await.unwrap_err();
        assert_eq!(error, ProcessError::Cancelled);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
