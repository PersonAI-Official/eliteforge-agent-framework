use crate::{
    ResponsesSteerOptions, ResponsesWsError, accumulator::StreamAccumulator,
    protocol::adapter_for_protocol, *,
};
use eliteforge_agent_core as fw;
use std::sync::{Arc, Mutex};

/// Protocol execution only; there is no retry or implicit non-stream fallback.
pub struct HttpProtocolClient {
    transport: Arc<dyn ModelTransport>,
}
impl HttpProtocolClient {
    pub fn new(transport: Arc<dyn ModelTransport>) -> Self {
        Self { transport }
    }
    pub async fn generate(
        &self,
        config: &AgentModelConfig,
        request: &ModelRequest,
    ) -> Result<ModelResponse, fw::ModelError> {
        if crate::genai_bridge::supported(config.protocol) {
            return self.transport.native_chat(config, request, None).await;
        }
        let adapter = adapter_for_protocol(config.protocol)
            .ok_or_else(|| fw::ModelError::Fatal("unsupported model protocol".into()))?;
        let body = adapter
            .request_body(config, request)
            .map_err(fw::ModelError::Fatal)?;
        let result = self
            .transport
            .json(
                config.api_path.as_deref().unwrap_or(adapter.default_path()),
                &body,
            )
            .await?;
        adapter
            .parse_response(&result)
            .map_err(fw::ModelError::Fatal)
    }
    pub async fn generate_stream(
        &self,
        config: &AgentModelConfig,
        request: &ModelRequest,
        sink: Arc<dyn Fn(ModelStreamEvent) + Send + Sync>,
    ) -> Result<ModelResponse, fw::ModelError> {
        self.generate_stream_sse(config, request, sink, 0).await
    }

    /// Stream through a native Responses WebSocket with opt-in `response.steer`.
    ///
    /// This is exactly [`Self::generate_stream`] when `steer` is `None`, when
    /// the model is not an opted-in Responses model, when native steering has
    /// already been disabled for the run, or when the injected transport
    /// cannot carry its own routing/authorization over WebSocket.
    ///
    /// A native attempt owns the run-scoped lifecycle guard from before
    /// acquiring a connection until this call returns. Failures are classified
    /// through the shared lifecycle:
    /// - handshake failure or a dropped/protocol error with no delivered
    ///   output transparently replays HTTP SSE in a fresh output-index range
    ///   after permanently disabling native steering for the run;
    /// - an explicit steer rejection permanently disables native steering and
    ///   returns a recognizable error without replaying the old request;
    /// - a yielded attempt (unconfirmed in-flight steer at completion, steer
    ///   send/drop while steering, or a non-steer upstream error) only releases
    ///   the current attempt's native ownership, so a later attempt may still
    ///   use WebSocket;
    /// - a dropped/protocol error after output returns `Indeterminate` and is
    ///   never silently replayed.
    ///
    /// Aborted segments always carry the real reason: `"steered"` only for a
    /// steer rejection or `response.incomplete(reason: "steered")`; all other
    /// failures use `"stream_dropped"`.
    pub async fn generate_stream_with_steer(
        &self,
        config: &AgentModelConfig,
        request: &ModelRequest,
        sink: Arc<dyn Fn(ModelStreamEvent) + Send + Sync>,
        steer: Option<ResponsesSteerOptions>,
    ) -> Result<ModelResponse, fw::ModelError> {
        let Some(steer) = steer else {
            return self.generate_stream(config, request, sink).await;
        };
        if crate::genai_bridge::supported(config.protocol) {
            return self.generate_stream(config, request, sink).await;
        }
        if config.protocol != AgentModelProtocol::Responses || !config.supports_response_steer {
            // Native steering was never selected for this model; leave the
            // channel's ownership decision to the caller that bound the model.
            return self.generate_stream(config, request, sink).await;
        }
        if steer.channel.ws_disabled_for_run() {
            // A previous failure already degraded this run; do not repeat a
            // handshake or attempt another WebSocket.
            return self.generate_stream(config, request, sink).await;
        }
        let Some(target) = self.transport.responses_websocket_target(config) else {
            // Custom transports keep their own routing/authorization; hand the
            // preemption decision back to generic soft steering.
            steer.channel.fallback_to_soft_preempt();
            return self.generate_stream(config, request, sink).await;
        };
        // Register this attempt as a native steering owner before any socket
        // work. The guard lives until this call returns; a concurrent fallback
        // makes ownership false immediately even while the guard is alive.
        let Some(_native_guard) = steer.channel.begin_native_attempt() else {
            return self.generate_stream(config, request, sink).await;
        };
        let session = match steer
            .pool
            .acquire(steer.scope.as_deref(), config, &target)
            .await
        {
            Ok(session) => session,
            Err(error) => {
                return self
                    .ws_fallback_or_error(config, request, sink, &steer.channel, error)
                    .await;
            }
        };
        match session
            .execute(config, request, &sink, Some(steer.channel.clone()))
            .await
        {
            Ok(response) => Ok(response),
            Err(error) => {
                self.ws_fallback_or_error(config, request, sink, &steer.channel, error)
                    .await
            }
        }
    }

    async fn ws_fallback_or_error(
        &self,
        config: &AgentModelConfig,
        request: &ModelRequest,
        sink: Arc<dyn Fn(ModelStreamEvent) + Send + Sync>,
        channel: &Arc<dyn fw::NativeSteerChannel>,
        error: ResponsesWsError,
    ) -> Result<ModelResponse, fw::ModelError> {
        match error {
            ResponsesWsError::Model(error) => Err(error),
            ResponsesWsError::ContextOverflow(message) => {
                Err(fw::ModelError::ContextOverflow(message))
            }
            ResponsesWsError::Fallback {
                kind,
                delivered_output,
                next_output_index,
            } => match kind {
                ResponsesWsFallback::SteerYielded => {
                    // Release only this attempt's native ownership. WebSocket
                    // remains available for the next attempt, and the
                    // framework turns the error into soft preemption while
                    // steer input is still pending.
                    channel.yield_attempt_to_soft_preempt();
                    Err(fw::ModelError::Indeterminate(
                        "native steer yielded to soft preemption".into(),
                    ))
                }
                ResponsesWsFallback::SteerRejected => {
                    // Permanent run-level rejection: replaying the old request
                    // as SSE would duplicate output and race pending input.
                    channel.fallback_to_soft_preempt();
                    Err(fw::ModelError::Indeterminate(
                        "native steer rejected before acceptance".into(),
                    ))
                }
                ResponsesWsFallback::HandshakeFailed
                | ResponsesWsFallback::StreamDropped
                | ResponsesWsFallback::Protocol => {
                    // Native steering is no longer authoritative for this run.
                    channel.fallback_to_soft_preempt();
                    if delivered_output {
                        // Never silently rerun a request whose partial output
                        // was already delivered to the host.
                        Err(fw::ModelError::Indeterminate(
                            "responses websocket stream ended after streamed output".into(),
                        ))
                    } else {
                        self.generate_stream_sse(config, request, sink, next_output_index)
                            .await
                    }
                }
            },
        }
    }

    async fn generate_stream_sse(
        &self,
        config: &AgentModelConfig,
        request: &ModelRequest,
        sink: Arc<dyn Fn(ModelStreamEvent) + Send + Sync>,
        output_index_offset: usize,
    ) -> Result<ModelResponse, fw::ModelError> {
        if crate::genai_bridge::supported(config.protocol) {
            return self
                .transport
                .native_chat(config, request, Some(sink))
                .await;
        }
        let adapter = adapter_for_protocol(config.protocol)
            .ok_or_else(|| fw::ModelError::Fatal("unsupported model protocol".into()))?;
        let body = adapter
            .stream_request_body(config, request)
            .map_err(fw::ModelError::Fatal)?;
        let state = Arc::new(Mutex::new((StreamAccumulator::default(), false, 0usize)));
        let callback_state = state.clone();
        let protocol = config.protocol;
        self.transport
            .events(
                config.api_path.as_deref().unwrap_or(adapter.default_path()),
                &body,
                Arc::new(move |event| {
                    let mut state = callback_state.lock().unwrap_or_else(|e| e.into_inner());
                    let first_event = state.2 == 0;
                    state.2 = state.2.saturating_add(
                        serde_json::to_vec(&event)
                            .map_err(|_| fw::ModelError::Fatal("invalid model event".into()))?
                            .len(),
                    );
                    if state.2 > 16 * 1024 * 1024 {
                        return Err(fw::ModelError::Fatal(
                            "model stream exceeds total byte limit".into(),
                        ));
                    }
                    if let Some(error) = stream_failure(&event, first_event) {
                        return Err(error);
                    }
                    if let Some(usage) = adapter.parse_usage(&event) {
                        state.0.token_usage = Some(usage);
                    }
                    if let Some(mut response) = adapter
                        .parse_stream_terminal_response(&event)
                        .map_err(fw::ModelError::Fatal)?
                    {
                        crate::protocol::shift_response_output_indices(
                            &mut response,
                            output_index_offset,
                        );
                        if protocol == AgentModelProtocol::Responses {
                            state
                                .0
                                .validate_response_items(&response)
                                .map_err(fw::ModelError::Fatal)?;
                        }
                        state.0.terminal_response = Some(response);
                        state.1 = true;
                    }
                    if let Some(reason) = event
                        .pointer("/choices/0/finish_reason")
                        .and_then(serde_json::Value::as_str)
                    {
                        if !matches!(reason, "stop" | "tool_calls" | "function_call") {
                            return Err(fw::ModelError::Fatal(
                                "model output stopped abnormally".into(),
                            ));
                        }
                        state.1 = true;
                    }
                    state.0.observe_raw_event(protocol, &event);
                    for mut delta in adapter
                        .parse_stream_events(&event)
                        .map_err(fw::ModelError::Fatal)?
                    {
                        crate::protocol::shift_stream_event_output_index(
                            &mut delta,
                            output_index_offset,
                        );
                        if protocol == AgentModelProtocol::Responses {
                            state
                                .0
                                .associate_response_message(&mut delta)
                                .map_err(fw::ModelError::Fatal)?;
                        }
                        state.0.observe_delta(&delta);
                        sink(delta);
                    }
                    Ok(())
                }),
            )
            .await?;
        let (state, terminal, _) = state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if !terminal {
            return Err(fw::ModelError::Indeterminate(
                "model stream ended without terminal response".into(),
            ));
        }
        let usage = state.token_usage;
        let unindexed_response_text = state.unindexed_response_text;
        let indexed_response_message = state.indexed_response_message;
        let mut response = if let Some(response) = state.terminal_response.clone() {
            response
        } else {
            state.into_response().ok_or_else(|| {
                fw::ModelError::Indeterminate("model stream completed without output".into())
            })?
        };
        if usage.is_some() {
            response.token_usage = usage;
        }
        if protocol == AgentModelProtocol::Responses && unindexed_response_text {
            let phased = response
                .output_items
                .iter()
                .any(|item| matches!(item, crate::ModelOutputItem::Message { phase: Some(_), .. }));
            if indexed_response_message || phased {
                return Err(fw::ModelError::Fatal(
                    "model stream cannot associate text with its output item".into(),
                ));
            }
            // Older compatible Responses providers stream a single unindexed
            // text channel. Retain their existing single-message behavior.
            response.output_items.clear();
        }
        Ok(response)
    }
}

pub(crate) fn stream_failure(
    event: &serde_json::Value,
    first_event: bool,
) -> Option<fw::ModelError> {
    // Native steering intentionally interrupts a response. That is a protocol
    // transition, never an indeterminate stream failure on replay paths.
    if crate::protocol::is_steered_incomplete(event) {
        return Some(fw::ModelError::Fatal(
            "model response was terminated by native steering".into(),
        ));
    }
    let has_error = event.get("error").is_some_and(|error| !error.is_null());
    let is_failure = crate::protocol::responses_event_type(event)
        .is_some_and(|kind| matches!(kind, "error" | "response.failed" | "response.incomplete"));
    if !has_error && !is_failure {
        return None;
    }

    // Keep provider diagnostics verbatim, including unknown error fields, but
    // do not copy the full generated output or request settings into the error.
    let mut details = event.clone();
    if let Some(response) = details
        .get_mut("response")
        .and_then(serde_json::Value::as_object_mut)
    {
        response.retain(|key, _| {
            matches!(
                key.as_str(),
                "id" | "status" | "error" | "incomplete_details"
            )
        });
    }
    // A first-frame model rejection is a definite pre-generation failure.
    // Keep every other stream failure indeterminate, including partial output.
    let error = event
        .get("error")
        .or_else(|| event.pointer("/response/error"));
    let code = error
        .and_then(|value| value.get("code"))
        .and_then(serde_json::Value::as_str);
    let message = error
        .and_then(|value| value.get("message"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let model_rejected = matches!(code, Some("model_not_found" | "model_not_available"))
        || message.contains("The model does not exist or you do not have access to it.");
    let message = format!("model stream failed before completion: {details}");
    Some(if first_event && model_rejected {
        fw::ModelError::Unavailable(message)
    } else {
        fw::ModelError::Indeterminate(message)
    })
}

/// Stable typed error carrier for legacy host ports. The invoker decodes the
/// SDK error before applying recovery; host heuristics must not reinterpret it.
pub fn encode_model_error(error: &fw::ModelError) -> String {
    format!(
        "SDK_MODEL_ERROR:{}",
        serde_json::to_string(error).expect("ModelError serialization")
    )
}
pub fn decode_model_error(value: &str) -> Option<fw::ModelError> {
    value
        .strip_prefix("SDK_MODEL_ERROR:")
        .and_then(|json| serde_json::from_str(json).ok())
}
