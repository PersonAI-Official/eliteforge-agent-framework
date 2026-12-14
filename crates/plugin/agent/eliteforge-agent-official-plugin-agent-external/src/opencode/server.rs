//! Manages the private `opencode serve` child process, stdout handshake, and stderr tail.
use std::{
    collections::VecDeque,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use eliteforge_agent_process::{self, ProcessTree};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::oneshot,
    task::AbortHandle,
};

use super::OpenCodeOptions;
use crate::TransportError;

const MAX_STDERR_LINES: usize = 64;
const MAX_STDERR_BYTES: usize = 8 * 1024;

pub(crate) struct ServerProcess {
    pub url: String,
    pub username: String,
    pub password: String,
    stderr_tail: Arc<Mutex<StderrTail>>,
    tree: ProcessTree,
    readers: Vec<AbortHandle>,
    exit_rx: oneshot::Receiver<Option<i32>>,
}

#[derive(Default)]
struct StderrTail {
    lines: VecDeque<String>,
    total_bytes: usize,
}

impl StderrTail {
    fn push(&mut self, line: String) {
        let len = line.len();
        self.lines.push_back(line);
        self.total_bytes = self.total_bytes.saturating_add(len);
        while self.lines.len() > MAX_STDERR_LINES || self.total_bytes > MAX_STDERR_BYTES {
            if let Some(removed) = self.lines.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(removed.len());
            } else {
                break;
            }
        }
    }

    fn format(&self) -> String {
        self.lines
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl ServerProcess {
    pub async fn start(
        command: &str,
        directory: &str,
        options: &OpenCodeOptions,
    ) -> Result<Self, TransportError> {
        ensure_min_version(
            command,
            directory,
            &options.extra_env,
            options.startup_timeout,
        )
        .await?;

        let mut cmd = Command::new(command);
        eliteforge_agent_process::prepare(&mut cmd);
        cmd.args(["serve", "--hostname", "127.0.0.1", "--port", "0"])
            .current_dir(directory)
            .env("NO_COLOR", "1")
            .env_remove("OPENCODE_SERVER_PASSWORD")
            .env_remove("OPENCODE_SERVER_USERNAME")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut preset_username = "opencode".to_string();
        let mut preset_password: Option<String> = None;
        for (key, value) in &options.extra_env {
            cmd.env(key, value);
            if key == "OPENCODE_SERVER_PASSWORD" && !value.is_empty() {
                preset_password = Some(value.clone());
            } else if key == "OPENCODE_SERVER_USERNAME" && !value.trim().is_empty() {
                preset_username = value.trim().to_owned();
            }
        }

        let mut child = cmd.spawn().map_err(|error| {
            TransportError::NotStarted(format!("opencode serve failed to start: {error}"))
        })?;
        let pid = child.id().ok_or_else(|| {
            TransportError::NotStarted("opencode serve child has no process identity".into())
        })?;
        let mut tree = ProcessTree::attach(pid).map_err(|error| {
            TransportError::NotStarted(format!("opencode process ownership failed: {error}"))
        })?;

        let stdout = child.stdout.take().ok_or_else(|| {
            TransportError::NotStarted("opencode serve did not expose stdout".into())
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            TransportError::NotStarted("opencode serve did not expose stderr".into())
        })?;

        let stderr_tail = Arc::new(Mutex::new(StderrTail::default()));
        let stderr_tail_writer = stderr_tail.clone();
        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(mut guard) = stderr_tail_writer.lock() {
                    guard.push(line);
                }
            }
        });

        let handshake_result = tokio::time::timeout(
            options.startup_timeout,
            read_handshake(stdout, &mut child, preset_password.as_deref()),
        )
        .await;

        let (url, password, remaining_stdout) = match handshake_result {
            Ok(Ok(value)) => value,
            Ok(Err(message)) => {
                stderr_task.abort();
                tree.terminate();
                let tail = stderr_tail.lock().map(|g| g.format()).unwrap_or_default();
                return Err(TransportError::NotStarted(append_stderr(&message, &tail)));
            }
            Err(_) => {
                stderr_task.abort();
                tree.terminate();
                let tail = stderr_tail.lock().map(|g| g.format()).unwrap_or_default();
                return Err(TransportError::NotStarted(append_stderr(
                    &format!(
                        "opencode serve handshake timed out after {}s",
                        options.startup_timeout.as_secs()
                    ),
                    &tail,
                )));
            }
        };

        let stdout_drain_task = tokio::spawn(async move {
            let mut lines = remaining_stdout;
            while let Ok(Some(_)) = lines.next_line().await {}
        });

        let (exit_tx, exit_rx) = oneshot::channel();
        let exit_task = tokio::spawn(async move {
            let code = child.wait().await.ok().and_then(|status| status.code());
            let _ = exit_tx.send(code);
        });

        Ok(Self {
            url,
            username: preset_username,
            password,
            stderr_tail,
            tree,
            readers: vec![
                stderr_task.abort_handle(),
                stdout_drain_task.abort_handle(),
                exit_task.abort_handle(),
            ],
            exit_rx,
        })
    }

    pub fn stderr_snapshot(&self) -> String {
        self.stderr_tail
            .lock()
            .map(|guard| guard.format())
            .unwrap_or_default()
    }

    pub async fn exited(&mut self) -> Option<i32> {
        match (&mut self.exit_rx).await {
            Ok(code) => code,
            Err(_) => None,
        }
    }

    pub fn terminate(&mut self) {
        for reader in self.readers.drain(..) {
            reader.abort();
        }
        self.tree.terminate();
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        self.terminate();
    }
}

async fn read_handshake(
    stdout: tokio::process::ChildStdout,
    child: &mut Child,
    preset_password: Option<&str>,
) -> Result<
    (
        String,
        String,
        tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    ),
    String,
> {
    let mut lines = BufReader::new(stdout).lines();
    let mut url: Option<String> = None;
    let mut password: Option<String> = preset_password.map(str::to_owned);

    loop {
        tokio::select! {
            line = lines.next_line() => {
                match line {
                    Ok(Some(line)) => {
                        if let Some(parsed_url) = parse_listening_url(&line) {
                            url = Some(parsed_url);
                        }
                        if let Some(parsed_password) = parse_server_password(&line) {
                            password = Some(parsed_password);
                        }
                        if let (Some(u), Some(p)) = (&url, &password) {
                            return Ok((u.clone(), p.clone(), lines));
                        }
                    }
                    Ok(None) => {
                        return Err("opencode serve closed stdout before handshake completed".into());
                    }
                    Err(error) => {
                        return Err(format!("failed reading opencode serve stdout: {error}"));
                    }
                }
            }
            status = child.wait() => {
                let detail = match status {
                    Ok(status) => format!("exited with {}", status.code().map(|c| c.to_string()).unwrap_or_else(|| "signal".into())),
                    Err(error) => format!("wait failed: {error}"),
                };
                return Err(format!("opencode serve {detail} before handshake completed"));
            }
        }
    }
}

fn parse_listening_url(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let rest = trimmed.split("listening on ").nth(1)?;
    let candidate = rest.split_whitespace().next()?.trim_end_matches('/');
    if candidate.starts_with("http://") || candidate.starts_with("https://") {
        Some(candidate.to_owned())
    } else {
        None
    }
}

fn parse_server_password(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix("server password ")?;
    let password = rest.split_whitespace().next()?;
    (!password.is_empty()).then(|| password.to_owned())
}

pub(crate) fn append_stderr(message: &str, stderr_tail: &str) -> String {
    let tail = stderr_tail.trim();
    if tail.is_empty() {
        message.to_owned()
    } else {
        format!("{message}\nstderr:\n{tail}")
    }
}

async fn ensure_min_version(
    command: &str,
    directory: &str,
    extra_env: &[(String, String)],
    startup_timeout: Duration,
) -> Result<(), TransportError> {
    let mut cmd = Command::new(command);
    eliteforge_agent_process::prepare(&mut cmd);
    cmd.arg("--version")
        .current_dir(directory)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in extra_env {
        cmd.env(key, value);
    }

    let mut child = cmd.spawn().map_err(|error| {
        TransportError::NotStarted(format!("opencode command failed to start: {error}"))
    })?;
    let pid = child.id().ok_or_else(|| {
        TransportError::NotStarted("opencode command has no process identity".into())
    })?;
    let mut tree = ProcessTree::attach(pid).map_err(|error| {
        TransportError::NotStarted(format!("opencode process ownership failed: {error}"))
    })?;

    let stdout = child.stdout.take();
    let probe_timeout = startup_timeout.min(Duration::from_secs(3));

    let result = tokio::time::timeout(probe_timeout, async {
        let mut collected = String::new();
        if let Some(stdout) = stdout {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if parse_listening_url(&line).is_some() {
                    // Mock scripts that ignore `--version` and immediately print handshake lines.
                    return Ok(None);
                }
                collected.push_str(&line);
                collected.push('\n');
            }
        }
        let status = child.wait().await.ok();
        Ok::<Option<(bool, String)>, TransportError>(Some((
            status.is_some_and(|s| s.success()),
            collected,
        )))
    })
    .await;

    tree.terminate();

    match result {
        Ok(Ok(Some((true, output)))) => {
            if let Some((major, raw)) = parse_major_version(&output)
                && major < 2
            {
                return Err(TransportError::NotStartedI18n(
                    eliteforge_agent_core::I18nMessage::new(
                        "framework.external_agent.opencode_version_required",
                    )
                    .with_arg("version", raw),
                ));
            }
            Ok(())
        }
        Ok(Ok(Some((false, _)))) | Ok(Ok(None)) | Err(_) => Ok(()),
        Ok(Err(error)) => Err(error),
    }
}

fn parse_major_version(text: &str) -> Option<(u64, String)> {
    for token in text.split_whitespace() {
        let candidate = token.trim().trim_start_matches('v');
        let mut parts = candidate.split('.');
        let Some(major_str) = parts.next() else {
            continue;
        };
        let Some(minor_str) = parts.next() else {
            continue;
        };
        if let (Ok(major), Ok(_minor)) = (
            major_str.parse::<u64>(),
            minor_str
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse::<u64>(),
        ) {
            return Some((major, candidate.to_owned()));
        }
    }
    None
}
