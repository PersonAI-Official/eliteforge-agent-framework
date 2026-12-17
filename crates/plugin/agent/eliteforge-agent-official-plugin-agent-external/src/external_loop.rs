use async_trait::async_trait;
use eliteforge_agent_core::*;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

/// Delegates execution to an external runtime while retaining Framework's run
/// admission, middleware, lifecycle events, cancellation and timeout path.
pub struct ExternalAgentLoop;

struct ExternalEvents<'a> {
    context: &'a RunContext,
    message_id: String,
    text: Mutex<String>,
    reasoning: Mutex<String>,
    tools: Mutex<Vec<HistoryToolInvocation>>,
    finished: AtomicBool,
}

impl<'a> ExternalEvents<'a> {
    fn new(context: &'a RunContext) -> Self {
        let message_id = RunId::new_v4().to_string();
        context.emit_output(OutputEvent::MessageStarted {
            message_id: message_id.clone(),
        });
        Self {
            context,
            message_id,
            text: Mutex::new(String::new()),
            reasoning: Mutex::new(String::new()),
            tools: Mutex::new(Vec::new()),
            finished: AtomicBool::new(false),
        }
    }

    fn finish(&self, result: &ExternalAgentResult) {
        let streamed = self.text.lock().unwrap_or_else(|error| error.into_inner());
        let matches = result.content.text().starts_with(streamed.as_str());
        self.context.emit_output(OutputEvent::MessageFinished {
            message_id: self.message_id.clone(),
            content: if matches {
                result.content.clone()
            } else {
                streamed.clone().into()
            },
            structured: if matches {
                result.structured.clone()
            } else {
                None
            },
            tool_calls: Vec::new(),
        });
        self.finished.store(true, Ordering::Release);
    }
}

impl Drop for ExternalEvents<'_> {
    fn drop(&mut self) {
        if !self.finished.load(Ordering::Acquire) {
            self.context.emit_output(OutputEvent::MessageAborted {
                message_id: self.message_id.clone(),
            });
        }
    }
}

#[async_trait]
impl ExternalAgentEventSink for ExternalEvents<'_> {
    async fn emit(&self, event: ExternalAgentEvent) {
        match &event {
            ExternalAgentEvent::TextDelta(delta) => {
                {
                    let mut text = self.text.lock().unwrap_or_else(|error| error.into_inner());
                    text.push_str(delta);
                    self.context.emit_output(OutputEvent::TextDelta {
                        message_id: self.message_id.clone(),
                        delta: delta.clone(),
                    });
                }
                self.context.text_delta(delta).await;
            }
            ExternalAgentEvent::ReasoningDelta(delta) => {
                self.reasoning
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_str(delta);
                self.context.emit_output(OutputEvent::ReasoningDelta {
                    message_id: self.message_id.clone(),
                    delta: delta.clone(),
                });
                self.context.reasoning_delta(delta).await;
            }
            ExternalAgentEvent::Tool { name, detail } => {
                let status = external_tool_status(detail);
                let now = unix_time_ms();
                let tool = merge_external_tool_observation(
                    &mut self.tools.lock().unwrap_or_else(|e| e.into_inner()),
                    HistoryToolInvocation {
                        batch_revision: None,
                        batch: None,
                        id: RunId::new_v4(),
                        run_id: self.context.run_id,
                        step_id: self.message_id.clone(),
                        message_id: self.message_id.clone(),
                        call_id: String::new(),
                        tool_id: name.clone(),
                        tool_name: name.clone(),
                        arguments: detail
                            .get("arguments")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null),
                        status,
                        content: Vec::new(),
                        structured: Some(detail.clone()),
                        is_error: None,
                        result_reference: None,
                        started_at_ms: Some(now),
                        finished_at_ms: matches!(
                            status,
                            HistoryStatus::Completed
                                | HistoryStatus::Failed
                                | HistoryStatus::Interrupted
                        )
                        .then_some(now),
                    },
                );
                let mut presented = detail.clone();
                if let Some(object) = presented.as_object_mut() {
                    object.insert("invocationId".into(), serde_json::json!(tool.id));
                    object.insert("messageId".into(), serde_json::json!(tool.message_id));
                    object.insert("historyStatus".into(), serde_json::json!(tool.status));
                }
                self.context.emit_output(OutputEvent::Custom {
                    name: "framework.external_agent".into(),
                    value: serde_json::to_value(ExternalAgentEvent::Tool {
                        name: name.clone(),
                        detail: presented,
                    })
                    .expect("serializable observation"),
                });
            }
            _ => self.context.emit_output(OutputEvent::Custom {
                name: "framework.external_agent".into(),
                value: serde_json::to_value(&event).expect("external observation is serializable"),
            }),
        }
        self.context.emit(AgentEvent::ExternalAgent(event)).await;
    }
}

#[async_trait]
impl AgentLoop for ExternalAgentLoop {
    fn execution_kind(&self) -> &str {
        "EXTERNAL"
    }
    fn cooperative_cancellation(&self) -> bool {
        true
    }
    fn supports_steering(&self) -> bool {
        false
    }
    fn requires_conversations(&self) -> bool {
        false
    }
    fn validate_services(&self, services: &AgentServices) -> Result<(), AgentError> {
        services
            .external_agent
            .as_ref()
            .map(|_| ())
            .ok_or(AgentError::MissingService("ExternalAgent"))
    }
    async fn run(
        &self,
        request: &RunRequest,
        context: &RunContext,
        services: &AgentServices,
    ) -> Result<RunResult, AgentError> {
        let external = services
            .external_agent
            .as_ref()
            .ok_or(AgentError::MissingService("ExternalAgent"))?;
        let session = request
            .extensions
            .get::<ExternalSessionRef>()
            .map(|value| (*value).clone());
        context.check_cancelled()?;
        if let Some(budget) = context.extensions.get::<ContinuationBudget>()
            && !budget.admit_step(
                context.execution_counters.as_ref(),
                request.limits.max_steps,
            )
        {
            return Err(AgentError::Run("continuation step budget exhausted".into()));
        }
        if let Some(counter) = context.extensions.get::<ModelDispatchCounter>() {
            counter.record_step();
        }
        let (mut permit, _) = UsagePermit::reserve_child(
            context.usage.clone(),
            context.token_ceiling,
            context.token_ceiling,
        )?;
        context.persist_budget().await?;
        if let Some(budget) = context.extensions.get::<ContinuationBudget>()
            && let Err(error) = budget.admit_model_call()
        {
            permit.release_unspent();
            context.persist_budget().await?;
            return Err(error.into());
        }
        if let Some(counter) = context.extensions.get::<ModelDispatchCounter>() {
            counter.record_opaque();
        }
        let events = ExternalEvents::new(context);
        // The checkpoint carries only the loop cursor. Conversation, history
        // and tool records commit next to it as an explicit delta: the user
        // turn, the running assistant segment and its step now; the finalized
        // message, step and observed tool calls when the run terminates.
        let mut durable = if let Some(store) = &services.state {
            let checkpoint = Checkpoint::new(
                context.run_id,
                &request.session_id,
                "external",
                1,
                serde_json::json!({"dispatched":true}),
            )
            .with_execution_scope(request.scope())
            .with_branch(
                request
                    .conversation_branch
                    .clone()
                    .unwrap_or_else(|| "main".into()),
            )
            .with_host_metadata(request);
            let step = HistoryStep {
                id: events.message_id.clone(),
                run_id: context.run_id,
                sequence: 1,
                attempt: 1,
                name: "external".into(),
                model: request.model.clone(),
                status: HistoryStatus::Running,
                usage: None,
                started_at_ms: unix_time_ms(),
                finished_at_ms: None,
                detail: None,
            };
            let message = HistoryMessage {
                annotations: Vec::new(),
                requested_skills: Vec::new(),
                id: events.message_id.clone(),
                run_id: context.run_id,
                step_id: Some(events.message_id.clone()),
                role: Role::Assistant,
                phase: None,
                output_index: None,
                provenance: context.assistant_provenance(),
                content: Vec::new(),
                structured: None,
                status: HistoryStatus::Running,
                created_at_ms: unix_time_ms(),
            };
            let user = HistoryMessage::user(context.run_id, &request.input)
                .with_annotations(request.annotations.clone())
                .with_provenance(request.message_provenance.clone());
            let user_context = user.model_message();
            let message_context = message.model_message();
            let delta = RunCommitDelta {
                messages: vec![
                    RunMessage::in_context(user, user_context),
                    RunMessage::in_context(message.clone(), message_context),
                ],
                steps: vec![step.clone()],
                tool_calls: Vec::new(),
                interactions: Vec::new(),
            };
            let previous = store
                .latest_scope(&request.session_id, request.scope())
                .await?;
            let checkpoint = store
                .create(checkpoint, delta, previous.map(|p| p.run_id))
                .await?;
            let ttl = std::time::Duration::from_secs(30);
            let lease = store.claim(context.run_id, RunId::new_v4(), ttl).await?;
            let guard = eliteforge_agent_run_support::ExecutionLeaseGuard::new(
                store.clone(),
                lease.clone(),
                ttl,
                request.limits.cleanup_timeout,
                context.clone(),
            );
            Some((store.clone(), checkpoint, step, message, lease, guard))
        } else {
            None
        };
        let mut external_extensions = request.extensions.clone();
        if let Some(directory) = &request.working_directory {
            external_extensions.insert(ExternalWorkingDirectory(directory.clone()));
        }
        let result = tokio::select! {
            biased;
            _=context.cancellation.cancelled()=>Err(if tokio::time::Instant::now() >= context.deadline {AgentError::Run("external run deadline exceeded".into())} else {AgentError::Cancelled}),
            _=tokio::time::sleep_until(context.deadline)=>Err(AgentError::Run("external run deadline exceeded".into())),
            result=external.run(
                ExternalAgentRequest {
                    annotations: request.annotations.clone(),
                    input: request.input.clone(),
                    model: request
                        .model
                        .as_ref()
                        .map(|model| format!("{}/{}", model.connection, model.model)),
                    session,
                    extensions: external_extensions,
                },
                &events,
            )=>result,
        };
        // Only a typed, certain pre-dispatch failure may release the reservation.
        // Cancellation and transport failures after dispatch remain conservative.
        if matches!(&result, Err(error) if matches!(
            error.primary(),
            AgentError::ExternalNotStarted(_) | AgentError::ExternalNotStartedI18n(_)
        )) {
            permit.release_unspent();
            context.persist_budget().await?;
        }
        if let Some((store, mut checkpoint, mut step, mut message, lease, guard)) = durable.take() {
            let reasoning = events
                .reasoning
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if !reasoning.is_empty() {
                message
                    .content
                    .push(HistoryContentBlock::Reasoning { text: reasoning });
            }
            match &result {
                Ok(result) => {
                    message.content.extend(history_content(&result.content));
                    message.structured = result.structured.clone();
                    message.status = HistoryStatus::Completed;
                    checkpoint.status = ExecutionStatus::Completed;
                    step.usage = Some((&result.usage).into());
                }
                Err(error) => {
                    message.content.push(HistoryContentBlock::Text {
                        text: events
                            .text
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone(),
                    });
                    message.status = HistoryStatus::Interrupted;
                    checkpoint.status = if matches!(error, AgentError::Cancelled) {
                        ExecutionStatus::Cancelled
                    } else {
                        ExecutionStatus::Failed
                    };
                }
            }
            step.status = match checkpoint.status {
                ExecutionStatus::Completed => HistoryStatus::Completed,
                ExecutionStatus::Cancelled => HistoryStatus::Interrupted,
                _ => HistoryStatus::Failed,
            };
            step.finished_at_ms = Some(unix_time_ms());
            let mut tools = events
                .tools
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            for tool in &mut tools {
                finalize_external_tool_observation(tool);
            }
            // External observations are opaque to the model: the external
            // runtime owns its context, so calls carry no model result.
            let delta = RunCommitDelta {
                messages: vec![RunMessage::in_context(
                    message.clone(),
                    message.model_message(),
                )],
                steps: vec![step],
                tool_calls: tools
                    .into_iter()
                    .map(|record| RunToolCall {
                        record,
                        model_result: None,
                    })
                    .collect(),
                interactions: Vec::new(),
            };
            let saved = store
                .commit(&lease, checkpoint.revision, checkpoint, delta)
                .await;
            let released = guard.close().await;
            saved?;
            released?;
        }
        let result = result?;
        // Zero reported usage is unknown, so the whole reserved allowance
        // remains charged. Reported usage itself stays honest in RunResult.
        permit.settle(&result.usage, context.token_ceiling)?;
        context.persist_budget().await?;
        let output = result.content.text();
        if let Some(session) = &result.session {
            events
                .emit(ExternalAgentEvent::Session(session.clone()))
                .await;
        }
        events.finish(&result);
        Ok(RunResult {
            output,
            content: result.content,
            structured: result.structured,
            interactions: Vec::new(),
            status: RunStatus::Completed,
            usage: result.usage,
            steps: 1,
            tool_calls: 0,
            external_session: result.session,
        })
    }
}
