# Model Integration

The starter program exports Genai types through the official pack's `model` module. If you do not use the official pack, depend on `eliteforge-agent-official-plugin-model-genai` from the same Framework checkout and switch the import prefix below to that crate.

## One Endpoint, One Model

The function below accepts host configuration without reading or printing credentials:

```rust
use eliteforge_agent_capability_official_local_first::model::{AdapterKind, AuthData, GenaiPlugin};

fn chat_plugin(model: &str, endpoint: &str, auth: AuthData) -> GenaiPlugin {
    GenaiPlugin::new(model)
        .connection("primary")
        .adapter(AdapterKind::OpenAI)
        .endpoint(endpoint)
        .auth(auth)
}
```

Pass the returned plugin to the official pack's `.model(...)` or the builder's `.plugin(...)`. `AuthData::from_env("ELITEFORGE_SKILL_AGENT_FRAMEWORK_API_KEY")` from the starter program can be passed directly as `auth`. Do not install the official pack's default model alongside it.

| Service Protocol | `AdapterKind` | Notes |
| --- | --- | --- |
| OpenAI Chat Completions compatible | `OpenAI` | The service root URL usually ends with `/v1/` |
| OpenAI Responses | `OpenAIResp` | Do not assume similar names are interchangeable with Chat Completions |
| Native Gemini protocol | `Gemini` | Include the corresponding API version prefix |
| Ollama | `Ollama` | Local unauthenticated services may use `AuthData::None` |
| Cohere | `Cohere` | Verify which operations the model actually supports |

`GenaiPlugin::new(model)` uses explicit configuration; only `default()` reads the framework's default environment configuration. The template uses explicit configuration to avoid implicit model sources. When switching protocols, update the adapter, endpoint, authentication, and model capabilities together—not just the model name.

## Registering Multiple Models on One Connection

`connection` is the host-defined connection identity, and `model` is the model ID within that connection. All three parameters in the example function are supplied by host configuration:

```rust
use eliteforge_agent_framework::ModelDescriptor;
use eliteforge_agent_capability_official_local_first::model::{AdapterKind, AuthData, GenaiPlugin};

fn multi_model_plugin(endpoint: &str, planner: &str, writer: &str, auth: AuthData) -> GenaiPlugin {
    GenaiPlugin::new(planner)
        .chat_model(ModelDescriptor::new(writer))
        .connection("primary")
        .adapter(AdapterKind::OpenAI)
        .endpoint(endpoint)
        .auth(auth)
}
```

Model IDs must not repeat; if `planner` and `writer` are the same, register it once. Pin an Agent to one of them:

```rust
use eliteforge_agent_framework::{AgentSelection, ModelRef};
let selection = AgentSelection {
    model: Some(ModelRef::new("primary", writer)),
    ..Default::default()
};
```

`writer` is a real model ID registered above. The connection ID is `primary`, while the plugin ID is `model.genai.primary`; never put the plugin ID in `ModelRef`.

For multiple endpoints, create separate plugins with distinct `.connection(...)` values. When you need a stage strategy, register it on the builder:

```rust
use eliteforge_agent_framework::*;
use std::sync::Arc;
let builder = builder.plugin(ModelStrategyPlugin(Arc::new(FixedModelStrategy(
    ModelRef::new("primary", writer),
))));
let selection = AgentSelection {
    model_strategy: Some("model.strategy".into()),
    ..Default::default()
};
```

For stage mapping, use `StageModelStrategy { stages, fallback }`, whose values are `Arc<dyn ModelSelectionStrategy>`. Stage names must match the stage identifiers the executor actually passes to the model; the strategy itself does not create a "plan/execute" workflow. When both an explicit `model` and a strategy are present, define their precedence clearly instead of adding more plugins to guess the selection outcome.

## Custom Model Adapter

When you already have a model SDK, implement Core's `ChatModel`, keeping streamed output consistent with the final result. The complete offline demo below is solely for illustrating the contract and is not a production model:

```rust
use async_trait::async_trait;
use eliteforge_agent_framework::*;

struct DemoModel;
#[async_trait]
impl ChatModel for DemoModel {
    async fn generate(
        &self, _: &str, _: ChatRequest, stream: &dyn ChatStream,
    ) -> Result<ChatResponse, ModelError> {
        let answer = "This is a fixed response from the local adapter.";
        stream.text_delta(answer).await;
        Ok(ChatResponse::text(answer))
    }
}
```

Replace the official pack's model with `.model(ChatModelPlugin::new(DemoModel))`. A production adapter converts `ChatRequest` into SDK input and forwards text deltas, tool calls, usage, and finish reasons; never drop thinking continuation data, tool-result pairing, or multimodal blocks. Return an explicit error for unsupported inputs.

Live steering is opt-in for custom adapters. `ChatExecutor::invoke_steerable` returns `ModelInvokeOutcome::{Completed, Steered, NativeSteered}` and defaults to delegating to `invoke`; `ChatStream::{message_abort, legacy_message_abort, steer_accepted}` default to no-ops. `message_abort(index, reason)` closes one message item, `legacy_message_abort(reason)` closes the text/reasoning-only carrier and rotates its message id, and `steer_accepted` is retained only for compatibility: native model-http reports confirmed inputs through the framework channel wrapper, not through stream events. Implement these only when the adapter can drop an in-flight provider future safely and report exactly what was streamed or aborted. See [Runtime and Interaction](runtime.md#4-steering-and-cancellation) for the engine contract.

## HTTP Protocol Model Plugin

The official pack's default model is Genai. Hosts that implement their own provider catalogue, routing, or account policy can instead integrate `eliteforge-agent-official-plugin-model-http` directly. It owns the Chat Completions, Responses, embedding, and rerank wire protocols plus single-attempt execution; the host supplies `AgentModelConfig` and a `ModelTransportFactory`. Use `ProtocolChatModel` with a Core `ModelConnection`, or `HttpEmbeddingModel` / `HttpRerankModel` for the matching model service. Raw `HttpProtocolClient` calls are integration primitives run under a Framework invocation, not a replacement for `ModelClient`.

`AgentModelConfig` serializes with camelCase keys. The steering switch is `supports_response_steer` in Rust and `supportsResponseSteer` in JSON; other examples include `modelCode`, `protocol`, `baseUrl`, `apiPath`, `modelName`, `supportsDeveloperRole`, `responsesStatefulEnabled`, `requestHeaders`, and `maxRequestBytes`. `protocol` uses SCREAMING_SNAKE_CASE values such as `"RESPONSES"` and `"CHAT_COMPLETIONS"`. `apiKey` and credential-bearing `requestHeaders` must never appear in descriptors, public catalog snapshots, or logs.

`supports_response_steer` defaults to `false`. Enable it only for an endpoint verified to accept `response.steer` over a Responses WebSocket, and only together with the host steering channel and WebSocket-capable transport described below. The Framework neither infers support from a model name nor probes the endpoint. A host may choose a default policy—for example, enabling it for OpenAI Responses text models in the GPT-6+ family while keeping a per-model override—but that heuristic belongs to host configuration, applies only to Responses text models, and should stay off wherever provider support is unverified. `supports_developer_role` is likewise opt-in and independent of `thinkingEnabled`.

`model_descriptor(config)` adds `MODEL_METADATA_SUPPORTS_RESPONSE_STEER` (`eliteforge.model.supports_response_steer: true`) to `ModelDescriptor.metadata` only when the protocol is Responses and `supportsResponseSteer` is enabled. A host that builds descriptors itself must set the same metadata key; the Framework grants native ownership from the selected descriptor, so a missing key makes pending host steering soft-preempt immediately. Auto routing re-reads the selected descriptor on every attempt.

## Responses WebSocket Native Steering

With `supportsResponseSteer` enabled and an advertising descriptor, `ProtocolChatModel` / `HttpProtocolClient::generate_stream_with_steer` may stream a Responses call over WebSocket and send pending steering as `response.steer` while the response is active. The path is used only when all of these hold:

1. The protocol is Responses (not the genai bridge), the call is streaming, and it is not a manual context compaction request.
2. `supportsResponseSteer` is `true` and the selected `ModelDescriptor.metadata` contains `MODEL_METADATA_SUPPORTS_RESPONSE_STEER` (`eliteforge.model.supports_response_steer: true`); `model_descriptor(config)` sets it, and custom descriptors must set it themselves.
3. The host inserted `NativeSteerChannelService` into the run extensions, with the channel exposing a shared run-scoped `NativeSteerLifecycle`; optionally insert `ResponsesWebSocketPoolService` and `ResponsesWebSocketScope` for a run-scoped connection pool. Without a channel, the call uses ordinary HTTP SSE.
4. Native steering is still enabled for the run (`!ws_disabled_for_run`). After any fallback it stays disabled for the run, so later turns go straight to HTTP SSE without another WebSocket attempt.
5. The injected transport returns a `ResponsesWebSocketTarget` from `ModelTransport::responses_websocket_target`. `HttpModelTransport` provides one; `PersonAiModelTransport` and custom transports inherit the default `None` and stay on HTTP SSE. A transport that returns `None` marks the run `ws_disabled` on the channel and uses SSE, preserving its own routing and authorization. A custom transport should override it only when it can carry its own routing and authorization over WebSocket.

Ownership is run-scoped but granted per attempt. `NativeSteerLifecycle` tracks `ws_disabled_for_run`, an owner count with RAII `NativeSteerAttemptGuard`s from `begin_attempt` / `begin_native_attempt`, and a `generation` that advances on every observable change (`Notify`-backed `wait_for_change_since`, no polling). `attempt_native_owner` is true only while the run is not disabled and at least one guard is alive; `fallback_to_soft_preempt` permanently disables native steering for the run, wakes waiters, and makes future `begin_native_attempt` calls return `None`. The Framework takes a guard before a steerable, non-compaction attempt when the selected descriptor advertises native support and the channel is not disabled; model-http takes another guard before entering its WebSocket path and drops it when that call returns. Auto routing therefore re-reads the selected descriptor each attempt rather than freezing ownership at run start.

In `wait_for_soft_steering`, the built-in run queue always soft-preempts immediately, even while a native owner exists. Host-owned pending input is handled event-driven: when `attempt_native_owner` is true, the wait consumes lifecycle generation changes (confirm clears pending, fallback releases ownership) without a polling sleep; when the owner is false, pending host input soft-preempts immediately. Rejected or dropped steers are therefore handed to generic soft preemption without racing an in-flight WebSocket attempt.

Acceptance is two-phase and input recording is reliable. The model layer previews pending inputs (`NativeSteerChannel::peek_inputs`), sends `response.steer`, and calls `confirm_accepted(count)` only after upstream emits `response.steer.accepted`. For each attempt, the Framework wraps the host channel in `RecordingNativeSteerChannel`; only a successful `confirm_accepted` return value is recorded, and confirming notifies lifecycle waiters. Native WebSocket no longer emits `ModelStreamEventKind::SteerAccepted` (the enum and `ChatStream::steer_accepted` remain for API compatibility only; `steer_accepted` is a no-op in the attempt stream). Rejected, unconfirmed, or dropped steers are never confirmed and remain pending for generic soft steering. An accepted steer ends the current segment with `response.incomplete` (`reason: "steered"`), closes streamed message items with `message_abort("steered")` and any reasoning-only legacy carrier with `legacy_abort("steered")`, rotates message identities, and continues the successor response in a fresh output-index range.

One model attempt commits accepted user messages in the order "aborted old segment, accepted user messages, successor response"; old segments are `HistoryStatus::Interrupted` and stay out of model context, while accepted user messages enter it. `ModelInvokeOutcome::NativeSteered(response, inputs)` tells the engine the successor already answered the steer: it emits `Steered` and treats the response as completed without another model call. If a soft preemption or a provider error occurs after inputs were accepted, the accepted inputs are still committed exactly once, the attempt settles as `ModelInvokeOutcome::Steered` (never retrying the stale request), and `AgentEvent::Steered` is emitted for each accepted input after the attempt's `StepFinished` output events. Unaccepted pending input stays with the channel for the next soft-preempted model step. ReAct syncs requested skills from accepted inputs before continuing. See [Runtime and Interaction](runtime.md#4-steering-and-cancellation) for loop and event behavior.

Abort reasons are truthful: `"steered"` is used only for a rejected/unaccepted steer, a `response.incomplete` with `reason: "steered"`, or a framework steer commit. Ordinary socket drops, protocol errors, non-steered incomplete/model errors, and segment switches use `"stream_dropped"`. Reasoning-only streams have no message item, so the model layer emits `ModelStreamEvent::legacy_abort(reason)` (`MessageAbort` with `output_index = None`), which `wire` routes to `ChatStream::legacy_message_abort(reason)`. The attempt stream retires the old legacy message id, records the old reasoning to be committed with `HistoryStatus::Interrupted` and kept out of model context, then rotates to a fresh id for the successor; a repeated or stray abort is a no-op. Output order is `framework.message.aborted` for the old id with the real reason, then `MessageAborted`, then the successor's `MessageStarted`; AG-UI closes the old reasoning/text card at that steering boundary.

Fallback matrix (any fallback below marks the run `ws_disabled` permanently via `fallback_to_soft_preempt`; no path confirms unaccepted input):

| WebSocket outcome | Client result | Framework behavior |
| --- | --- | --- |
| Dial/handshake failure with no output delivered, or `StreamDropped` / `Protocol` with no output delivered | Transparent HTTP SSE replay once, in a fresh output-index range; nothing to abort | The SSE result completes the attempt; later turns skip WebSocket entirely. Pending steering stays pending and uses generic soft preemption. |
| `SteerRejectedOrDropped` (`response.steer.failed`, failed local confirmation, or socket closed/completed with an unaccepted steer in flight) | No SSE replay of the old request; returns `ModelError::Indeterminate("native steer rejected before acceptance")`; open segment aborts with `"steered"` | When `ws_disabled` and pending input exist, or any input was already accepted, `ModelInvoker` converts the attempt to soft `Steered`, committing accepted inputs and leaving pending input for the next step; no stale request is retried. If neither accepted inputs nor pending input exist, the error follows the normal failure path. |
| `StreamDropped` / `Protocol` after output was delivered | No SSE replay; returns `ModelError::Indeterminate("responses websocket stream ended after streamed output")`; open segment aborts with `"stream_dropped"` | Never silently reruns the request; any accepted inputs still settle as soft `Steered`, otherwise normal model error handling applies. |
| Definite upstream model error (`ResponsesWsError::Model`) | No SSE replay; upstream error returned; open segment aborts with `"stream_dropped"` | Accepted inputs, if any, settle as soft `Steered` without retrying the stale request; otherwise normal Framework model-error handling applies. |
| Request or steering payload exceeds the byte limit (`ContextOverflow`) | No SSE replay; returned as `ModelError::ContextOverflow`; an in-flight segment aborts with `"stream_dropped"` | Handled by the existing model-error path: context-overflow recovery applies only before any output was emitted, while accepted inputs, if any, settle as soft `Steered` instead of retrying the stale request. |
| Native steering not eligible: `steer` is `None`, non-Responses/genai protocol, manual compaction, no channel, or already `ws_disabled` | No WebSocket attempt; ordinary HTTP SSE | Pending input is not consumed here; the normal soft-steering path handles it. |

Fallback and transport boundaries:

- Transparent SSE replay happens only for dial/handshake/drop/protocol failures before any output was delivered, and only once; it resends the model request, so the provider may charge or observe both attempts even though the Framework treats the step as one logical call. Keep the switch off where duplicate attempts or added latency are unacceptable. A rejected steer or a failure after output is never replayed over SSE.
- The target uses the transport's `base_url` (`http://` becomes `ws://`, `https://` becomes `wss://`), `api_key` as a bearer token, configured headers, and `api_path` (default `responses`). Dialing uses `tokio-tungstenite` with rustls and webpki-roots; it does **not** inherit `HttpModelTransport`'s HTTP proxy, custom CA/trust roots, or redirect policy. Hosts requiring a proxy or custom certificates should leave `supportsResponseSteer` off and stay on HTTP SSE. The WebSocket handshake timeout is 15 seconds; one message or stream is capped at 16 MiB, with frames at 1 MiB.
- `ResponsesWebSocketPool` caches idle connections by run scope, base URL, model name, API path, and a credential fingerprint. `new` / `with_idle_timeout` configure expiry (default 300 seconds; up to 4 idle connections cached per key); `close`, `close_scope`, and `idle_len` manage and inspect the pool. `scope = None` opens a private connection that closes after the call. Only a completed response (including a native-steered successor) returns a connection to the pool; failed or dropped connections are evicted. Run-scoped pooling is host-owned: insert `ResponsesWebSocketPoolService(ResponsesWebSocketPool::new())` and `ResponsesWebSocketScope(run_scope)`, and release or drop those extensions when the run ends.
- Provider support varies and is not verified by the Framework. Enabling the switch on an unsupported endpoint may result in a rejected steer that disables WebSocket for the run and hands pending input to soft preemption; do not assume transparent SSE fallback after a rejection. WebSocket pool diagnostics are limited to `idle_len()`; no WebSocket-specific metrics or traces are wired, so hosts should not assume telemetry coverage and should rely on their own logging plus the returned model errors.
- Native steering adds `previous_response_id` only to the in-flight `response.steer` (the active response id). It does not create cross-turn continuation; cross-turn `previous_response_id` / `response_input_items` remain host/product-supplied as before, with the same conservative policy. The WebSocket idle pool, rustls/webpki-roots TLS behavior, and pool limits described above are also unchanged.


## Embeddings and Other Model Operations

Chain `.embedding_model(embedding_model_id)` onto an existing Genai plugin; that ID must be an embedding model supported by the service. Chat and Embedding can share authentication, but they are separate operation bindings.

After registering and building the Agent:

```rust
use eliteforge_agent_framework::{EmbeddingRequest, ModelRef};
let mut request = EmbeddingRequest::texts(["Order refund window", "Shipping methods"]);
request.choice.model = Some(ModelRef::new("primary", embedding_model_id));
let response = agent.embed(request).await?;
// Hand the vectors in response together with their model/space metadata to the host indexing layer.
```

This invokes the embedding operation directly without asking a Chat model to emit a tool call. Retrieval must reuse the `EmbeddingSpace` used to build the index and call `agent.embed_query(&space, request)`; never let automatic routing swap vector spaces. Changes to the model, version, dimensionality, or preprocessing require a new index or an explicit migration.

| Operation | Agent Entry Point | Required Implementation |
| --- | --- | --- |
| Text / multimodal embeddings | `embed` / `embed_query` | `EmbeddingModel` |
| Document reranking | `rerank` | `RerankModel` |
| Image generation | `generate_image` | `ImageGenerationModel` |
| Video generation tasks | `generate_video` | `VideoGenerationModel` |
| Speech recognition / synthesis | Corresponding speech ops | `SpeechRecognitionModel` / `SpeechSynthesisModel` |
| Realtime sessions | Corresponding realtime ops | `RealtimeModel` |

Having a contract in Core does not mean Genai implements every operation. Register implementations through the matching provider plugin or the PersonAI pack; do not force every model operation through a Chat HTTP request.

When you only need titles or summaries without an Agent session, use the host's `ModelClient`: `chat` for a fixed model, `text_generation(request, &limits, stage)` for automatic text selection, and the matching `*_observed` calls when usage reporting is needed. None of these automatically create user sessions or persist conversations.

## Error Handling

For HTTP 404, verify the base path and protocol first; for 401/403, verify the active account and authorization. Never bypass authentication errors by unconditionally switching models. `ModelRecoveryPlugin(ModelRecoveryPolicy { candidates, allow_explicit_model_replacement: false })` configures candidate fallback for eligible model-unavailable errors; by default it does not replace an explicitly selected model, nor does it retry recklessly after output has already been emitted or when budget is exhausted.

Do not treat tokenizer estimates as billing usage. Context budgets must respect the model window, and cost accounting should prefer the actual `usage` returned by the provider.
