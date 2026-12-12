//! External process execution.
//!
//! Every external process (brightnessctl, apps) goes through
//! [`CommandRunner`]. Production uses [`TokioRunner`]; tests use
//! [`RecordingRunner`], which never spawns anything.

use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Default timeout for a single command.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// A program plus its argument list. Never a shell string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub timeout: Duration,
}

impl CommandSpec {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

/// A desktop notification from luneodeck.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    pub summary: String,
    pub body: String,
    /// Stays on screen until dismissed.
    pub critical: bool,
}

impl Notification {
    pub fn new(summary: impl Into<String>, body: impl Into<String>, critical: bool) -> Self {
        Self {
            summary: summary.into(),
            body: body.into(),
            critical,
        }
    }

    /// The same notification as a `notify-send` command.
    pub fn command(&self) -> CommandSpec {
        let spec = CommandSpec::new("notify-send").arg("--app-name=luneodeck");
        let spec = if self.critical {
            spec.args(["-u", "critical"])
        } else {
            spec
        };
        spec.args(["--", &self.summary, &self.body])
    }
}

type Notifier = Box<dyn Fn(Notification) + Send + Sync>;

static NOTIFIER: OnceLock<Notifier> = OnceLock::new();

/// Sends [`TokioRunner`] notifications through `f` (the daemon's D-Bus
/// client) instead of `notify-send`. Only the first call counts.
pub fn set_notifier(f: impl Fn(Notification) + Send + Sync + 'static) {
    let _ = NOTIFIER.set(Box::new(f));
}

/// Result of a finished command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandOutput {
    /// Exit code; `None` if the process was killed by a signal.
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        self.status == Some(0)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error("failed to spawn `{program}`: {source}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("`{program}` timed out after {timeout:?}")]
    Timeout { program: String, timeout: Duration },
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Runs external processes.
pub trait CommandRunner: Send + Sync {
    /// Runs the command to completion and captures its output.
    fn run<'a>(
        &'a self,
        spec: &'a CommandSpec,
    ) -> BoxFuture<'a, Result<CommandOutput, CommandError>>;

    /// Starts the command detached (apps, long-running tools) without waiting for it.
    fn spawn(&self, spec: &CommandSpec) -> Result<(), CommandError>;

    /// Like [`spawn`](Self::spawn), but calls `on_fail` with a short reason
    /// if the process exits unsuccessfully within [`QUICK_FAIL`]. Later exits
    /// (closed apps) are ignored.
    fn spawn_watched(
        &self,
        spec: &CommandSpec,
        on_fail: Box<dyn FnOnce(String) + Send>,
    ) -> Result<(), CommandError> {
        let _ = on_fail;
        self.spawn(spec)
    }

    /// Shows a desktop notification; by default with `notify-send`.
    fn notify(&self, n: &Notification) {
        if let Err(e) = self.spawn(&n.command()) {
            tracing::warn!(summary = %n.summary, error = %e, "notification failed");
        }
    }
}

/// How long [`CommandRunner::spawn_watched`] waits for a failing exit.
pub const QUICK_FAIL: Duration = Duration::from_secs(3);

/// Bytes of stderr kept for the failure reason.
const STDERR_TAIL: usize = 2048;

/// `exit status 1: <last stderr line>`.
fn fail_reason(status: std::process::ExitStatus, stderr: &[u8]) -> String {
    let status = match status.code() {
        Some(c) => format!("exit status {c}"),
        None => "killed by a signal".to_owned(),
    };
    let text = String::from_utf8_lossy(stderr);
    match text.lines().map(str::trim).rfind(|l| !l.is_empty()) {
        Some(line) => format!("{status}: {line}"),
        None => status,
    }
}

/// Production runner based on `tokio::process::Command`.
#[derive(Debug, Default, Clone)]
pub struct TokioRunner;

impl TokioRunner {
    fn command(spec: &CommandSpec) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(&spec.program);
        cmd.args(&spec.args).stdin(Stdio::null());
        cmd
    }
}

impl CommandRunner for TokioRunner {
    fn run<'a>(
        &'a self,
        spec: &'a CommandSpec,
    ) -> BoxFuture<'a, Result<CommandOutput, CommandError>> {
        Box::pin(async move {
            let mut cmd = Self::command(spec);
            cmd.kill_on_drop(true);
            let output = tokio::time::timeout(spec.timeout, cmd.output())
                .await
                .map_err(|_| CommandError::Timeout {
                    program: spec.program.clone(),
                    timeout: spec.timeout,
                })?
                .map_err(|source| CommandError::Spawn {
                    program: spec.program.clone(),
                    source,
                })?;
            Ok(CommandOutput {
                status: output.status.code(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })
        })
    }

    fn spawn(&self, spec: &CommandSpec) -> Result<(), CommandError> {
        let mut child = Self::command(spec)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|source| CommandError::Spawn {
                program: spec.program.clone(),
                source,
            })?;
        let program = spec.program.clone();
        // Reap the child so it does not linger as a zombie.
        tokio::spawn(async move {
            if let Err(err) = child.wait().await {
                tracing::warn!(%program, %err, "waiting for detached process failed");
            }
        });
        Ok(())
    }

    fn spawn_watched(
        &self,
        spec: &CommandSpec,
        on_fail: Box<dyn FnOnce(String) + Send>,
    ) -> Result<(), CommandError> {
        use tokio::io::AsyncReadExt;

        let mut child = Self::command(spec)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| CommandError::Spawn {
                program: spec.program.clone(),
                source,
            })?;
        let program = spec.program.clone();
        let started = tokio::time::Instant::now();
        tokio::spawn(async move {
            // Drain stderr so a chatty app never blocks; keep only the tail.
            let mut tail = Vec::new();
            if let Some(mut err) = child.stderr.take() {
                let mut buf = [0u8; 1024];
                while let Ok(n @ 1..) = err.read(&mut buf).await {
                    tail.extend_from_slice(&buf[..n]);
                    let excess = tail.len().saturating_sub(STDERR_TAIL);
                    tail.drain(..excess);
                }
            }
            match child.wait().await {
                Ok(s) if !s.success() && started.elapsed() < QUICK_FAIL => {
                    on_fail(fail_reason(s, &tail));
                }
                Ok(_) => {}
                Err(err) => tracing::warn!(%program, %err, "waiting for detached process failed"),
            }
        });
        Ok(())
    }

    fn notify(&self, n: &Notification) {
        match NOTIFIER.get() {
            Some(f) => f(n.clone()),
            None => {
                if let Err(e) = self.spawn(&n.command()) {
                    tracing::warn!(summary = %n.summary, error = %e, "notification failed");
                }
            }
        }
    }
}

/// How a [`RecordingRunner`] call was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallKind {
    Run,
    Spawn,
}

/// Test runner: records calls and returns a canned output. Never spawns processes.
#[derive(Debug, Clone, Default)]
pub struct RecordingRunner {
    calls: Arc<Mutex<Vec<(CallKind, CommandSpec)>>>,
    response: Arc<Mutex<CommandOutput>>,
}

impl RecordingRunner {
    pub fn new() -> Self {
        Self::with_response(CommandOutput {
            status: Some(0),
            ..CommandOutput::default()
        })
    }

    pub fn with_response(response: CommandOutput) -> Self {
        Self {
            calls: Arc::default(),
            response: Arc::new(Mutex::new(response)),
        }
    }

    /// All recorded calls in order.
    pub fn calls(&self) -> Vec<(CallKind, CommandSpec)> {
        self.calls.lock().map(|c| c.clone()).unwrap_or_default()
    }

    /// Recorded calls as `program arg1 arg2 …` strings, handy for assertions.
    pub fn command_lines(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .map(|(_, spec)| {
                std::iter::once(spec.program)
                    .chain(spec.args)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    }

    fn record(&self, kind: CallKind, spec: &CommandSpec) {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push((kind, spec.clone()));
        }
    }
}

impl CommandRunner for RecordingRunner {
    fn run<'a>(
        &'a self,
        spec: &'a CommandSpec,
    ) -> BoxFuture<'a, Result<CommandOutput, CommandError>> {
        self.record(CallKind::Run, spec);
        let response = self.response.lock().map(|r| r.clone()).unwrap_or_default();
        Box::pin(async move { Ok(response) })
    }

    fn spawn(&self, spec: &CommandSpec) -> Result<(), CommandError> {
        self.record(CallKind::Spawn, spec);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_lines() {
        let line = |n: Notification| {
            let s = n.command();
            format!("{} {}", s.program, s.args.join(" "))
        };
        assert_eq!(
            line(Notification::new("-x", "body", false)),
            "notify-send --app-name=luneodeck -- -x body"
        );
        assert_eq!(
            line(Notification::new("T", "", true)),
            "notify-send --app-name=luneodeck -u critical -- T "
        );
    }

    #[tokio::test]
    async fn recording_runner_records_without_spawning() {
        let runner = RecordingRunner::new();
        let out = runner
            .run(&CommandSpec::new("wpctl").args(["set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"]))
            .await
            .unwrap();
        assert!(out.success());
        runner.spawn(&CommandSpec::new("firefox")).unwrap();
        assert_eq!(
            runner.command_lines(),
            ["wpctl set-mute @DEFAULT_AUDIO_SINK@ toggle", "firefox"]
        );
        assert_eq!(runner.calls()[1].0, CallKind::Spawn);
    }

    #[tokio::test]
    async fn tokio_runner_passes_args_verbatim() {
        let out = TokioRunner
            .run(&CommandSpec::new("printf").args(["%s|", "a b", "$HOME"]))
            .await
            .unwrap();
        assert!(out.success());
        assert_eq!(out.stdout, "a b|$HOME|");
    }

    #[tokio::test]
    async fn tokio_runner_times_out() {
        let err = TokioRunner
            .run(
                &CommandSpec::new("sleep")
                    .arg("5")
                    .timeout(Duration::from_millis(50)),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, CommandError::Timeout { .. }));
    }

    #[tokio::test]
    async fn spawn_watched_reports_quick_failure() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        TokioRunner
            .spawn_watched(
                &CommandSpec::new("sh")
                    .args(["-c", "echo first >&2; echo 'no such route' >&2; exit 3"]),
                Box::new(move |r| {
                    let _ = tx.send(r);
                }),
            )
            .unwrap();
        assert_eq!(rx.await.unwrap(), "exit status 3: no such route");
    }

    #[tokio::test]
    async fn spawn_watched_ignores_success() {
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        TokioRunner
            .spawn_watched(
                &CommandSpec::new("true"),
                Box::new(move |r| drop(tx.send(r))),
            )
            .unwrap();
        // The callback is dropped without being called.
        assert!(rx.await.is_err());
    }

    #[tokio::test]
    async fn tokio_runner_reports_missing_program() {
        let err = TokioRunner
            .run(&CommandSpec::new("luneodeck-does-not-exist"))
            .await
            .unwrap_err();
        assert!(matches!(err, CommandError::Spawn { .. }));
    }
}
