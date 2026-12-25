use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use eliteforge_agent_core::ToolError;
use serde::Serialize;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, Command},
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};
use uuid::Uuid;

use eliteforge_agent_process::ProcessTree;

const MAX_RUNNING_TASKS: usize = 32;
const MAX_RETAINED_TASKS: usize = 256;
pub(crate) const MAX_READ_WAIT: Duration = Duration::from_secs(10);
pub(crate) const MAX_READ_BYTES: usize = 64 * 1024;
pub(crate) const INITIAL_READ_BYTES: usize = 16 * 1024;
pub(crate) const HEAD_PREVIEW_BYTES: usize = 4 * 1024;
const OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

const MAX_INPUT_BYTES: usize = 64 * 1024;
const MAX_ECHO_FIELD_BYTES: usize = 512;
const MAX_ECHO_TOTAL_ARGS_BYTES: usize = 1024;
type InputControl = Arc<Mutex<Option<mpsc::Sender<InputMessage>>>>;

pub(crate) struct CommandRequest {
    pub task_id: String,
    pub capture: Option<(crate::CommandOutputFile, crate::CommandOutputFile)>,
    pub capture_only_if_overflow: bool,
    pub auto_capture_threshold_bytes: usize,
    pub session_id: String,
    pub command: String,
    pub display_command: Option<String>,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub env_remove: Vec<String>,
    pub stdin: Option<String>,
    pub sudo: Option<crate::sudo::SudoInput>,
    pub interactive: bool,
    pub tty: bool,
    pub rows: u16,
    pub cols: u16,
}

/// Generate a command task id. Callers generate this before opening output
/// captures so hosts can derive a stable explicit-capture file name from it.
pub(crate) fn new_task_id() -> String {
    format!("cmd-{}", Uuid::new_v4())
}

/// Echo-truncate one `command` / `args` field. The prefix is kept on whole
/// UTF-8 scalars and an explicit omission marker is appended; the result is
/// always within `max_bytes` (very small caps fall back to a plain boundary
/// cut because even the marker would not fit).
fn bounded_echo_string(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    if max_bytes == 0 {
        return String::new();
    }
    // Reserve room for the widest omission count this value could produce;
    // the actual count never exceeds `value.len()`.
    let suffix_reserve = format!("…[{} bytes omitted]", value.len()).len();
    if max_bytes <= suffix_reserve {
        let mut end = max_bytes;
        while end > 0 && !value.is_char_boundary(end) {
            end -= 1;
        }
        return value[..end].to_owned();
    }
    let mut end = max_bytes - suffix_reserve;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    let omitted = value.len() - end;
    format!("{}…[{omitted} bytes omitted]", &value[..end])
}

/// Echo-truncate the whole `args` list: each field is capped at
/// [`MAX_ECHO_FIELD_BYTES`] and the concatenated echoes at
/// [`MAX_ECHO_TOTAL_ARGS_BYTES`]. Arguments past the remaining budget collapse
/// into one `…[N more args, M bytes omitted]` entry.
fn bounded_echo_args(args: &[String]) -> Vec<String> {
    let bounded: Vec<String> = args
        .iter()
        .map(|arg| bounded_echo_string(arg, MAX_ECHO_FIELD_BYTES))
        .collect();
    let total: usize = bounded.iter().map(String::len).sum();
    if total <= MAX_ECHO_TOTAL_ARGS_BYTES {
        return bounded;
    }
    let mut omitted_bytes = vec![0usize; args.len() + 1];
    for index in (0..args.len()).rev() {
        omitted_bytes[index] = omitted_bytes[index + 1].saturating_add(args[index].len());
    }
    let mut kept_bytes = vec![0usize; bounded.len() + 1];
    for index in 0..bounded.len() {
        kept_bytes[index + 1] = kept_bytes[index].saturating_add(bounded[index].len());
    }
    for kept in (0..args.len()).rev() {
        let marker = format!(
            "…[{} more args, {} bytes omitted]",
            args.len() - kept,
            omitted_bytes[kept]
        );
        if kept_bytes[kept].saturating_add(marker.len()) <= MAX_ECHO_TOTAL_ARGS_BYTES {
            let mut echoed = bounded[..kept].to_vec();
            echoed.push(marker);
            return echoed;
        }
    }
    // Absurdly long counts can make the marker itself exceed the cap.
    let marker = format!(
        "…[{} more args, {} bytes omitted]",
        args.len(),
        omitted_bytes[0]
    );
    let mut end = MAX_ECHO_TOTAL_ARGS_BYTES.min(marker.len());
    while end > 0 && !marker.is_char_boundary(end) {
        end -= 1;
    }
    vec![marker[..end].to_owned()]
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningCommandRecord {
    pub task_id: String,
    pub command: String,
    pub cwd: Option<String>,
    pub pid: u32,
    pub age_ms: u64,
    pub tty: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommandSummary {
    task_id: String,
    command: String,
    args: Vec<String>,
    pub(crate) cwd: Option<String>,
    status: CommandTaskStatus,
    exit_code: Option<i32>,
    tty: bool,
    pid: u32,
    stdin_open: bool,
    age_ms: u64,
}

struct InputMessage {
    data: zeroize::Zeroizing<String>,
    append_newline: bool,
    close: bool,
    ack: oneshot::Sender<Result<(), String>>,
}

struct ProcessExit {
    success: bool,
    code: Option<i32>,
}

enum NativeChild {
    Pipes(Child),
    Pty(crate::pty_process::PtyProcess),
}

struct OwnedChild {
    native: Option<NativeChild>,
    tree: Option<ProcessTree>,
    pid: u32,
    finished: bool,
}

impl OwnedChild {
    fn new(native: NativeChild) -> std::io::Result<Self> {
        let pid = match &native {
            NativeChild::Pipes(child) => child.id(),
            NativeChild::Pty(child) => child.process_id(),
        }
        .ok_or_else(|| std::io::Error::other("command has no process ID"))?;
        let mut owned = Self {
            native: Some(native),
            tree: None,
            pid,
            finished: false,
        };
        if matches!(owned.native, Some(NativeChild::Pipes(_))) {
            owned.tree = Some(ProcessTree::attach(pid)?);
        }
        Ok(owned)
    }

    async fn wait(&mut self) -> std::io::Result<ProcessExit> {
        loop {
            let exit = match self.native.as_mut().expect("owned child") {
                NativeChild::Pipes(child) => child.try_wait()?.map(|s| ProcessExit {
                    success: s.success(),
                    code: s.code(),
                }),
                NativeChild::Pty(child) => child.try_wait()?.map(|s| ProcessExit {
                    success: s.success(),
                    code: if s.signal().is_some() {
                        None
                    } else {
                        i32::try_from(s.exit_code()).ok()
                    },
                }),
            };
            if let Some(exit) = exit {
                self.finished = true;
                return Ok(exit);
            }
            sleep(Duration::from_millis(10)).await;
        }
    }

    fn terminate(&mut self) {
        if let Some(tree) = &mut self.tree {
            tree.terminate();
        }
        match self.native.as_mut() {
            Some(NativeChild::Pipes(child)) if !self.finished => {
                let _ = child.start_kill();
            }
            Some(NativeChild::Pty(child)) => {
                let _ = child.kill();
            }
            _ => {}
        }
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        self.terminate();
        // Tokio reaps pipe children on drop. PTY children need a waiter even if
        // the supervising future was aborted or the runtime has shut down.
        if let Some(NativeChild::Pty(mut child)) = self.native.take()
            && !self.finished
        {
            let _ = std::thread::Builder::new()
                .name("command-pty-reaper".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
    }
}

struct RunningCommand {
    child: OwnedChild,
    input: InputControl,
    stdout_reader: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<()>>,
    stdin_writer: Option<JoinHandle<()>>,
}

impl RunningCommand {
    fn spawn(
        request: &CommandRequest,
        stdout: Arc<Mutex<BoundedOutput>>,
        stderr: Arc<Mutex<BoundedOutput>>,
        limit: usize,
        changes: watch::Sender<u64>,
    ) -> Result<Self, ToolError> {
        let fail = |error: String| {
            ToolError::Failed(format!(
                "command `{}` could not start: {error}",
                request.command
            ))
        };
        let (sender, receiver) = mpsc::channel(4);
        let input = Arc::new(Mutex::new(None));
        let mut process = if request.tty {
            if !request.env_remove.is_empty() {
                return Err(ToolError::Failed(
                    "PTY command environment removal is unsupported".into(),
                ));
            }
            let mut command = crate::PtyCommand::new(&request.command);
            command.args(&request.args);
            if let Some(cwd) = &request.cwd {
                command.cwd(cwd);
            }
            for (name, value) in &request.env {
                command.env(name, value);
            }
            let (process, reader, writer) =
                crate::pty_process::PtyProcess::spawn(&command, request.cols, request.rows)
                    .map_err(|error| fail(error.to_string()))?;
            let child = OwnedChild::new(NativeChild::Pty(process))
                .map_err(|error| fail(error.to_string()))?;
            Self {
                child,
                input: input.clone(),
                stdout_reader: Some(tokio::task::spawn_blocking(move || {
                    pump_pty_output(reader, stdout, limit, changes)
                })),
                stderr_reader: None,
                stdin_writer: Some(tokio::task::spawn_blocking(move || {
                    write_pty_input(writer, receiver)
                })),
            }
        } else {
            let mut command = Command::new(&request.command);
            crate::command_shell::process_arguments(&mut command, &request.command, &request.args);
            command
                .kill_on_drop(true)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            #[cfg(windows)]
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
            if let Some(cwd) = &request.cwd {
                command.current_dir(cwd);
            }
            for key in &request.env_remove {
                command.env_remove(key);
            }
            command.envs(&request.env);
            command.stdin(if request.interactive || request.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
            #[cfg(unix)]
            command.process_group(0);
            let child = command.spawn().map_err(|e| fail(e.to_string()))?;
            let mut child =
                OwnedChild::new(NativeChild::Pipes(child)).map_err(|e| fail(e.to_string()))?;
            let Some(NativeChild::Pipes(native)) = child.native.as_mut() else {
                unreachable!()
            };
            let reader = native.stdout.take().expect("piped stdout");
            let error_reader = native.stderr.take().expect("piped stderr");
            let writer = native.stdin.take();
            Self {
                stdout_reader: Some(tokio::spawn(pump_output(
                    reader,
                    stdout,
                    limit,
                    changes.clone(),
                ))),
                stderr_reader: Some(tokio::spawn(pump_output(
                    error_reader,
                    stderr,
                    limit,
                    changes,
                ))),
                stdin_writer: writer.map(|writer| tokio::spawn(write_pipe_input(writer, receiver))),
                child,
                input: input.clone(),
            }
        };
        if process.stdin_writer.is_some() {
            if let Some(data) = &request.stdin {
                let (ack, _) = oneshot::channel();
                sender
                    .try_send(InputMessage {
                        data: zeroize::Zeroizing::new(data.clone()),
                        append_newline: false,
                        close: !request.interactive && !request.tty,
                        ack,
                    })
                    .map_err(|_| fail("initial stdin queue is unavailable".into()))?;
            }
            if request.interactive || request.tty {
                *lock(&input) = Some(sender);
            }
        }
        // Non-interactive stdin closes after its initial payload, as before.
        process.input = input;
        Ok(process)
    }
}

impl Drop for RunningCommand {
    fn drop(&mut self) {
        self.child.terminate();
        lock(&self.input).take();
        for task in [&self.stdout_reader, &self.stderr_reader, &self.stdin_writer]
            .into_iter()
            .flatten()
        {
            task.abort();
        }
    }
}

async fn write_pipe_input(mut writer: ChildStdin, mut receiver: mpsc::Receiver<InputMessage>) {
    while let Some(message) = receiver.recv().await {
        let result = async {
            writer.write_all(message.data.as_bytes()).await?;
            if message.append_newline {
                writer.write_all(b"\n").await?;
            }
            Ok::<(), std::io::Error>(())
        }
        .await
        .map_err(|e| e.to_string());
        let failed = result.is_err();
        let _ = message.ack.send(result);
        if failed || message.close {
            break;
        }
    }
}

fn write_pty_input(
    mut writer: Box<dyn std::io::Write + Send>,
    mut receiver: mpsc::Receiver<InputMessage>,
) {
    while let Some(message) = receiver.blocking_recv() {
        let result = writer
            .write_all(message.data.as_bytes())
            .and_then(|_| {
                if message.append_newline {
                    writer.write_all(b"\n")
                } else {
                    Ok(())
                }
            })
            .and_then(|_| writer.flush())
            .map_err(|e| e.to_string());
        let failed = result.is_err();
        let _ = message.ack.send(result);
        if failed || message.close {
            break;
        }
    }
}

fn pump_pty_output(
    mut reader: Box<dyn std::io::Read + Send>,
    output: Arc<Mutex<BoundedOutput>>,
    limit: usize,
    changes: watch::Sender<u64>,
) {
    let mut buffer = [0; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => {
                lock(&output).finish(CaptureStatus::Eof, None);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                lock(&output).finish(CaptureStatus::ReadError, Some(error.to_string()));
                break;
            }
            Ok(count) => {
                lock(&output).push(&buffer[..count], limit.max(1));
                changes.send_modify(|revision| *revision = revision.wrapping_add(1));
            }
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct CommandTaskManager {
    tasks: Arc<Mutex<HashMap<String, Arc<CommandTask>>>>,
}

impl CommandTaskManager {
    pub(crate) fn start(
        &self,
        mut request: CommandRequest,
        timeout_limit: Duration,
        permanent: bool,
        output_limit: usize,
    ) -> Result<Arc<CommandTask>, ToolError> {
        let mut tasks = lock(&self.tasks);
        evict_finished_tasks(&mut tasks);
        let running = tasks
            .values()
            .filter(|task| !task.state_tx.borrow().status.is_terminal())
            .count();
        if running >= MAX_RUNNING_TASKS {
            return Err(ToolError::Failed(format!(
                "the Agent already has {MAX_RUNNING_TASKS} running commands"
            )));
        }
        if tasks.len() >= MAX_RETAINED_TASKS {
            return Err(ToolError::Failed(
                "the Agent command history is full".into(),
            ));
        }
        let (state_tx, _) = watch::channel(CommandTaskState::running());
        let (changes_tx, _) = watch::channel(0_u64);
        let (stop_tx, stop_rx) = watch::channel(false);
        let (permanent_tx, permanent_rx) = watch::channel(permanent);
        let (stdout_capture, stderr_capture) = match request.capture.take() {
            Some((stdout, stderr)) => (Some(stdout), Some(stderr)),
            None => (None, None),
        };
        let stdout_buffer = Arc::new(Mutex::new(BoundedOutput::new(
            stdout_capture,
            request.capture_only_if_overflow,
            request.auto_capture_threshold_bytes as u64,
        )));
        let stderr_buffer = Arc::new(Mutex::new(BoundedOutput::new(
            stderr_capture,
            request.capture_only_if_overflow,
            request.auto_capture_threshold_bytes as u64,
        )));
        if request.tty {
            lock(&stderr_buffer).finish(CaptureStatus::Eof, None);
        }
        let process = RunningCommand::spawn(
            &request,
            stdout_buffer.clone(),
            stderr_buffer.clone(),
            output_limit,
            changes_tx.clone(),
        )?;
        let task_id = if request.task_id.is_empty() {
            new_task_id()
        } else {
            request.task_id.clone()
        };
        let display_command = request
            .display_command
            .unwrap_or_else(|| request.command.clone());
        let task = Arc::new(CommandTask {
            task_id: task_id.clone(),
            session_id: request.session_id,
            command: request.command,
            display_command,
            args: request.args,
            cwd: request.cwd,
            tty: request.tty,
            sudo: request.sudo,
            pid: process.child.pid,
            input: process.input.clone(),
            created_at: Instant::now(),
            state_tx: state_tx.clone(),
            changes_tx: changes_tx.clone(),
            stop_tx,
            monitor: Mutex::new(None),
            stdout: stdout_buffer.clone(),
            stderr: stderr_buffer.clone(),
            permanent: permanent_tx,
        });
        let monitor = tokio::spawn(supervise(
            process,
            state_tx,
            changes_tx,
            stop_rx,
            timeout_limit,
            permanent_rx,
            stdout_buffer,
            stderr_buffer,
        ));
        *lock(&task.monitor) = Some(monitor);
        tasks.insert(task_id, task.clone());
        Ok(task)
    }

    pub(crate) fn list(&self, session_id: &str, include_completed: bool) -> Vec<CommandSummary> {
        let mut tasks: Vec<_> = lock(&self.tasks)
            .values()
            .filter(|task| task.session_id == session_id)
            .filter(|task| include_completed || !task.state_tx.borrow().status.is_terminal())
            .cloned()
            .collect();
        tasks.sort_by_key(|task| task.created_at);
        tasks.iter().map(|task| task.summary()).collect()
    }

    pub(crate) fn list_running(&self, session_id: &str) -> Vec<RunningCommandRecord> {
        self.list_running_where(session_id, false)
    }

    fn list_running_where(
        &self,
        session_id: &str,
        exclude_permanent: bool,
    ) -> Vec<RunningCommandRecord> {
        let mut tasks: Vec<_> = lock(&self.tasks)
            .values()
            .filter(|task| task.session_id == session_id)
            .filter(|task| !task.state_tx.borrow().status.is_terminal())
            .filter(|task| !exclude_permanent || !*task.permanent.borrow())
            .cloned()
            .collect();
        tasks.sort_by_key(|task| task.created_at);
        tasks
            .iter()
            .map(|task| RunningCommandRecord {
                task_id: task.task_id.clone(),
                command: task.display_command.clone(),
                cwd: task.cwd.as_ref().map(|p| p.display().to_string()),
                pid: task.pid,
                age_ms: task.created_at.elapsed().as_millis().min(u64::MAX as u128) as u64,
                tty: task.tty,
            })
            .collect()
    }

    pub(crate) async fn stop(&self, session_id: &str, task_id: &str) -> Result<bool, ToolError> {
        let task = self.get(session_id, task_id)?;
        let requested = task.request_stop();
        if requested {
            task.wait_for_terminal(Duration::from_secs(3)).await;
        }
        Ok(requested)
    }

    pub(crate) fn stop_now(&self, session_id: &str, task_id: &str) -> Result<(), ToolError> {
        self.get(session_id, task_id)?.request_stop();
        Ok(())
    }

    pub(crate) fn get(
        &self,
        session_id: &str,
        task_id: &str,
    ) -> Result<Arc<CommandTask>, ToolError> {
        let tasks = lock(&self.tasks);
        tasks
            .get(task_id)
            .filter(|task| task.session_id == session_id)
            .cloned()
            .ok_or_else(|| ToolError::Failed(format!("command task `{task_id}` was not found")))
    }

    pub(crate) fn make_permanent(&self, session_id: &str, task_id: &str) -> Result<(), ToolError> {
        let task = self.get(session_id, task_id)?;
        task.permanent.send_replace(true);
        Ok(())
    }

    pub(crate) fn stop_all(&self) {
        for task in lock(&self.tasks).values() {
            task.request_stop();
        }
    }

    pub(crate) async fn shutdown(&self) -> Result<(), String> {
        let tasks: Vec<_> = lock(&self.tasks).values().cloned().collect();
        for task in &tasks {
            task.request_stop();
        }
        timeout(Duration::from_secs(5), async {
            loop {
                if tasks
                    .iter()
                    .all(|task| task.state_tx.borrow().status.is_terminal())
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "command supervisors did not finish during shutdown".to_owned())
    }

    pub(crate) async fn stop_run_owned(&self, session_id: &str) {
        let tasks: Vec<_> = lock(&self.tasks)
            .values()
            .filter(|task| task.session_id == session_id)
            .filter(|task| !task.state_tx.borrow().status.is_terminal())
            .filter(|task| !*task.permanent.borrow())
            .cloned()
            .collect();
        for task in &tasks {
            task.request_stop();
        }
        timeout(Duration::from_secs(3), async {
            loop {
                if tasks
                    .iter()
                    .all(|task| task.state_tx.borrow().status.is_terminal())
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .ok();
    }
}

fn evict_finished_tasks(tasks: &mut HashMap<String, Arc<CommandTask>>) {
    while tasks.len() >= MAX_RETAINED_TASKS {
        let oldest_finished = tasks
            .iter()
            .filter(|(_, task)| task.state_tx.borrow().status.is_terminal())
            .min_by_key(|(_, task)| task.created_at)
            .map(|(id, _)| id.clone());
        let Some(task_id) = oldest_finished else {
            return;
        };
        tasks.remove(&task_id);
    }
}

pub(crate) struct CommandTask {
    task_id: String,
    session_id: String,
    command: String,
    display_command: String,
    args: Vec<String>,
    cwd: Option<PathBuf>,
    tty: bool,
    pid: u32,
    input: InputControl,
    sudo: Option<crate::sudo::SudoInput>,
    created_at: Instant,
    state_tx: watch::Sender<CommandTaskState>,
    changes_tx: watch::Sender<u64>,
    stop_tx: watch::Sender<bool>,
    monitor: Mutex<Option<JoinHandle<()>>>,
    stdout: Arc<Mutex<BoundedOutput>>,
    stderr: Arc<Mutex<BoundedOutput>>,
    permanent: watch::Sender<bool>,
}

impl CommandTask {
    pub(crate) fn task_id(&self) -> &str {
        &self.task_id
    }
    pub(crate) fn is_sudo(&self) -> bool {
        self.sudo.is_some()
    }
    pub(crate) async fn supply_sudo_password(
        &self,
        run: &eliteforge_agent_core::RunContext,
    ) -> Result<(), ToolError> {
        if let Some(input) = &self.sudo {
            input.supply(self, run).await?;
        }
        Ok(())
    }

    pub(crate) fn cwd(&self) -> Option<&std::path::Path> {
        self.cwd.as_deref()
    }
    fn summary(&self) -> CommandSummary {
        let state = self.state_tx.borrow().clone();
        CommandSummary {
            task_id: self.task_id.clone(),
            command: bounded_echo_string(&self.command, MAX_ECHO_FIELD_BYTES),
            args: bounded_echo_args(&self.args),
            cwd: self.cwd.as_ref().map(|p| p.display().to_string()),
            tty: self.tty,
            pid: self.pid,
            status: state.status,
            exit_code: state.exit_code,
            age_ms: self.created_at.elapsed().as_millis().min(u64::MAX as u128) as u64,
            stdin_open: self.stdin_open(),
        }
    }

    pub(crate) fn stdin_open(&self) -> bool {
        lock(&self.input)
            .as_ref()
            .is_some_and(|sender| !sender.is_closed())
    }

    pub(crate) async fn write(&self, data: String, close: bool) -> Result<(), ToolError> {
        self.write_input(zeroize::Zeroizing::new(data), close, false)
            .await
    }
    pub(crate) async fn write_secret(
        &self,
        data: zeroize::Zeroizing<String>,
    ) -> Result<(), ToolError> {
        self.write_input(data, true, true).await
    }
    async fn write_input(
        &self,
        data: zeroize::Zeroizing<String>,
        close: bool,
        append_newline: bool,
    ) -> Result<(), ToolError> {
        if data.len() > MAX_INPUT_BYTES {
            return Err(ToolError::Failed(format!(
                "stdin input exceeds {MAX_INPUT_BYTES} bytes"
            )));
        }
        if self.state_tx.borrow().status.is_terminal() {
            return Err(ToolError::Failed("the command has already finished".into()));
        }
        let sender = lock(&self.input).clone().ok_or_else(|| {
            ToolError::Failed(
                "stdin is closed; start the command with interactive=true or tty=true".into(),
            )
        })?;
        let (ack, receipt) = oneshot::channel();
        let permit = timeout(MAX_READ_WAIT, sender.reserve())
            .await
            .map_err(|_| ToolError::Failed("stdin queue is full; no input was sent".into()))?
            .map_err(|_| ToolError::Failed("command stdin is closed".into()))?;
        permit.send(InputMessage {
            data,
            append_newline,
            close,
            ack,
        });
        match timeout(MAX_READ_WAIT, receipt).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(error))) => Err(ToolError::Indeterminate(format!("stdin write failed (input may be partial): {error}"))),
            _ => Err(ToolError::Indeterminate("stdin write was interrupted or timed out; input may have been delivered, do not blindly resend".into())),
        }
    }

    pub(crate) async fn wait_for_terminal(&self, max_wait: Duration) {
        let mut state = self.state_tx.subscribe();
        let _ = timeout(max_wait, async {
            loop {
                if state.borrow().status.is_terminal() || state.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
    }

    pub(crate) async fn wait_for_output(
        &self,
        stdout_cursor: u64,
        stderr_cursor: u64,
        max_wait: Duration,
    ) {
        let mut changes = self.changes_tx.subscribe();
        let revision = *changes.borrow_and_update();
        let has_output = [&self.stdout, &self.stderr]
            .into_iter()
            .zip([stdout_cursor, stderr_cursor])
            .any(|(stream, cursor)| {
                let page = lock(stream).read(cursor, MAX_READ_BYTES);
                !page.content.is_empty() || page.dropped_bytes > 0
            });
        if has_output || self.state_tx.borrow().status.is_terminal() || max_wait.is_zero() {
            return;
        }
        let _ = timeout(max_wait, async {
            loop {
                if *changes.borrow() != revision || self.state_tx.borrow().status.is_terminal() {
                    return;
                }
                if changes.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
    }

    pub(crate) fn request_stop(&self) -> bool {
        if self.state_tx.borrow().status.is_terminal() {
            return false;
        }
        self.stop_tx.send_replace(true);
        true
    }

    /// Initial `command_exec` preview.
    ///
    /// A command that already ended and produced more than
    /// [`INITIAL_READ_BYTES`] returns a Head + Tail preview: `headPreview`
    /// (the first up to [`HEAD_PREVIEW_BYTES`]) plus `content` as the retained
    /// tail (the last up to 12 KiB of the 64 KiB ring window), never
    /// overlapping and together within [`INITIAL_READ_BYTES`]. Cursor reads
    /// stay authoritative: a follow-up read with a non-zero cursor starts at
    /// that cursor (clamped to the earliest retained byte), and cursor `0`
    /// restarts from the earliest retained byte of the ring.
    pub(crate) fn initial_view(&self) -> CommandTaskOutput {
        let state = self.state_tx.borrow().clone();
        let terminal = state.status.is_terminal();
        let stdout = lock(&self.stdout).first_page(terminal, INITIAL_READ_BYTES);
        let stderr = lock(&self.stderr).first_page(terminal, INITIAL_READ_BYTES);
        CommandTaskOutput {
            task_id: self.task_id.clone(),
            status: state.status,
            command: bounded_echo_string(&self.command, MAX_ECHO_FIELD_BYTES),
            args: bounded_echo_args(&self.args),
            cwd: self.cwd.as_ref().map(|path| path.display().to_string()),
            success: state.success,
            exit_code: state.exit_code,
            error: state.error.clone(),
            stdout,
            stderr,
            stop_requested: None,
            tty: self.tty,
            pid: self.pid,
            stdin_open: self.stdin_open(),
        }
    }

    pub fn view(
        &self,
        stdout_cursor: u64,
        stderr_cursor: u64,
        max_bytes: usize,
    ) -> CommandTaskOutput {
        let state = self.state_tx.borrow().clone();
        let stdout = lock(&self.stdout).read(stdout_cursor, max_bytes);
        let stderr = lock(&self.stderr).read(stderr_cursor, max_bytes);
        CommandTaskOutput {
            task_id: self.task_id.clone(),
            status: state.status,
            command: bounded_echo_string(&self.command, MAX_ECHO_FIELD_BYTES),
            args: bounded_echo_args(&self.args),
            cwd: self.cwd.as_ref().map(|path| path.display().to_string()),
            success: state.success,
            exit_code: state.exit_code,
            error: state.error.clone(),
            stdout,
            stderr,
            stop_requested: None,
            tty: self.tty,
            pid: self.pid,
            stdin_open: self.stdin_open(),
        }
    }

    pub(crate) fn completion_summary(&self) -> Option<serde_json::Value> {
        let state = self.state_tx.borrow().clone();
        let stdout = lock(&self.stdout).first_page(true, INITIAL_READ_BYTES);
        let stderr = lock(&self.stderr).first_page(true, INITIAL_READ_BYTES);
        let stdout_truncated = stdout.page_start_cursor > 0;
        let stderr_truncated = stderr.page_start_cursor > 0;
        let mut summary = serde_json::json!({
            "taskId": self.task_id,
            "status": state.status,
            "exitCode": state.exit_code,
            "error": state.error,
            "stdoutBytes": stdout.end_cursor,
            "stderrBytes": stderr.end_cursor,
            "stdoutTruncated": stdout_truncated,
            "stderrTruncated": stderr_truncated,
            "stdoutCaptureStatus": stdout.capture_status,
            "stderrCaptureStatus": stderr.capture_status,
            "stdoutTail": stdout.content,
            "stderrTail": stderr.content,
            "stdoutFileCapture": stdout.file_capture,
            "stderrFileCapture": stderr.file_capture,
        });
        if let Some(head) = stdout.head_preview {
            summary["stdoutHead"] = serde_json::Value::String(head);
        }
        if let Some(head) = stderr.head_preview {
            summary["stderrHead"] = serde_json::Value::String(head);
        }
        Some(summary)
    }
}

impl Drop for CommandTask {
    fn drop(&mut self) {
        self.stop_tx.send_replace(true);
        if let Some(monitor) = lock(&self.monitor).take() {
            monitor.abort();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandTaskStatus {
    Running,
    Completed,
    Cancelled,
    TimedOut,
    Failed,
}

impl CommandTaskStatus {
    fn is_terminal(self) -> bool {
        self != Self::Running
    }
}

#[derive(Debug, Clone)]
struct CommandTaskState {
    status: CommandTaskStatus,
    success: Option<bool>,
    exit_code: Option<i32>,
    error: Option<String>,
}

impl CommandTaskState {
    fn running() -> Self {
        Self {
            status: CommandTaskStatus::Running,
            success: None,
            exit_code: None,
            error: None,
        }
    }

    fn from_status(status: ProcessExit) -> Self {
        Self {
            status: CommandTaskStatus::Completed,
            success: Some(status.success),
            exit_code: status.code,
            error: None,
        }
    }

    fn terminal(status: CommandTaskStatus, error: Option<String>) -> Self {
        Self {
            status,
            success: Some(false),
            exit_code: None,
            error,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandTaskOutput {
    pub task_id: String,
    pub status: CommandTaskStatus,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    /// Command-process result, not the tool invocation status. `None` while a
    /// task is still running; `false` is a normal result for a nonzero exit.
    pub success: Option<bool>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub stdout: OutputPage,
    pub stderr: OutputPage,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_requested: Option<bool>,
    pub tty: bool,
    pub pid: u32,
    pub stdin_open: bool,
}

impl CommandTaskOutput {
    pub(crate) fn stderr_contains(&self, marker: &str) -> bool {
        self.stderr.content.contains(marker)
    }

    pub(crate) fn progress(&self) -> (&str, &str, u64, u64, bool) {
        (
            &self.stdout.content,
            &self.stderr.content,
            self.stdout.next_cursor,
            self.stderr.next_cursor,
            self.status.is_terminal(),
        )
    }

    pub(crate) fn with_stop_requested(mut self, stop_requested: bool) -> Self {
        self.stop_requested = Some(stop_requested);
        self
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureStatus {
    Running,
    Eof,
    ReadError,
    DrainTimeout,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileCaptureMetadata {
    status: &'static str,
    captured_bytes: u64,
    max_bytes: u64,
    /// True when capture stopped at maxBytes before the stream ended
    /// (`status == "limit_exceeded"`).
    truncated: bool,
    /// Bytes durably handed to the host writer; always equals capturedBytes.
    saved_bytes: u64,
    file_ref: Option<serde_json::Value>,
    /// Present only when `fileRef` exists: how to fetch the captured bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    retrieval_hint: Option<serde_json::Value>,
    error: Option<String>,
}

impl FileCaptureMetadata {
    fn sync(&mut self) {
        self.truncated = self.status == "limit_exceeded";
        self.saved_bytes = self.captured_bytes;
    }
}

struct BoundedOutput {
    /// First [`HEAD_PREVIEW_BYTES`] of the stream, never evicted by the tail
    /// ring. Used only for the terminal Head + Tail initial preview.
    head: Vec<u8>,
    bytes: VecDeque<u8>,
    end_cursor: u64,
    capture_status: CaptureStatus,
    capture_error: Option<String>,
    file: Option<crate::CommandOutputFile>,
    file_capture: Option<FileCaptureMetadata>,
    publish_only_if_overflow: bool,
    overflow_threshold_bytes: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputPage {
    pub content: String,
    /// Head preview from byte 0 on a truncated terminal initial page.
    /// Omitted when the full stream fits in the initial page or on cursor reads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_preview: Option<String>,
    /// Raw byte span from byte 0 covered by `headPreview`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_preview_bytes: Option<usize>,
    pub page_start_cursor: u64,
    pub next_cursor: u64,
    pub end_cursor: u64,
    pub has_more: bool,
    /// Bytes irreversibly lost to ring-buffer eviction since the requested
    /// cursor: `retainedStart - requestedCursor` (0 when the cursor is still
    /// retained). Buffered bytes skipped by `omittedPrefixBytes` are NOT
    /// counted here because they can still be read with a smaller cursor.
    pub dropped_bytes: u64,
    /// Buffered bytes before `pageStartCursor`, always
    /// `pageStartCursor - retainedStart`. On a terminal Head + Tail preview
    /// this includes the prefix already shown by `headPreview`; it can also
    /// cover up to three bytes skipped when a cursor lands inside a UTF-8
    /// scalar. 0 for ordinary page-boundary reads.
    pub omitted_prefix_bytes: u64,
    /// Byte span consumed by this page: `nextCursor - pageStartCursor`.
    /// Deliberately not `content.len()`: lossy UTF-8 replacement can expand
    /// invalid bytes, so the content length may exceed the consumed bytes.
    pub returned_bytes: usize,
    /// Bytes still buffered after `next_cursor`: endCursor - nextCursor.
    pub remaining_buffered_bytes: u64,
    pub capture_status: CaptureStatus,
    pub capture_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_capture: Option<FileCaptureMetadata>,
}

impl BoundedOutput {
    fn new(
        file: Option<crate::CommandOutputFile>,
        publish_only_if_overflow: bool,
        overflow_threshold_bytes: u64,
    ) -> Self {
        let file_capture = file.as_ref().map(|file| {
            let mut meta = FileCaptureMetadata {
                status: "writing",
                captured_bytes: 0,
                max_bytes: file.max_bytes,
                truncated: false,
                saved_bytes: 0,
                file_ref: None,
                retrieval_hint: None,
                error: None,
            };
            meta.sync();
            meta
        });
        Self {
            head: Vec::new(),
            bytes: VecDeque::new(),
            end_cursor: 0,
            capture_status: CaptureStatus::Running,
            capture_error: None,
            file,
            file_capture,
            publish_only_if_overflow,
            overflow_threshold_bytes,
        }
    }

    fn finish(&mut self, status: CaptureStatus, error: Option<String>) {
        if self.capture_status == CaptureStatus::Running {
            self.capture_status = status;
            self.capture_error = error;
        }
    }

    fn push(&mut self, incoming: &[u8], capacity: usize) {
        // A blocking PTY reader can outlive its drain deadline. Freeze the
        // snapshot before publishing files so no bytes arrive after finalization.
        if self.capture_status != CaptureStatus::Running {
            return;
        }
        if let (Some(file), Some(meta)) = (&mut self.file, &mut self.file_capture)
            && meta.status == "writing"
        {
            let count = incoming
                .len()
                .min(meta.max_bytes.saturating_sub(meta.captured_bytes) as usize);
            let mut written = 0;
            while written < count {
                match std::io::Write::write(&mut file.writer, &incoming[written..count]) {
                    Ok(0) => {
                        meta.status = "write_error";
                        meta.error = Some("output file writer made no progress".into());
                        break;
                    }
                    Ok(bytes) => {
                        written += bytes;
                        meta.captured_bytes += bytes as u64;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        meta.status = "write_error";
                        meta.error = Some(error.to_string());
                        break;
                    }
                }
            }
            if meta.status == "writing" && count < incoming.len() {
                meta.status = "limit_exceeded";
            }
            meta.sync();
        }
        // Keep the stream start for the terminal Head + Tail preview; the
        // ring below may evict it, this fixed buffer never does.
        if self.head.len() < HEAD_PREVIEW_BYTES {
            let take = incoming.len().min(HEAD_PREVIEW_BYTES - self.head.len());
            self.head.extend_from_slice(&incoming[..take]);
        }
        self.end_cursor += incoming.len() as u64;
        self.bytes.extend(incoming);
        let excess = self.bytes.len().saturating_sub(capacity);
        self.bytes.drain(..excess);
    }

    /// Initial `command_exec` page. A terminal stream larger than `max_bytes`
    /// previews its head plus retained tail; every other read is
    /// cursor-authoritative.
    fn first_page(&self, terminal: bool, max_bytes: usize) -> OutputPage {
        if terminal && self.end_cursor > max_bytes as u64 {
            self.read_head_tail(max_bytes)
        } else {
            self.read(0, max_bytes)
        }
    }

    /// Head + Tail preview: up to `max_bytes / 4` (capped at
    /// [`HEAD_PREVIEW_BYTES`]) from byte 0 plus the last contiguous retained
    /// bytes within the remaining budget, aligned forward to a UTF-8 scalar
    /// boundary. The tail never overlaps the head. `pageStartCursor` is the
    /// first byte actually included in `content`. Bytes evicted before the
    /// retained window are `droppedBytes`; all still-buffered bytes before the
    /// tail start are `omittedPrefixBytes = pageStartCursor - retainedStart`
    /// (this includes the span shown by `headPreview`; they remain readable
    /// with a smaller cursor, e.g. cursor 0).
    fn read_head_tail(&self, max_bytes: usize) -> OutputPage {
        let retained_start = self.end_cursor.saturating_sub(self.bytes.len() as u64);
        let head_budget = (max_bytes / 4).min(HEAD_PREVIEW_BYTES);
        let head_len = utf8_safe_prefix_len(&self.head[..head_budget.min(self.head.len())]);
        let tail_budget = max_bytes.saturating_sub(head_len).max(1);
        let mut offset = self.bytes.len().saturating_sub(tail_budget);
        // Never let the tail run back into the head preview.
        let min_offset = (head_len as u64).saturating_sub(retained_start) as usize;
        offset = offset.max(min_offset);
        while offset < self.bytes.len() && self.bytes[offset] & 0xc0 == 0x80 {
            offset += 1;
        }
        let bytes: Vec<u8> = self.bytes.iter().skip(offset).copied().collect();
        let content = String::from_utf8_lossy(&bytes).into_owned();
        let returned_bytes = bytes.len();
        let page_start_cursor = retained_start + offset as u64;
        let next_cursor = self.end_cursor;
        let head_preview =
            (head_len > 0).then(|| String::from_utf8_lossy(&self.head[..head_len]).into_owned());
        OutputPage {
            content,
            head_preview,
            head_preview_bytes: (head_len > 0).then_some(head_len),
            page_start_cursor,
            next_cursor,
            end_cursor: self.end_cursor,
            has_more: next_cursor < self.end_cursor,
            dropped_bytes: retained_start,
            omitted_prefix_bytes: page_start_cursor.saturating_sub(retained_start),
            returned_bytes,
            remaining_buffered_bytes: self.end_cursor.saturating_sub(next_cursor),
            capture_status: self.capture_status,
            capture_error: self.capture_error.clone(),
            file_capture: self.file_capture.clone(),
        }
    }

    fn read(&self, cursor: u64, max_bytes: usize) -> OutputPage {
        let retained_start = self.end_cursor.saturating_sub(self.bytes.len() as u64);
        let effective_cursor = cursor.clamp(retained_start, self.end_cursor);
        let mut offset = (effective_cursor - retained_start) as usize;
        // Never start in the middle of a valid UTF-8 scalar after eviction.
        while offset < self.bytes.len() && self.bytes[offset] & 0xc0 == 0x80 {
            offset += 1;
        }
        let mut end = (offset + max_bytes.max(1)).min(self.bytes.len());
        if end < self.bytes.len() && self.bytes[end] & 0xc0 == 0x80 {
            while end > offset && self.bytes[end] & 0xc0 == 0x80 {
                end -= 1;
            }
            // A page budget smaller than one scalar may exceed its budget by
            // up to three bytes so even maxBytes=1 makes forward progress.
            if end == offset {
                end = (offset + max_bytes.max(1)).min(self.bytes.len());
                while end < self.bytes.len() && self.bytes[end] & 0xc0 == 0x80 {
                    end += 1;
                }
            }
        }
        let mut bytes: Vec<_> = self
            .bytes
            .iter()
            .skip(offset)
            .take(end - offset)
            .copied()
            .collect();
        if self.capture_status == CaptureStatus::Running {
            // A read can observe a pipe chunk ending mid-scalar. Keep its
            // incomplete suffix for the next page, including after invalid bytes.
            let mut valid = 0;
            while valid < bytes.len() {
                match std::str::from_utf8(&bytes[valid..]) {
                    Ok(_) => break,
                    Err(error) => match error.error_len() {
                        Some(length) => valid += error.valid_up_to() + length,
                        None => {
                            bytes.truncate(valid + error.valid_up_to());
                            break;
                        }
                    },
                }
            }
        }
        let page_start_cursor = retained_start + offset as u64;
        let next_cursor = page_start_cursor + bytes.len() as u64;
        let content = String::from_utf8_lossy(&bytes).into_owned();
        // The byte span is the authoritative "returned bytes" value; lossy
        // replacement of invalid bytes can make `content.len()` larger.
        let returned_bytes = bytes.len();
        OutputPage {
            content,
            head_preview: None,
            head_preview_bytes: None,
            page_start_cursor,
            next_cursor,
            end_cursor: self.end_cursor,
            has_more: next_cursor < self.end_cursor,
            dropped_bytes: retained_start.saturating_sub(cursor),
            omitted_prefix_bytes: page_start_cursor.saturating_sub(effective_cursor),
            returned_bytes,
            remaining_buffered_bytes: self.end_cursor.saturating_sub(next_cursor),
            capture_status: self.capture_status,
            capture_error: self.capture_error.clone(),
            file_capture: self.file_capture.clone(),
        }
    }
}

/// Length of the longest prefix of `bytes` that does not end in the middle of
/// a UTF-8 scalar. Internal invalid sequences are left for `from_utf8_lossy`;
/// only a trailing incomplete scalar is trimmed.
fn utf8_safe_prefix_len(bytes: &[u8]) -> usize {
    let mut end = bytes.len();
    let mut start = end;
    let floor = end.saturating_sub(3);
    while start > floor && bytes[start - 1] & 0xc0 == 0x80 {
        start -= 1;
    }
    if start == 0 {
        return end;
    }
    let lead = bytes[start - 1];
    let width = match lead {
        0x00..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 1,
    };
    if start - 1 + width > end {
        end = start - 1;
    }
    end
}

async fn publish_capture(output: Arc<Mutex<BoundedOutput>>) {
    let (file, publish_only_if_overflow, overflow_threshold_bytes) = {
        let mut guard = lock(&output);
        (
            guard.file.take(),
            guard.publish_only_if_overflow,
            guard.overflow_threshold_bytes,
        )
    };
    let Some(mut file) = file else {
        return;
    };
    let mut meta = lock(&output)
        .file_capture
        .clone()
        .expect("capture metadata");
    if publish_only_if_overflow
        && meta.captured_bytes <= overflow_threshold_bytes
        && meta.status == "writing"
    {
        drop(file);
        lock(&output).file_capture = None;
        return;
    }
    let result = tokio::task::spawn_blocking(
        move || -> Result<Option<crate::CommandOutputPublish>, String> {
            use std::io::Write;
            file.writer.flush().map_err(|error| error.to_string())?;
            // Empty streams have no attachment; the zero byte count is explicit.
            if meta.captured_bytes == 0 && meta.status != "write_error" {
                return Ok(None);
            }
            file.writer.publish().map(Some)
        },
    )
    .await;
    match result {
        Ok(Ok(Some(crate::CommandOutputPublish::Published(reference)))) => {
            meta.retrieval_hint = Some(capture_retrieval_hint(&reference));
            meta.file_ref = Some(reference);
            if meta.status == "writing" {
                meta.status = "saved";
            }
        }
        Ok(Ok(Some(crate::CommandOutputPublish::SkippedQuota))) => {
            meta.file_ref = None;
            meta.retrieval_hint = None;
            meta.status = "skipped_quota";
            meta.error = None;
        }
        Ok(Ok(None)) => {
            meta.file_ref = None;
            meta.retrieval_hint = None;
            if meta.status == "writing" {
                meta.status = "saved";
            }
        }
        error => {
            meta.file_ref = None;
            meta.retrieval_hint = None;
            meta.status = "publish_error";
            meta.error = Some(match error {
                Ok(Err(error)) => error,
                Err(error) => error.to_string(),
                _ => unreachable!(),
            });
        }
    }
    meta.sync();
    lock(&output).file_capture = Some(meta);
}

/// Structured pointer to the unified bounded reader for a captured stream.
fn capture_retrieval_hint(file_ref: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "tool": eliteforge_agent_core::FILE_READ_CALL_NAME,
        "toolId": eliteforge_agent_core::FILE_READ_TOOL_ID,
        "arguments": {"fileRef": file_ref, "offset": 0, "maxBytes": 65536},
        "description": "Call file_read with this fileRef; continue with offset=nextOffset until eof."
    })
}

async fn pump_output<R>(
    mut reader: R,
    output: Arc<Mutex<BoundedOutput>>,
    limit: usize,
    changes: watch::Sender<u64>,
) where
    R: AsyncRead + Unpin,
{
    let mut buffer = [0_u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => {
                lock(&output).finish(CaptureStatus::Eof, None);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                lock(&output).finish(CaptureStatus::ReadError, Some(error.to_string()));
                break;
            }
            Ok(count) => {
                lock(&output).push(&buffer[..count], limit.max(1));
                changes.send_modify(|revision| *revision = revision.wrapping_add(1));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)] // process handle + every channel the task exposes
async fn supervise(
    mut process: RunningCommand,
    state: watch::Sender<CommandTaskState>,
    changes: watch::Sender<u64>,
    mut stop: watch::Receiver<bool>,
    timeout_limit: Duration,
    mut permanent: watch::Receiver<bool>,
    stdout: Arc<Mutex<BoundedOutput>>,
    stderr: Arc<Mutex<BoundedOutput>>,
) {
    let terminal_state = tokio::select! {
        result = process.child.wait() => match result {
            Ok(status) => CommandTaskState::from_status(status),
            Err(error) => CommandTaskState::terminal(CommandTaskStatus::Failed, Some(format!("waiting for the command failed: {error}"))),
        },
        _ = wait_for_stop(&mut stop) => CommandTaskState::terminal(CommandTaskStatus::Cancelled, None),
        _ = async {
            loop {
                if *permanent.borrow() {
                    if permanent.changed().await.is_err() { std::future::pending::<()>().await; }
                } else {
                    tokio::select! {
                        _ = sleep(timeout_limit) => break,
                        changed = permanent.changed() => if changed.is_err() { break },
                    }
                }
            }
        } => CommandTaskState::terminal(CommandTaskStatus::TimedOut, Some("command exceeded its configured timeout".into())),
    };
    // Always reap the direct child and terminate remaining members of its group,
    // including when the shell exits successfully while children remain alive.
    process.child.terminate();
    if !process.child.finished {
        let _ = timeout(OUTPUT_DRAIN_TIMEOUT, process.child.wait()).await;
    }
    lock(&process.input).take();
    // ConPTY closes after its output reader has started draining.
    let drain = async {
        for (reader, output) in [
            (&mut process.stdout_reader, &stdout),
            (&mut process.stderr_reader, &stderr),
        ] {
            if let Some(reader) = reader
                && let Err(error) = reader.await
            {
                lock(output).finish(CaptureStatus::ReadError, Some(error.to_string()));
            }
        }
        if let Some(writer) = &mut process.stdin_writer {
            let _ = writer.await;
        }
    };
    if timeout(OUTPUT_DRAIN_TIMEOUT, drain).await.is_err() {
        for reader in [
            &process.stdout_reader,
            &process.stderr_reader,
            &process.stdin_writer,
        ]
        .into_iter()
        .flatten()
        {
            reader.abort();
        }
    }
    for output in [&stdout, &stderr] {
        lock(output).finish(
            CaptureStatus::DrainTimeout,
            Some("output reader did not reach EOF before the drain deadline".into()),
        );
    }
    // Publish outside stream locks and runtime worker threads.
    tokio::join!(publish_capture(stdout), publish_capture(stderr));
    state.send_replace(terminal_state);
    changes.send_modify(|revision| *revision = revision.wrapping_add(1));
}

async fn wait_for_stop(stop: &mut watch::Receiver<bool>) {
    loop {
        if *stop.borrow() || stop.changed().await.is_err() {
            return;
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terminal_output(bytes: &[u8], capacity: usize) -> BoundedOutput {
        let mut output = BoundedOutput::new(None, false, 0);
        output.push(bytes, capacity);
        output.finish(CaptureStatus::Eof, None);
        output
    }

    fn command_task(
        command: &str,
        args: Vec<String>,
        stdout: BoundedOutput,
        stderr: BoundedOutput,
    ) -> CommandTask {
        let (state_tx, _) = watch::channel(CommandTaskState::from_status(ProcessExit {
            success: true,
            code: Some(0),
        }));
        let (changes_tx, _) = watch::channel(0_u64);
        let (stop_tx, _) = watch::channel(false);
        let (permanent_tx, _) = watch::channel(false);
        CommandTask {
            task_id: "cmd-test".into(),
            session_id: "session-test".into(),
            command: command.to_owned(),
            display_command: command.to_owned(),
            args,
            cwd: None,
            tty: false,
            pid: 1,
            input: Arc::new(Mutex::new(None)),
            sudo: None,
            created_at: Instant::now(),
            state_tx,
            changes_tx,
            stop_tx,
            monitor: Mutex::new(None),
            stdout: Arc::new(Mutex::new(stdout)),
            stderr: Arc::new(Mutex::new(stderr)),
            permanent: permanent_tx,
        }
    }

    #[test]
    fn tail_preview_splits_evicted_and_omitted_prefix_bytes() {
        let small = terminal_output(&vec![b'x'; 20 * 1024], 64 * 1024);
        let page = small.first_page(true, INITIAL_READ_BYTES);
        assert_eq!(page.end_cursor, 20 * 1024);
        assert_eq!(page.head_preview_bytes, Some(4 * 1024));
        assert_eq!(page.head_preview.as_deref().map(str::len), Some(4 * 1024));
        assert_eq!(page.page_start_cursor, 8 * 1024);
        assert_eq!(page.next_cursor, page.end_cursor);
        assert_eq!(page.returned_bytes, 12 * 1024);
        assert_eq!(
            page.returned_bytes as u64,
            page.next_cursor - page.page_start_cursor
        );
        assert_eq!(page.dropped_bytes, 0);
        assert_eq!(page.omitted_prefix_bytes, 8 * 1024);
        assert_eq!(
            page.page_start_cursor,
            page.dropped_bytes + page.omitted_prefix_bytes
        );
        assert_eq!(
            page.head_preview_bytes.unwrap() + page.returned_bytes,
            INITIAL_READ_BYTES
        );
        assert!(page.head_preview_bytes.unwrap() as u64 <= page.page_start_cursor);
        assert!(!page.has_more);
        assert_eq!(page.remaining_buffered_bytes, 0);

        let large = terminal_output(&vec![b'y'; 200 * 1024], 64 * 1024);
        let page = large.first_page(true, INITIAL_READ_BYTES);
        let retained_start = 200 * 1024 - 64 * 1024;
        assert_eq!(page.dropped_bytes, retained_start);
        assert_eq!(page.page_start_cursor, 192_512);
        assert_eq!(page.omitted_prefix_bytes, 52 * 1024);
        assert_eq!(
            page.page_start_cursor,
            retained_start + page.omitted_prefix_bytes
        );
        assert_eq!(page.head_preview_bytes, Some(4 * 1024));
        assert_eq!(page.returned_bytes, 12 * 1024);
        assert_eq!(
            page.returned_bytes as u64,
            page.next_cursor - page.page_start_cursor
        );
        assert_eq!(
            page.head_preview_bytes.unwrap() + page.returned_bytes,
            INITIAL_READ_BYTES
        );
        assert!(!page.has_more);
        assert_eq!(page.remaining_buffered_bytes, 0);

        // A stream that fits in the initial page has no Head preview.
        let short = terminal_output(&vec![b'z'; INITIAL_READ_BYTES], 64 * 1024);
        let page = short.first_page(true, INITIAL_READ_BYTES);
        assert_eq!(page.page_start_cursor, 0);
        assert_eq!(page.head_preview, None);
        assert_eq!(page.head_preview_bytes, None);
        assert_eq!(page.returned_bytes, INITIAL_READ_BYTES);
    }

    #[test]
    fn cursor_reads_only_count_evicted_bytes_as_dropped() {
        let data = vec![b'z'; 200 * 1024];
        let output = terminal_output(&data, 64 * 1024);
        let retained_start = 200 * 1024 - 64 * 1024;

        let page = output.read(0, INITIAL_READ_BYTES);
        assert_eq!(page.page_start_cursor, retained_start);
        assert_eq!(page.dropped_bytes, retained_start);
        assert_eq!(page.omitted_prefix_bytes, 0);
        assert_eq!(
            page.returned_bytes as u64,
            page.next_cursor - page.page_start_cursor
        );
        assert!(page.has_more);
        assert_eq!(
            page.remaining_buffered_bytes,
            page.end_cursor - page.next_cursor
        );
        assert_eq!(
            page.page_start_cursor,
            page.dropped_bytes + page.omitted_prefix_bytes
        );
        assert!(page.head_preview.is_none());
        assert!(page.head_preview_bytes.is_none());

        // A cursor inside the retained window never reports dropped bytes.
        let page = output.read(retained_start + 10, INITIAL_READ_BYTES);
        assert_eq!(page.dropped_bytes, 0);
        assert_eq!(page.omitted_prefix_bytes, 0);
        assert_eq!(page.page_start_cursor, retained_start + 10);
        assert!(page.head_preview.is_none());
        assert!(page.head_preview_bytes.is_none());
    }

    #[test]
    fn returned_bytes_is_byte_span_for_lossy_content() {
        let mut output = BoundedOutput::new(None, false, 0);
        let invalid = vec![b'a', 0xff, b'b', 0xfe, 0xff, b'c'];
        output.push(&invalid, 64 * 1024);
        output.finish(CaptureStatus::Eof, None);
        let page = output.first_page(true, INITIAL_READ_BYTES);
        assert!(page.content.contains('\u{fffd}'));
        assert!(
            page.content.len() > page.returned_bytes,
            "lossy replacement expands content beyond the raw byte span"
        );
        assert_eq!(
            page.returned_bytes as u64,
            page.next_cursor - page.page_start_cursor
        );
        assert_eq!(page.page_start_cursor, 0);
        assert_eq!(page.next_cursor, invalid.len() as u64);
    }

    #[test]
    fn utf8_alignment_skip_is_omitted_not_dropped() {
        // Ring capacity 3 keeps the last three bytes of "éé" (4 bytes), which
        // begins inside the first scalar.
        let data = "éé".as_bytes();
        let page = terminal_output(data, 3).read(0, 64);
        assert_eq!(page.end_cursor, 4);
        assert_eq!(page.page_start_cursor, 2);
        assert_eq!(page.dropped_bytes, 1); // byte 0 evicted
        assert_eq!(page.omitted_prefix_bytes, 1); // continuation byte skipped
        assert_eq!(page.returned_bytes, 2);
        assert_eq!(page.content, "é");
    }

    #[test]
    fn head_tail_preview_preserves_stream_start_after_ring_eviction() {
        let total = 200 * 1024;
        let mut data = vec![b'.'; total];
        data[..13].copy_from_slice(b"START_MARKER\n");
        data[total - 11..].copy_from_slice(b"END_MARKER\n");
        let output = terminal_output(&data, 64 * 1024);

        let page = output.first_page(true, INITIAL_READ_BYTES);
        let head = page.head_preview.as_deref().expect("head preview");
        assert!(head.starts_with("START_MARKER"));
        assert_eq!(page.head_preview_bytes, Some(head.len()));
        assert!(head.len() <= HEAD_PREVIEW_BYTES);
        assert_eq!(head.as_bytes(), &data[..head.len()]);
        assert!(page.content.ends_with("END_MARKER\n"));
        assert_eq!(
            page.head_preview_bytes.unwrap() + page.returned_bytes,
            INITIAL_READ_BYTES
        );
        assert!(page.content.len() <= 12 * 1024);
        assert!(page.page_start_cursor >= page.head_preview_bytes.unwrap() as u64);
        assert_eq!(
            page.returned_bytes as u64,
            page.end_cursor - page.page_start_cursor
        );
        assert_eq!(page.next_cursor, page.end_cursor);
        assert_eq!(page.dropped_bytes, total as u64 - 64 * 1024);
        assert_eq!(
            page.omitted_prefix_bytes,
            page.page_start_cursor - page.dropped_bytes
        );
        assert!(!page.has_more);
        assert_eq!(page.remaining_buffered_bytes, 0);

        // Cursor reads never carry a head preview: cursor 0 starts at the
        // earliest retained byte of the 64 KiB tail ring.
        let cursor_page = output.read(0, INITIAL_READ_BYTES);
        assert!(cursor_page.head_preview.is_none());
        assert!(cursor_page.head_preview_bytes.is_none());
        assert_eq!(cursor_page.page_start_cursor, page.dropped_bytes);
    }

    #[test]
    fn head_tail_preview_respects_utf8_boundaries() {
        // 3-byte scalars: both the 4 KiB head cut and the tail cutoff land
        // inside a scalar, so each must be moved to a scalar boundary.
        let chinese = "中".repeat(7_000); // 21,000 bytes
        let output = terminal_output(chinese.as_bytes(), 64 * 1024);
        let page = output.first_page(true, INITIAL_READ_BYTES);
        let head = page.head_preview.as_deref().expect("head preview");
        let head_len = page.head_preview_bytes.expect("head bytes");
        assert_eq!(head_len, 4_095);
        assert_eq!(head, "中".repeat(1_365));
        assert_eq!(
            page.returned_bytes as u64,
            page.end_cursor - page.page_start_cursor
        );
        assert_eq!(page.page_start_cursor % 3, 0);
        assert_eq!(page.returned_bytes % 3, 0);
        assert_eq!(page.returned_bytes, 12_288);
        assert_eq!(page.content, "中".repeat(page.returned_bytes / 3));
        assert!(head_len + page.returned_bytes <= INITIAL_READ_BYTES);
        assert!(!page.content.contains('\u{fffd}'));
        assert!(!head.contains('\u{fffd}'));

        // 4-byte emoji after an ASCII prefix put both cut points mid-scalar.
        let mut emoji = String::from("a");
        emoji.push_str(&"😀".repeat(5_000));
        let output = terminal_output(emoji.as_bytes(), 64 * 1024);
        let page = output.first_page(true, INITIAL_READ_BYTES);
        let head = page.head_preview.as_deref().expect("head preview");
        let head_len = page.head_preview_bytes.expect("head bytes");
        assert_eq!(head, format!("a{}", "😀".repeat(1_023)));
        assert_eq!(head_len, 1 + 4 * 1_023);
        assert!(head_len + page.returned_bytes <= INITIAL_READ_BYTES);
        assert!(page.content.chars().all(|ch| ch == '😀'));
        assert_eq!(page.returned_bytes % 4, 0);
        assert_eq!(page.returned_bytes, 12_288);
        assert_eq!(page.content, "😀".repeat(3_072));
        assert!(!page.content.contains('\u{fffd}'));
        assert!(page.page_start_cursor >= head_len as u64);
    }

    #[test]
    fn bounded_echo_truncates_large_command_and_args() {
        let command = format!("echo {}", "长".repeat(10_000));
        let args: Vec<String> = (0..8)
            .map(|index| format!("arg-{index}-{}", "x".repeat(1_000)))
            .collect();

        let echoed_command = bounded_echo_string(&command, MAX_ECHO_FIELD_BYTES);
        assert!(echoed_command.len() <= MAX_ECHO_FIELD_BYTES);
        assert!(echoed_command.starts_with("echo 长"));
        assert!(echoed_command.ends_with("bytes omitted]"));
        assert!(command.len() > MAX_ECHO_FIELD_BYTES);

        let echoed_args = bounded_echo_args(&args);
        let args_total: usize = echoed_args.iter().map(String::len).sum();
        assert!(args_total <= MAX_ECHO_TOTAL_ARGS_BYTES);
        assert!(
            echoed_args
                .iter()
                .all(|arg| arg.len() <= MAX_ECHO_FIELD_BYTES)
        );
        assert_eq!(echoed_args.len(), 2);
        assert!(echoed_args.last().unwrap().contains("more args"));
        assert!(echoed_args.last().unwrap().contains("bytes omitted"));

        // Tiny caps still respect the byte limit and never split a scalar.
        for cap in 1..=64 {
            let echoed = bounded_echo_string("😀ab", cap);
            assert!(echoed.len() <= cap);
            assert!(echoed.is_char_boundary(echoed.len()));
        }
        let capped = bounded_echo_string(&"x".repeat(1_000), 128);
        assert!(capped.len() <= 128);
        assert!(capped.ends_with("bytes omitted]"));
        assert!(bounded_echo_args(&[]).is_empty());
        let short = vec!["a".to_owned(), "b".to_owned()];
        assert_eq!(bounded_echo_args(&short), short);

        // The echo cap is applied to every task view without touching the
        // stored command or argv used for execution.
        let task = command_task(
            &command,
            args.clone(),
            terminal_output(&[], 64 * 1024),
            terminal_output(&[], 64 * 1024),
        );
        let summary = task.summary();
        assert_eq!(summary.command, echoed_command);
        assert_eq!(summary.args, echoed_args);
        let initial = task.initial_view();
        assert_eq!(initial.command, echoed_command);
        assert_eq!(initial.args, echoed_args);
        let view = task.view(0, 0, INITIAL_READ_BYTES);
        assert_eq!(view.command, echoed_command);
        assert_eq!(view.args, echoed_args);
        assert!(view.command.len() <= MAX_ECHO_FIELD_BYTES);
        assert!(view.args.iter().map(String::len).sum::<usize>() <= MAX_ECHO_TOTAL_ARGS_BYTES);
        assert_eq!(task.command, command);
        assert_eq!(task.args, args);
    }

    #[test]
    fn completion_summary_includes_head_and_tail_when_truncated() {
        let total = 20 * 1024;
        let mut stdout = vec![b'.'; total];
        stdout[..13].copy_from_slice(b"START_MARKER\n");
        stdout[total - 11..].copy_from_slice(b"END_MARKER\n");
        let stderr = b"short stderr".to_vec();
        let task = command_task(
            "cat log",
            Vec::new(),
            terminal_output(&stdout, 64 * 1024),
            terminal_output(&stderr, 64 * 1024),
        );

        let summary = task.completion_summary().expect("completion summary");
        assert_eq!(summary["taskId"].as_str(), Some("cmd-test"));
        assert_eq!(summary["status"].as_str(), Some("completed"));
        assert_eq!(summary["stdoutBytes"].as_u64(), Some(total as u64));
        assert_eq!(summary["stderrBytes"].as_u64(), Some(stderr.len() as u64));
        assert_eq!(summary["stdoutTruncated"].as_bool(), Some(true));
        assert_eq!(summary["stderrTruncated"].as_bool(), Some(false));
        let stdout_head = summary["stdoutHead"].as_str().expect("stdoutHead");
        let stdout_tail = summary["stdoutTail"].as_str().expect("stdoutTail");
        assert!(stdout_head.starts_with("START_MARKER"));
        assert!(stdout_tail.ends_with("END_MARKER\n"));
        assert!(stdout_head.len() <= HEAD_PREVIEW_BYTES);
        assert!(stdout_head.len() + stdout_tail.len() <= INITIAL_READ_BYTES);
        assert_eq!(stdout_tail.len(), stdout.len() - 8 * 1024);
        assert_eq!(summary["stderrTail"].as_str(), Some("short stderr"));
        assert!(summary.get("stderrHead").is_none());

        // A stream that fits in 16 KiB is not truncated and has no head key.
        let short_task = command_task(
            "echo hi",
            Vec::new(),
            terminal_output(&[b's'; 100], 64 * 1024),
            terminal_output(&[], 64 * 1024),
        );
        let short = short_task.completion_summary().expect("completion summary");
        assert_eq!(short["stdoutTruncated"].as_bool(), Some(false));
        assert_eq!(short["stdoutTail"].as_str().map(str::len), Some(100));
        assert!(short.get("stdoutHead").is_none());
        assert!(short.get("stderrHead").is_none());
        assert_eq!(short["stderrTruncated"].as_bool(), Some(false));
    }
}
