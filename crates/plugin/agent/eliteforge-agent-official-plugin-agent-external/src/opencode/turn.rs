//! Single-turn state machine, watchdog, and cancellation guard for OpenCode `serve`.
use std::{
    collections::HashMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::json;

use super::{
    OpenCodeOptions,
    client::{CreateSessionRequest, OpenCodeClient, SessionLocation},
    events::{OcEvent, StructuredError},
    model::ModelRef,
    server::{ServerProcess, append_stderr},
    sse::SseStream,
};
use crate::{
    ExternalAgentEvent, ExternalAgentResult, ExternalAgentSink, ExternalAgentUsage,
    ExternalCliRequest, TransportError,
};

enum TurnOutcome {
    Succeeded,
    Failed(StructuredError),
    Interrupted(Option<String>),
}

struct CancelGuard {
    server: Option<ServerProcess>,
    client: OpenCodeClient,
    session_id: Option<String>,
    finished: bool,
}

impl CancelGuard {
    fn stderr_snapshot(&self) -> String {
        self.server
            .as_ref()
            .map(ServerProcess::stderr_snapshot)
            .unwrap_or_default()
    }

    fn finish_and_terminate(&mut self) {
        self.finished = true;
        if let Some(mut server) = self.server.take() {
            server.terminate();
        }
    }
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        let server = self.server.take();
        if !self.finished
            && let Some(session_id) = self.session_id.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let client = self.client.clone();
            handle.spawn(async move {
                let _server = server;
                let _ =
                    tokio::time::timeout(Duration::from_millis(500), client.interrupt(&session_id))
                        .await;
            });
            return;
        }
        if let Some(mut server) = server {
            server.terminate();
        }
    }
}

pub(crate) async fn run_turn(
    command: &str,
    directory: &str,
    options: &OpenCodeOptions,
    model: Option<ModelRef>,
    non_interactive: bool,
    request: ExternalCliRequest,
    sink: ExternalAgentSink,
) -> Result<ExternalAgentResult, TransportError> {
    let mut server = ServerProcess::start(command, directory, options).await?;
    let client = OpenCodeClient::new(&server.url, &server.username, &server.password)
        .map_err(|error| TransportError::NotStarted(error.to_string()))?;

    // Subscribe to SSE before sending the prompt so no early events are missed.
    let mut sse = connect_and_wait_ready(&mut server, &client, options.startup_timeout).await?;

    let mut guard = CancelGuard {
        server: Some(server),
        client: client.clone(),
        session_id: None,
        finished: false,
    };

    let requested_session = request
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let is_resumed = requested_session.is_some();

    let session_id = match ensure_session(
        &client,
        directory,
        requested_session.as_deref(),
        model.as_ref(),
        options.agent.as_deref(),
    )
    .await
    {
        Ok(id) => id,
        Err(error) => {
            let tail = guard.stderr_snapshot();
            guard.finish_and_terminate();
            return Err(TransportError::NotStarted(append_stderr(
                &error.to_string(),
                &tail,
            )));
        }
    };
    guard.session_id = Some(session_id.clone());
    sink(ExternalAgentEvent::session_observed(&session_id));

    if let Err(error) = client.send_prompt(&session_id, &request.prompt).await {
        let tail = guard.stderr_snapshot();
        guard.finish_and_terminate();
        return Err(TransportError::Failed(append_stderr(
            &format!("opencode prompt submission failed: {error}"),
            &tail,
        )));
    }

    let idle_timeout = options.idle_timeout;
    let idle_sleep = tokio::time::sleep(idle_timeout);
    tokio::pin!(idle_sleep);

    let mut last_event_name = "prompt_sent";
    let mut accumulated_text = String::new();
    let mut step_usage: Option<ExternalAgentUsage> = None;
    let mut calibrated_usage: Option<ExternalAgentUsage> = None;
    let mut tool_names: HashMap<String, String> = HashMap::new();

    let outcome = loop {
        tokio::select! {
            event = sse.next_event() => {
                match event {
                    Ok(None) => {
                        let tail = guard.stderr_snapshot();
                        guard.finish_and_terminate();
                        return Err(TransportError::Failed(append_stderr(
                            "opencode SSE stream ended unexpectedly",
                            &tail,
                        )));
                    }
                    Err(err) => {
                        let tail = guard.stderr_snapshot();
                        guard.finish_and_terminate();
                        return Err(TransportError::Failed(append_stderr(&err, &tail)));
                    }
                    Ok(Some(raw)) => {
                        let event = OcEvent::parse(&raw.data);
                        if matches!(event, OcEvent::LocationShutdown) {
                            let tail = guard.stderr_snapshot();
                            guard.finish_and_terminate();
                            return Err(TransportError::Failed(append_stderr(
                                "opencode server location shutdown",
                                &tail,
                            )));
                        }
                        if let Some(event_sid) = event.session_id()
                            && event_sid != session_id
                        {
                            continue;
                        }
                        if matches!(event, OcEvent::Unknown | OcEvent::ServerConnected) {
                            continue;
                        }
                        last_event_name = event.kind_name();
                        idle_sleep
                            .as_mut()
                            .reset(tokio::time::Instant::now() + idle_timeout);

                        match event {
                            OcEvent::SessionTextDelta { delta, .. } => {
                                if !delta.is_empty() {
                                    accumulated_text.push_str(&delta);
                                    sink(ExternalAgentEvent::text_delta(delta));
                                }
                            }
                            OcEvent::SessionReasoningDelta { delta, .. } => {
                                if !delta.is_empty() {
                                    sink(ExternalAgentEvent::reasoning_summary_delta(delta));
                                }
                            }
                            OcEvent::SessionToolCalled { call_id, tool_name, .. } => {
                                tool_names.insert(call_id.clone(), tool_name.clone());
                                sink(ExternalAgentEvent::tool_observed(
                                    tool_name,
                                    json!({
                                        "event": "session.tool.called",
                                        "id": call_id,
                                        "status": "running",
                                    }),
                                ));
                            }
                            OcEvent::SessionToolProgress { call_id, .. } => {
                                let name = tool_names
                                    .get(&call_id)
                                    .cloned()
                                    .unwrap_or_else(|| "external".into());
                                sink(ExternalAgentEvent::tool_observed(
                                    name,
                                    json!({
                                        "event": "session.tool.progress",
                                        "id": call_id,
                                        "status": "running",
                                    }),
                                ));
                            }
                            OcEvent::SessionToolSuccess { call_id, tool_name, .. } => {
                                let name = tool_name
                                    .or_else(|| tool_names.get(&call_id).cloned())
                                    .unwrap_or_else(|| "external".into());
                                sink(ExternalAgentEvent::tool_observed(
                                    name,
                                    json!({
                                        "event": "session.tool.success",
                                        "id": call_id,
                                        "status": "completed",
                                    }),
                                ));
                            }
                            OcEvent::SessionToolFailed { call_id, tool_name, .. } => {
                                let name = tool_name
                                    .or_else(|| tool_names.get(&call_id).cloned())
                                    .unwrap_or_else(|| "external".into());
                                sink(ExternalAgentEvent::tool_observed(
                                    name,
                                    json!({
                                        "event": "session.tool.failed",
                                        "id": call_id,
                                        "status": "failed",
                                    }),
                                ));
                            }
                            OcEvent::PermissionAsked { request_id, action, resources, .. } => {
                                let interaction = action.to_ascii_lowercase().replace(['_', '-'], "");
                                let asks_user = non_interactive && matches!(interaction.as_str(),
                                    "question" | "askuser" | "askuserquestion" | "requestuserinput");
                                let decision = if options.auto_approve && !asks_user { "once" } else { "reject" };
                                sink(ExternalAgentEvent::approval_observed(json!({
                                    "event": "permission.asked",
                                    "id": request_id,
                                    "action": action,
                                    "resources": resources,
                                    "decision": decision,
                                })));
                                client
                                    .reply_permission(&session_id, &request_id, decision)
                                    .await
                                    .map_err(|error| TransportError::Failed(error.to_string()))?;
                            }
                            OcEvent::SessionStepStarted { .. } => {
                                sink(ExternalAgentEvent::status("step_start"));
                            }
                            OcEvent::SessionStepEnded { tokens, .. } => {
                                if let Some(tokens) = tokens {
                                    accumulate_usage(&mut step_usage, tokens.to_external_usage());
                                }
                                sink(ExternalAgentEvent::status("step_finish"));
                            }
                            OcEvent::SessionUsageUpdated { tokens, .. } => {
                                calibrated_usage = Some(tokens.to_external_usage());
                            }
                            OcEvent::SessionRetryScheduled { attempt, at, error, .. } => {
                                let retry_after_ms = error
                                    .retry_after_ms
                                    .or_else(|| retry_after_from_epoch_ms(at));
                                sink(ExternalAgentEvent::status_with_detail(
                                    "retry_scheduled",
                                    json!({
                                        "type": error.error_type,
                                        "message": error.message,
                                        "attempt": attempt,
                                        "retryAfterMs": retry_after_ms,
                                        "at": at,
                                    }),
                                ));
                            }
                            OcEvent::SessionStepFailed { error, .. } => {
                                let retryable = error.retry_after_ms.is_some();
                                sink(ExternalAgentEvent::status_with_detail(
                                    "step_failed",
                                    json!({
                                        "type": error.error_type,
                                        "message": error.message,
                                        "status": error.status,
                                        "retryable": retryable,
                                    }),
                                ));
                            }
                            OcEvent::SessionExecutionSucceeded { .. } => {
                                break TurnOutcome::Succeeded;
                            }
                            OcEvent::SessionExecutionFailed { error, .. } => {
                                break TurnOutcome::Failed(error);
                            }
                            OcEvent::SessionExecutionInterrupted { reason, .. } => {
                                break TurnOutcome::Interrupted(reason);
                            }
                            OcEvent::SessionIdle { .. } => {
                                // Fallback only if idle arrives without a terminal execution event.
                                sink(ExternalAgentEvent::status_with_detail(
                                    "idle_fallback",
                                    json!({
                                        "warning": "session.idle received without terminal execution event",
                                    }),
                                ));
                                break TurnOutcome::Succeeded;
                            }
                            OcEvent::SessionCreated { .. }
                            | OcEvent::SessionExecutionStarted { .. }
                            | OcEvent::SessionStepFirstToken { .. }
                            | OcEvent::ServerConnected
                            | OcEvent::LocationShutdown
                            | OcEvent::Unknown => {}
                        }
                    }
                }
            }
            exit_code = wait_server_exit(&mut guard.server) => {
                let tail = guard.stderr_snapshot();
                guard.finish_and_terminate();
                let code = exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "unknown".into());
                return Err(TransportError::Failed(append_stderr(
                    &format!("opencode server exited unexpectedly (exit code {code})"),
                    &tail,
                )));
            }
            () = &mut idle_sleep => {
                let _ = tokio::time::timeout(
                    Duration::from_millis(500),
                    client.interrupt(&session_id),
                )
                .await;
                guard.finish_and_terminate();
                return Err(TransportError::Failed(format!(
                    "Stalled {{ last_event: {last_event_name}, idle_for: {}s }}",
                    idle_timeout.as_secs()
                )));
            }
        }
    };

    match outcome {
        TurnOutcome::Succeeded => {
            let fetched_text = client
                .get_last_assistant_text(&session_id)
                .await
                .ok()
                .flatten()
                .filter(|text| !text.is_empty());
            let streamed_anything = !accumulated_text.is_empty();
            let final_output = fetched_text.unwrap_or(accumulated_text);
            if !streamed_anything && !final_output.is_empty() {
                sink(ExternalAgentEvent::text_delta(final_output.clone()));
            }
            let usage = if is_resumed {
                step_usage.or(calibrated_usage)
            } else {
                calibrated_usage.or(step_usage)
            };
            guard.finish_and_terminate();
            Ok(ExternalAgentResult {
                output: final_output,
                usage,
                session_id: Some(session_id),
                run_id: None,
            })
        }
        TurnOutcome::Interrupted(reason) => {
            guard.finish_and_terminate();
            Err(TransportError::Failed(format!(
                "opencode execution interrupted: {}",
                reason.unwrap_or_else(|| "unknown".into())
            )))
        }
        TurnOutcome::Failed(error) => {
            let rejected = format_rejected_error(&client, model.as_ref(), error).await;
            guard.finish_and_terminate();
            Err(rejected)
        }
    }
}

async fn connect_and_wait_ready(
    server: &mut ServerProcess,
    client: &OpenCodeClient,
    startup_timeout: Duration,
) -> Result<SseStream, TransportError> {
    let connect_fut = async {
        let response = client
            .subscribe_events()
            .await
            .map_err(|error| error.to_string())?;
        let mut sse = SseStream::new(response);
        loop {
            tokio::select! {
                event = sse.next_event() => {
                    match event {
                        Ok(Some(raw)) => {
                            if matches!(OcEvent::parse(&raw.data), OcEvent::ServerConnected) {
                                return Ok(sse);
                            }
                        }
                        Ok(None) => return Err("opencode SSE stream closed before server.connected".into()),
                        Err(error) => return Err(error),
                    }
                }
                exit_code = server.exited() => {
                    let code = exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "unknown".into());
                    return Err(format!("opencode server exited ({code}) before server.connected"));
                }
            }
        }
    };

    match tokio::time::timeout(startup_timeout, connect_fut).await {
        Ok(Ok(sse)) => Ok(sse),
        Ok(Err(message)) => {
            let tail = server.stderr_snapshot();
            server.terminate();
            Err(TransportError::NotStarted(append_stderr(&message, &tail)))
        }
        Err(_) => {
            let tail = server.stderr_snapshot();
            server.terminate();
            Err(TransportError::NotStarted(append_stderr(
                &format!(
                    "opencode SSE server.connected timed out after {}s",
                    startup_timeout.as_secs()
                ),
                &tail,
            )))
        }
    }
}

async fn ensure_session(
    client: &OpenCodeClient,
    directory: &str,
    requested_session_id: Option<&str>,
    model: Option<&ModelRef>,
    agent: Option<&str>,
) -> Result<String, super::client::ClientError> {
    let agent = agent
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    if let Some(session_id) = requested_session_id {
        if let Some(existing) = client.get_session(session_id).await? {
            if let Some(target_model) = model
                && existing.model.as_ref() != Some(target_model)
            {
                client.set_session_model(&existing.id, target_model).await?;
            }
            return Ok(existing.id);
        }
        let created = client
            .create_session(&CreateSessionRequest {
                id: Some(session_id.to_owned()),
                location: SessionLocation {
                    directory: directory.to_owned(),
                },
                model: model.cloned(),
                agent,
            })
            .await?;
        return Ok(created.id);
    }

    let created = client
        .create_session(&CreateSessionRequest {
            id: None,
            location: SessionLocation {
                directory: directory.to_owned(),
            },
            model: model.cloned(),
            agent,
        })
        .await?;
    Ok(created.id)
}

async fn wait_server_exit(server: &mut Option<ServerProcess>) -> Option<i32> {
    match server.as_mut() {
        Some(server) => server.exited().await,
        None => std::future::pending().await,
    }
}

fn accumulate_usage(target: &mut Option<ExternalAgentUsage>, next: ExternalAgentUsage) {
    *target = Some(match target.take() {
        None => next,
        Some(prev) => ExternalAgentUsage {
            input_tokens: prev.input_tokens.saturating_add(next.input_tokens),
            output_tokens: prev.output_tokens.saturating_add(next.output_tokens),
            total_tokens: prev.total_tokens.saturating_add(next.total_tokens),
            cached_input_tokens: sum_opt(prev.cached_input_tokens, next.cached_input_tokens),
            reasoning_tokens: sum_opt(prev.reasoning_tokens, next.reasoning_tokens),
        },
    });
}

fn sum_opt(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.saturating_add(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn retry_after_from_epoch_ms(at: Option<u64>) -> Option<u64> {
    let at = at?;
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())?;
    Some(at.saturating_sub(now_ms))
}

async fn format_rejected_error(
    client: &OpenCodeClient,
    model: Option<&ModelRef>,
    error: StructuredError,
) -> TransportError {
    let kind = error.error_type;
    let retryable = error.retry_after_ms.is_some()
        || (!matches!(kind.as_str(), "provider.auth" | "provider.no-route")
            && error
                .status
                .is_some_and(|status| status == 429 || status >= 500));

    let message = match kind.as_str() {
        "provider.auth" => {
            if let Some(provider_id) = model.map(|m| m.provider_id.as_str()) {
                let env_names = client.get_provider_env_names(provider_id).await;
                let message = eliteforge_agent_core::I18nMessage::new(
                    "framework.external_agent.provider_auth",
                )
                .with_arg("provider_id", provider_id)
                .with_arg("error", error.message)
                .with_arg("env_names", env_names.join(", "));
                return TransportError::I18n(message);
            } else {
                return TransportError::I18n(
                    eliteforge_agent_core::I18nMessage::new(
                        "framework.external_agent.provider_auth",
                    )
                    .with_arg("provider_id", "opencode")
                    .with_arg("error", error.message)
                    .with_arg("env_names", ""),
                );
            }
        }
        "provider.no-route" => {
            return TransportError::I18n(
                eliteforge_agent_core::I18nMessage::new(
                    "framework.external_agent.model_unavailable",
                )
                .with_arg("error", error.message),
            );
        }
        _ => error.message,
    };

    TransportError::Rejected {
        kind,
        message,
        status: error.status,
        retryable,
    }
}
