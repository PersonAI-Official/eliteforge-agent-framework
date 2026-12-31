//! Durable ReAct model and tool execution.
use crate::state::{ReactCursor, ReactState};
use async_trait::async_trait;
use eliteforge_agent_core::budget::{BudgetJournal, ExecutionCounters, UsageLedger};
use eliteforge_agent_core::*;
use eliteforge_agent_framework::*;
use futures::{FutureExt, StreamExt, stream::FuturesUnordered};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};
#[path = "tool_batches.rs"]
mod tool_batches;

/// Bound on consecutive model soft preemptions without a completed response.
/// Repeated steering must converge on a completed model step instead of
/// looping forever without making progress.
const MAX_CONSECUTIVE_STEER_PREEMPTIONS: usize = 8;

/// Structured result for a call that was never dispatched because live
/// steering arrived first. Started calls are always allowed to finish.
fn steered_skipped_output() -> ToolOutput {
    let mut output = ToolOutput::text(
        "Tool not executed: user provided a new steering instruction before this tool started. Re-evaluate your plan using the user's latest message.",
    );
    output.structured = Some(serde_json::json!({
        "kind": "toolSkipped",
        "skipped": true,
        "reason": "steered",
    }));
    output
}

/// Close every call that never started because live steering interrupted the
/// batch. Already-started calls are intentionally preserved so they can drain;
/// returns the skipped indices for tests and diagnostics.
fn skip_unstarted_executions(executions: &mut [ToolExecution]) -> Vec<usize> {
    let mut skipped = Vec::new();
    for (index, execution) in executions.iter_mut().enumerate() {
        if matches!(
            execution.state,
            ToolExecutionState::Planned | ToolExecutionState::Approved
        ) {
            execution.state = ToolExecutionState::Finished(steered_skipped_output());
            skipped.push(index);
        }
    }
    skipped
}

/// Whether live steering is pending in either the framework queue or a
/// host-owned live input source. Both hints are lock-free.
fn steering_pending(context: &RunContext) -> bool {
    context.has_pending_steering()
        || context
            .extensions
            .get::<LiveInputSourceService>()
            .is_some_and(|source| source.0.has_pending())
}

/// Account for one completed-free steering preemption. Bound consecutive
/// preemptions without a completed model response so repeated steering cannot
/// spin the ReAct loop forever.
fn record_steer_preemption(consecutive: &mut usize) -> Result<(), AgentError> {
    *consecutive = consecutive.saturating_add(1);
    if *consecutive > MAX_CONSECUTIVE_STEER_PREEMPTIONS {
        return Err(AgentError::Run(
            "too many consecutive steering preemptions without a completed model response".into(),
        ));
    }
    Ok(())
}

/// A completed model response (including native steered success) resets the
/// consecutive soft-preemption counter.
fn complete_model_step(consecutive: &mut usize) {
    *consecutive = 0;
}

/// Bookkeeping for a soft-preempted model step. Steered attempts produce no
/// completed response, so steps/usage/output/tool call state must stay
/// untouched; only the shared requested-skills selection is synchronized and
/// the consecutive preemption budget advances.
fn settle_steered_outcome(
    state: &mut ReactState,
    context: &RunContext,
    consecutive: &mut usize,
) -> Result<(), AgentError> {
    if let Some(selected) = context.extensions.get::<RequestedSkills>() {
        state.request.requested_skills = selected.names();
    }
    record_steer_preemption(consecutive)
}

pub struct ModelExecutionEngine {
    lease_duration: Duration,
}
impl ModelExecutionEngine {
    pub fn new() -> Self {
        Self {
            lease_duration: Duration::from_secs(30),
        }
    }
}

impl ModelExecutionEngine {
    pub async fn run_react(
        &self,
        request: &RunRequest,
        context: &RunContext,
        services: &AgentServices,
    ) -> Result<RunResult, AgentError> {
        let store = services
            .state
            .clone()
            .ok_or(AgentError::MissingService("StateStore"))?;
        // Conversation messages commit with the checkpoint (single write path).
        // A resumed run keeps the branch recorded on its checkpoint; the
        // request only selects the branch of a new run.
        let branch = request
            .conversation_branch
            .clone()
            .unwrap_or_else(|| "main".into());
        let history = services.history.clone();
        let mut initial_tools = if request.resume.is_none() {
            Some(crate::react_support::ToolSet::load(&services.tools, context).await?)
        } else {
            None
        };
        let (mut checkpoint, mut records) = if let Some(resume) = &request.resume {
            let checkpoint = store.load(resume.run_id).await?;
            if checkpoint.session_id != request.session_id
                || checkpoint.execution_scope != request.scope()
                || checkpoint.loop_id != "framework.react"
                || checkpoint.loop_version != 1
            {
                return Err(AgentError::InvalidConfiguration(
                    "resume identity or ReAct version mismatch".into(),
                ));
            }
            // Committed records, not the checkpoint, carry history; they are
            // read back under the lease below, together with the cursor.
            (checkpoint, RunRecords::default())
        } else {
            let previous = store
                .latest_scope(&request.session_id, request.scope())
                .await?;
            let mut saved_request = request.clone();
            saved_request.resume = None;
            saved_request.extensions = Extensions::default();
            let state = ReactState {
                request: saved_request,
                steps: 0,
                phase_continuations: 0,
                tool_calls: 0,
                tool_batch_limit_reached: false,
                cursor: ReactCursor::Model,
                pending_model_response: None,
                visible_tools: initial_tools
                    .as_ref()
                    .expect("new run catalog")
                    .by_name
                    .values()
                    .filter(|binding| binding.exposed)
                    .map(|binding| binding.descriptor.id.clone())
                    .collect(),
                revoked_tools: BTreeSet::new(),
                interactions: Vec::new(),
                answers: Vec::new(),
                output: Content::default(),
                structured: None,
                usage: Usage::default(),
                budget_usage: Usage::default(),
                child_runs: 0,
                outcome: None,
            };
            let checkpoint = Checkpoint::new(
                context.run_id,
                &request.session_id,
                "framework.react",
                1,
                serde_json::to_value(state).map_err(state_encoding)?,
            )
            .with_execution_scope(request.scope())
            .with_branch(branch.clone())
            .with_host_metadata(request);
            let history = HistoryMessage::user(context.run_id, &request.input)
                .with_annotations(request.annotations.clone())
                .with_requested_skills(request.requested_skills.clone())
                .with_provenance(request.message_provenance.clone());
            let input = RunMessage::in_context(
                history,
                Message::user(&request.input)
                    .with_annotations(request.annotations.clone())
                    .with_provenance(request.message_provenance.clone()),
            );
            let delta = RunCommitDelta {
                messages: vec![input.clone()],
                ..Default::default()
            };
            let checkpoint = store
                .create(checkpoint, delta, previous.map(|p| p.run_id))
                .await?;
            let records = RunRecords {
                messages: vec![input],
                ..Default::default()
            };
            (checkpoint, records)
        };
        let state: ReactState =
            serde_json::from_value(checkpoint.state.clone()).map_err(state_encoding)?;
        if state.request.model_stage.trim().is_empty() {
            return Err(AgentError::InvalidConfiguration(
                "persisted ReAct definition differs from installed ReAct".into(),
            ));
        }
        state.request.limits.validate()?;
        if request.resume.is_some()
            && context.lineage.depth == 0
            && let Some(counter) = context.extensions.get::<ModelDispatchCounter>()
        {
            counter.restore(
                state.request.limits.clone(),
                state.budget_usage.clone(),
                state.steps,
                state.tool_calls,
                state.child_runs,
                !checkpoint.status.is_terminal() && matches!(&state.cursor, ReactCursor::Model),
            );
        }

        if checkpoint.status.is_terminal() {
            if let Some(resume) = &request.resume
                && resume
                    .response
                    .as_ref()
                    .is_some_and(|response| !state.answers.contains(response))
            {
                return Err(AgentError::InvalidConfiguration(
                    "terminal run cannot accept a new answer".into(),
                ));
            }
            let result = match checkpoint.status {
                ExecutionStatus::Cancelled => Err(AgentError::Cancelled),
                ExecutionStatus::Failed => Err(AgentError::Run("persisted ReAct failed".into())),
                _ => Ok(RunResult {
                    output: state.output.text(),
                    content: state.output,
                    structured: state.structured,
                    interactions: state.interactions,
                    status: state.outcome.ok_or_else(|| {
                        AgentError::Run("terminal ReAct is missing its outcome".into())
                    })?,
                    usage: state.usage,
                    steps: state.steps,
                    tool_calls: state.tool_calls,
                    external_session: None,
                }),
            };
            return result;
        }
        let mut tools = match initial_tools.take() {
            Some(tools) => tools,
            None => crate::react_support::ToolSet::load(&services.tools, context).await?,
        };
        let lease = store
            .claim(checkpoint.run_id, RunId::new_v4(), self.lease_duration)
            .await?;
        let guard = eliteforge_agent_run_support::ExecutionLeaseGuard::new(
            store.clone(),
            lease.clone(),
            self.lease_duration,
            request.limits.cleanup_timeout,
            context.clone(),
        );
        let result = async {
            // Reload under the acquired fencing token: state may have advanced after
            // the optimistic read but before claim. Resume always acts on that state.
            checkpoint = store.load(checkpoint.run_id).await?;
            // Answers captured below are injected as new history records; the head
            // must stay the last committed state so their delta is written instead
            // of being treated as already persisted.
            let mut committed_records = RunRecords::default();
            if request.resume.is_some() {
                records = run_records(&history, checkpoint.run_id).await?;
                committed_records = records.clone();
            }
            let mut state: ReactState =
                serde_json::from_value(checkpoint.state.clone()).map_err(state_encoding)?;
            if let ReactCursor::Tools {
                assistant,
                executions,
                message_id,
            } = &mut state.cursor
            {
                // The durable invocation remains authoritative, including when
                // loading a checkpoint written before ToolCall carried its ID.
                for execution in executions.iter_mut() {
                    execution.call.invocation_id = execution.invocation_id;
                    if let Some(call) = assistant
                        .tool_calls
                        .iter_mut()
                        .find(|call| call.id == execution.call.id)
                    {
                        call.invocation_id = execution.invocation_id;
                    }
                }
                // The last message of the step carries the provider's calls.
                // Durable tool records name that step when the cursor does not.
                if message_id.is_empty() {
                    *message_id = records
                        .tool_calls
                        .iter()
                        .find(|t| executions.iter().any(|e| e.invocation_id == t.record.id))
                        .and_then(|t| step_message_id(&records, &t.record.step_id))
                        .unwrap_or_default();
                }
            }
            // The optimistic snapshot can be replaced before we acquire the
            // lease. Never execute its successor without validating it again.
            checkpoint.validate()?;
            if checkpoint.run_id != context.run_id
                || checkpoint.session_id != request.session_id || checkpoint.execution_scope != request.scope()
                || checkpoint.loop_id != "framework.react"
                || checkpoint.loop_version != 1
                || state.request.session_id != checkpoint.session_id
                || checkpoint.status.is_terminal()
            {
                return Err(AgentError::InvalidConfiguration(
                    "acquired checkpoint does not match the installed ReAct and run".into(),
                ));
            }
            state.request.limits.validate()?;
            if !state.request.requested_skills.is_empty() && context.extensions.get::<ExplicitSkillSelectionSupport>().is_none() {
                return Err(AgentError::InvalidConfiguration("restored explicit skills require an installed skills runtime".into()));
            }
            if let Some(selected) = context.extensions.get::<RequestedSkills>() {
                selected.extend(&state.request.requested_skills)?;
                state.request.requested_skills = selected.names();
            }
            if request.resume.is_some() && context.lineage.depth == 0
                && let Some(counter) = context.extensions.get::<ModelDispatchCounter>()
            {
                counter.restore(state.request.limits.clone(), state.budget_usage.clone(), state.steps, state.tool_calls, state.child_runs, !checkpoint.status.is_terminal() && matches!(&state.cursor, ReactCursor::Model));
            }

            state.request.generation.validate()?;
            let mut execution_context = context.clone();
            execution_context.model = state.request.model.clone();
            execution_context.limits.max_steps = execution_context
                .limits
                .max_steps
                .min(state.request.limits.max_steps);
            execution_context.limits.max_total_tokens = execution_context
                .limits
                .max_total_tokens
                .min(state.request.limits.max_total_tokens);
            execution_context.token_ceiling = context
                .token_ceiling
                .min(state.request.limits.max_total_tokens);
            execution_context.max_child_runs = context
                .max_child_runs
                .min(state.request.limits.max_child_runs);
            execution_context.max_child_depth = context
                .max_child_depth
                .min(state.request.limits.max_delegation_depth);
            execution_context.deadline = context
                .deadline
                .min(tokio::time::Instant::now() + state.request.limits.run_timeout);
            let context = &execution_context;
            // An embedded ReAct shares its parent's restored ledger. Resetting
            // it here would erase reservations held by concurrent DAG siblings.
            if context.budget_journal.is_none() {
                context
                    .usage
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .usage = state.budget_usage.clone();
            }
            context
                .child_runs
                .fetch_max(state.child_runs, std::sync::atomic::Ordering::AcqRel);
            context.revoke_tools(&state.revoked_tools.iter().cloned().collect::<Vec<_>>())?;
            for binding in tools.by_name.values_mut() {
                // Hidden legacy aliases stay undiscoverable even if an old
                // checkpoint recorded their historical ID as visible.
                binding.exposed = !binding.legacy_alias
                    && ((tools.gateway
                        && (is_gateway_descriptor(&binding.descriptor)
                            || tools.native_ids.contains(&binding.descriptor.id)))
                        || state.visible_tools.contains(&binding.descriptor.id));
            }
            tools.refresh_gateway_search();
            let mut incoming = request.clone();
            if !state.interactions.is_empty() {
                let manager = services.interactions.as_ref().ok_or(AgentError::MissingService("InteractionStore"))?;
                let publications = state.interaction_publications();
                manager.publish(&publications, context).await?;
                if let Some(response) = incoming.resume.as_ref().and_then(|r| r.response.as_ref())
                    && let Some(interaction) = state.interactions.iter().find(|i|i.id == response.interaction_id) {
                        interaction.validate_response(response, 0)?;
                        manager.0.answer_with_provenance(&context.session_id, response, incoming.message_provenance.as_ref()).await?;
                        incoming.resume.as_mut().unwrap().response = None;
                }
                // Apply committed answers only when their tool batch is complete.
                let unfinished = matches!(&state.cursor, ReactCursor::Tools { executions, .. } if executions.iter().any(|e| !matches!(e.state, ToolExecutionState::Finished(_))));
                let ids = state.interactions.iter()
                    .filter(|interaction| !matches!(interaction.kind, InteractionKind::Input) || !unfinished)
                    .map(|interaction| interaction.id).collect::<Vec<_>>();
                for record in manager.0.get_many(&context.session_id, &ids).await? {
                    if let Some(response) = record.response {
                        let mut answered = incoming.clone();
                        answered.message_provenance = record.response_provenance;
                        answered.resume = Some(ResumeRequest {run_id:context.run_id,response:Some(response)});
                        apply_resume(&answered, &mut state, &checkpoint, &mut records, &tools)?;
                    }
                }
            }
            let resumed = apply_resume(&incoming, &mut state, &checkpoint, &mut records, &tools);
            for binding in tools.by_name.values_mut() {
                binding.exposed = !binding.legacy_alias
                    && ((tools.gateway
                        && (is_gateway_descriptor(&binding.descriptor)
                            || tools.native_ids.contains(&binding.descriptor.id)))
                        || state.visible_tools.contains(&binding.descriptor.id));
            }
            tools.refresh_gateway_search();
            context.revoke_tools(&state.revoked_tools.iter().cloned().collect::<Vec<_>>())?;
            match resumed {
                Err(error) => Err(error),
                Ok(()) => {
                    checkpoint.status = ExecutionStatus::Running;
                    if request.resume.is_some() {
                        // The former executor is gone; its open records are closed.
                        for message in &mut records.messages {
                            if message.history.status == HistoryStatus::Running {
                                message.history.status = HistoryStatus::Interrupted;
                            }
                        }
                        for step in &mut records.steps {
                            if step.status == HistoryStatus::Running {
                                step.status = HistoryStatus::Interrupted;
                                step.finished_at_ms = Some(unix_time_ms());
                            }
                        }
                    }
                    // One authority for this lease: the cursor and every record
                    // the loop and the model committer write next to it.
                    let journal = Arc::new(ReactBudgetJournal {
                        store: store.clone(),
                        lease: lease.clone(),
                        assistant_provenance: context.assistant_provenance(),
                        head: tokio::sync::Mutex::new(RunHead {
                            checkpoint: checkpoint.clone(),
                            records: committed_records,
                        }),
                    });
                    let mut runtime = ModelExecutionRuntime {
                        journal,
                        store: store.as_ref(),
                        lease: &lease,
                        checkpoint,
                        records,
                        state,
                        tools,
                        context,
                        services,
                        processed_results: Default::default(),
                        published_batch_snapshots: Default::default(),
                        consecutive_steer_preemptions: 0,
                    };
                    let result = match runtime.save(None).await {
                        Ok(()) => runtime.execute().await,
                        Err(error) => Err(error),
                    };
                    if let Err(error) = &result {
                        // Storage failures have an unknown write outcome. Never
                        // overwrite them with a guessed terminal transition.
                        if !error.contains_state_error() {
                            runtime.checkpoint.status =
                                if matches!(error.primary(), AgentError::Cancelled) {
                                    ExecutionStatus::Cancelled
                                } else {
                                    ExecutionStatus::Failed
                                };
                            let saved = runtime
                                .save(Some(AgentEvent::RunFailed(error.to_string())))
                                .await;
                            if saved.is_ok()
                                && let ReactCursor::Tools { assistant, executions, .. } =
                                    &runtime.state.cursor
                                {
                                    for event in tool_batches::interrupted_result_events(assistant,executions) {
                                        runtime.context.emit_output(event);
                                    }
                                }
                            return finish_with_cleanup(result, saved);
                        }
                    }
                    result
                }
            }
        }
        .await;
        let released = guard.close().await;
        finish_with_cleanup(result, released.map_err(Into::into))
    }
}

/// A run's committed records for resume. A new run needs none; a resumed run
/// cannot continue without its messages and tool records, so a missing history
/// store is a hard error rather than an empty transcript.
async fn run_records(
    history: &Option<Arc<dyn HistoryStore>>,
    run_id: RunId,
) -> Result<RunRecords, AgentError> {
    let history = history
        .as_ref()
        .ok_or(AgentError::MissingService("HistoryStore"))?;
    match history.run_records(run_id).await {
        Ok(records) => Ok(records),
        Err(StateError::NotFound) => Ok(RunRecords::default()),
        Err(error) => Err(error.into()),
    }
}

fn state_encoding(_: serde_json::Error) -> AgentError {
    AgentError::State(StateError::Invalid(
        "ReAct state cannot be encoded or decoded".into(),
    ))
}

/// The last committed message of one model step. It carries the provider's
/// tool calls and enters the model context once every call has a result.
fn step_message_id(records: &RunRecords, step_id: &str) -> Option<String> {
    records
        .messages
        .iter()
        .rev()
        .find(|m| m.history.step_id.as_deref() == Some(step_id))
        .map(|m| m.id().to_owned())
}

fn apply_resume(
    request: &RunRequest,
    state: &mut ReactState,
    checkpoint: &Checkpoint,
    records: &mut RunRecords,
    tools: &crate::react_support::ToolSet,
) -> Result<(), AgentError> {
    let Some(resume) = &request.resume else {
        return Ok(());
    };
    if let Some(response) = &resume.response {
        if let Some(previous) = state
            .answers
            .iter()
            .find(|a| a.interaction_id == response.interaction_id)
        {
            if previous != response {
                return Err(AgentError::InvalidConfiguration(
                    "conflicting answer for resolved interaction".into(),
                ));
            }
        } else {
            let index = state
                .interactions
                .iter()
                .position(|i| i.id == response.interaction_id)
                .ok_or_else(|| {
                    AgentError::InvalidConfiguration(
                        "interaction is not pending on this run".into(),
                    )
                })?;
            let interaction = &state.interactions[index];
            // Expiry is enforced atomically by InteractionStore when accepting an answer.
            // A committed answer remains valid when recovery happens after expiry.
            interaction.validate_response(response, 0)?;
            match interaction.kind {
                InteractionKind::Input => {
                    if let ReactCursor::Tools {
                        executions,
                        message_id,
                        ..
                    } = &state.cursor
                    {
                        if !executions.iter().any(|e| matches!(&e.state, ToolExecutionState::Finished(output) if matches!(&output.effect, ToolEffect::RequestInput(r) if r.id == interaction.id))) {
                            return Err(AgentError::InvalidConfiguration("input interaction has no matching tool result".into()));
                        }
                        let mut completed = Vec::new();
                        for execution in executions {
                            let ToolExecutionState::Finished(output) = &execution.state else {
                                return Err(AgentError::InvalidConfiguration(
                                    "input answer requires a completed tool batch".into(),
                                ));
                            };
                            let mut output = output.clone();
                            match &output.effect {
                                ToolEffect::ExposeTools(ids) => {
                                    if ids.iter().all(|id| {
                                        tools.by_name.values().any(|b| &b.descriptor.id == id)
                                    }) {
                                        state.visible_tools.extend(ids.iter().cloned());
                                    } else {
                                        output = ToolOutput::error(
                                            "Tool exposure contains an unauthorized ID",
                                        );
                                    }
                                }
                                ToolEffect::SetExposedTools(ids) => {
                                    if ids.iter().all(|id| {
                                        tools.by_name.values().any(|b| &b.descriptor.id == id)
                                    }) {
                                        state.visible_tools = ids.iter().cloned().collect();
                                    } else {
                                        output = ToolOutput::error(
                                            "Tool exposure contains an unauthorized ID",
                                        );
                                    }
                                }
                                ToolEffect::RevokeTools(ids) => {
                                    state.revoked_tools.extend(ids.iter().cloned())
                                }
                                _ => {}
                            }
                            completed.push((execution, output));
                        }
                        // The answered batch is complete: pair every provider
                        // call with its result and release the step message.
                        for (invocation_id, message) in tool_batches::model_results(&completed) {
                            if let Some(record) = records.tool_call_mut(invocation_id)
                                && record.model_result.is_none()
                            {
                                record.model_result = Some(message);
                            }
                        }
                        promote_carrying_message(records, message_id);
                        state.cursor = ReactCursor::Model;
                    }
                    let content = Content(vec![ContentBlock::Json {
                        value: serde_json::json!({"interaction_id":response.interaction_id,"answer":response.value}),
                    }]);
                    // One durable answer message per interaction; replaying a
                    // committed answer replaces the same identity.
                    let mut history = HistoryMessage::user(checkpoint.run_id, &content)
                        .with_provenance(request.message_provenance.clone());
                    history.id = format!("answer/{}", response.interaction_id);
                    upsert_record(
                        &mut records.messages,
                        RunMessage::in_context(
                            history,
                            Message::user(content)
                                .with_provenance(request.message_provenance.clone()),
                        ),
                    );
                }
                InteractionKind::Approval { invocation_id } => {
                    let ReactCursor::Tools { executions, .. } = &mut state.cursor else {
                        return Err(AgentError::InvalidConfiguration(
                            "approval has no pending tool batch".into(),
                        ));
                    };
                    let execution = executions.iter_mut().find(|e| e.invocation_id == invocation_id && matches!(e.state,ToolExecutionState::WaitingApproval { interaction_id } if interaction_id == interaction.id)).ok_or_else(||AgentError::InvalidConfiguration("approval no longer matches pending invocation".into()))?;
                    execution.state = if response.value == serde_json::Value::Bool(true) {
                        ToolExecutionState::Approved
                    } else {
                        ToolExecutionState::Finished(ToolOutput::error(
                            "Tool denied by approval response",
                        ))
                    };
                }
            }
            if let Some(record) = records
                .interactions
                .iter_mut()
                .find(|i| i.id == response.interaction_id)
            {
                record.response = Some(response.value.clone());
                record.response_provenance = request.message_provenance.clone();
            }
            state.interactions.remove(index);
            state.answers.push(response.clone());
        }
    }
    Ok(())
}

/// A message carrying tool calls enters the model context only once every
/// top-level call of its step has a committed result; the store projects those
/// results right after the message, so the transcript never has an unpaired
/// call. A call without a durable record keeps the message out of the context.
fn promote_carrying_message(records: &mut RunRecords, message_id: &str) {
    if message_id.is_empty() {
        return;
    }
    let Some(message) = records.message(message_id) else {
        return;
    };
    if message.context.tool_calls.is_empty() || message.in_model_context {
        return;
    }
    let Some(step_id) = message.history.step_id.as_deref() else {
        return;
    };
    let calls = || {
        records
            .tool_calls
            .iter()
            .filter(move |t| t.record.step_id == step_id && t.record.batch.is_none())
    };
    let pending = calls().any(|t| t.model_result.is_none());
    let recorded = message
        .context
        .tool_calls
        .iter()
        .all(|call| calls().any(|t| t.record.call_id == call.id));
    if !pending
        && recorded
        && let Some(message) = records.message_mut(message_id)
    {
        message.in_model_context = true;
    }
}

/// Records of `next` that differ from the committed `head`.
fn delta_since(head: &RunRecords, next: &RunRecords) -> RunCommitDelta {
    RunCommitDelta {
        messages: next
            .messages
            .iter()
            .filter(|message| head.message(message.id()) != Some(message))
            .cloned()
            .collect(),
        steps: next
            .steps
            .iter()
            .filter(|step| !head.steps.contains(step))
            .cloned()
            .collect(),
        tool_calls: next
            .tool_calls
            .iter()
            .filter(|call| head.tool_call(call.record.id) != Some(call))
            .cloned()
            .collect(),
        interactions: next
            .interactions
            .iter()
            .filter(|interaction| !head.interactions.contains(interaction))
            .cloned()
            .collect(),
    }
}

/// Enforce the batch and per-turn model-visible output budgets over the
/// current tool step, updating execution states to the budgeted outputs.
///
/// Runs only when the step is fully finished or the run is terminal: at that
/// point every top-level result is known and the greedy "largest first"
/// downgrade is computed once, so repeated saves are idempotent and never
/// write duplicate artifacts. `model_results`, `result_events`,
/// `interrupted_results`, batch snapshots and the durable records all read the
/// same execution states afterwards. Returns whether any output changed.
async fn enforce_tool_step_budget(
    executions: &mut [ToolExecution],
    records: &mut RunRecords,
    guard: Option<Arc<dyn ToolOutputBudgetGuard>>,
    session_id: &str,
    terminal: bool,
) -> Result<bool, AgentError> {
    if executions.is_empty() {
        return Ok(false);
    }
    let all_finished = executions
        .iter()
        .all(|execution| matches!(execution.state, ToolExecutionState::Finished(_)));
    if !all_finished && !terminal {
        return Ok(false);
    }
    // Hosts may configure custom budgets on the installed guard; without a
    // guard the defaults apply.
    let batch_budget = guard
        .as_ref()
        .map_or_else(BatchOutputBudget::default, |guard| {
            guard.batch_output_budget()
        });
    let turn_budget = guard
        .as_ref()
        .map_or_else(TurnOutputBudget::default, |guard| {
            guard.turn_output_budget()
        });
    // A fresh token: budget enforcement also has to finish while the run is
    // being cancelled so its durable terminal output is already bounded.
    let cancellation = CancellationToken::new();
    let mut changed = false;

    if let Some(guard) = &guard {
        // Same offloader the tool middleware uses, applied at the loop level so
        // a step that bypassed middleware still gets bounded atomic outputs.
        let atomic: Vec<usize> = executions
            .iter()
            .enumerate()
            .filter_map(|(index, execution)| {
                (execution.batch_item.is_none()
                    && matches!(execution.state, ToolExecutionState::Finished(_)))
                .then_some(index)
            })
            .collect();
        for index in atomic {
            // Bounded `file_read` pages are requested explicitly and
            // must be delivered whole; skip only the per-tool re-offload for
            // the trusted reader identity (they still count in the turn
            // budget and structural safety net below).
            if is_file_read_tool(&executions[index].tool_id) {
                continue;
            }
            let ToolExecutionState::Finished(output) = &executions[index].state else {
                continue;
            };
            let budgeted = guard
                .offload_model_output(output.clone(), session_id, cancellation.clone())
                .await?;
            if &budgeted != output {
                executions[index].state = ToolExecutionState::Finished(budgeted);
                changed = true;
            }
        }
    } else {
        // Graceful fallback without an installed guard: bound an oversized
        // atomic output structurally (same 64 KiB per-output budget as the
        // offloader threshold) so no path silently skips the budget. A real
        // guard replaces this with lossless `offloaded_output` artifacts.
        for execution in executions.iter_mut() {
            if execution.batch_item.is_some() {
                continue;
            }
            if is_file_read_tool(&execution.tool_id) {
                continue;
            }
            let ToolExecutionState::Finished(output) = &execution.state else {
                continue;
            };
            if model_output_bytes(output, false) <= batch_budget.max_bytes {
                continue;
            }
            if let Some(compacted) = compact_turn_outputs(
                vec![output.clone()],
                &[false],
                &TurnOutputBudget::new(batch_budget.max_bytes),
            )
            .pop()
                && &compacted != output
            {
                execution.state = ToolExecutionState::Finished(compacted);
                changed = true;
            }
        }
    }

    // 1. Batch budget, one batch parent at a time.
    let groups = tool_batches::top_level_outputs(executions, terminal);
    for group in &groups {
        if !group.batch || model_output_bytes(&group.output, true) <= batch_budget.max_bytes {
            continue;
        }
        let budgeted = match &guard {
            Some(guard) => match guard
                .enforce_batch_budget(
                    group.output.clone(),
                    &batch_budget,
                    session_id,
                    cancellation.clone(),
                )
                .await
            {
                Ok(output) => output,
                // A guard that cannot shrink its minimum envelope further
                // is repaired structurally instead of aborting the step.
                Err(error) if is_budget_shrink_error(&error) => {
                    compact_batch_output(group.output.clone(), &batch_budget)
                }
                Err(error) => return Err(error),
            },
            None => compact_batch_output(group.output.clone(), &batch_budget),
        };
        // Even a best-effort guard result must not leave a batch over budget
        // while pure structural compaction can still bound it.
        let budgeted = if model_output_bytes(&budgeted, true) > batch_budget.max_bytes {
            compact_batch_output(budgeted, &batch_budget)
        } else {
            budgeted
        };
        if tool_batches::apply_budgeted_batch(executions, group.invocation_id, &budgeted) {
            changed = true;
        }
    }

    // 2. Per-turn budget over the independent top-level outputs of this step.
    // Reader pages are included: multiple pages in one step are bounded by
    // largest-first downgrades, never exempted wholesale.
    let groups = tool_batches::top_level_outputs(executions, terminal);
    let outputs: Vec<ToolOutput> = groups.iter().map(|group| group.output.clone()).collect();
    let flags: Vec<bool> = groups.iter().map(|group| group.batch).collect();
    let total = |outputs: &[ToolOutput], flags: &[bool]| {
        outputs
            .iter()
            .zip(flags)
            .fold(0usize, |sum, (output, batch)| {
                sum.saturating_add(model_output_bytes(output, *batch))
            })
    };
    if total(&outputs, &flags) > turn_budget.max_bytes {
        let rewritten = match &guard {
            Some(guard) => match guard
                .enforce_turn_budget(
                    outputs.clone(),
                    &flags,
                    &turn_budget,
                    session_id,
                    cancellation.clone(),
                )
                .await
            {
                Ok(outputs) => Some(outputs),
                // Shrink impossibility is repaired by the structural safety
                // net below; genuine storage/serialization errors surface.
                Err(error) if is_budget_shrink_error(&error) => None,
                Err(error) => return Err(error),
            },
            None => Some(compact_turn_outputs(outputs, &flags, &turn_budget)),
        };
        if let Some(rewritten) = rewritten {
            changed |= apply_top_level_outputs(executions, &groups, rewritten);
        }
    }

    // 3. Safety net: whatever the guard returned, the derived step total must
    // fit the turn budget. Any residual overshoot (or a guard missing/buggy) is
    // repaired with pure structural compaction, never silently ignored.
    for _ in 0..8 {
        let groups = tool_batches::top_level_outputs(executions, terminal);
        let outputs: Vec<ToolOutput> = groups.iter().map(|group| group.output.clone()).collect();
        let flags: Vec<bool> = groups.iter().map(|group| group.batch).collect();
        if total(&outputs, &flags) <= turn_budget.max_bytes {
            break;
        }
        let rewritten = compact_turn_outputs(outputs, &flags, &turn_budget);
        if !apply_top_level_outputs(executions, &groups, rewritten) {
            break;
        }
        changed = true;
    }

    if changed {
        // Cached model results and finalized parent records were derived from
        // the pre-budget outputs; let `update_history` rebuild them from the
        // budgeted execution states.
        let groups = tool_batches::top_level_outputs(executions, terminal);
        for group in &groups {
            if let Some(record) = records.tool_call_mut(group.invocation_id) {
                record.model_result = None;
                if group.batch {
                    // `update_batch_history` skips finalized parents; reopen it
                    // so the parent record is recomputed from budgeted children.
                    record.record.is_error = None;
                }
            }
        }
    }
    Ok(changed)
}

/// Write budgeted top-level outputs back onto their executions. Batch parents
/// must be `tool_batch_output`-shaped so their items map onto the item
/// executions; a non-decomposable batch preview is left for the structural
/// safety net to compact instead.
fn apply_top_level_outputs(
    executions: &mut [ToolExecution],
    groups: &[tool_batches::TopLevelOutput],
    rewritten: Vec<ToolOutput>,
) -> bool {
    let mut changed = false;
    for (group, output) in groups.iter().zip(rewritten) {
        if output == group.output {
            continue;
        }
        if group.batch {
            if tool_batches::apply_budgeted_batch(executions, group.invocation_id, &output) {
                changed = true;
            }
        } else if let Some(execution) = executions
            .iter_mut()
            .find(|execution| execution.invocation_id == group.invocation_id)
            && matches!(execution.state, ToolExecutionState::Finished(_))
        {
            execution.state = ToolExecutionState::Finished(output);
            changed = true;
        }
    }
    changed
}

struct ModelExecutionRuntime<'a> {
    // One authority for this lease, shared by every model/tool stage and any
    // retained child-accounting context. Phase-local snapshots can go stale.
    journal: Arc<ReactBudgetJournal>,
    store: &'a dyn StateStore,
    lease: &'a ExecutionLease,
    checkpoint: Checkpoint,
    // This lease's working copy of the shared head's records. It is reloaded
    // from the head after every model invocation, which commits through the
    // committer; `save` commits it back with the next checkpoint.
    records: RunRecords,
    state: ReactState,
    tools: crate::react_support::ToolSet,
    context: &'a RunContext,
    services: &'a AgentServices,
    // A failed commit must not invoke host post-processing a second time during
    // terminal cleanup. Durable history takes over this guard after a commit.
    processed_results: BTreeSet<RunId>,
    published_batch_snapshots:
        std::collections::BTreeMap<String, serde_json::Map<String, serde_json::Value>>,
    // Consecutive model soft preemptions since the last completed response.
    consecutive_steer_preemptions: usize,
}
impl ModelExecutionRuntime<'_> {
    fn has_started_tools(&self) -> bool {
        matches!(&self.state.cursor,ReactCursor::Tools { executions,.. } if executions.iter().any(|e|matches!(e.state,ToolExecutionState::Started)))
    }
    /// Live steering is pending either in the framework queue or in a host
    /// live-input source. Both hints are advisory and lock-free.
    fn has_pending_steering(&self) -> bool {
        steering_pending(self.context)
    }
    /// Close every call that has not started yet because live steering arrived.
    /// Calls already in `Started` always run to completion.
    fn skip_unstarted_tools(&mut self) {
        let ReactCursor::Tools { executions, .. } = &mut self.state.cursor else {
            return;
        };
        let _ = skip_unstarted_executions(executions);
    }
    /// Adopt the shared head's latest cursor and records. Model and budget
    /// stages commit through the head while tools run; a stale working copy
    /// must never overwrite them.
    async fn reload_head(&mut self) {
        let head = self.journal.head.lock().await.clone();
        self.checkpoint = head.checkpoint;
        self.records = head.records;
    }
    fn result(&self, status: RunStatus) -> RunResult {
        RunResult {
            output: self.state.output.text(),
            content: self.state.output.clone(),
            structured: self.state.structured.clone(),
            interactions: self.state.interactions.clone(),
            status,
            usage: self.state.usage.clone(),
            steps: self.state.steps,
            tool_calls: self.state.tool_calls,
            external_session: None,
        }
    }
    /// Project the cursor's executions onto the run's durable records. Tool
    /// results live on tool-call records (`ef_tool_calls`), never as messages.
    fn update_history(&mut self) {
        let now = unix_time_ms();
        if let ReactCursor::Tools {
            executions,
            message_id,
            ..
        } = &self.state.cursor
        {
            // A tool step is final only once every top-level call has settled
            // (or the run has stopped). Until then results stay provisional:
            // a committed row with `is_error: Some` is immutable, so the
            // budget pass on the final save could not rewrite it. `is_error`
            // (and therefore model_result) is therefore written only for a
            // complete step; content may be provisionally projected meanwhile.
            let terminal = self.checkpoint.status.is_terminal();
            let step_complete = terminal
                || executions
                    .iter()
                    .all(|e| matches!(e.state, ToolExecutionState::Finished(_)));
            tool_batches::update_batch_history(
                executions,
                &mut self.records.tool_calls,
                now,
                step_complete,
            );
            for execution in executions {
                let Some(record) = self
                    .records
                    .tool_calls
                    .iter_mut()
                    .find(|t| t.record.id == execution.invocation_id)
                else {
                    continue;
                };
                let record = &mut record.record;
                record.tool_id = execution.tool_id.clone();
                record.status = match &execution.state {
                    ToolExecutionState::Planned => HistoryStatus::Planned,
                    ToolExecutionState::Approved => HistoryStatus::Approved,
                    ToolExecutionState::WaitingApproval { .. } => HistoryStatus::Waiting,
                    ToolExecutionState::Started => {
                        if self.checkpoint.status.is_terminal() {
                            HistoryStatus::Unknown
                        } else {
                            HistoryStatus::Running
                        }
                    }
                    ToolExecutionState::Finished(output) => {
                        let presented = output.for_presentation();
                        record.content = history_content(&presented.content);
                        record.structured = presented.structured;
                        if step_complete {
                            record.is_error = Some(presented.is_error);
                        }
                        record.result_reference = output.result_reference.as_ref().map(|r| {
                            HistoryContentBlock::Resource {
                                uri: r.uri.clone(),
                                mime_type: r.mime_type.clone(),
                                name: r.name.clone(),
                                size_bytes: r.size_bytes,
                            }
                        });
                        record.finished_at_ms.get_or_insert(now);
                        if output.is_error {
                            HistoryStatus::Failed
                        } else {
                            HistoryStatus::Completed
                        }
                    }
                };
                if matches!(execution.state, ToolExecutionState::Started) {
                    record.started_at_ms.get_or_insert(now);
                }
            }
            // One model result per provider call, from the processed output the
            // execution state holds (host redaction applies to the model too).
            // A batch parent pairs only once all its children finished.
            let complete = executions
                .iter()
                .all(|e| matches!(e.state, ToolExecutionState::Finished(_)));
            let completed: Vec<_> = executions
                .iter()
                .filter_map(|e| match &e.state {
                    ToolExecutionState::Finished(output) if complete || e.batch_item.is_none() => {
                        Some((e, output.clone()))
                    }
                    _ => None,
                })
                .collect();
            for (invocation_id, message) in tool_batches::model_results(&completed) {
                if let Some(record) = self.records.tool_call_mut(invocation_id)
                    && record.record.batch.is_none()
                    && record.record.is_error.is_some()
                    && record.model_result.is_none()
                {
                    record.model_result = Some(message);
                }
            }
            promote_carrying_message(&mut self.records, message_id);
        }
        for request in &self.state.interactions {
            if !self.records.interactions.iter().any(|i| i.id == request.id) {
                self.records.interactions.push(HistoryInteraction {
                    id: request.id,
                    run_id: self.context.run_id,
                    invocation_id: match request.kind {
                        InteractionKind::Approval { invocation_id } => Some(invocation_id),
                        InteractionKind::Input => None,
                    },
                    prompt: history_content(&request.prompt),
                    response_schema: request.response_schema.clone(),
                    presentation: request.presentation.clone(),
                    response: None,
                    response_provenance: None,
                    expires_at_ms: request.expires_at_unix_ms,
                });
            }
        }
        for response in &self.state.answers {
            if let Some(record) = self
                .records
                .interactions
                .iter_mut()
                .find(|i| i.id == response.interaction_id)
            {
                record.response = Some(response.value.clone());
            }
        }
    }
    async fn process_finished_history_tools(&mut self) -> Result<(), AgentError> {
        let ReactCursor::Tools { executions, .. } = &self.state.cursor else {
            return Ok(());
        };
        let pending: Vec<_> = executions
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                matches!(e.state, ToolExecutionState::Finished(_))
                    && !self.processed_results.contains(&e.invocation_id)
                    && self
                        .records
                        .tool_call(e.invocation_id)
                        .is_none_or(|t| t.record.is_error.is_none())
            })
            .map(|(i, e)| (i, e.clone()))
            .collect();
        for (index, execution) in pending {
            let ToolExecutionState::Finished(mut output) = execution.state.clone() else {
                continue;
            };
            let processed = std::panic::AssertUnwindSafe(async {
                // Resolve native effects before publishing/auditing a final result.
                // A rejected exposure must never be persisted as a success.
                output = self.apply_tool_effect(output)?;
                let applied_effect = output.effect.clone();
                if let Some(processor) = self.context.extensions.get::<ToolResultProcessorService>()
                {
                    let was_error = output.is_error;
                    let item_context = tool_batches::invocation_context(self.context, &execution);
                    output = processor
                        .0
                        .process(
                            &ToolInvocationContext {
                                invocation_id: &execution.invocation_id.to_string(),
                                call: &execution.call,
                                descriptor: &execution.descriptor,
                                run: &item_context,
                            },
                            output,
                        )
                        .await?;
                    if was_error && !output.is_error {
                        return Err(AgentError::Run(
                            "tool result processor converted a failure to success".into(),
                        ));
                    }
                }
                // Host processors may supply an exposure effect of their own.
                if output.effect != applied_effect {
                    output = self.apply_tool_effect(output)?;
                }
                Ok::<_, AgentError>(output)
            })
            .catch_unwind()
            .await
            .unwrap_or_else(|_| Err(AgentError::Run("tool result processor panicked".into())));
            let output = match processed {
                Ok(output) => output,
                Err(error) => {
                    // The call already returned. Do not expose unprocessed data
                    // (a host processor may redact it), or claim it never ran.
                    // Report a failed result to the model without replaying the
                    // call or aborting unrelated tools in the same batch.
                    ToolOutput::error(format!(
                        "Tool result processing failed: {error}. Execution effects may already exist. Verify them before retrying; the unprocessed result is unavailable."
                    ))
                }
            };
            self.execution_mut(index).state = ToolExecutionState::Finished(output);
            self.processed_results.insert(execution.invocation_id);
        }
        Ok(())
    }
    fn apply_tool_effect(&mut self, mut output: ToolOutput) -> Result<ToolOutput, AgentError> {
        match &output.effect {
            ToolEffect::ExposeTools(ids) => {
                if let Err(error) = self.tools.apply_exposure(ids) {
                    output = ToolOutput::error(error);
                } else {
                    self.state.visible_tools.extend(ids.iter().cloned());
                }
            }
            ToolEffect::SetExposedTools(ids) => {
                if let Err(error) = self.tools.set_exposure(ids) {
                    output = ToolOutput::error(error);
                } else {
                    self.state.visible_tools = ids.iter().cloned().collect();
                }
            }
            ToolEffect::RevokeTools(ids) => self.context.revoke_tools(ids)?,
            ToolEffect::RequestInput(_) | ToolEffect::AwaitInput | ToolEffect::Continue => {}
        }
        Ok(output)
    }
    /// Commit the cursor and the records this lease changed in one write. The
    /// model committer and this path share the lease's head, so no message is
    /// ever written twice and the projected transcript is exactly the delta.
    async fn save(&mut self, mut event: Option<AgentEvent>) -> Result<(), AgentError> {
        self.process_finished_history_tools().await?;
        if let Some(AgentEvent::ToolFinished {
            call_id, is_error, ..
        }) = &mut event
            && let ReactCursor::Tools { executions, .. } = &self.state.cursor
            && let Some(ToolExecution {
                state: ToolExecutionState::Finished(output),
                ..
            }) = executions
                .iter()
                .find(|execution| execution.call.id == *call_id)
        {
            *is_error = output.is_error;
        }
        // Apply batch/per-turn output budgets before any projection: execution
        // states are updated in place so the model message, live events and
        // durable parent record all derive the same budgeted outputs.
        {
            let terminal = self.checkpoint.status.is_terminal();
            let session_id = self.checkpoint.session_id.clone();
            let guard = self.services.tool_output_budget.clone();
            if let ReactCursor::Tools { executions, .. } = &mut self.state.cursor {
                enforce_tool_step_budget(
                    executions,
                    &mut self.records,
                    guard,
                    &session_id,
                    terminal,
                )
                .await?;
            }
        }
        self.update_history();
        if self.checkpoint.status.is_terminal() {
            self.state.interactions.clear();
            // A later user turn must see confirmed effects and unknown outcomes,
            // not repeat the original plan. Keep the cursor for audit; terminal
            // runs never dispatch it.
            self.finalize_interrupted_batch();
        }
        self.state.revoked_tools = self
            .context
            .revoked_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        // Serialize ReAct transitions with budget/history commits from current
        // and earlier stages. Only this lease's shared head supplies the revision;
        // an external executor still must pass the store's CAS and fencing checks.
        let journal = self.journal.clone();
        let mut current = journal.head.lock().await;
        self.checkpoint.revision = current.checkpoint.revision;
        self.state.budget_usage = self
            .context
            .usage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .including_reservations();
        self.state.child_runs = self
            .context
            .child_runs
            .load(std::sync::atomic::Ordering::Acquire);
        self.checkpoint.state = serde_json::to_value(&self.state).map_err(state_encoding)?;
        // Only records that changed since the head's last commit travel in
        // the delta; the store merges them over the rows it already holds.
        let delta = delta_since(&current.records, &self.records);
        self.checkpoint = self
            .store
            .commit(
                self.lease,
                self.checkpoint.revision,
                self.checkpoint.clone(),
                delta,
            )
            .await?;
        *current = RunHead {
            checkpoint: self.checkpoint.clone(),
            records: self.records.clone(),
        };
        drop(current);
        if self.checkpoint.status.is_terminal() {
            if let Some(manager) = &self.services.interactions {
                // Also close independently configured/remote interaction stores.
                manager
                    .0
                    .close_run(&self.checkpoint.session_id, self.checkpoint.run_id)
                    .await?;
            }
        } else if !self.state.interactions.is_empty() {
            let publications = self.state.interaction_publications();
            self.services
                .interactions
                .as_ref()
                .ok_or(AgentError::MissingService("InteractionStore"))?
                .publish(&publications, self.context)
                .await?;
        }
        // Publish only committed states. Resumes get a fresh snapshot, while
        // repeated saves of the same state produce no duplicate progress frame.
        if !self.checkpoint.status.is_terminal()
            && let ReactCursor::Tools {
                assistant,
                executions,
                ..
            } = &self.state.cursor
        {
            let snapshot_budget = self
                .services
                .tool_output_budget
                .as_ref()
                .map_or_else(BatchOutputBudget::default, |guard| {
                    guard.batch_output_budget()
                });
            for event in tool_batches::batch_snapshot_events(
                assistant,
                executions,
                &self.records.history(),
                &snapshot_budget,
            ) {
                if let OutputEvent::ActivitySnapshot { id, content, .. } = &event {
                    if self.published_batch_snapshots.get(id) == Some(content) {
                        continue;
                    }
                    self.published_batch_snapshots
                        .insert(id.clone(), content.clone());
                }
                self.context.emit_output(event);
            }
        }
        if let Some(event) = event {
            // Agent owns the sole live terminal event.
            if !matches!(
                event,
                AgentEvent::RunFailed(_)
                    | AgentEvent::RunCancelled
                    | AgentEvent::RunFinished { .. }
            ) {
                self.context.emit(event).await;
            }
        }
        Ok(())
    }
    /// Close an unfinished batch when the run stops: confirmed results stay,
    /// started calls report an unknown outcome and the rest did not run. The
    /// carrying message is released in the same commit, so the transcript the
    /// next user turn reads stays valid.
    fn finalize_interrupted_batch(&mut self) {
        let ReactCursor::Tools {
            assistant,
            executions,
            message_id,
        } = &self.state.cursor
        else {
            return;
        };
        for (invocation_id, message) in tool_batches::interrupted_results(assistant, executions) {
            if let Some(record) = self.records.tool_call_mut(invocation_id)
                && record.model_result.is_none()
            {
                record.model_result = Some(message);
            }
        }
        promote_carrying_message(&mut self.records, message_id);
    }
    async fn record_steering(&mut self, pending: Vec<LiveInput>) -> Result<(), AgentError> {
        if pending.is_empty() {
            return Ok(());
        }
        // Validate the whole batch before touching durable records or the
        // shared skill selection, so a rejected input leaves no partial state.
        let skill_support = self
            .context
            .extensions
            .get::<ExplicitSkillSelectionSupport>()
            .is_some();
        let selected = self.context.extensions.get::<RequestedSkills>();
        let mut scratch = selected.is_some().then(RequestedSkills::default);
        if let (Some(selected), Some(scratch)) = (selected.as_ref(), scratch.as_mut()) {
            scratch.extend(&selected.names())?;
        }
        for input in &pending {
            if !input.requested_skills.is_empty() && !skill_support {
                return Err(AgentError::InvalidConfiguration(
                    "live explicit skills require an installed skills runtime".into(),
                ));
            }
            if let Some(scratch) = scratch.as_mut() {
                scratch.extend(&input.requested_skills)?;
            }
            validate_annotations(&input.annotations).map_err(AgentError::InvalidConfiguration)?;
        }
        if let Some(selected) = selected {
            for input in &pending {
                selected.extend(&input.requested_skills)?;
            }
            self.state.request.requested_skills = selected.names();
        }
        let mut steered = Vec::with_capacity(pending.len());
        for input in pending {
            let annotations = input.annotations;
            let requested_skills = input.requested_skills;
            let provenance = input
                .provenance
                .or_else(|| self.context.message_provenance());
            let input = input.content;
            let text = input.protocol_text();
            // One durable user message per live input, public and model views.
            upsert_record(
                &mut self.records.messages,
                RunMessage::in_context(
                    HistoryMessage::user(self.context.run_id, &input)
                        .with_annotations(annotations.clone())
                        .with_requested_skills(requested_skills)
                        .with_provenance(provenance.clone()),
                    Message::user(input)
                        .with_annotations(annotations)
                        .with_provenance(provenance),
                ),
            );
            steered.push(text);
        }
        // Persist every steered message in one checkpoint before publishing any
        // live event, including at the final reply boundary.
        self.save(None).await?;
        for text in steered {
            self.context.emit(AgentEvent::Steered(text)).await;
        }
        Ok(())
    }
    async fn stop(
        &mut self,
        status: RunStatus,
        execution: ExecutionStatus,
    ) -> Result<RunResult, AgentError> {
        if status == RunStatus::AwaitingInput {
            self.state.output = self
                .state
                .interactions
                .first()
                .map(|r| r.prompt.clone())
                .unwrap_or_default();
            self.state.structured = None;
        }
        self.checkpoint.status = execution;
        self.state.outcome = Some(status.clone());
        self.save(None).await?;
        if let ReactCursor::Tools {
            assistant,
            executions,
            ..
        } = &self.state.cursor
        {
            let completed: Vec<_> = executions
                .iter()
                .filter_map(|execution| {
                    let ToolExecutionState::Finished(output) = &execution.state else {
                        return None;
                    };
                    if let Some(item) = &execution.batch_item
                        && executions.iter().any(|e| {
                            e.batch_item.as_ref().is_some_and(|i| {
                                i.parent_invocation_id == item.parent_invocation_id
                            }) && !matches!(e.state, ToolExecutionState::Finished(_))
                        })
                    {
                        return None;
                    }
                    Some((execution, output.clone()))
                })
                .collect();
            for event in tool_batches::result_events(assistant, &completed) {
                self.context.emit_output(event);
            }
        }
        Ok(self.result(status))
    }
    async fn execute(&mut self) -> Result<RunResult, AgentError> {
        loop {
            self.context.check_cancelled()?;
            if self.has_started_tools() {
                return Err(AgentError::Run(
                    "tool execution was interrupted before its result was saved".into(),
                ));
            }
            if !self.state.interactions.is_empty() {
                return self
                    .stop(RunStatus::AwaitingInput, ExecutionStatus::Waiting)
                    .await;
            }
            match &self.state.cursor {
                ReactCursor::Model => {
                    if self.state.pending_model_response.is_none()
                        && (RunLimits::count_exhausted(
                            self.state.steps,
                            self.state.request.limits.max_steps,
                        ) || !admit_native_step(
                            self.context,
                            self.state.request.limits.max_steps,
                        ))
                    {
                        return self
                            .stop(RunStatus::StepLimit, ExecutionStatus::Completed)
                            .await;
                    }
                    let mut steering: Vec<LiveInput> = self.context.take_steering_inputs();
                    if let Some(source) = self.context.extensions.get::<LiveInputSourceService>() {
                        steering.extend(source.0.drain_inputs(self.context, false).await?);
                    }
                    self.record_steering(steering).await?;
                    let instructions = Vec::new();
                    let descriptors: Vec<_> = self
                        .tools
                        .descriptors()
                        .into_iter()
                        .filter(|tool| !self.context.is_tool_revoked(&tool.id))
                        .map(|tool| tool.resolve_model_display())
                        .collect();
                    // The committed conversation projection is the model
                    // context. This loop only reads it: messages land once,
                    // through the model committer and the checkpoint delta.
                    let key = ConversationKey {
                        session_id: self.checkpoint.session_id.clone(),
                        branch: self.checkpoint.branch.clone(),
                    };
                    let mut memory = match self.services.conversations.snapshot(&key).await? {
                        Some(snapshot) => TranscriptProjection::from_snapshot(snapshot),
                        None => TranscriptProjection::new(Vec::new()).with_key(key),
                    };
                    let journal = self.journal.clone();
                    let mut model_context = self.context.clone();
                    model_context.budget_journal = Some(journal.clone());
                    model_context
                        .extensions
                        .insert(HistoryCommitterService(journal.clone()));
                    let outcome = if let Some(response) = self.state.pending_model_response.take() {
                        Ok(ModelInvokeOutcome::Completed(response))
                    } else {
                        self.services
                            .models
                            .as_ref()
                            .ok_or(AgentError::MissingService("ChatModel"))?
                            .invoke_steerable(
                                ModelCall {
                                    stage: &self.state.request.model_stage,
                                    step: self.state.steps + 1,
                                    instructions: &instructions,
                                    tools: &descriptors,
                                    limits: &self.state.request.limits,
                                    options: &self.state.request.generation,
                                },
                                &mut memory,
                                &model_context,
                            )
                            .await
                    };
                    // The committer committed this step's messages, tool calls
                    // and recovery response under the shared head.
                    self.reload_head().await;
                    let response = match outcome? {
                        ModelInvokeOutcome::Steered => {
                            // A soft preemption produced no completed step: leave
                            // steps, usage and output untouched and return to the
                            // top to drain and persist the steering input. Bound
                            // consecutive preemptions so steering cannot spin the
                            // loop forever without a completed model response.
                            // Accepted native steers may already have extended the
                            // shared RequestedSkills extension before this attempt
                            // was preempted; keep the durable request in sync.
                            settle_steered_outcome(
                                &mut self.state,
                                self.context,
                                &mut self.consecutive_steer_preemptions,
                            )?;
                            continue;
                        }
                        ModelInvokeOutcome::Completed(response) => {
                            complete_model_step(&mut self.consecutive_steer_preemptions);
                            response
                        }
                        ModelInvokeOutcome::NativeSteered(response, inputs) => {
                            // Native steering was accepted upstream and answered
                            // by the successor response; its user messages are
                            // already committed by the model attempt. Publish
                            // the steered notifications and mirror the skill
                            // selection without saving or invoking again.
                            complete_model_step(&mut self.consecutive_steer_preemptions);
                            let skill_support = self
                                .context
                                .extensions
                                .get::<ExplicitSkillSelectionSupport>()
                                .is_some();
                            let selected = self.context.extensions.get::<RequestedSkills>();
                            for input in &inputs {
                                if !input.requested_skills.is_empty() && !skill_support {
                                    return Err(AgentError::InvalidConfiguration(
                                        "live explicit skills require an installed skills runtime"
                                            .into(),
                                    ));
                                }
                                validate_annotations(&input.annotations)
                                    .map_err(AgentError::InvalidConfiguration)?;
                            }
                            if let Some(selected) = selected {
                                for input in &inputs {
                                    selected.extend(&input.requested_skills)?;
                                }
                                self.state.request.requested_skills = selected.names();
                            }
                            for input in inputs {
                                self.context
                                    .emit(AgentEvent::Steered(input.content.protocol_text()))
                                    .await;
                            }
                            response
                        }
                    };
                    // Maintenance assembles and persists context through the same model
                    // service, but has no reply message or further ReAct stage.
                    if self
                        .context
                        .extensions
                        .get::<ContextCompactionRequest>()
                        .is_some()
                    {
                        return self
                            .stop(RunStatus::Completed, ExecutionStatus::Completed)
                            .await;
                    }
                    self.state.steps += 1;
                    self.state.usage.add(&response.usage);
                    self.state.output = response.content.clone();
                    self.state.structured = response.structured.clone();
                    let disposition = response.disposition;
                    if response.tool_calls.is_empty() {
                        if disposition == Some(ModelDisposition::Continue) {
                            if self.state.phase_continuations
                                >= self.state.request.limits.max_phase_continuations
                            {
                                self.save(None).await?;
                                return Err(AgentError::Run(
                                    "model returned only commentary without a final answer".into(),
                                ));
                            }
                            self.state.phase_continuations += 1;
                            self.save(None).await?;
                            continue;
                        }
                        if self.state.output.is_empty() {
                            self.save(None).await?;
                            return Err(AgentError::Run("model returned empty content".into()));
                        }

                        let mut steering: Vec<LiveInput> = self.context.take_steering_inputs();
                        if let Some(source) =
                            self.context.extensions.get::<LiveInputSourceService>()
                        {
                            steering.extend(
                                source
                                    .0
                                    .drain_inputs(self.context, steering.is_empty())
                                    .await?,
                            );
                        }
                        if steering.is_empty() {
                            steering = self.context.pending_inputs_or_seal();
                        }
                        if steering.is_empty() {
                            return self
                                .stop(RunStatus::Completed, ExecutionStatus::Completed)
                                .await;
                        }
                        self.record_steering(steering).await?;
                    } else {
                        // The execution cursor needs the whole call batch; the
                        // provider messages and tool records are already durable.
                        let mut assistant = Message::assistant(response.content.clone());
                        assistant.tool_calls = response.tool_calls.clone();
                        let expanded =
                            tool_batches::expand_calls(&assistant.tool_calls, &self.tools)?;
                        let remaining = if self.state.request.limits.max_tool_calls
                            == RunLimits::UNLIMITED_COUNT
                        {
                            expanded.len()
                        } else {
                            self.state
                                .request
                                .limits
                                .max_tool_calls
                                .saturating_sub(self.state.tool_calls)
                        };
                        let overflow = expanded.len() > remaining;
                        if overflow
                            && (remaining == 0
                                || self.state.request.limits.tool_batch_budget_policy
                                    == ToolBatchBudgetPolicy::RejectBatch)
                        {
                            return self
                                .stop(RunStatus::ToolCallLimit, ExecutionStatus::Completed)
                                .await;
                        }
                        let admitted = expanded.len().min(remaining);
                        if !admit_native_tools(
                            self.context,
                            self.state.request.limits.max_tool_calls,
                            admitted,
                        ) {
                            return self
                                .stop(RunStatus::ToolCallLimit, ExecutionStatus::Completed)
                                .await;
                        }
                        self.state.tool_batch_limit_reached = overflow;
                        let mut executions = Vec::new();
                        for (index, (call, batch_item, batch_error)) in expanded.iter().enumerate()
                        {
                            let binding = self.tools.by_name.get(&call.call_name).filter(|b| {
                                descriptors.iter().any(|d| d.id == b.descriptor.id)
                                    || (b.legacy_alias
                                        && !self.context.is_tool_revoked(&b.descriptor.id))
                                    || (self.state.request.limits.allow_unexposed_tools
                                        && !self.context.is_tool_revoked(&b.descriptor.id))
                            });
                            // Gateway unwrap: a `tool_execute` envelope is
                            // rewritten to the inner tool's call so schema
                            // validation, policy, middleware, audit and
                            // dispatch all see the real tool. The assistant
                            // transcript keeps the provider-faithful envelope;
                            // the provider call id and invocation identity are
                            // preserved for result pairing.
                            let via_gateway = binding
                                .as_ref()
                                .is_some_and(|b| b.descriptor.id == TOOL_EXECUTE_ID);
                            let (descriptor, state, execution_call) = if via_gateway {
                                match GatewayEnvelope::parse(&call.arguments) {
                                    Ok(envelope) => {
                                        match self.tools.by_name.get(&envelope.tool).filter(|b| {
                                            (b.exposed
                                                || b.legacy_alias
                                                || self.state.request.limits.allow_unexposed_tools)
                                                && !self.context.is_tool_revoked(&b.descriptor.id)
                                        }) {
                                            Some(inner) => (
                                                inner.descriptor.clone(),
                                                ToolExecutionState::Planned,
                                                envelope.unwrap_call(call),
                                            ),
                                            None => (
                                                ToolDescriptor::new(
                                                    "unavailable",
                                                    &envelope.tool,
                                                    "Unavailable tool",
                                                    serde_json::json!({}),
                                                ),
                                                ToolExecutionState::Finished(ToolOutput::error(
                                                    "Tool is not exposed for this stage",
                                                )),
                                                // Keep the inner name so rejection
                                                // diagnostics address the tool the
                                                // model actually asked for.
                                                envelope.unwrap_call(call),
                                            ),
                                        }
                                    }
                                    Err(message) => (
                                        ToolDescriptor::new(
                                            "unavailable",
                                            &call.call_name,
                                            "Unavailable tool",
                                            serde_json::json!({}),
                                        ),
                                        ToolExecutionState::Finished(ToolOutput::error(format!(
                                            "Invalid tool_execute arguments: {message}"
                                        ))),
                                        call.clone(),
                                    ),
                                }
                            } else {
                                match binding {
                                    Some(binding) => (
                                        binding.descriptor.clone(),
                                        ToolExecutionState::Planned,
                                        call.clone(),
                                    ),
                                    None => (
                                        ToolDescriptor::new(
                                            "unavailable",
                                            &call.call_name,
                                            "Unavailable tool",
                                            serde_json::json!({}),
                                        ),
                                        ToolExecutionState::Finished(ToolOutput::error(
                                            "Tool is not exposed for this stage",
                                        )),
                                        call.clone(),
                                    ),
                                }
                            };
                            let state = if let Some(error) = batch_error {
                                ToolExecutionState::Finished(ToolOutput::error(error))
                            } else if index >= admitted {
                                ToolExecutionState::Finished(ToolOutput::error(
                                    "Tool not executed: tool-call budget exhausted",
                                ))
                            } else {
                                state
                            };
                            executions.push(ToolExecution {
                                invocation_id: call.invocation_id,
                                tool_id: descriptor.id.clone(),
                                descriptor,
                                call: execution_call,
                                state,
                                via_gateway,
                                batch_item: batch_item.clone(),
                                preparation: None,
                                batch_file_ref: None,
                                batch_retrieval_hint: None,
                            });
                        }
                        self.state.tool_calls += admitted;
                        // The step's last message carries the provider calls;
                        // it stays out of the model context until the batch
                        // has a result for every call.
                        let message_id = self
                            .records
                            .steps
                            .last()
                            .and_then(|step| step_message_id(&self.records, &step.id))
                            .unwrap_or_default();
                        self.state.cursor = ReactCursor::Tools {
                            assistant: Box::new(assistant),
                            executions,
                            message_id,
                        };
                        self.save(None).await?;
                    }
                }
                ReactCursor::Tools { .. } => {
                    if let Some(result) = self.execute_tools().await? {
                        return Ok(result);
                    }
                }
            }
        }
    }
    async fn execute_tools(&mut self) -> Result<Option<RunResult>, AgentError> {
        if let ReactCursor::Tools { executions, .. } = &self.state.cursor {
            for execution in executions {
                if let ToolExecutionState::Finished(output) = &execution.state
                    && let ToolEffect::RevokeTools(ids) = &output.effect
                {
                    self.context.revoke_tools(ids)?;
                }
            }
        }
        let ReactCursor::Tools { executions, .. } = &self.state.cursor else {
            unreachable!()
        };
        let count = executions.len();
        // Freeze every resource observation before any sibling can mutate state.
        for index in 0..count {
            let execution = self.execution(index).clone();
            if !matches!(
                execution.state,
                ToolExecutionState::Planned | ToolExecutionState::Approved
            ) || execution.preparation.is_some()
            {
                continue;
            }
            if let Some(binding) = self.tools.by_name.get(&execution.call.call_name).cloned() {
                let context = tool_batches::invocation_context(self.context, &execution);
                let result = tokio::select! {
                    biased;
                    _ = self.context.cancelled() => return Err(AgentError::Cancelled),
                    result = tokio::time::timeout_at(self.context.deadline, binding.executor.prepare(&execution.call.arguments, &context)) => result.map_err(|_| AgentError::Run("tool preparation deadline exceeded".into()))?,
                };
                match result {
                    Ok(preparation) => self.execution_mut(index).preparation = preparation,
                    Err(error) => {
                        self.execution_mut(index).state =
                            ToolExecutionState::Finished(ToolOutput::error(error.to_string()))
                    }
                }
            }
        }
        let mut overlapping = std::collections::BTreeSet::new();
        for left in 0..count {
            for right in left + 1..count {
                let (Some(a), Some(b)) = (
                    &self.execution(left).preparation,
                    &self.execution(right).preparation,
                ) else {
                    continue;
                };
                if a.conflicts_with(b) {
                    overlapping.insert(left);
                    overlapping.insert(right);
                }
            }
        }
        for index in overlapping {
            if matches!(
                self.execution(index).state,
                ToolExecutionState::Planned | ToolExecutionState::Approved
            ) {
                self.execution_mut(index).state = ToolExecutionState::Finished(ToolOutput::error(
                    "notApplied: overlapping writers in one model response; combine related changes into one patch",
                ));
            }
        }
        // Evaluate the entire batch before effects. An approval-gated sibling
        // cannot be overtaken by a supposedly parallel-safe tool.
        for index in 0..count {
            let execution = self.execution(index).clone();
            if matches!(
                execution.state,
                ToolExecutionState::Finished(_) | ToolExecutionState::WaitingApproval { .. }
            ) {
                continue;
            }
            let binding = self
                .tools
                .by_name
                .get(&execution.call.call_name)
                .filter(|b| {
                    (b.exposed || b.legacy_alias || self.state.request.limits.allow_unexposed_tools)
                        && !self.context.is_tool_revoked(&b.descriptor.id)
                        && b.descriptor == execution.descriptor
                });
            let Some(binding) = binding else {
                self.execution_mut(index).state = ToolExecutionState::Finished(ToolOutput::error(
                    "Tool not executed: its contract is no longer available. Discover the current tools before continuing.",
                ));
                continue;
            };
            let validation = compile_schema(&binding.descriptor.input_schema)
                .map(|schema| schema.is_valid(&execution.call.arguments));
            if !matches!(validation, Ok(true)) {
                let message = match validation {
                    Err(error) => format!("Tool not executed: invalid input schema: {error}"),
                    _ => "Tool arguments do not match input schema".into(),
                };
                self.execution_mut(index).state =
                    ToolExecutionState::Finished(ToolOutput::error(message));
                continue;
            }
            let invocation_id = execution.invocation_id.to_string();
            let item_context = tool_batches::invocation_context(self.context, &execution);
            let invocation = ToolInvocationContext {
                invocation_id: &invocation_id,
                call: &execution.call,
                descriptor: &execution.descriptor,
                run: &item_context,
            };
            let approved = matches!(&execution.state, ToolExecutionState::Approved);
            let mut approval = None;
            let mut denied = None;
            for policy in &self.services.tool_policy {
                let decision = std::panic::AssertUnwindSafe(policy.evaluate(&invocation))
                    .catch_unwind()
                    .await;
                match decision {
                    Ok(Ok(ToolPolicyDecision::Allow)) => {}
                    Ok(Ok(ToolPolicyDecision::Deny(reason))) => {
                        denied = Some(reason);
                        break;
                    }
                    Ok(Ok(ToolPolicyDecision::RequireApproval(prompt))) if !approved => {
                        if self.context.extensions.get::<NonInteractive>().is_some() {
                            denied = Some("Tool not executed: this unattended run cannot request a new user approval. Choose an alternative within existing permissions, or report the blocker.".into());
                            break;
                        }
                        if approval.is_none() {
                            approval = Some(prompt);
                        }
                    }
                    Ok(Ok(ToolPolicyDecision::RequireApproval(_))) => {}
                    Ok(Err(error)) => {
                        denied = Some(format!(
                            "Tool not executed: policy evaluation failed: {error}"
                        ));
                        break;
                    }
                    Err(_) => {
                        denied = Some("Tool not executed: policy evaluation panicked".into());
                        break;
                    }
                }
            }
            if let Some(reason) = denied {
                self.execution_mut(index).state =
                    ToolExecutionState::Finished(ToolOutput::error(reason));
                continue;
            }
            if let Some(prompt) = approval {
                let mut interaction = InteractionRequest::approval(execution.invocation_id, prompt);
                interaction.presentation = Some(
                    serde_json::to_value(ToolApprovalDetails {
                        tool: execution.call.call_name.clone(),
                        parameters: execution.call.arguments.clone(),
                        batch: execution.batch_item.clone(),
                    })
                    .expect("approval details serialize"),
                );
                self.execution_mut(index).state = ToolExecutionState::WaitingApproval {
                    interaction_id: interaction.id,
                };
                self.state.interactions.push(interaction);
            }
        }
        self.save(None).await?;
        if !self.state.interactions.is_empty() {
            return self
                .stop(RunStatus::AwaitingInput, ExecutionStatus::Waiting)
                .await
                .map(Some);
        }
        if !self.execute_parallel(count).await? {
            for index in 0..count {
                if matches!(self.execution(index).state, ToolExecutionState::Finished(_)) {
                    continue;
                }
                self.context.check_cancelled()?;
                if self.has_pending_steering() {
                    // Steering arrived before this call was dispatched. Calls
                    // already started have completed above; leave every
                    // not-yet-started call skipped so the model can replan.
                    self.skip_unstarted_tools();
                    break;
                }
                let execution = self.execution(index).clone();
                self.execution_mut(index).state = ToolExecutionState::Started;
                self.save(Some(AgentEvent::ToolStarted {
                    tool_id: execution.tool_id.clone(),
                    call_id: execution.call.id.clone(),
                }))
                .await?;
                let journal = self.journal.clone();
                let mut context = tool_batches::invocation_context(self.context, &execution);
                context.budget_journal = Some(journal.clone());
                let result = self
                    .services
                    .tool_invoker
                    .invoke(
                        &execution.invocation_id.to_string(),
                        &execution.call,
                        &self.tools.by_name[&execution.call.call_name],
                        &context,
                        self.state.request.limits.tool_timeout,
                    )
                    .await;
                self.reload_head().await;
                self.finish_tool_result(index, result).await?;
            }
        }
        // Known results are durable before cancellation can terminate the run.
        self.context.check_cancelled()?;
        if self.has_started_tools() {
            return Err(AgentError::Run(
                "tool execution ended without a confirmed result".into(),
            ));
        }
        // Parallel dispatch stops claiming slots once steering is pending and
        // every started call was drained above. Any call that never started is
        // therefore skipped; this also closes the window where the host's
        // pending hint clears before the batch finishes committing.
        self.skip_unstarted_tools();
        self.complete_tool_batch().await?;
        if self.state.tool_batch_limit_reached {
            return self
                .stop(RunStatus::ToolCallLimit, ExecutionStatus::Completed)
                .await
                .map(Some);
        }
        if !self.state.interactions.is_empty() {
            return self
                .stop(RunStatus::AwaitingInput, ExecutionStatus::Waiting)
                .await
                .map(Some);
        }
        Ok(None)
    }
    async fn finish_tool_result(
        &mut self,
        index: usize,
        result: Result<ToolOutput, ToolError>,
    ) -> Result<(), AgentError> {
        let execution = self.execution(index).clone();
        let mut output = match result {
            Ok(output) => output,
            Err(error @ ToolError::Indeterminate(_)) => {
                // Finish and persist this invocation so recovery never silently
                // dispatches it again. Uncertainty is a tool result, not a reason
                // to stop the model from inspecting state or choosing another tool.
                let mut output = ToolOutput::error(format!(
                    "{error}. The operation may already have taken effect. Do not repeat it automatically. Inspect fresh external state before deciding whether to act again."
                ));
                output.structured = Some(serde_json::json!({
                    "kind": "toolExecutionError", "code": "TOOL_OUTCOME_UNCERTAIN",
                    "outcomeUncertain": true, "tool": execution.call.call_name,
                    "message": error.to_string(), "nextStep": "inspect_state",
                }));
                output
            }
            Err(error) => ToolOutput::error(error.to_string()),
        };
        if self.context.extensions.get::<NonInteractive>().is_some()
            && matches!(
                output.effect,
                ToolEffect::AwaitInput | ToolEffect::RequestInput(_)
            )
        {
            output = ToolOutput::error(
                "User interaction is disabled for this unattended run. Make the decision from available evidence and continue; do not ask a question or create a form. This result supplies no user answer or approval.",
            );
        }
        if output.effect == ToolEffect::AwaitInput {
            output = match InteractionRequest::input(
                &output.content,
                serde_json::json!({"type":"string"}),
            ) {
                Ok(interaction) => output.request_input(interaction),
                Err(error) => {
                    ToolOutput::error(format!("Tool returned an invalid input request: {error}"))
                }
            };
        }
        if let ToolEffect::RequestInput(interaction) = &output.effect {
            let invalid_identity = !matches!(interaction.kind, InteractionKind::Input)
                || interaction.id.is_nil()
                || self
                    .state
                    .interactions
                    .iter()
                    .any(|i| i.id == interaction.id)
                || self
                    .state
                    .answers
                    .iter()
                    .any(|a| a.interaction_id == interaction.id);
            let schema = compile_response_schema(&interaction.response_schema);
            if invalid_identity {
                output = ToolOutput::error("Tool returned invalid interaction identity/kind");
            } else if let Err(error) = schema {
                output = ToolOutput::error(format!(
                    "Tool returned an invalid interaction schema: {error}"
                ));
            } else {
                self.state.interactions.push(interaction.as_ref().clone());
                // An answer may change the plan. In-flight siblings must still be
                // collected; only calls not dispatched yet can be skipped.
                if let ReactCursor::Tools { executions, .. } = &mut self.state.cursor {
                    for (other, pending) in executions.iter_mut().enumerate() {
                        if other != index
                            && matches!(
                                pending.state,
                                ToolExecutionState::Planned | ToolExecutionState::Approved
                            )
                        {
                            pending.state = ToolExecutionState::Finished(ToolOutput::error(
                                "Tool not executed: awaiting input; replan after the answer",
                            ));
                        }
                    }
                }
            }
        }
        let is_error = output.is_error;
        self.execution_mut(index).state = ToolExecutionState::Finished(output);
        self.save(Some(AgentEvent::ToolFinished {
            tool_id: execution.tool_id,
            call_id: execution.call.id,
            is_error,
        }))
        .await
    }
    async fn execute_parallel(&mut self, count: usize) -> Result<bool, AgentError> {
        let indices: Vec<_> = (0..count)
            .filter(|&i| !matches!(self.execution(i).state, ToolExecutionState::Finished(_)))
            .collect();
        let limit = self.state.request.limits.max_parallel_tools;
        if limit < 2
            || indices.len() < 2
            || indices
                .iter()
                .any(|&i| !self.tools.by_name[&self.execution(i).call.call_name].parallel_safe)
        {
            return Ok(false);
        }
        let journal = self.journal.clone();
        let mut pending = indices.into_iter();
        let mut running = FuturesUnordered::new();
        let mut failure = None;
        loop {
            while running.len() < limit
                && failure.is_none()
                && self.context.check_cancelled().is_ok()
                && self.state.interactions.is_empty()
                && !self.has_pending_steering()
            {
                let Some(index) = pending.next() else {
                    break;
                };
                let execution = self.execution(index).clone();
                // Persist only the calls occupying a dispatch slot. Queued calls
                // remain Planned/Approved and become NotExecuted on cancellation.
                self.reload_head().await;
                if self.has_pending_steering() {
                    // A steer landed while the head was reloading: do not claim
                    // this slot; the unstarted call is skipped after drain.
                    break;
                }
                self.execution_mut(index).state = ToolExecutionState::Started;
                self.save(Some(AgentEvent::ToolStarted {
                    tool_id: execution.tool_id.clone(),
                    call_id: execution.call.id.clone(),
                }))
                .await?;
                let binding = self.tools.by_name[&execution.call.call_name].clone();
                let mut context = tool_batches::invocation_context(self.context, &execution);
                context.budget_journal = Some(journal.clone());
                let invoker = self.services.tool_invoker.clone();
                let timeout = self.state.request.limits.tool_timeout;
                running.push(async move {
                    let result = invoker
                        .invoke(
                            &execution.invocation_id.to_string(),
                            &execution.call,
                            &binding,
                            &context,
                            timeout,
                        )
                        .await;
                    (index, result)
                });
            }
            let Some((index, result)) = running.next().await else {
                break;
            };
            // Share the revision with concurrent budget reservations. Never let
            // an older journal checkpoint overwrite a completed sibling.
            self.reload_head().await;
            let saved = self.finish_tool_result(index, result).await;
            if let Err(error) = saved {
                if error.contains_state_error() {
                    return Err(error);
                }
                failure.get_or_insert(error);
            }
            // Even after cancellation or a persistence failure, drain in-flight
            // results before returning the error. Known successes remain known.
        }
        self.context.check_cancelled()?;
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(true)
    }
    async fn complete_tool_batch(&mut self) -> Result<(), AgentError> {
        let ReactCursor::Tools {
            assistant,
            executions,
            message_id,
        } = self.state.cursor.clone()
        else {
            unreachable!()
        };
        let mut completed = Vec::new();
        for execution in &executions {
            let ToolExecutionState::Finished(output) = execution.state.clone() else {
                return Err(AgentError::Run("unfinished tool in completed batch".into()));
            };
            completed.push((execution, output));
        }
        // Every provider call has its final processed result: pair the batch
        // parents as well, then release the step message into the model context.
        for (invocation_id, message) in tool_batches::model_results(&completed) {
            if let Some(record) = self.records.tool_call_mut(invocation_id)
                && record.model_result.is_none()
            {
                record.model_result = Some(message);
            }
        }
        let outputs = tool_batches::result_events(&assistant, &completed);
        promote_carrying_message(&mut self.records, &message_id);
        self.state.cursor = ReactCursor::Model;
        self.save(None).await?;
        for output in outputs {
            self.context.emit_output(output);
        }
        Ok(())
    }
    fn execution(&self, index: usize) -> &ToolExecution {
        let ReactCursor::Tools { executions, .. } = &self.state.cursor else {
            unreachable!()
        };
        &executions[index]
    }
    fn execution_mut(&mut self, index: usize) -> &mut ToolExecution {
        let ReactCursor::Tools { executions, .. } = &mut self.state.cursor else {
            unreachable!()
        };
        &mut executions[index]
    }
}

/// The lease's single authority: the loop cursor and every record committed
/// next to it. Model and budget stages commit through the head while the
/// runtime works on a copy, which it reloads after each model invocation.
#[derive(Clone)]
struct RunHead {
    checkpoint: Checkpoint,
    records: RunRecords,
}

struct ReactBudgetJournal {
    store: Arc<dyn StateStore>,
    lease: ExecutionLease,
    assistant_provenance: Option<MessageProvenance>,
    head: tokio::sync::Mutex<RunHead>,
}
impl ReactBudgetJournal {
    /// Commit `next` at the head's revision and adopt the stored checkpoint.
    async fn commit_head(
        &self,
        current: &mut RunHead,
        next: RunHead,
        delta: RunCommitDelta,
    ) -> Result<(), StateError> {
        let revision = current.checkpoint.revision;
        let checkpoint = self
            .store
            .commit(&self.lease, revision, next.checkpoint, delta)
            .await?;
        *current = RunHead {
            checkpoint,
            records: next.records,
        };
        Ok(())
    }
}
#[async_trait]
impl HistoryCommitter for ReactBudgetJournal {
    async fn context_compaction(&self, status: HistoryStatus) -> Result<(), StateError> {
        let mut current = self.head.lock().await;
        let mut next = current.clone();
        let run_id = next.checkpoint.run_id;
        let pending = next.records.steps.iter_mut().rev().find(|step| {
            step.name == CONTEXT_COMPACTION_STEP && step.status == HistoryStatus::Running
        });
        let now = unix_time_ms();
        let step = if let Some(pending) = pending {
            if status == HistoryStatus::Running {
                return Ok(());
            }
            pending.status = status;
            pending.finished_at_ms = Some(now);
            pending.clone()
        } else if status == HistoryStatus::Running {
            let step = HistoryStep {
                id: format!("context-compaction/{}/{}", run_id, next.records.steps.len()),
                run_id,
                sequence: 0,
                attempt: 1,
                name: CONTEXT_COMPACTION_STEP.into(),
                model: None,
                status,
                usage: None,
                started_at_ms: now,
                finished_at_ms: None,
                detail: None,
            };
            next.records.steps.push(step.clone());
            step
        } else {
            return Ok(());
        };
        let delta = RunCommitDelta {
            steps: vec![step],
            ..Default::default()
        };
        self.commit_head(&mut current, next, delta).await
    }
    /// Land one model attempt exactly once: its step, its messages and the
    /// tool calls the provider requested, all in the same commit as the cursor.
    async fn model_attempt(
        &self,
        mut step: HistoryStep,
        messages: Vec<RunMessage>,
        response: Option<ChatResponse>,
        tool_parents: BTreeMap<RunId, String>,
    ) -> Result<(), StateError> {
        let mut current = self.head.lock().await;
        let mut next = current.clone();
        let mut delta = RunCommitDelta::default();
        // Only the terminal response closes the attempt and reports its usage.
        if let Some(response) = &response {
            step.status = HistoryStatus::Completed;
            step.finished_at_ms = Some(unix_time_ms());
            step.usage = Some((&response.usage).into());
            step.detail = provider_detail(response);
        }
        upsert_record(&mut next.records.steps, step.clone());
        delta.steps.push(step.clone());
        // A failed or interrupted attempt stays public but never enters the
        // model context: only a successful response used to join the transcript.
        let hidden = matches!(
            step.status,
            HistoryStatus::Failed | HistoryStatus::Interrupted
        );
        // Segments keep provider order inside the step even when a later
        // segment ends first; a re-sent record replaces its earlier version.
        let last_message_id = messages.last().map(|m| m.id().to_owned());
        for message in messages {
            let id = message.id().to_owned();
            let mut message = message;
            // Only hide segments that belong to this failed/interrupted step.
            // Confirmed native-steer user inputs have no step_id and must stay
            // in the model context even when they were committed alongside the
            // failed attempt.
            if hidden && message.history.step_id.as_deref() == Some(step.id.as_str()) {
                message.in_model_context = false;
            }
            // Hidden or pending messages stay so: a later segment update must
            // neither re-enable them ahead of their results nor after a failed
            // attempt, nor drop the step's calls or provider continuation.
            if let Some(existing) = next.records.message(&id) {
                if !existing.in_model_context {
                    message.in_model_context = false;
                }
                if !existing.context.tool_calls.is_empty() {
                    message.context.tool_calls = existing.context.tool_calls.clone();
                    message.context.model_context = existing.context.model_context.clone();
                    message.context.structured = existing.context.structured.clone();
                }
            }
            let (step_id, output_index) = (
                message.history.step_id.clone(),
                message.history.output_index,
            );
            let ordered = step_id
                .as_deref()
                .zip(output_index)
                .filter(|_| next.records.message(&id).is_none())
                .and_then(|(step_id, output_index)| {
                    next.records.messages.iter().position(|existing| {
                        existing.history.step_id.as_deref() == Some(step_id)
                            && existing
                                .history
                                .output_index
                                .is_some_and(|index| index > output_index)
                    })
                });
            match ordered {
                Some(position) => next.records.messages.insert(position, message),
                None => upsert_record(&mut next.records.messages, message),
            }
        }
        if hidden {
            // The whole attempt leaves the model context in this commit,
            // including any segment not re-sent on the failure path.
            for record in next
                .records
                .messages
                .iter_mut()
                .filter(|m| m.history.step_id.as_deref() == Some(step.id.as_str()))
            {
                record.in_model_context = false;
            }
        }
        if let Some(response) = &response {
            // Backfill what only the terminal response carries.
            for record in next
                .records
                .messages
                .iter_mut()
                .filter(|m| m.history.step_id.as_deref() == Some(step.id.as_str()))
            {
                record.context.output_group_id = Some(step.id.clone());
                record.context.provenance = self.assistant_provenance.clone();
            }
            // The step's last message carries the provider-faithful calls. It
            // leaves the model context until every call has a result.
            let carrying = step_message_id(&next.records, &step.id).ok_or_else(|| {
                StateError::Invalid("model attempt completed without a message".into())
            })?;
            if let Some(last) = next.records.message_mut(&carrying) {
                last.context.tool_calls = response.tool_calls.clone();
                last.context.structured = response.structured.clone();
                // Provider continuation (Gemini thought signatures, Anthropic
                // thinking) is model-private and must reach the next turn.
                last.context.model_context = response.model_context.clone();
                if !last.context.tool_calls.is_empty() {
                    last.in_model_context = false;
                }
            }
            // Segments were hidden while streaming; a completed response brings
            // them into the model context. Only a carrier with pending calls waits.
            for record in next.records.messages.iter_mut().filter(|m| {
                m.history.step_id.as_deref() == Some(step.id.as_str())
                    && m.context.tool_calls.is_empty()
                    && m.history.status != HistoryStatus::Interrupted
            }) {
                record.in_model_context = true;
            }
            // Planned tool records. Gateway envelopes keep the inner tool for
            // durable history; the update path rewrites tool_id from the execution.
            for call in &response.tool_calls {
                if next
                    .records
                    .tool_calls
                    .iter()
                    .any(|t| t.record.id == call.invocation_id)
                {
                    continue;
                }
                let presented = presented_call(call);
                let durable = presented.as_ref().unwrap_or(call);
                let message_id = tool_parents
                    .get(&call.invocation_id)
                    .cloned()
                    .or(last_message_id.clone())
                    .ok_or_else(|| {
                        StateError::Invalid("tool call requires a history message".into())
                    })?;
                let record = RunToolCall {
                    record: HistoryToolInvocation {
                        batch_revision: None,
                        batch: None,
                        id: call.invocation_id,
                        run_id: step.run_id,
                        step_id: step.id.clone(),
                        message_id,
                        call_id: call.id.clone(),
                        tool_id: durable.call_name.clone(),
                        tool_name: durable.call_name.clone(),
                        arguments: durable.arguments.clone(),
                        status: HistoryStatus::Planned,
                        content: Vec::new(),
                        structured: None,
                        is_error: None,
                        result_reference: None,
                        started_at_ms: None,
                        finished_at_ms: None,
                    },
                    model_result: None,
                };
                next.records.tool_calls.push(record.clone());
                delta.tool_calls.push(record);
            }
            // Recovery consumes the committed response without dispatching again.
            let mut state: ReactState = serde_json::from_value(next.checkpoint.state.clone())
                .map_err(|_| StateError::Invalid("invalid history ReAct state".into()))?;
            state.pending_model_response = Some(response.clone());
            next.checkpoint.state = serde_json::to_value(state)
                .map_err(|_| StateError::Invalid("invalid history ReAct state".into()))?;
        }
        // The whole step, after the backfill, so the delta is the stored truth.
        // Accepted native-steer user messages are committed by the same
        // attempt but are not tied to the step id; carry any record changed in
        // this commit as well so they are durable instead of only present in
        // the in-memory head.
        delta.messages = next
            .records
            .messages
            .iter()
            .filter(|m| {
                m.history.step_id.as_deref() == Some(step.id.as_str())
                    || current.records.message(m.id()) != Some(*m)
            })
            .cloned()
            .collect();
        self.commit_head(&mut current, next, delta).await
    }
}
#[async_trait]
impl BudgetJournal for ReactBudgetJournal {
    async fn save(
        &self,
        ledger: Arc<std::sync::Mutex<UsageLedger>>,
        child_runs: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Result<(), StateError> {
        let mut current = self.head.lock().await;
        let mut next = current.clone();
        let mut state: ReactState = serde_json::from_value(next.checkpoint.state.clone())
            .map_err(|_| StateError::Invalid("invalid ReAct budget state".into()))?;
        // Read the ledger after acquiring the journal lock. Concurrent callers
        // cannot commit an older, smaller reservation snapshot after a newer one.
        state.budget_usage = ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .including_reservations();
        state.child_runs = child_runs.load(std::sync::atomic::Ordering::Acquire);
        next.checkpoint.state = serde_json::to_value(state)
            .map_err(|_| StateError::Invalid("invalid ReAct budget state".into()))?;
        self.commit_head(&mut current, next, RunCommitDelta::default())
            .await
    }
}

/// Provider-reported token details, indexed by stores as columns.
fn provider_detail(response: &ChatResponse) -> Option<serde_json::Value> {
    let metrics = response.provider_metrics()?;
    let mut detail = serde_json::Map::new();
    if let Some(cached) = metrics.cached_input_tokens {
        detail.insert("cachedInputTokens".into(), cached.into());
    }
    if let Some(reasoning) = metrics.reasoning_tokens {
        detail.insert("reasoningTokens".into(), reasoning.into());
    }
    (!detail.is_empty()).then_some(serde_json::Value::Object(detail))
}

fn admit_native_step(context: &RunContext, local_limit: usize) -> bool {
    let admitted = if let Some(budget) = context.extensions.get::<ContinuationBudget>() {
        budget.admit_step(context.execution_counters.as_ref(), local_limit)
    } else {
        context
            .execution_counters
            .as_ref()
            .is_none_or(|counter| ExecutionCounters::admit(&counter.steps, 1, local_limit))
    };
    if admitted && let Some(counter) = context.extensions.get::<ModelDispatchCounter>() {
        counter.record_step();
    }
    admitted
}
fn admit_native_tools(context: &RunContext, local_limit: usize, amount: usize) -> bool {
    let admitted = if let Some(budget) = context.extensions.get::<ContinuationBudget>() {
        budget.admit_tools(context.execution_counters.as_ref(), local_limit, amount)
    } else {
        context
            .execution_counters
            .as_ref()
            .is_none_or(|counter| ExecutionCounters::admit(&counter.tools, amount, local_limit))
    };
    if admitted && let Some(counter) = context.extensions.get::<ModelDispatchCounter>() {
        counter.record_tools(amount);
    }
    admitted
}
