use crate::*;
use async_trait::async_trait;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
#[derive(Clone)]
pub struct ModelInvoker {
    catalog: ModelCatalog,
    runtime: Option<Arc<ModelRuntime>>,
    strategy: Arc<dyn ModelSelectionStrategy>,
    middleware: Vec<Arc<dyn ModelMiddleware>>,
    assembler: Arc<dyn ContextAssembler>,
    recovery: ModelRecoveryPolicy,
    refreshers: Vec<Arc<dyn ModelCatalogRefresh>>,
    call_limit: Option<ModelCallLimit>,
    control: Option<RunContext>,
}
impl ModelInvoker {
    pub fn new(
        catalog: ModelCatalog,
        strategy: Option<Arc<dyn ModelSelectionStrategy>>,
    ) -> Result<Self, AgentError> {
        let strategy = strategy.unwrap_or_else(|| Arc::new(CatalogModelStrategy::default()));
        strategy.validate(&catalog)?;
        Ok(Self {
            catalog,
            runtime: None,
            strategy,
            middleware: Vec::new(),
            assembler: Arc::new(DefaultContextAssembler::default()),
            recovery: ModelRecoveryPolicy::default(),
            refreshers: Vec::new(),
            call_limit: None,
            control: None,
        })
    }
    pub fn with_call_limit(mut self, maximum: usize) -> Result<Self, AgentError> {
        self.call_limit = Some(ModelCallLimit::new(maximum)?);
        Ok(self)
    }
    pub fn with_control_context(mut self, context: RunContext) -> Self {
        self.control = Some(context);
        self
    }
    fn control_context(&self, supplied: &RunContext) -> RunContext {
        let mut context = self.control.clone().unwrap_or_else(|| supplied.clone());
        if let Some(limit) = &self.call_limit {
            context.extensions.insert(limit.clone());
        }
        context
    }
    fn control_limits(&self, supplied: &RunLimits, context: &RunContext) -> RunLimits {
        let mut limits = supplied.clone();
        if self.control.is_some() {
            let bound = context.limits();
            limits.max_context_tokens = limits.max_context_tokens.min(bound.max_context_tokens);
            limits.max_context_messages =
                limits.max_context_messages.min(bound.max_context_messages);
            limits.max_model_output_tokens = limits
                .max_model_output_tokens
                .min(bound.max_model_output_tokens);
            limits.max_total_tokens = limits.max_total_tokens.min(bound.max_total_tokens);
            limits.max_model_retries = limits.max_model_retries.min(bound.max_model_retries);
            limits.max_phase_continuations = limits
                .max_phase_continuations
                .min(bound.max_phase_continuations);
            limits.max_overflow_recoveries = limits
                .max_overflow_recoveries
                .min(bound.max_overflow_recoveries);
            limits.cleanup_timeout = limits.cleanup_timeout.min(bound.cleanup_timeout);
            limits.model_timeout = limits.model_timeout.min(bound.model_timeout);
            limits.max_model_calls_per_step = match (
                limits.max_model_calls_per_step,
                bound.max_model_calls_per_step,
            ) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
        }
        limits
    }
    pub fn with_runtime(mut self, runtime: Arc<ModelRuntime>) -> Self {
        self.runtime = Some(runtime);
        self
    }
    pub fn with_recovery(
        mut self,
        policy: ModelRecoveryPolicy,
        refreshers: Vec<Arc<dyn ModelCatalogRefresh>>,
    ) -> Self {
        self.recovery = policy;
        self.refreshers = refreshers;
        self
    }
    pub fn catalog_snapshot(&self) -> Arc<ModelCatalog> {
        self.runtime.as_ref().map_or_else(
            || Arc::new(self.catalog.clone()),
            |runtime| runtime.snapshot().chat.clone(),
        )
    }
    pub fn with_middleware(mut self, middleware: Vec<Arc<dyn ModelMiddleware>>) -> Self {
        self.middleware = middleware;
        self
    }
    pub fn with_assembler(mut self, assembler: Arc<dyn ContextAssembler>) -> Self {
        self.assembler = assembler;
        self
    }
    pub fn catalog(&self) -> &ModelCatalog {
        &self.catalog
    }

    fn scoped(&self, context: &RunContext) -> Self {
        let Some(scope) = context.extensions.get::<ModelExecutionScope>() else {
            return self.clone();
        };
        Self {
            catalog: (*scope.runtime.snapshot().chat).clone(),
            runtime: Some(scope.runtime.clone()),
            strategy: scope.strategy.clone(),
            recovery: scope.recovery.clone(),
            refreshers: scope.refreshers.clone(),
            middleware: self.middleware.clone(),
            assembler: self.assembler.clone(),
            call_limit: self.call_limit.clone(),
            control: self.control.clone(),
        }
    }

    fn notify_unavailable(&self, model: &ModelRef) {
        for service in &self.refreshers {
            if service.connection_id() == model.connection {
                service.request_refresh();
            }
        }
    }

    async fn recover_unavailable(
        &self,
        selected: &ModelRef,
        messages: &[Message],
        call: &ModelCall<'_>,
        context: &RunContext,
        state: &mut crate::model_recovery::RecoveryState,
    ) -> Result<Option<(Arc<ModelCatalog>, ModelRef)>, AgentError> {
        if self.recovery.candidates.is_empty()
            || (context.model.is_some() && !self.recovery.allow_explicit_model_replacement)
        {
            return Ok(None);
        }
        state.failed.push(selected.clone());
        state.check_account(selected)?;
        if !state.refreshed {
            state.refreshed = true;
            if let Some(service) = self
                .refreshers
                .iter()
                .find(|service| service.connection_id() == selected.connection)
            {
                let update = tokio::select! {
                    biased;
                    _ = context.cancelled() => return Err(AgentError::Cancelled),
                    result = tokio::time::timeout(call.limits.model_timeout, service.refresh()) => {
                        result.map_err(|_| ModelError::Transient("model catalog refresh timed out".into()))??
                    }
                };
                state.check_account(selected)?;
                if let Some(runtime) = &self.runtime {
                    let accepted = runtime.replace_connection_if_current(
                        service.connection_id(),
                        &update.account_scope,
                        update.revision,
                        update.clone(),
                    )?;
                    if !accepted {
                        return Ok(None);
                    }
                }
            }
        }
        let catalog = self.catalog_snapshot();
        for candidate in &self.recovery.candidates {
            if state.failed.contains(candidate) {
                continue;
            }
            state.check_account(candidate)?;
            if !catalog.get(candidate).is_some_and(|descriptor| {
                let mut options = call.options.clone();
                options.max_output_tokens =
                    Some(descriptor.output_limit(call.limits.max_model_output_tokens, &options));
                descriptor.accepts(messages, call.tools, &options)
                    && descriptor.input_capacity(call.limits, &options).is_ok()
            }) {
                continue;
            }
            context.emit_output(OutputEvent::Custom {
                name: "framework.model_recovery".into(),
                value: serde_json::json!({ "from": selected, "to": candidate, "step": call.step }),
            });
            return Ok(Some((catalog, candidate.clone())));
        }
        Ok(None)
    }

    /// A fixed-model auxiliary call (for example, summarization). It uses the
    /// same validation, middleware, cancellation, usage and durable reservations
    /// as ordinary calls, but does not recursively reduce or inject context and
    /// never publishes summary text as the user's answer. No automatic retry.
    pub async fn invoke_auxiliary(
        &self,
        model: &ModelRef,
        request: ChatRequest,
        stage: &str,
        limits: &RunLimits,
        context: &RunContext,
    ) -> Result<ChatResponse, AgentError> {
        let context = self.control_context(context);
        let limits = self.control_limits(limits, &context);
        let scoped = self.scoped(&context);
        let snapshot = scoped.catalog_snapshot();
        scoped
            .invoke_auxiliary_in_catalog(&snapshot, model, request, stage, &limits, &context)
            .await
    }

    /// Context preparation shares the answer invocation's immutable bindings,
    /// including its authorization context, even if discovery refreshes meanwhile.
    pub(crate) async fn invoke_auxiliary_in_catalog(
        &self,
        catalog: &ModelCatalog,
        model: &ModelRef,
        mut request: ChatRequest,
        stage: &str,
        limits: &RunLimits,
        context: &RunContext,
    ) -> Result<ChatResponse, AgentError> {
        request.tools = request
            .tools
            .into_iter()
            .map(|tool| model_tool_descriptor(&tool))
            .collect();
        limits.validate()?;
        context.check_cancelled()?;
        if catalog.get(model).is_none() {
            self.notify_unavailable(model);
            return Err(
                ModelError::Unavailable(format!("{}/{}", model.connection, model.model)).into(),
            );
        }
        let descriptor = catalog.get(model).expect("validated model");
        let budget = ContextBudget {
            max_messages: limits.max_context_messages,
            max_tokens: descriptor.input_capacity(limits, &request.options)?,
        };
        let options = request.options.clone();
        let authorized_tools = request.tools.clone();
        let invocation = ModelInvocationContext {
            model,
            stage,
            step: 0,
            attempt: 1,
            run: context,
        };
        let next = ModelNext {
            middleware: &self.middleware,
            provider: catalog.adapter(model).expect("validated model"),
            stream: &SilentStream,
            budget,
            descriptor,
            estimator: catalog.connections[&model.connection]
                .token_estimator
                .as_ref(),
            max_total_tokens: limits.max_total_tokens,
            default_output_tokens: limits.max_model_output_tokens,
            run: context,
            target: model,
            authorized_tools: &authorized_tools,
        };
        context
            .emit(AgentEvent::ModelSelected {
                stage: stage.into(),
                model: model.clone(),
                step: 0,
                attempt: 1,
            })
            .await;
        context
            .emit(AgentEvent::ModelStarted {
                step: 0,
                attempt: 1,
            })
            .await;
        let request_extensions = request.extensions.clone();
        let result = tokio::select! {
            biased;
            _ = context.cancelled() => return Err(AgentError::Cancelled),
            result = tokio::time::timeout(limits.model_timeout, next.run(request, &invocation)) => {
                result.unwrap_or_else(|_| Err(ModelError::Indeterminate("auxiliary model invocation timed out".into())))
            }
        };
        let mut response = match result {
            Ok(response) => response,
            Err(error) => {
                catalog
                    .adapter(model)
                    .expect("validated model")
                    .on_failure(&request_extensions, &error);
                return Err(error.into());
            }
        };
        crate::middleware::validate_model_response(&mut response, &options)?;
        if let Some(report) = context
            .extensions
            .get::<Arc<crate::model_observation::ModelReportState>>()
        {
            report.response(&response);
        }
        if let Some(data) = &mut response.model_context {
            data.model = model.clone();
            data.protocol = catalog.protocol(model).expect("validated model").into();
        }
        context
            .emit(AgentEvent::ModelUsage {
                stage: stage.into(),
                model: model.clone(),
                usage: response.usage.clone(),
            })
            .await;
        Ok(response)
    }

    pub async fn invoke(
        &self,
        call: ModelCall<'_>,
        memory: &mut dyn ConversationSession,
        context: &RunContext,
    ) -> Result<ChatResponse, AgentError> {
        match self.invoke_with(call, memory, context, false).await? {
            ModelInvokeOutcome::Completed(response) => Ok(response),
            ModelInvokeOutcome::NativeSteered(response, inputs) => {
                for input in inputs {
                    context
                        .emit(AgentEvent::Steered(input.content.protocol_text()))
                        .await;
                }
                Ok(response)
            }
            ModelInvokeOutcome::Steered => Err(AgentError::Run(
                "non-steerable model invocation was preempted".into(),
            )),
        }
    }

    /// Run one model step that may be softly preempted by live steering.
    ///
    /// Unlike [`Self::invoke`], an ordinary (non-compaction) call opts into
    /// generic soft preemption unless a native steering channel currently
    /// owns preemption for this run.
    pub async fn invoke_steerable(
        &self,
        call: ModelCall<'_>,
        memory: &mut dyn ConversationSession,
        context: &RunContext,
    ) -> Result<ModelInvokeOutcome, AgentError> {
        self.invoke_with(call, memory, context, true).await
    }

    async fn invoke_with(
        &self,
        call: ModelCall<'_>,
        memory: &mut dyn ConversationSession,
        context: &RunContext,
        steerable: bool,
    ) -> Result<ModelInvokeOutcome, AgentError> {
        let context = self.control_context(context);
        let limits = self.control_limits(call.limits, &context);
        let manual = context
            .extensions
            .get::<ContextCompactionRequest>()
            .is_some();
        if manual && let Some(history) = context.extensions.get::<HistoryCommitterService>() {
            history.0.context_compaction(HistoryStatus::Running).await?;
        }
        if manual {
            context.emit_output(OutputEvent::Custom {
                name: "agent.memory.compaction.started".into(),
                value: serde_json::json!({}),
            });
        }
        let result = self
            .scoped(&context)
            .invoke_in_scope(
                ModelCall {
                    limits: &limits,
                    ..call
                },
                memory,
                &context,
                steerable,
            )
            .await;
        if manual {
            context.emit_output(OutputEvent::Custom {
                name: if result.is_ok() {
                    "agent.memory.compaction.completed"
                } else {
                    "agent.memory.compaction.failed"
                }
                .into(),
                value: serde_json::json!({}),
            });
        }
        if result.is_err()
            && let Some(history) = context.extensions.get::<HistoryCommitterService>()
        {
            let _ = history.0.context_compaction(HistoryStatus::Failed).await;
        }
        result
    }

    async fn invoke_in_scope(
        &self,
        call: ModelCall<'_>,
        memory: &mut dyn ConversationSession,
        context: &RunContext,
        steerable: bool,
    ) -> Result<ModelInvokeOutcome, AgentError> {
        // This is the last shared stop before every direct, workflow, retry and
        // Agent-loop model request. Authorization keeps the original descriptors
        // above this boundary; only the model-facing schemas are projected.
        let projected_tools = call
            .tools
            .iter()
            .map(model_tool_descriptor)
            .collect::<Vec<_>>();
        let call = ModelCall {
            tools: &projected_tools,
            ..call
        };
        call.limits.validate()?;
        call.options.validate()?;
        let manual_compaction = context
            .extensions
            .get::<ContextCompactionRequest>()
            .is_some();
        let runtime_snapshot = self.runtime.as_ref().map(|runtime| runtime.snapshot());
        let mut catalog_snapshot = runtime_snapshot.as_ref().map_or_else(
            || Arc::new(self.catalog.clone()),
            |snapshot| snapshot.chat.clone(),
        );
        let mut replacement: Option<ModelRef> = None;
        let mut recovery = crate::model_recovery::RecoveryState::new(&self.refreshers);
        let mut retries = 0;
        let mut authentication_recovered = false;
        let mut recoveries = 0;
        let mut attempt = 0;
        let mut previous = None;
        // Quota failures permit replacing an automatic choice, never retrying
        // that same model. Retain the original structured error if the policy
        // cannot select another authorized candidate.
        let mut quota_failures = std::collections::BTreeMap::<ModelRef, ModelError>::new();
        let snapshot = memory.snapshot().await?;
        let selection_messages: Vec<_> = call
            .instructions
            .iter()
            .chain(&snapshot.messages)
            .cloned()
            .collect();
        let mut models = crate::model_call_budget::StepModels {
            inner: self,
            catalog_snapshot: catalog_snapshot.clone(),
            limit: match (
                call.limits.max_model_calls_per_step,
                context.limits().max_model_calls_per_step,
            ) {
                (Some(call), Some(run)) => Some(call.min(run)),
                (call, run) => call.or(run),
            },
            used: std::sync::atomic::AtomicUsize::new(0),
        };
        let mut overflow: Option<(String, Vec<Message>)> = None;
        let mut byte_tightening_level: u8 = 0;
        loop {
            let catalog = catalog_snapshot.as_ref();
            context.check_cancelled()?;
            let consumed = context.usage();
            if consumed.input_tokens.saturating_add(consumed.output_tokens)
                >= call.limits.max_total_tokens
            {
                return Err(AgentError::Run("total model token budget exhausted".into()));
            }
            attempt += 1;
            let selected = if let Some(model) = &replacement {
                model.clone()
            } else if let Some(model) = &context.model {
                model.clone()
            } else {
                self.strategy
                    .select(
                        &ModelSelectionContext {
                            stage: call.stage,
                            step: call.step,
                            attempt,
                            transient_failures: retries,
                            previous: previous.as_ref(),
                            tools: call.tools,
                            messages: &selection_messages,
                            options: call.options,
                            run: context,
                        },
                        catalog,
                    )
                    .await?
            };
            if let Some(error) = quota_failures.get(&selected) {
                return Err(error.clone().into());
            }
            if !quota_failures.is_empty() && !self.recovery.candidates.contains(&selected) {
                return Err(AgentError::InvalidConfiguration(
                    "quota recovery selected a model outside authorized candidates".into(),
                ));
            }
            if catalog.get(&selected).is_none() {
                self.notify_unavailable(&selected);
                if retries < call.limits.max_model_retries
                    && let Some((fresh, candidate)) = self
                        .recover_unavailable(
                            &selected,
                            &selection_messages,
                            &call,
                            context,
                            &mut recovery,
                        )
                        .await?
                {
                    retries += 1;
                    catalog_snapshot = fresh;
                    models.catalog_snapshot = catalog_snapshot.clone();
                    replacement = Some(candidate);
                    continue;
                }
                return Err(ModelError::Unavailable(format!(
                    "{}/{}",
                    selected.connection, selected.model
                ))
                .into());
            }
            let descriptor = catalog.get(&selected).expect("validated model");
            let mut selected_options = call.options.clone();
            selected_options.max_output_tokens = Some(
                descriptor.output_limit(call.limits.max_model_output_tokens, &selected_options),
            );
            let call = ModelCall {
                stage: call.stage,
                step: call.step,
                instructions: call.instructions,
                tools: call.tools,
                limits: call.limits,
                options: &selected_options,
            };
            let estimator = catalog.connections[&selected.connection]
                .token_estimator
                .as_ref();
            if !call.tools.is_empty() && descriptor.supports_tools == Some(false) {
                return Err(AgentError::InvalidConfiguration(
                    "selected model does not support tools".into(),
                ));
            }
            let full_budget = ContextBudget {
                max_messages: call.limits.max_context_messages,
                max_tokens: descriptor.input_capacity(call.limits, call.options)?,
            };
            let assembled = self
                .assembler
                .assemble(&ContextAssemblyInput {
                    stage: call.stage,
                    attempt,
                    step: call.step,
                    model: &selected,
                    budget: full_budget,
                    estimator,
                    history: &snapshot,
                    instructions: call.instructions,
                    tools: call.tools,
                    options: call.options,
                    run: context,
                    models: &models,
                    limits: call.limits,
                    overflow_recoveries: recoveries,
                })
                .await;
            if let Err(error) = &assembled {
                let report = match error {
                    AgentError::ContextAssembly { report, .. } => report.as_ref().clone(),
                    _ => ContextFailureReport::new(
                        selected.clone(),
                        call.stage.into(),
                        call.step,
                        attempt,
                        Vec::new(),
                        error,
                    ),
                };
                context
                    .emit(AgentEvent::ContextAssemblyFailed(report))
                    .await;
            }
            let window = match assembled {
                Ok(window) => window,
                Err(error)
                    if overflow.is_some()
                        && matches!(
                            error.primary(),
                            AgentError::Context(ContextError::BudgetExceeded(_))
                        ) =>
                {
                    return Err(
                        ModelError::ContextOverflow(overflow.as_ref().unwrap().0.clone()).into(),
                    );
                }
                Err(error) => return Err(error),
            };
            let messages = window.messages;
            if let Some((error, previous_messages)) = &overflow {
                if &messages == previous_messages {
                    return Err(ModelError::ContextOverflow(error.clone()).into());
                }
                context.emit(AgentEvent::ContextRecovered).await;
            }
            context
                .emit(AgentEvent::ContextAssembled(window.report))
                .await;
            if let Some(history) = context.extensions.get::<HistoryCommitterService>() {
                history
                    .0
                    .context_compaction(HistoryStatus::Completed)
                    .await?;
            }
            if manual_compaction {
                return Ok(ModelInvokeOutcome::Completed(ChatResponse::text("")));
            }
            models.reserve(false)?;
            let attempted_messages = messages.clone();
            context
                .emit(AgentEvent::ModelSelected {
                    stage: call.stage.into(),
                    model: selected.clone(),
                    step: call.step,
                    attempt,
                })
                .await;
            context
                .emit(AgentEvent::ModelStarted {
                    step: call.step,
                    attempt,
                })
                .await;
            let attempt_id = RunId::new_v4().to_string();
            let mut history_step = HistoryStep {
                id: attempt_id.clone(),
                run_id: context.run_id,
                sequence: call.step,
                attempt,
                name: call.stage.into(),
                model: Some(selected.clone()),
                status: HistoryStatus::Running,
                usage: None,
                started_at_ms: unix_time_ms(),
                finished_at_ms: None,
                detail: None,
            };
            let stream = AttemptStream {
                context,
                emitted: AtomicBool::new(false),
                message_id: attempt_id.clone(),
                finished: AtomicBool::new(false),
                legacy_open: AtomicBool::new(false),
                content: std::sync::Mutex::new(Vec::new()),
                items: std::sync::Mutex::new(std::collections::BTreeMap::new()),
                legacy_id: std::sync::Mutex::new(attempt_id.clone()),
                legacy_counter: std::sync::atomic::AtomicUsize::new(0),
                aborted_legacy: std::sync::Mutex::new(Vec::new()),
                tool_boundary: std::sync::Mutex::new(None),
                buffered_items: std::sync::Mutex::new(std::collections::BTreeMap::new()),
                history_step: history_step.clone(),
                stream_error: std::sync::Mutex::new(None),
            };
            let mut history_message = HistoryMessage {
                annotations: Vec::new(),
                requested_skills: Vec::new(),
                id: stream.message_id.clone(),
                run_id: context.run_id,
                step_id: Some(stream.message_id.clone()),
                role: Role::Assistant,
                phase: None,
                output_index: None,
                provenance: context.assistant_provenance(),
                content: Vec::new(),
                structured: None,
                status: HistoryStatus::Running,
                created_at_ms: history_step.started_at_ms,
            };
            if let Some(writer) = context.extensions.get::<HistoryCommitterService>() {
                writer
                    .0
                    .model_attempt(history_step.clone(), Vec::new(), None, Default::default())
                    .await?;
            }
            context.emit_output(OutputEvent::StepStarted {
                id: stream.message_id.clone(),
                name: format!("{} / step {} / attempt {}", call.stage, call.step, attempt),
            });
            let provider = catalog.adapter(&selected).expect("validated model");
            let invocation_context = ModelInvocationContext {
                model: &selected,
                stage: call.stage,
                step: call.step,
                attempt,
                run: context,
            };
            let next = ModelNext {
                middleware: &self.middleware,
                provider,
                stream: &stream,
                budget: full_budget,
                descriptor,
                estimator,
                max_total_tokens: call.limits.max_total_tokens,
                default_output_tokens: call.limits.max_model_output_tokens,
                run: context,
                target: &selected,
                authorized_tools: call.tools,
            };
            let mut request_extensions = context.extensions.clone();
            if byte_tightening_level == 1 {
                let base_limit = descriptor.max_request_bytes.unwrap_or(16 * 1024 * 1024);
                request_extensions.insert(PayloadByteLimitOverride {
                    max_request_bytes: Some(base_limit.saturating_mul(3) / 4),
                    max_image_size_bytes: Some(150 * 1024),
                    max_image_edge_px: Some(1024),
                    max_recent_images: Some(6),
                    strip_all_media: false,
                });
            } else if byte_tightening_level >= 2 {
                request_extensions.insert(PayloadByteLimitOverride {
                    strip_all_media: true,
                    ..Default::default()
                });
            }
            // Ordinary steerable calls soft-abort their provider stream when a
            // live steering input arrives. Manual compaction never takes this
            // path.
            let allow_soft_preempt = steerable && !manual_compaction;
            // Native ownership is acquired before entering select so a host
            // steer arriving before model-http polls its WS cannot be mistaken
            // for generic soft preemption. The guard covers only this provider
            // attempt future, not response handling. Host retry/backoff sleeps
            // that run inside the future must yield ownership when steering
            // arrives (for example Tron's SessionModelRetry select).
            let native_service = context.extensions.get::<NativeSteerChannelService>();
            let recording = native_service
                .as_ref()
                .map(|service| Arc::new(RecordingNativeSteerChannel::new(service.0.clone())));
            if let Some(recording) = &recording {
                let wrapped: Arc<dyn NativeSteerChannel> = recording.clone();
                request_extensions.insert(NativeSteerChannelService(wrapped));
            }
            let mut native_attempt_guard =
                if allow_soft_preempt && descriptor_supports_response_steer(descriptor) {
                    native_service.as_ref().and_then(|service| {
                        if service.0.ws_disabled_for_run() {
                            None
                        } else {
                            service.0.begin_native_attempt()
                        }
                    })
                } else {
                    None
                };
            let outcome = tokio::select! {
                biased;
                _ = context.cancelled() => AttemptCompletion::Response(Box::new(Err(ModelError::Indeterminate("model invocation cancelled".into())))),
                _ = wait_for_soft_steering(context), if allow_soft_preempt => AttemptCompletion::Steered,
                response = tokio::time::timeout(
                    call.limits.model_timeout,
                    next.run(
                        ChatRequest {
                            messages,
                            tools: call.tools.to_vec(),
                            extensions: request_extensions,
                            options: call.options.clone(),
                        },
                        &invocation_context,
                    ),
                ) => AttemptCompletion::Response(Box::new(
                    response.unwrap_or_else(|_| Err(ModelError::Indeterminate("model invocation timed out".into())))
                )),
            };
            let accepted = recording
                .as_ref()
                .map(|recording| recording.take_recorded())
                .unwrap_or_default();
            let response = match outcome {
                AttemptCompletion::Steered => {
                    // The provider future and its stream were dropped when the
                    // select settled. Persist the produced prefix (and any
                    // provider-acknowledged steer inputs), then explicitly drop
                    // the stream so StepFinished precedes Steered events.
                    stream.commit_steered(&mut history_step, &accepted).await?;
                    drop(stream);
                    for input in &accepted {
                        context
                            .emit(AgentEvent::Steered(input.content.protocol_text()))
                            .await;
                    }
                    return Ok(ModelInvokeOutcome::Steered);
                }
                AttemptCompletion::Response(response) => {
                    // The provider attempt is over. Release native ownership
                    // before validation/error handling so pending steering can
                    // take over even on Model/ContextOverflow/timeout errors
                    // that never yielded explicitly from the transport.
                    drop(native_attempt_guard.take());
                    *response
                }
            };
            let response = response.and_then(|mut response| {
                crate::middleware::validate_model_response(&mut response, call.options)?;
                Ok(response)
            });
            if response.as_ref().is_err_and(|error| error.is_unavailable()) {
                self.notify_unavailable(&selected);
            }
            previous = Some(selected.clone());
            if response.is_err() {
                let cancelled = context.cancellation.is_cancelled();
                // Native steering may release attempt ownership without
                // permanently disabling WS: a non-streaming yield, a rejected
                // steer, or a WS fallback. If the provider error beat the
                // biased select branch while host input is still pending,
                // post-check ownership and convert to a soft-steer outcome
                // instead of retrying the stale request.
                let native_fallback_soft = allow_soft_preempt
                    && context
                        .extensions
                        .get::<NativeSteerChannelService>()
                        .is_some_and(|channel| !channel.0.attempt_native_owner())
                    && has_pending_steering_hint(context);
                if cancelled {
                    accept_live_inputs(context, &accepted)?;
                    history_step.status = HistoryStatus::Interrupted;
                    history_step.finished_at_ms = Some(unix_time_ms());
                    let failed_messages = stream.failed_records(&accepted);
                    if let Some(writer) = context.extensions.get::<HistoryCommitterService>() {
                        writer
                            .0
                            .model_attempt(
                                history_step.clone(),
                                failed_messages,
                                None,
                                Default::default(),
                            )
                            .await?;
                    }
                    return Err(AgentError::Cancelled);
                }
                if !accepted.is_empty() || native_fallback_soft {
                    // Keep provider-acknowledged steers durable and close the
                    // attempt as a soft steer; never retry the stale request.
                    stream.commit_steered(&mut history_step, &accepted).await?;
                    drop(stream);
                    for input in &accepted {
                        context
                            .emit(AgentEvent::Steered(input.content.protocol_text()))
                            .await;
                    }
                    return Ok(ModelInvokeOutcome::Steered);
                }
                // Genuine model error: preserve the existing failure/retry path.
                history_step.status = HistoryStatus::Failed;
                history_step.finished_at_ms = Some(unix_time_ms());
                let failed_messages = stream.failed_records(&[]);
                if let Some(writer) = context.extensions.get::<HistoryCommitterService>() {
                    writer
                        .0
                        .model_attempt(
                            history_step.clone(),
                            failed_messages,
                            None,
                            Default::default(),
                        )
                        .await?;
                }
            }
            match response {
                Ok(mut response) => {
                    if let Some(report) = context
                        .extensions
                        .get::<Arc<crate::model_observation::ModelReportState>>()
                    {
                        report.response(&response);
                    }
                    // Provider IDs need only be unique within one response.
                    // Fresh framework identities also isolate providers/middleware
                    // that return clones of a previously constructed response.
                    for tool in &mut response.tool_calls {
                        tool.invocation_id = RunId::new_v4();
                    }
                    // Keep ordered provider tool items bound to the same framework invocation IDs.
                    let mut tools = response.tool_calls.iter();
                    for item in &mut response.output_items {
                        if let ModelOutputItem::ToolCall { call, .. } = item
                            && let Some(tool) = tools.next()
                        {
                            *call = tool.clone();
                        }
                    }
                    for item in &response.output_items {
                        if let ModelOutputItem::ToolCall { output_index, .. } = item
                            && !stream.item_aborted(*output_index)
                        {
                            stream.tool_boundary(*output_index).await;
                        }
                        if let ModelOutputItem::Message {
                            output_index,
                            phase,
                            content,
                            ..
                        } = item
                        {
                            let terminal_text = content.text();
                            let existing = stream
                                .items
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(output_index)
                                .cloned();
                            // A native WS steer may have closed this segment
                            // before the successor response completed. Never
                            // re-complete or rewrite an aborted segment.
                            if existing.as_ref().is_some_and(|item| item.aborted) {
                                continue;
                            }
                            if let Some(existing) = existing
                                && (!terminal_text.starts_with(&existing.text)
                                    || (existing.ended && terminal_text != existing.text))
                            {
                                stream.fail("streamed model text differs from completed message");
                                continue;
                            }
                            stream.message_start(*output_index, phase.as_deref()).await;
                            stream
                                .message_end(*output_index, phase.as_deref(), &terminal_text)
                                .await;
                        }
                    }
                    let stream_error = stream
                        .stream_error
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if let Some(error) = stream_error {
                        accept_live_inputs(context, &accepted)?;
                        history_step.status = HistoryStatus::Failed;
                        history_step.finished_at_ms = Some(unix_time_ms());
                        let partial = stream.failed_records(&accepted);
                        if let Some(writer) = context.extensions.get::<HistoryCommitterService>() {
                            writer
                                .0
                                .model_attempt(history_step, partial, None, Default::default())
                                .await?;
                        }
                        if !accepted.is_empty() {
                            // Provider-acknowledged steers must survive a
                            // streamed failure: commit them with the attempt,
                            // publish steer abort hints before the stream drop
                            // closes open segments, then emit Steered and let
                            // the engine continue with the full context.
                            stream.emit_steer_aborts();
                            drop(stream);
                            for input in &accepted {
                                context
                                    .emit(AgentEvent::Steered(input.content.protocol_text()))
                                    .await;
                            }
                            return Ok(ModelInvokeOutcome::Steered);
                        }
                        return Err(ModelError::Indeterminate(error).into());
                    }
                    if let Some(data) = &mut response.model_context {
                        data.model = selected.clone();
                        data.protocol =
                            catalog.protocol(&selected).expect("validated model").into();
                    }
                    history_step.status = HistoryStatus::Completed;
                    history_step.finished_at_ms = Some(unix_time_ms());
                    history_step.usage = Some((&response.usage).into());
                    history_message.status = HistoryStatus::Completed;
                    history_message.structured = response.structured.clone();
                    history_message.content = stream
                        .content
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .filter(|b| matches!(b, HistoryContentBlock::Reasoning { .. }))
                        .cloned()
                        .collect();
                    if let Some(reasoning) = &response.reasoning {
                        history_message.content = vec![HistoryContentBlock::Reasoning {
                            text: reasoning.clone(),
                        }];
                    }
                    history_message.content.extend(history_content(
                        response
                            .public_content
                            .as_ref()
                            .unwrap_or(&response.content),
                    ));
                    history_message.id = stream.current_legacy_id();
                    let segmented = !stream
                        .items
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_empty();
                    let mut messages = stream.history_items(true);
                    if let Some(structured) = &response.structured {
                        let index = messages
                            .iter()
                            .rposition(|message| {
                                message.phase.as_deref() == Some("final_answer")
                                    && message.status != HistoryStatus::Interrupted
                            })
                            .or_else(|| {
                                messages.iter().rposition(|message| {
                                    message.phase.is_none()
                                        && message.status != HistoryStatus::Interrupted
                                })
                            });
                        if let Some(index) = index {
                            messages[index].structured = Some(structured.clone());
                        }
                    }
                    let mut aborted_legacy = stream.aborted_legacy_records();
                    if !aborted_legacy.is_empty() {
                        aborted_legacy.append(&mut messages);
                        messages = aborted_legacy;
                    }
                    let mut tool_parents = std::collections::BTreeMap::new();
                    if !segmented {
                        stream.ensure_legacy();
                        messages.push(history_message.clone());
                    } else if stream.legacy_open.load(Ordering::Acquire) {
                        // The carrier holds streamed reasoning only; text items have their own records.
                        history_message
                            .content
                            .retain(|part| matches!(part, HistoryContentBlock::Reasoning { .. }));
                        messages.push(history_message.clone());
                    }
                    if segmented {
                        let mut previous_message: Option<String> = None;
                        for item in &response.output_items {
                            match item {
                                ModelOutputItem::Message { output_index, .. } => {
                                    if stream.item_aborted(*output_index) {
                                        continue;
                                    }
                                    previous_message = Some(stream.item_id(*output_index))
                                }
                                ModelOutputItem::ToolCall { call, .. } => {
                                    let legacy_id = stream.current_legacy_id();
                                    let parent = previous_message
                                        .clone()
                                        .unwrap_or_else(|| legacy_id.clone());
                                    if parent == legacy_id
                                        && !messages.iter().any(|m| m.id == parent)
                                    {
                                        stream.ensure_legacy();
                                        let mut carrier = history_message.clone();
                                        carrier.content.clear();
                                        carrier.id = legacy_id;
                                        messages.push(carrier);
                                    }
                                    tool_parents.insert(call.invocation_id, parent);
                                }
                                _ => {}
                            }
                        }
                        // Plugins that still report calls only in the aggregate
                        // attach them to the final available message.
                        for call in &response.tool_calls {
                            if !tool_parents.contains_key(&call.invocation_id)
                                && let Some(parent) = previous_message.clone()
                            {
                                tool_parents.insert(call.invocation_id, parent);
                            }
                        }
                    }
                    // Native-acknowledged steer inputs (recorded by our channel
                    // wrapper) become durable user messages at this attempt
                    // boundary. They are ordered after interrupted old segments
                    // and before non-aborted successor segments (or before a
                    // legacy carrier when the attempt produced no items).
                    accept_live_inputs(context, &accepted)?;
                    let records = if accepted.is_empty() {
                        messages
                            .into_iter()
                            .map(attempt_message)
                            .collect::<Vec<_>>()
                    } else {
                        let (old, successor): (Vec<_>, Vec<_>) = messages
                            .into_iter()
                            .partition(|message| message.status == HistoryStatus::Interrupted);
                        let mut records = Vec::new();
                        records.extend(old.into_iter().map(attempt_message));
                        records.extend(live_input_messages(
                            context.run_id,
                            &accepted,
                            context.message_provenance(),
                        ));
                        records.extend(successor.into_iter().map(attempt_message));
                        records
                    };
                    if let Some(writer) = context.extensions.get::<HistoryCommitterService>() {
                        writer
                            .0
                            .model_attempt(
                                history_step,
                                records,
                                Some(response.clone()),
                                tool_parents.clone(),
                            )
                            .await?;
                    }
                    if segmented {
                        if stream.legacy_open.load(Ordering::Acquire) {
                            context.emit_output(OutputEvent::MessageFinished {
                                message_id: stream.current_legacy_id(),
                                content: Content::default(),
                                structured: None,
                                tool_calls: Vec::new(),
                            });
                        }
                        let mut declared = std::collections::HashSet::new();
                        for item in &response.output_items {
                            match item {
                                ModelOutputItem::Message { output_index, .. } => {
                                    stream.flush_deferred_before(*output_index);
                                    stream.flush_item(*output_index)
                                }
                                ModelOutputItem::ToolCall {
                                    output_index, call, ..
                                } => {
                                    stream.flush_deferred_before(*output_index);
                                    let parent = tool_parents
                                        .get(&call.invocation_id)
                                        .cloned()
                                        .unwrap_or_else(|| stream.current_legacy_id());
                                    context.emit_output(OutputEvent::ToolCalls {
                                        message_id: parent,
                                        calls: vec![call.clone()],
                                    });
                                    declared.insert(call.invocation_id);
                                }
                                _ => {}
                            }
                        }
                        stream.flush_deferred_before(usize::MAX);
                        for call in &response.tool_calls {
                            if declared.insert(call.invocation_id) {
                                let parent = tool_parents
                                    .get(&call.invocation_id)
                                    .cloned()
                                    .unwrap_or_else(|| stream.current_legacy_id());
                                context.emit_output(OutputEvent::ToolCalls {
                                    message_id: parent,
                                    calls: vec![call.clone()],
                                });
                            }
                        }
                        stream.flush_all();
                        if response.disposition == Some(ModelDisposition::Final)
                            && response.tool_calls.is_empty()
                        {
                            let explicit = response.output_items.iter().any(|item| matches!(item,
                                ModelOutputItem::Message { phase: Some(phase), content, .. } if phase == "final_answer" && !content.text().trim().is_empty()));
                            let ids: Vec<String> = response
                                .output_items
                                .iter()
                                .filter_map(|item| match item {
                                    ModelOutputItem::Message {
                                        output_index,
                                        phase,
                                        content,
                                        ..
                                    } if !content.text().trim().is_empty()
                                        && !stream.item_aborted(*output_index)
                                        && (phase.as_deref() == Some("final_answer")
                                            || (!explicit && phase.is_none())) =>
                                    {
                                        Some(stream.item_id(*output_index))
                                    }
                                    _ => None,
                                })
                                .collect();
                            if !ids.is_empty() {
                                context.emit_output(OutputEvent::Custom {
                                    name: "framework.final_message_ids".into(),
                                    value: serde_json::json!({"messageIds": ids}),
                                });
                            }
                        }
                    } else {
                        context.emit_output(OutputEvent::MessageFinished {
                            message_id: stream.current_legacy_id(),
                            content: response.content.clone(),
                            structured: response.structured.clone(),
                            tool_calls: response.tool_calls.clone(),
                        });
                    }
                    stream.finished.store(true, Ordering::Release);
                    context
                        .emit(AgentEvent::ModelUsage {
                            stage: call.stage.into(),
                            model: selected,
                            usage: response.usage.clone(),
                        })
                        .await;
                    return Ok(if accepted.is_empty() {
                        ModelInvokeOutcome::Completed(response)
                    } else {
                        ModelInvokeOutcome::NativeSteered(response, accepted)
                    });
                }
                Err(ModelError::Provider(ref error))
                    if error.category == ProviderErrorCategory::Authentication
                        && !authentication_recovered
                        && !stream.emitted.load(Ordering::Acquire) =>
                {
                    let authentication_error = ModelError::Provider(error.clone());
                    // Refreshing credentials has side effects. Do not refresh when
                    // any authoritative admission ceiling forbids another dispatch.
                    let no_capacity = self
                        .call_limit
                        .as_ref()
                        .is_some_and(|limit| limit.remaining() == 0)
                        || models
                            .limit
                            .is_some_and(|limit| models.used.load(Ordering::Acquire) >= limit)
                        || context
                            .extensions
                            .get::<ModelCallLimit>()
                            .is_some_and(|limit| limit.remaining() == 0)
                        || context
                            .extensions
                            .get::<ContinuationBudget>()
                            .is_some_and(|budget| budget.remaining_model_calls() == 0);
                    let retry_request = ChatRequest {
                        messages: attempted_messages.clone(),
                        tools: call.tools.to_vec(),
                        extensions: context.extensions.clone(),
                        options: call.options.clone(),
                    };
                    let input = if no_capacity {
                        None
                    } else {
                        tokio::select! {
                            biased;
                            _ = context.cancelled() => return Err(AgentError::Cancelled),
                            result = tokio::time::timeout(call.limits.model_timeout, estimator.request(&selected, &retry_request)) => result.ok().and_then(Result::ok),
                        }
                    };
                    let token_capacity = input.is_some_and(|input| {
                        context
                            .usage
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .can_reserve(
                                input.min(u64::MAX as usize) as u64,
                                context.token_ceiling.min(call.limits.max_total_tokens),
                            )
                    });
                    if no_capacity || !token_capacity {
                        provider.on_failure(&context.extensions, &authentication_error);
                        return Err(authentication_error.into());
                    }
                    authentication_recovered = true;
                    let refreshed = tokio::select! {
                        biased;
                        _ = context.cancelled() => return Err(AgentError::Cancelled),
                        result = tokio::time::timeout(call.limits.model_timeout, provider.recover_authentication(&context.extensions, &authentication_error)) => result.unwrap_or_else(|_|Err(ModelError::Fatal("credential refresh timed out".into()))),
                    };
                    let refreshed = match refreshed {
                        Ok(value) => value,
                        Err(error) => {
                            provider.on_failure(&context.extensions, &error);
                            return Err(error.into());
                        }
                    };
                    if !refreshed {
                        let error = ModelError::Provider(error.clone());
                        provider.on_failure(&context.extensions, &error);
                        return Err(error.into());
                    }
                    context
                        .emit(AgentEvent::ModelRetry {
                            step: call.step,
                            attempt,
                        })
                        .await;
                }
                Err(error)
                    if error.is_unavailable()
                        && !stream.emitted.load(Ordering::Acquire)
                        && retries < call.limits.max_model_retries =>
                {
                    let Some((fresh, candidate)) = self
                        .recover_unavailable(
                            &selected,
                            &selection_messages,
                            &call,
                            context,
                            &mut recovery,
                        )
                        .await?
                    else {
                        provider.on_failure(&context.extensions, &error);
                        return Err(error.into());
                    };
                    retries += 1;
                    catalog_snapshot = fresh;
                    models.catalog_snapshot = catalog_snapshot.clone();
                    replacement = Some(candidate);
                    overflow = None;
                }
                Err(ref error)
                    if (error.is_transient()
                        || (matches!(error, ModelError::Provider(detail) if detail.category == ProviderErrorCategory::Quota)
                            && context.model.is_none()
                            && self.recovery.candidates.len() > 1))
                        && !stream.emitted.load(Ordering::Acquire)
                        && retries < call.limits.max_model_retries =>
                {
                    if matches!(error, ModelError::Provider(detail) if detail.category == ProviderErrorCategory::Quota)
                    {
                        quota_failures.insert(selected.clone(), error.clone());
                    }
                    // A forced recovery binding bypasses the selection strategy.
                    // Do not pin subsequent retries to a failed replacement when
                    // the host has authorized further recovery candidates.
                    if replacement.is_some()
                        && let Some((fresh, candidate)) = self
                            .recover_unavailable(
                                &selected,
                                &selection_messages,
                                &call,
                                context,
                                &mut recovery,
                            )
                            .await?
                    {
                        catalog_snapshot = fresh;
                        models.catalog_snapshot = catalog_snapshot.clone();
                        replacement = Some(candidate);
                        overflow = None;
                    }
                    retries += 1;
                    context
                        .emit(AgentEvent::ModelRetry {
                            step: call.step,
                            attempt,
                        })
                        .await;
                    tokio::time::sleep(std::time::Duration::from_millis(
                        10 * retries.min(100) as u64,
                    ))
                    .await;
                }
                Err(ModelError::ContextOverflow(message))
                    if !stream.emitted.load(Ordering::Acquire)
                        && is_byte_limit_overflow(&message)
                        && attempted_messages.iter().any(|m| m.content.has_media())
                        && byte_tightening_level < 2 =>
                {
                    byte_tightening_level += 1;
                    context
                        .emit(AgentEvent::ModelRetry {
                            step: call.step,
                            attempt,
                        })
                        .await;
                }
                Err(ModelError::ContextOverflow(message))
                    if !stream.emitted.load(Ordering::Acquire)
                        && recoveries < call.limits.max_overflow_recoveries =>
                {
                    overflow = Some((message, attempted_messages));
                    recoveries += 1;
                }
                Err(error) => {
                    provider.on_failure(&context.extensions, &error);
                    return Err(error.into());
                }
            }
        }
    }
}

fn is_byte_limit_overflow(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("byte limit")
        || lower.contains("payload_too_large")
        || lower.contains("payload too large")
        || lower.contains("request_too_large")
        || lower.contains("entity too large")
        || lower.contains("http 413")
}

/// One attempt message as the committer stores it: the public record next to
/// its model view. Reasoning-only carriers have empty model content.
fn attempt_message(history: HistoryMessage) -> RunMessage {
    RunMessage::pending(history.clone(), history.model_message())
}

/// Validate native accepted steering inputs and apply their requested skills
/// before any history record is committed. Mirrors the ReAct loop's live
/// steering validation so a native steer cannot bypass skill/annotation rules.
fn accept_live_inputs(context: &RunContext, inputs: &[LiveInput]) -> Result<(), AgentError> {
    if inputs.is_empty() {
        return Ok(());
    }
    let skill_support = context
        .extensions
        .get::<ExplicitSkillSelectionSupport>()
        .is_some();
    let selected = context.extensions.get::<RequestedSkills>();
    let mut scratch = selected.is_some().then(RequestedSkills::default);
    if let (Some(selected), Some(scratch)) = (selected.as_ref(), scratch.as_mut()) {
        scratch.extend(&selected.names())?;
    }
    for input in inputs {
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
        for input in inputs {
            selected.extend(&input.requested_skills)?;
        }
    }
    Ok(())
}

/// Build the durable user messages for native accepted steering inputs, using
/// the same public/model projections as the engine's live-steering boundary.
fn live_input_messages(
    run_id: RunId,
    inputs: &[LiveInput],
    default_provenance: Option<MessageProvenance>,
) -> Vec<RunMessage> {
    inputs
        .iter()
        .map(|input| {
            let annotations = input.annotations.clone();
            let requested_skills = input.requested_skills.clone();
            let provenance = input
                .provenance
                .clone()
                .or_else(|| default_provenance.clone());
            let content = input.content.clone();
            RunMessage::in_context(
                HistoryMessage::user(run_id, &content)
                    .with_annotations(annotations.clone())
                    .with_requested_skills(requested_skills)
                    .with_provenance(provenance.clone()),
                Message::user(content)
                    .with_annotations(annotations)
                    .with_provenance(provenance),
            )
        })
        .collect()
}

/// Outcome of racing one provider call against cancellation, timeout and soft
/// steering preemption. `Steered` carries no response: the attempt's produced
/// prefix is committed as interrupted and the provider future is dropped.
enum AttemptCompletion {
    Response(Box<Result<ChatResponse, ModelError>>),
    Steered,
}

fn has_pending_steering_hint(context: &RunContext) -> bool {
    context.has_pending_steering() || host_pending_steering(context)
}
fn host_pending_steering(context: &RunContext) -> bool {
    context
        .extensions
        .get::<LiveInputSourceService>()
        .is_some_and(|source| source.0.has_pending())
}

/// Whether the selected model's descriptor advertises native Responses
/// `response.steer` support. Only such attempts may own native preemption.
fn descriptor_supports_response_steer(descriptor: &ModelDescriptor) -> bool {
    descriptor
        .metadata
        .get(MODEL_METADATA_SUPPORTS_RESPONSE_STEER)
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

/// Wraps the host native steering channel for one attempt, recording inputs
/// only after `confirm_accepted` succeeds. This removes accepted-input transport
/// from the bounded model stream: the framework reads them directly from here.
struct RecordingNativeSteerChannel {
    inner: Arc<dyn NativeSteerChannel>,
    recorded: std::sync::Mutex<Vec<LiveInput>>,
}

impl RecordingNativeSteerChannel {
    fn new(inner: Arc<dyn NativeSteerChannel>) -> Self {
        Self {
            inner,
            recorded: std::sync::Mutex::new(Vec::new()),
        }
    }
    fn take_recorded(&self) -> Vec<LiveInput> {
        std::mem::take(&mut *self.recorded.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

#[async_trait]
impl NativeSteerChannel for RecordingNativeSteerChannel {
    fn native_steer_lifecycle(&self) -> &Arc<NativeSteerLifecycle> {
        self.inner.native_steer_lifecycle()
    }
    fn has_confirmed_inputs(&self) -> bool {
        !self
            .recorded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }
    async fn wait_for_pending(&self) {
        self.inner.wait_for_pending().await
    }
    async fn peek_inputs(&self) -> Result<Vec<LiveInput>, AgentError> {
        self.inner.peek_inputs().await
    }
    async fn confirm_accepted(&self, count: usize) -> Result<Vec<LiveInput>, AgentError> {
        let inputs = self.inner.confirm_accepted(count).await?;
        if !inputs.is_empty() {
            self.recorded
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(inputs.iter().cloned());
        }
        // Confirming clears host pending and changes native ownership/state;
        // wake framework waiters even if the caller drops the returned inputs.
        self.inner.notify_steer_state_change();
        Ok(inputs)
    }
}

/// Wait until generic soft preemption should take over. The built-in
/// `RunContext` queue is always framework-owned and returns immediately.
/// Host pending input is owned by native WS only while
/// `attempt_native_owner()` is true; we then wait on lifecycle generation
/// changes (confirm/fallback/guard drop) instead of polling.
async fn wait_for_soft_steering(context: &RunContext) {
    loop {
        let channel = context.extensions.get::<NativeSteerChannelService>();
        // Capture generation before reading state: if a lifecycle transition
        // races the state snapshot, the generation check observes it below
        // instead of waiting for a future change that already happened.
        let since = channel
            .as_ref()
            .map_or(0, |channel| channel.0.native_steer_state_generation());
        // Built-in steering is never visible to a host-native channel.
        if context.has_pending_steering() {
            return;
        }
        let host_pending = host_pending_steering(context);
        let owner = channel
            .as_ref()
            .is_some_and(|channel| channel.0.attempt_native_owner());
        if host_pending {
            if !owner {
                // No native attempt owns preemption (never native, Auto picked
                // a non-native model, or WS fell back): generic soft abort.
                return;
            }
            let Some(channel) = channel.as_ref() else {
                return;
            };
            tokio::select! {
                biased;
                _ = context.wait_for_steering() => {}
                _ = channel.0.wait_for_steer_state_change(since) => {}
            }
            continue;
        }
        // No host input is pending. Wait for host admission, built-in steering,
        // or (re)check after a lifecycle transition observed above.
        if let Some(source) = context.extensions.get::<LiveInputSourceService>() {
            tokio::select! {
                biased;
                _ = context.wait_for_steering() => {}
                _ = source.0.wait_for_pending(context) => {}
                _ = wait_for_lifecycle_change(channel.as_deref(), since) => {}
            }
        } else {
            tokio::select! {
                biased;
                _ = context.wait_for_steering() => {}
                _ = wait_for_lifecycle_change(channel.as_deref(), since) => {}
            }
        }
    }
}

async fn wait_for_lifecycle_change(channel: Option<&NativeSteerChannelService>, since: u64) {
    match channel {
        Some(channel) => {
            let _ = channel.0.wait_for_steer_state_change(since).await;
        }
        None => std::future::pending::<()>().await,
    }
}

struct AttemptStream<'a> {
    context: &'a RunContext,
    emitted: AtomicBool,
    message_id: String,
    finished: AtomicBool,
    legacy_open: AtomicBool,
    content: std::sync::Mutex<Vec<HistoryContentBlock>>,
    items: std::sync::Mutex<std::collections::BTreeMap<usize, AttemptItem>>,
    legacy_id: std::sync::Mutex<String>,
    legacy_counter: std::sync::atomic::AtomicUsize,
    aborted_legacy: std::sync::Mutex<Vec<HistoryMessage>>,
    tool_boundary: std::sync::Mutex<Option<usize>>,
    buffered_items: std::sync::Mutex<std::collections::BTreeMap<usize, Vec<OutputEvent>>>,
    history_step: HistoryStep,
    stream_error: std::sync::Mutex<Option<String>>,
}

#[derive(Clone, Default)]
struct AttemptItem {
    phase: Option<String>,
    text: String,
    ended: bool,
    aborted: bool,
}

impl AttemptStream<'_> {
    fn emit_item(&self, index: usize, event: OutputEvent) {
        let defer = self
            .tool_boundary
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|boundary| index > boundary);
        if defer {
            self.buffered_items
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(index)
                .or_default()
                .push(event);
        } else {
            self.context.emit_output(event);
        }
    }
    fn flush_item(&self, index: usize) {
        let events = self
            .buffered_items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&index)
            .unwrap_or_default();
        for event in events {
            self.context.emit_output(event);
        }
    }
    /// Flush deferred events for segments that precede `index`. Segments closed
    /// before the final response (for example an aborted native-steer segment)
    /// are never in `response.output_items`, but their start/delta/abort events
    /// must still precede later response items in publication order.
    fn flush_deferred_before(&self, index: usize) {
        let earlier: Vec<usize> = self
            .items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(item_index, _)| **item_index < index)
            .map(|(item_index, _)| *item_index)
            .collect();
        for item_index in earlier {
            self.flush_item(item_index);
        }
    }
    fn flush_all(&self) {
        let events = std::mem::take(
            &mut *self
                .buffered_items
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        for events in events.into_values() {
            for event in events {
                self.context.emit_output(event);
            }
        }
    }
    fn ensure_legacy(&self) {
        if !self.legacy_open.swap(true, Ordering::AcqRel) {
            self.context.emit_output(OutputEvent::MessageStarted {
                message_id: self.current_legacy_id(),
            });
        }
    }
    fn current_legacy_id(&self) -> String {
        self.legacy_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    fn aborted_legacy_records(&self) -> Vec<HistoryMessage> {
        self.aborted_legacy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    fn legacy_record(&self, status: HistoryStatus) -> HistoryMessage {
        HistoryMessage {
            annotations: Vec::new(),
            requested_skills: Vec::new(),
            id: self.current_legacy_id(),
            run_id: self.context.run_id,
            step_id: Some(self.message_id.clone()),
            role: Role::Assistant,
            phase: None,
            output_index: None,
            provenance: self.context.assistant_provenance(),
            content: self
                .content
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            structured: None,
            status,
            created_at_ms: self.history_step.started_at_ms,
        }
    }
    fn item_id(&self, index: usize) -> String {
        format!("{}/message/{index}", self.message_id)
    }
    fn item_record(
        &self,
        index: usize,
        item: &AttemptItem,
        status: HistoryStatus,
    ) -> HistoryMessage {
        HistoryMessage {
            annotations: Vec::new(),
            requested_skills: Vec::new(),
            id: self.item_id(index),
            run_id: self.context.run_id,
            step_id: Some(self.message_id.clone()),
            role: Role::Assistant,
            phase: item.phase.clone(),
            output_index: Some(index),
            provenance: self.context.assistant_provenance(),
            content: vec![HistoryContentBlock::Text {
                text: item.text.clone(),
            }],
            structured: None,
            status,
            created_at_ms: self.history_step.started_at_ms,
        }
    }
    fn history_items(&self, success: bool) -> Vec<HistoryMessage> {
        self.items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(index, item)| {
                self.item_record(
                    *index,
                    item,
                    if item.aborted {
                        HistoryStatus::Interrupted
                    } else if success || item.ended {
                        HistoryStatus::Completed
                    } else {
                        HistoryStatus::Interrupted
                    },
                )
            })
            .collect()
    }
    fn item_aborted(&self, index: usize) -> bool {
        self.items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&index)
            .is_some_and(|item| item.aborted)
    }
    /// Interrupted (aborted old) items first, then every other item, both in
    /// output-index order, so accepted user messages can be inserted between
    /// the aborted segment and its successor.
    fn history_items_split(&self, success: bool) -> (Vec<HistoryMessage>, Vec<HistoryMessage>) {
        let items = self.items.lock().unwrap_or_else(|e| e.into_inner());
        let mut aborted = Vec::new();
        let mut others = Vec::new();
        for (index, item) in items.iter() {
            let status = if item.aborted {
                HistoryStatus::Interrupted
            } else if success || item.ended {
                HistoryStatus::Completed
            } else {
                HistoryStatus::Interrupted
            };
            let record = self.item_record(*index, item, status);
            if item.aborted {
                aborted.push(record);
            } else {
                others.push(record);
            }
        }
        (aborted, others)
    }
    /// Commit the produced prefix as an interrupted step and close every open
    /// message id with `framework.message.aborted`. The subsequent
    /// `AttemptStream::drop` emits `MessageAborted` and `StepFinished`.
    async fn commit_steered(
        &self,
        history_step: &mut HistoryStep,
        accepted: &[LiveInput],
    ) -> Result<(), AgentError> {
        accept_live_inputs(self.context, accepted)?;
        history_step.status = HistoryStatus::Interrupted;
        history_step.finished_at_ms = Some(unix_time_ms());
        let records = if accepted.is_empty() {
            let mut messages = self.aborted_legacy_records();
            messages.append(&mut self.history_items(false));
            if self.legacy_open.load(Ordering::Acquire) {
                messages.push(self.legacy_record(HistoryStatus::Interrupted));
            }
            messages
                .into_iter()
                .map(attempt_message)
                .collect::<Vec<_>>()
        } else {
            // Native steers accepted before this soft abort are already
            // durable user inputs: keep them between aborted old segments and
            // any partially produced successor segment.
            let (aborted, others) = self.history_items_split(false);
            let mut records = Vec::new();
            records.extend(
                self.aborted_legacy_records()
                    .into_iter()
                    .map(attempt_message),
            );
            records.extend(aborted.into_iter().map(attempt_message));
            records.extend(live_input_messages(
                self.context.run_id,
                accepted,
                self.context.message_provenance(),
            ));
            records.extend(others.into_iter().map(attempt_message));
            if self.legacy_open.load(Ordering::Acquire) {
                records.push(attempt_message(
                    self.legacy_record(HistoryStatus::Interrupted),
                ));
            }
            records
        };
        if let Some(writer) = self.context.extensions.get::<HistoryCommitterService>() {
            writer
                .0
                .model_attempt(history_step.clone(), records, None, Default::default())
                .await?;
        }
        self.emit_steer_aborts();
        Ok(())
    }
    /// Flush deferred segment events, then publish `framework.message.aborted`
    /// for a still-open legacy carrier and every open (not ended/aborted) item.
    /// Callers drop the stream afterwards so these hints precede the drop's
    /// `MessageAborted`/`StepFinished` terminal events.
    fn emit_steer_aborts(&self) {
        // Flush deferred segment events before the abort markers so consumers
        // observe MessageStarted/TextDelta ahead of framework.message.aborted.
        self.flush_all();
        if self.legacy_open.load(Ordering::Acquire) {
            self.context.emit_output(OutputEvent::Custom {
                name: "framework.message.aborted".into(),
                value: serde_json::json!({
                    "messageId": self.current_legacy_id(),
                    "reason": "steered",
                }),
            });
        }
        let open: Vec<usize> = self
            .items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(_, item)| !item.ended && !item.aborted)
            .map(|(index, _)| *index)
            .collect();
        for index in open {
            self.context.emit_output(OutputEvent::Custom {
                name: "framework.message.aborted".into(),
                value: serde_json::json!({
                    "messageId": self.item_id(index),
                    "reason": "steered",
                }),
            });
        }
    }
    /// Failure/cancellation records: existing message items followed by the
    /// still-open legacy carrier, with any aborted legacy segments first and
    /// accepted native-steer user messages between aborted and successor parts.
    fn failed_records(&self, accepted: &[LiveInput]) -> Vec<RunMessage> {
        if accepted.is_empty() {
            let mut messages = self.aborted_legacy_records();
            messages.append(&mut self.history_items(false));
            if self.legacy_open.load(Ordering::Acquire) {
                messages.push(self.legacy_record(HistoryStatus::Interrupted));
            }
            messages.into_iter().map(attempt_message).collect()
        } else {
            let (aborted, others) = self.history_items_split(false);
            let mut records = Vec::new();
            records.extend(
                self.aborted_legacy_records()
                    .into_iter()
                    .map(attempt_message),
            );
            records.extend(aborted.into_iter().map(attempt_message));
            records.extend(live_input_messages(
                self.context.run_id,
                accepted,
                self.context.message_provenance(),
            ));
            records.extend(others.into_iter().map(attempt_message));
            if self.legacy_open.load(Ordering::Acquire) {
                records.push(attempt_message(
                    self.legacy_record(HistoryStatus::Interrupted),
                ));
            }
            records
        }
    }
    fn fail(&self, error: impl Into<String>) {
        let mut current = self.stream_error.lock().unwrap_or_else(|e| e.into_inner());
        if current.is_none() {
            *current = Some(error.into());
        }
    }
    fn append(&self, text: &str, reasoning: bool) {
        let mut blocks = self.content.lock().unwrap_or_else(|e| e.into_inner());
        match blocks
            .iter_mut()
            .find(|block| matches!(block, HistoryContentBlock::Reasoning { .. }) == reasoning)
        {
            Some(HistoryContentBlock::Text { text: current }) if !reasoning => {
                current.push_str(text)
            }
            Some(HistoryContentBlock::Reasoning { text: current }) if reasoning => {
                current.push_str(text)
            }
            _ => blocks.push(if reasoning {
                HistoryContentBlock::Reasoning { text: text.into() }
            } else {
                HistoryContentBlock::Text { text: text.into() }
            }),
        }
    }
}
impl Drop for AttemptStream<'_> {
    fn drop(&mut self) {
        self.flush_all();
        if !self.finished.load(Ordering::Acquire) {
            if self.legacy_open.load(Ordering::Acquire) {
                self.context.emit_output(OutputEvent::MessageAborted {
                    message_id: self.current_legacy_id(),
                });
            }
            for (index, item) in self.items.lock().unwrap_or_else(|e| e.into_inner()).iter() {
                if !item.ended {
                    self.context.emit_output(OutputEvent::MessageAborted {
                        message_id: self.item_id(*index),
                    });
                }
            }
        }
        self.context.emit_output(OutputEvent::StepFinished {
            id: self.message_id.clone(),
        });
    }
}

struct SilentStream;
#[async_trait]
impl ChatStream for SilentStream {
    async fn text_delta(&self, _: &str) {}
    async fn reasoning_delta(&self, _: &str) {}
}
#[async_trait]
impl ChatStream for AttemptStream<'_> {
    async fn text_delta(&self, text: &str) {
        if !text.is_empty() {
            self.ensure_legacy();
            self.append(text, false);
            self.emitted.store(true, Ordering::Release);
            self.context.emit_output(OutputEvent::TextDelta {
                message_id: self.current_legacy_id(),
                delta: text.into(),
            });
        }
        self.context.text_delta(text).await;
    }
    async fn reasoning_delta(&self, text: &str) {
        if !text.is_empty() {
            self.ensure_legacy();
            self.append(text, true);
            self.emitted.store(true, Ordering::Release);
            self.context.emit_output(OutputEvent::ReasoningDelta {
                message_id: self.current_legacy_id(),
                delta: text.into(),
            });
        }
        self.context.reasoning_delta(text).await;
    }
    async fn message_start(&self, index: usize, phase: Option<&str>) {
        let (created, ended, current_phase) = {
            let mut items = self.items.lock().unwrap_or_else(|e| e.into_inner());
            if items.get(&index).is_some_and(|item| item.aborted) {
                return;
            }
            let created = !items.contains_key(&index);
            let item = items.entry(index).or_default();
            if let Some(phase) = phase {
                if item.phase.as_deref().is_some_and(|old| old != phase) {
                    self.fail("model message phase changed during streaming");
                } else {
                    item.phase = Some(phase.to_owned());
                }
            }
            (created, item.ended, item.phase.clone())
        };
        let message_id = self.item_id(index);
        if created {
            self.emit_item(
                index,
                OutputEvent::MessageStarted {
                    message_id: message_id.clone(),
                },
            );
        }
        if ended {
            self.emit_item(index, OutputEvent::Custom { name: "framework.message.metadata".into(), value: serde_json::json!({"messageId":message_id,"stepId":self.message_id,"outputIndex":index,"phase":current_phase}) });
        } else {
            self.emit_item(
                index,
                OutputEvent::MessageMetadata {
                    message_id,
                    step_id: self.message_id.clone(),
                    output_index: index,
                    phase: current_phase,
                },
            );
        }
    }
    async fn message_delta(&self, index: usize, text: &str) {
        if text.is_empty() {
            return;
        }
        if !self
            .items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&index)
        {
            self.message_start(index, None).await;
        }
        {
            let mut items = self.items.lock().unwrap_or_else(|e| e.into_inner());
            let Some(item) = items.get_mut(&index) else {
                return;
            };
            if item.aborted {
                return;
            }
            if item.ended {
                self.fail("model streamed text after message end");
                return;
            }
            item.text.push_str(text);
        }
        self.emitted.store(true, Ordering::Release);
        self.emit_item(
            index,
            OutputEvent::TextDelta {
                message_id: self.item_id(index),
                delta: text.into(),
            },
        );
        self.context.text_delta(text).await;
    }
    async fn message_end(&self, index: usize, phase: Option<&str>, text: &str) {
        if self.item_aborted(index) {
            return;
        }
        self.message_start(index, phase).await;
        let item = self
            .items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&index)
            .cloned()
            .unwrap_or_default();
        if item.aborted {
            return;
        }
        if !text.is_empty() {
            if let Some(suffix) = text.strip_prefix(&item.text) {
                if !suffix.is_empty() {
                    if item.ended {
                        self.fail("completed model message changed");
                        return;
                    }
                    self.message_delta(index, suffix).await;
                }
            } else {
                self.fail("streamed model text differs from completed message");
                return;
            }
        }
        let (item, newly_ended) = {
            let mut items = self.items.lock().unwrap_or_else(|e| e.into_inner());
            let item = items.get_mut(&index).expect("message was started");
            // A concurrent abort wins over a normal completion.
            if item.aborted {
                return;
            }
            let newly_ended = !item.ended;
            item.ended = true;
            (item.clone(), newly_ended)
        };
        if let Some(writer) = self.context.extensions.get::<HistoryCommitterService>() {
            let record = self.item_record(index, &item, HistoryStatus::Completed);
            // A finished segment carries no tool calls yet, so it may enter
            // the model context; the attempt's completion revisits it.
            if let Err(error) = writer
                .0
                .model_attempt(
                    self.history_step.clone(),
                    vec![RunMessage::pending(record.clone(), record.model_message())],
                    None,
                    Default::default(),
                )
                .await
            {
                self.fail(format!("model message history commit failed: {error}"));
                if newly_ended
                    && let Some(item) = self
                        .items
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_mut(&index)
                    && !item.aborted
                {
                    item.ended = false;
                }
                return;
            }
        }
        if self.item_aborted(index) {
            // An abort raced the history commit; the final attempt commit
            // records the interrupted status, so never emit a normal finish.
            return;
        }
        if newly_ended {
            self.emit_item(
                index,
                OutputEvent::MessageFinished {
                    message_id: self.item_id(index),
                    content: item.text.clone().into(),
                    structured: None,
                    tool_calls: Vec::new(),
                },
            );
        }
    }
    async fn message_abort(&self, index: usize, reason: &str) {
        // Ensure the item exists so its start/metadata events precede the
        // abort markers. An already-aborted item is closed exactly once.
        let exists = self
            .items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&index);
        if !exists {
            self.message_start(index, None).await;
        }
        {
            let mut items = self.items.lock().unwrap_or_else(|e| e.into_inner());
            let Some(item) = items.get_mut(&index) else {
                return;
            };
            if item.aborted {
                return;
            }
            item.ended = true;
            item.aborted = true;
        }
        // Aborted output is observable state: never silently retry and replay
        // this attempt over the closed segment.
        self.emitted.store(true, Ordering::Release);
        let message_id = self.item_id(index);
        self.emit_item(
            index,
            OutputEvent::Custom {
                name: "framework.message.aborted".into(),
                value: serde_json::json!({
                    "messageId": message_id,
                    "reason": reason,
                }),
            },
        );
        self.emit_item(index, OutputEvent::MessageAborted { message_id });
    }
    async fn legacy_message_abort(&self, reason: &str) {
        // Only an open legacy carrier has a reasoning/text card to close. A
        // repeated or stray abort after rotation is a no-op.
        if !self.legacy_open.swap(false, Ordering::AcqRel) {
            return;
        }
        let old_id = self.current_legacy_id();
        let blocks = std::mem::take(&mut *self.content.lock().unwrap_or_else(|e| e.into_inner()));
        if !blocks.is_empty() {
            let record = HistoryMessage {
                annotations: Vec::new(),
                requested_skills: Vec::new(),
                id: old_id.clone(),
                run_id: self.context.run_id,
                step_id: Some(self.message_id.clone()),
                role: Role::Assistant,
                phase: None,
                output_index: None,
                provenance: self.context.assistant_provenance(),
                content: blocks,
                structured: None,
                status: HistoryStatus::Interrupted,
                created_at_ms: self.history_step.started_at_ms,
            };
            self.aborted_legacy
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(record);
        }
        // The successor's legacy reasoning must use a fresh message identity;
        // the aborted id stays a tombstone and must not block reopening.
        let next = self
            .legacy_counter
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        *self.legacy_id.lock().unwrap_or_else(|e| e.into_inner()) =
            format!("{}/legacy/{next}", self.message_id);
        self.context.emit_output(OutputEvent::Custom {
            name: "framework.message.aborted".into(),
            value: serde_json::json!({
                "messageId": old_id,
                "reason": reason,
            }),
        });
        self.context
            .emit_output(OutputEvent::MessageAborted { message_id: old_id });
    }
    async fn tool_boundary(&self, index: usize) {
        let mut boundary = self.tool_boundary.lock().unwrap_or_else(|e| e.into_inner());
        *boundary = Some(boundary.map_or(index, |previous| previous.min(index)));
    }
}

#[async_trait]
impl ChatExecutor for ModelInvoker {
    async fn validate_async(&self) -> Result<(), AgentError> {
        self.strategy.validate_async(&self.catalog_snapshot()).await
    }
    fn catalog(&self) -> &ModelCatalog {
        self.catalog()
    }
    fn catalog_snapshot(&self) -> Arc<ModelCatalog> {
        self.catalog_snapshot()
    }
    fn catalog_for_run(&self, context: &RunContext) -> Arc<ModelCatalog> {
        self.scoped(context).catalog_snapshot()
    }
    async fn invoke(
        &self,
        call: ModelCall<'_>,
        memory: &mut dyn ConversationSession,
        context: &RunContext,
    ) -> Result<ChatResponse, AgentError> {
        self.invoke(call, memory, context).await
    }
    async fn invoke_steerable(
        &self,
        call: ModelCall<'_>,
        memory: &mut dyn ConversationSession,
        context: &RunContext,
    ) -> Result<ModelInvokeOutcome, AgentError> {
        self.invoke_steerable(call, memory, context).await
    }
    async fn invoke_auxiliary(
        &self,
        model: &ModelRef,
        request: ChatRequest,
        stage: &str,
        limits: &RunLimits,
        context: &RunContext,
    ) -> Result<ChatResponse, AgentError> {
        self.invoke_auxiliary(model, request, stage, limits, context)
            .await
    }
}
