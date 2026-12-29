use std::{path::Path, process::Stdio};

use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
};

use crate::output::{ParsedSystemAgentOutput, parse_complete_stdout, parse_stream_line};
use crate::{
    ExternalAgentEvent as TransportEvent, ExternalAgentEventKind as TransportEventKind,
    ExternalAgentResult, ExternalAgentSink as TransportSink, ExternalCliKind as SystemAgentCliKind,
    ExternalCliRequest, TransportError,
};

const STREAM_DELTA_CHUNK_CHARS: usize = 72;

#[derive(Debug, Clone)]
pub struct ExternalCli {
    command_name: String,
    kind: SystemAgentCliKind,
    working_directory: Option<String>,
    reasoning_effort: Option<String>,
    fast_mode: Option<bool>,
    auto_approve: bool,
    non_interactive: bool,
    dsh_options: crate::DshCliOptions,
    opencode_options: crate::OpenCodeOptions,
}

impl ExternalCli {
    pub fn new(
        kind: SystemAgentCliKind,
        command_name: impl Into<String>,
        working_directory: Option<String>,
    ) -> Self {
        Self {
            command_name: command_name.into(),
            kind,
            working_directory,
            reasoning_effort: None,
            fast_mode: None,
            auto_approve: false,
            non_interactive: false,
            dsh_options: crate::DshCliOptions::default(),
            opencode_options: crate::OpenCodeOptions::default(),
        }
    }

    pub fn with_working_directory(mut self, directory: String) -> Self {
        let directory = std::path::PathBuf::from(directory);
        let directory = if directory.is_relative() {
            self.working_directory
                .as_ref()
                .map(|base| Path::new(base).join(&directory))
                .unwrap_or(directory)
        } else {
            directory
        };
        self.working_directory = Some(directory.to_string_lossy().into_owned());
        self
    }

    pub fn with_reasoning_effort(mut self, effort: Option<String>) -> Self {
        self.reasoning_effort = effort;
        self
    }

    pub fn with_dsh_options(mut self, options: crate::DshCliOptions) -> Self {
        self.dsh_options = options;
        self
    }

    pub fn with_opencode_options(mut self, options: crate::OpenCodeOptions) -> Self {
        self.opencode_options = options;
        self
    }

    pub fn with_fast_mode(mut self, enabled: bool) -> Self {
        self.fast_mode = Some(enabled);
        self
    }

    /// Explicit host authorization for unattended CLI tool execution. Codex
    /// and dsh use their full-access presets; OpenCode approves permission asks.
    /// This is separate from suppressing user questions.
    pub fn with_auto_approve(mut self, enabled: bool) -> Self {
        self.auto_approve = enabled;
        if enabled {
            self.opencode_options.auto_approve = true;
        }
        self
    }

    /// Suppress interactive tools and require the agent to make its own decisions.
    /// Does not itself grant execution permissions.
    pub fn with_non_interactive(mut self, enabled: bool) -> Self {
        self.non_interactive = enabled;
        self
    }

    pub async fn invoke(
        &self,
        mut context: ExternalCliRequest,
        sink: Option<TransportSink>,
    ) -> Result<ExternalAgentResult, TransportError> {
        if self.non_interactive && !context.prompt.trim().is_empty() {
            context.prompt = format!(
                "Unattended execution: do not ask the user questions, request input or confirmation, or wait for user interaction. Make intermediate decisions yourself using reasonable assumptions. Do not invoke question or ask-user tools. If a required credential or capability is unavailable, try alternatives and report the concrete blocker.\n\n{}",
                context.prompt
            );
        }
        if self.kind == SystemAgentCliKind::Dsh {
            return crate::dsh::invoke(
                &self.command_name,
                self.working_directory.as_deref(),
                &self.dsh_options,
                self.reasoning_effort.as_deref(),
                self.auto_approve,
                self.non_interactive,
                context,
                sink.unwrap_or_else(|| std::sync::Arc::new(|_| {})),
            )
            .await;
        }
        if self.kind == SystemAgentCliKind::OpenCode {
            let mut options = self.opencode_options.clone();
            if self.auto_approve {
                options.auto_approve = true;
            }
            return crate::opencode::invoke(
                &self.command_name,
                self.working_directory.as_deref(),
                &options,
                self.reasoning_effort.as_deref(),
                self.non_interactive,
                context,
                sink.unwrap_or_else(|| std::sync::Arc::new(|_| {})),
            )
            .await;
        }
        self.invoke_stream(context, sink.unwrap_or_else(|| std::sync::Arc::new(|_| {})))
            .await
    }

    fn build_command(&self, context: &ExternalCliRequest) -> Result<Command, TransportError> {
        let prompt = context.prompt.trim();
        if prompt.is_empty() {
            return Err(TransportError::PromptRequired);
        }
        let resume_session_id = context
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());

        let mut command = Command::new(&self.command_name);
        eliteforge_agent_process::prepare(&mut command);
        command.env("NO_COLOR", "1");
        let working_directory = self.working_directory.as_deref().ok_or_else(|| {
            TransportError::NotStarted("configured working directory is required".into())
        })?;
        if !Path::new(working_directory).is_absolute() || !Path::new(working_directory).is_dir() {
            return Err(TransportError::NotStarted(format!(
                "configured working directory `{working_directory}` is unavailable"
            )));
        }
        command.current_dir(working_directory);

        match self.kind {
            SystemAgentCliKind::Dsh => unreachable!("dsh uses its own protocol"),
            SystemAgentCliKind::Codex => {
                command.arg("exec");
                if resume_session_id.is_some() {
                    command.arg("resume");
                }
                command.arg("--skip-git-repo-check");
                command.arg("--json");
                if self.auto_approve {
                    command.arg("--dangerously-bypass-approvals-and-sandbox");
                } else if self.non_interactive {
                    command.args(["--config", "approval_policy=\"never\""]);
                }
                if let Some(fast_mode) = self.fast_mode {
                    command.arg("--config");
                    command.arg(if fast_mode {
                        "service_tier=\"fast\""
                    } else {
                        "service_tier=\"default\""
                    });
                    command.arg("--config");
                    command.arg(format!("features.fast_mode={fast_mode}"));
                }
                if let Some(effort) = &self.reasoning_effort {
                    command.arg("--config");
                    command.arg(format!(
                        "model_reasoning_effort={}",
                        serde_json::to_string(effort).expect("string serialization")
                    ));
                }
                if let Some(model_name) =
                    normalized_value(Some(context.model.clone().unwrap_or_default()))
                {
                    command.arg("--model");
                    command.arg(model_name);
                }
                if resume_session_id.is_none() {
                    command.arg("--cd");
                    command.arg(working_directory);
                }
                if let Some(session_id) = resume_session_id {
                    command.arg(session_id);
                }
                command.arg(prompt);
            }
            SystemAgentCliKind::OpenCode => {
                unreachable!("opencode uses its own server protocol")
            }
            SystemAgentCliKind::Agy => {
                command.args([
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                    "--add-dir",
                    working_directory,
                ]);
                if self.auto_approve {
                    command.arg("--dangerously-skip-permissions");
                }
                if let Some(effort) = normalized_value(self.reasoning_effort.clone()) {
                    command.arg("--effort");
                    command.arg(effort);
                }
                if let Some(model_name) = normalized_value(context.model.clone()) {
                    command.arg("--model");
                    command.arg(model_name);
                }
                if let Some(session_id) = resume_session_id {
                    command.arg("--conversation");
                    command.arg(session_id);
                }
            }
        }

        Ok(command)
    }

    async fn invoke_stream(
        &self,
        context: ExternalCliRequest,
        sink: TransportSink,
    ) -> Result<ExternalAgentResult, TransportError> {
        let mut command = self.build_command(&context)?;
        command.kill_on_drop(true);
        let send_stream_json_prompt = self.kind == SystemAgentCliKind::Agy;
        command.stdin(if send_stream_json_prompt {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        command.stdout(Stdio::piped());
        command.stderr(Stdio::piped());

        let mut child = command.spawn().map_err(|error| {
            TransportError::NotStarted(format!(
                "{} command failed to start: {error}",
                system_agent_name(self.kind)
            ))
        })?;

        let mut tree =
            eliteforge_agent_process::ProcessTree::attach(child.id().ok_or_else(|| {
                TransportError::Failed("CLI child has no process identity".into())
            })?)
            .map_err(|error| {
                TransportError::Failed(format!("CLI process ownership failed: {error}"))
            })?;
        let mut reader_handles = Vec::with_capacity(3);
        let stdin_task = if send_stream_json_prompt {
            let mut stdin = child.stdin.take().ok_or_else(|| {
                TransportError::Failed(format!(
                    "{} command did not expose stdin stream",
                    system_agent_name(self.kind)
                ))
            })?;
            let payload = serde_json::json!({
                "event": "user",
                "message": { "content": context.prompt.trim() }
            });
            let mut bytes = serde_json::to_vec(&payload).map_err(|error| {
                TransportError::Failed(format!("failed to serialize agy prompt: {error}"))
            })?;
            bytes.push(b'\n');
            let task = tokio::spawn(async move {
                // Ignore broken pipe when the child exits early with a structured error.
                let _ = stdin.write_all(&bytes).await;
                let _ = stdin.shutdown().await;
            });
            reader_handles.push(task.abort_handle());
            Some(task)
        } else {
            None
        };
        let stdout = child.stdout.take().ok_or_else(|| {
            TransportError::Failed(format!(
                "{} command did not expose stdout stream",
                system_agent_name(self.kind)
            ))
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            TransportError::Failed(format!(
                "{} command did not expose stderr stream",
                system_agent_name(self.kind)
            ))
        })?;

        let kind = self.kind;
        let sink_for_stdout = sink.clone();
        let stdout_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            let mut stream_output = CliStreamOutput::default();
            while let Some(line) = lines
                .next_line()
                .await
                .map_err(|error| format!("{kind:?} stdout read failed: {error}"))?
            {
                stream_output.stdout.push_str(&line);
                stream_output.stdout.push('\n');
                let events = parse_stream_line(kind, line.as_str(), &mut stream_output.parsed);
                for event in events {
                    if event.kind == TransportEventKind::Text {
                        stream_output.emitted_text_delta = true;
                    }
                    sink_for_stdout(event);
                }
            }
            Ok::<CliStreamOutput, String>(stream_output)
        });

        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            let mut stderr_buffer = String::new();
            while let Some(line) = lines
                .next_line()
                .await
                .map_err(|error| format!("{kind:?} stderr read failed: {error}"))?
            {
                stderr_buffer.push_str(&line);
                stderr_buffer.push('\n');
            }
            Ok::<String, String>(stderr_buffer)
        });

        // Reader tasks must not outlive a stopped/dropped Framework run.
        reader_handles.push(stdout_task.abort_handle());
        reader_handles.push(stderr_task.abort_handle());
        let _readers = AbortReaders(reader_handles);
        let status = child.wait().await.map_err(|error| {
            TransportError::Failed(format!(
                "{} command failed while waiting: {error}",
                system_agent_name(self.kind)
            ))
        })?;

        tree.terminate();
        if let Some(task) = stdin_task {
            let _ = task.await;
        }
        let stream_output = stdout_task
            .await
            .map_err(|error| {
                TransportError::Failed(format!(
                    "{} stdout task join failed: {error}",
                    system_agent_name(self.kind)
                ))
            })?
            .map_err(TransportError::Failed)?;

        let stderr = stderr_task
            .await
            .map_err(|error| {
                TransportError::Failed(format!(
                    "{} stderr task join failed: {error}",
                    system_agent_name(self.kind)
                ))
            })?
            .map_err(TransportError::Failed)?;

        if !status.success() {
            let diagnostic = stream_output
                .parsed
                .error
                .as_deref()
                .filter(|text| !text.trim().is_empty())
                .unwrap_or(&stderr);
            return Err(TransportError::Failed(format_command_failure(
                self.kind,
                status.code(),
                &stream_output.stdout,
                diagnostic,
            )));
        }

        if let Some(error) = stream_output.parsed.error.as_deref() {
            return Err(TransportError::Failed(format!(
                "{} command failed: {error}",
                system_agent_name(self.kind)
            )));
        }

        if !stream_output.emitted_text_delta
            && let Some(output) = stream_output.parsed.final_output.clone()
            && !output.is_empty()
        {
            for chunk in split_stream_chunks(output.as_str(), STREAM_DELTA_CHUNK_CHARS) {
                sink(TransportEvent::text_delta(chunk));
            }
        }

        let parsed = if stream_output.parsed.final_output.is_none() {
            parse_complete_stdout(self.kind, &stream_output.stdout)
        } else {
            stream_output.parsed
        };
        self.run_result_from_parsed(context, parsed, stream_output.stdout)
    }

    fn run_result_from_parsed(
        &self,
        context: ExternalCliRequest,
        parsed: ParsedSystemAgentOutput,
        stdout: String,
    ) -> Result<ExternalAgentResult, TransportError> {
        let final_output = parsed
            .final_output
            .or_else(|| normalized_value(Some(stdout)))
            .ok_or_else(|| {
                TransportError::Failed(format!(
                    "{} command returned no assistant output",
                    system_agent_name(self.kind)
                ))
            })?;

        Ok(ExternalAgentResult {
            output: final_output,
            usage: parsed.token_usage,
            session_id: parsed.system_agent_session_id.or(context.session_id),
            run_id: None,
        })
    }
}

#[derive(Debug, Default)]
struct CliStreamOutput {
    emitted_text_delta: bool,
    parsed: ParsedSystemAgentOutput,
    stdout: String,
}

fn format_command_failure(
    kind: SystemAgentCliKind,
    status_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> String {
    let diagnostic = normalized_value(Some(stderr.to_string()))
        .or_else(|| normalized_value(Some(stdout.to_string())))
        .unwrap_or_else(|| "no diagnostics available".into());
    let status = status_code
        .map(|code| code.to_string())
        .unwrap_or_else(|| "unknown".into());
    format!(
        "{} command failed with exit code {}: {}",
        system_agent_name(kind),
        status,
        diagnostic
    )
}

fn normalized_value(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn split_stream_chunks(value: &str, max_chars: usize) -> Vec<String> {
    if value.is_empty() || max_chars == 0 {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0usize;
    for character in value.chars() {
        current.push(character);
        current_chars += 1;
        if current_chars >= max_chars {
            chunks.push(current.clone());
            current.clear();
            current_chars = 0;
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn system_agent_name(kind: SystemAgentCliKind) -> &'static str {
    match kind {
        SystemAgentCliKind::Codex => "codex",
        SystemAgentCliKind::OpenCode => "opencode",
        SystemAgentCliKind::Dsh => "dsh",
        SystemAgentCliKind::Agy => "agy",
    }
}

struct AbortReaders(Vec<tokio::task::AbortHandle>);
impl Drop for AbortReaders {
    fn drop(&mut self) {
        for reader in &self.0 {
            reader.abort();
        }
    }
}
