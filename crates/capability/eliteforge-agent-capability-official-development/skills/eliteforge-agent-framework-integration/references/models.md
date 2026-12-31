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

Live steering is opt-in for custom adapters. `ChatExecutor::invoke_steerable` returns `ModelInvokeOutcome::{Completed, Steered, NativeSteered}` and defaults to delegating to `invoke`; `ChatStream::{message_abort, legacy_message_abort}` default to no-ops. `message_abort(index, reason)` closes one message item and `legacy_message_abort(reason)` closes the text/reasoning-only carrier and rotates its message id. Implement these only when the adapter can drop an in-flight provider future safely and report exactly what was streamed or aborted. See [Runtime and Interaction](runtime.md#4-steering-and-cancellation) for the engine contract.

## HTTP Protocol Model Plugin

The official pack's default model is Genai. Hosts that implement their own provider catalogue, routing, or account policy can instead integrate `eliteforge-agent-official-plugin-model-http` directly. It owns the Chat Completions, Responses, embedding, and rerank wire protocols plus single-attempt execution; the host supplies `AgentModelConfig` and a `ModelTransportFactory`. Use `ProtocolChatModel` with a Core `ModelConnection`, or `HttpEmbeddingModel` / `HttpRerankModel` for the matching model service. Raw `HttpProtocolClient` calls are integration primitives run under a Framework invocation, not a replacement for `ModelClient`.

`AgentModelConfig` serializes with camelCase keys. The steering switch is `supports_response_steer` in Rust and `supportsResponseSteer` in JSON; other examples include `modelCode`, `protocol`, `baseUrl`, `apiPath`, `modelName`, `supportsDeveloperRole`, `responsesStatefulEnabled`, `requestHeaders`, and `maxRequestBytes`. `protocol` uses SCREAMING_SNAKE_CASE values such as `"RESPONSES"` and `"CHAT_COMPLETIONS"`. `apiKey` and credential-bearing `requestHeaders` must never appear in descriptors, public catalog snapshots, or logs.

`supports_response_steer` defaults to `false`. Enable it only for an endpoint verified to accept `response.steer` over a Responses WebSocket, and only together with the host steering channel and WebSocket-capable transport described below. The Framework neither infers support from a model name nor probes the endpoint. A host may choose a default policy—for example, enabling it for OpenAI Responses text models in the GPT-6+ family while keeping a per-model override—but that heuristic belongs to host configuration, applies only to Responses text models, and should stay off wherever provider support is unverified. `supports_developer_role` is likewise opt-in and independent of `thinkingEnabled`.

`model_descriptor(config)` adds `MODEL_METADATA_SUPPORTS_RESPONSE_STEER` (`eliteforge.model.supports_response_steer: true`) to `ModelDescriptor.metadata` only when the protocol is Responses and `supportsResponseSteer` is enabled. A host that builds descriptors itself must set the same metadata key; the Framework grants native ownership from the selected descriptor, so a missing key makes pending host steering soft-preempt immediately. Auto routing re-reads the selected descriptor on every attempt.

`HttpModelTransport` builds WebSocket targets from its `ModelHttpClient`. `ModelHttpClient::from_options` records whether `proxy_url` or `accept_invalid_certificates` was configured and retains `connect_timeout`; explicit proxy or invalid-certificate settings disable WebSocket for the target. For proxy detection the WebSocket policy uses the same reqwest 0.12 / hyper-util matcher that HTTP uses, snapshotted alongside the HTTP client and evaluating the target with `ws`/`wss` mapped to `http`/`https`. This covers environment or system proxies (system proxy settings apply when the dependency graph enables hyper-util's `client-proxy-system` feature; otherwise HTTP and WS both use environment proxies only), and that same matcher handles `NO_PROXY`/`no_proxy`, CGI suppression, and invalid proxy entries. When a proxy intercepts the target, `ModelTransport::responses_websocket_target` returns `None`, keeping the call on HTTP SSE with no WebSocket handshake attempt and marking the run `ws_disabled` through `fallback_to_soft_preempt`, avoiding a wasted 5-second handshake wait. Only whether a proxy intercepts is reported; proxy URLs and credentials are not exposed, copied, or logged. `ResponsesWebSocketTarget.connect_timeout` drives the WebSocket handshake deadline and defaults to 5 seconds when absent. `ModelHttpClient::from_builder` cannot inspect explicit builder proxy/TLS policy, so it assumes no explicit proxy, valid certificates, and the 5-second handshake default while still applying environment or system proxy detection; a host that configures a proxy, custom trust roots, or invalid-certificate acceptance through a builder must use `from_options` so those policies are recorded and honored. The WebSocket dial itself still uses rustls with webpki-roots and does not inherit the reqwest proxy, custom CA/trust roots, or redirect policy.

## Responses WebSocket Native Steering

With `supportsResponseSteer` enabled and an advertising descriptor, `ProtocolChatModel` / `HttpProtocolClient::generate_stream_with_steer` may stream a Responses call over WebSocket and send pending steering as `response.steer` while the response is active. The path is used only when all of these hold:

1. The protocol is Responses (not the genai bridge), the call is streaming, and it is not a manual context compaction request.
2. `supportsResponseSteer` is `true` and the selected `ModelDescriptor.metadata` contains `MODEL_METADATA_SUPPORTS_RESPONSE_STEER` (`eliteforge.model.supports_response_steer: true`); `model_descriptor(config)` sets it, and custom descriptors must set it themselves.
3. The host inserted `NativeSteerChannelService` into the run extensions, with the channel exposing a shared run-scoped `NativeSteerLifecycle`; optionally insert `ResponsesWebSocketPoolService` and `ResponsesWebSocketScope` for a run-scoped connection pool. Without a channel, the call uses ordinary HTTP SSE.
4. Native steering has not been permanently disabled for the run (`!ws_disabled_for_run`). An explicit steer rejection, handshake failure, or drop/protocol fallback (before or after output) disables it permanently; a yielded attempt only releases current-attempt ownership, so a later streaming attempt may still use WebSocket.
5. The injected transport returns a `ResponsesWebSocketTarget` from `ModelTransport::responses_websocket_target`. `HttpModelTransport` returns one only when `ModelHttpClient` has no explicit proxy/invalid-certificate configuration and no environment or system proxy (system proxy when the dependency feature is enabled) intercepts the target under the shared reqwest/hyper-util matcher; `PersonAiModelTransport` and custom transports inherit the default `None` and stay on HTTP SSE. A transport that returns `None` marks the run `ws_disabled` on the channel and uses SSE, preserving its own routing and authorization. A custom transport should override it only when it can carry its own routing and authorization over WebSocket.

Non-streaming execution cannot honor two-phase native steering. `ProtocolChatModel` with `streaming = false` calls `yield_attempt_to_soft_preempt` before the non-streaming request; host adapters with a sink-less non-streaming path (for example the Tron model adapter when `sink` is `None`) must likewise yield before the request. That releases only the current attempt's native ownership so pending input can soft-preempt, without permanently disabling WebSocket for later streaming attempts.

Ownership is run-scoped but granted per attempt. `NativeSteerLifecycle` tracks `ws_disabled_for_run`, an owner count with RAII `NativeSteerAttemptGuard`s from `begin_attempt` / `begin_native_attempt`, and a `generation` that advances on every observable change (`Notify`-backed `wait_for_change_since`, no polling). `attempt_native_owner` is true only while the run is not disabled and at least one guard is alive. `yield_attempt_to_soft_preempt` sets the owner count to zero and wakes waiters without setting `ws_disabled_for_run`, so the current attempt can be soft-preempted while later attempts may still use WebSocket; `fallback_to_soft_preempt` permanently disables native steering for the run, wakes waiters, and makes future `begin_native_attempt` calls return `None`. The Framework takes a guard before a steerable, non-compaction attempt when the selected descriptor advertises native support and the channel is not disabled; that guard covers only the provider attempt future and is released as soon as the provider responds or errors, before response validation, error handling, or retry backoff (the soft-`Steered` branch releases it after its commit and event emission). model-http takes another guard before entering its WebSocket path and holds it until that WebSocket call returns; non-streaming paths yield as described above. Auto routing therefore re-reads the selected descriptor each attempt rather than freezing ownership at run start.

Host retry and backoff loops must not hold native ownership while sleeping or block pending steering during a retry delay. A host loop such as Tron's `SessionModelRetry` (2–30 s backoff) should race `NativeSteerChannelService::wait_for_pending()` against its sleep; when steering arrives, call `yield_attempt_to_soft_preempt()`, reset the backoff count, and return a yield-style `Indeterminate("native steer yielded to soft preemption")`. When steering takes over on an error, skip retry failure bookkeeping and reset the retry count so the next attempt does not sleep on stale backoff.

In `wait_for_soft_steering`, the built-in run queue always soft-preempts immediately, even while a native owner exists. Host-owned pending input is handled event-driven: when `attempt_native_owner` is true, the wait consumes lifecycle generation changes (confirm clears pending; yield, fallback, and guard drops release ownership) without a polling sleep; when the owner is false, pending host input soft-preempts immediately. On a model error result from a steerable attempt, `ModelInvoker` recognizes the soft-steer takeover when a native channel exists, `!attempt_native_owner()` holds, and pending input is present; already-accepted inputs take priority regardless of ownership. Because the Framework attempt guard is released before response validation and error handling, this covers any error returned after the provider attempt settles (including WS `Model`/`ContextOverflow`, validation failure, or model timeout) that did not explicitly yield or reject, provided a host channel exists and pending steering remains. Either condition settles the attempt as soft `Steered` without retrying the stale request; cancellation still wins, `SteerRejected` reaches this path through permanent fallback, and `SteerYielded` through attempt-only yield. With no accepted inputs and no pending steering, ordinary model-error handling and retry/authentication recovery are unchanged.

Acceptance is two-phase and input recording is reliable. The model layer previews pending inputs (`NativeSteerChannel::peek_inputs`), sends `response.steer`, and calls `confirm_accepted(count)` only after upstream emits `response.steer.accepted`. For each attempt, the Framework wraps the host channel in `RecordingNativeSteerChannel`; only a successful `confirm_accepted` return value is recorded, and confirming notifies lifecycle waiters. Accepted inputs travel only through this recording wrapper, not through stream events. `NativeSteerChannel::has_confirmed_inputs` reports whether this attempt has confirmed inputs (the recording wrapper overrides it), so host model wrappers that perform inner silent recovery can skip those retries. Rejected, unconfirmed, or dropped steers are never confirmed and remain pending for generic soft steering. An accepted steer ends the current segment with `response.incomplete` (`reason: "steered"`), closes streamed message items with `message_abort("steered")` and any reasoning-only legacy carrier with `legacy_abort("steered")`, rotates message identities, and continues the successor response in a fresh output-index range.

One model attempt commits accepted user messages in the order "aborted old segment, accepted user messages, successor response"; old segments are `HistoryStatus::Interrupted` and stay out of model context, while accepted user messages enter it. The failed/interrupted commit hides only messages owned by that step (`step_id == Some(step.id)`); confirmed native-steer USER messages have no step id and keep `in_model_context = true`, so later model context retains them even when they were committed alongside a failed, interrupted, or steered attempt. `ModelInvokeOutcome::NativeSteered(response, inputs)` tells the engine the successor already answered the steer: it emits `Steered` and treats the response as completed without another model call. If a soft preemption, an attempt-stream failure (`stream_error`), or a provider error occurs after inputs were accepted, the attempt commits accepted inputs and any aborted legacy/partial records exactly once, explicitly closes the attempt so `StepFinished` precedes the `Steered` events, emits `AgentEvent::Steered` for each accepted input, and returns `ModelInvokeOutcome::Steered` without retrying the stale request. On `stream_error` with non-empty accepted inputs, after the history commit and before dropping the stream, the attempt emits `framework.message.aborted` with `reason: "steered"` for the still-open legacy carrier and any not-ended/not-aborted items; the drop then emits `MessageAborted`/`StepFinished`. `commit_steered` keeps the same ordering, and no steer abort hint is emitted when accepted inputs are empty. Unaccepted pending input stays with the channel for the next soft-preempted model step.

Host integration notes:

- Host model wrappers with inner silent retries (for example output-limit or media-strip recovery) should check `has_confirmed_inputs()` and skip those retries once a native steer is confirmed, letting the Framework settle the accepted or pending steering; clear residual host model-error state when accepted or pending steering takes over.
- Host-owned provider continuation/checkpoint state that cannot include the Framework-inserted accepted USER messages must safely skip that turn's checkpoint even on a successful native-steered response (omit `model_context` and reset turn state, as Tron does) instead of publishing a digest or `previous_response_id` that will mismatch; the next turn restores an earlier valid checkpoint or replays from scratch.
- Tool-call output events without an explicit parent attach to the current legacy message id, so after a legacy abort they follow the rotated successor id. ReAct syncs requested skills from accepted inputs before continuing. See [Runtime and Interaction](runtime.md#4-steering-and-cancellation) for loop and event behavior.

Abort reasons are truthful: `"steered"` is used only for `SteerRejected`, `SteerYielded`, a `response.incomplete` with `reason: "steered"`, or a framework steer commit. Handshake failure, ordinary socket drops, protocol errors, non-steered incomplete/model errors, and segment switches use `"stream_dropped"`. Reasoning-only streams have no message item, so the model layer emits `ModelStreamEvent::legacy_abort(reason)` (`MessageAbort` with `output_index = None`), which `wire` routes to `ChatStream::legacy_message_abort(reason)`. The attempt stream retires the old legacy message id, records the old reasoning to be committed with `HistoryStatus::Interrupted` and kept out of model context, then rotates to a fresh id for the successor; a repeated or stray abort is a no-op. Output order is `framework.message.aborted` for the old id with the real reason, then `MessageAborted`, then the successor's `MessageStarted`; AG-UI closes the old reasoning/text card at that steering boundary.

Fallback matrix. Only the explicit permanent paths set `ws_disabled` via `fallback_to_soft_preempt` and block future WebSocket attempts; `SteerYielded` calls `yield_attempt_to_soft_preempt` and leaves WebSocket available for the next attempt. No path confirms unaccepted input.

| WebSocket outcome | Lifecycle effect | Client result | Framework behavior |
| --- | --- | --- | --- |
| Explicit `proxy_url`/`accept_invalid_certs`, or an environment or system proxy (system proxy when the dependency feature is enabled) intercepts the target under the shared reqwest/hyper-util matcher; transport returns `None` | Permanent `ws_disabled` via `fallback_to_soft_preempt` | No WebSocket attempt; ordinary HTTP SSE immediately (no 5-second handshake wait) | Pending input stays pending for soft preemption; later turns use HTTP SSE. |
| Handshake failure, or `StreamDropped` / `Protocol` with no output delivered | Permanent `ws_disabled` via `fallback_to_soft_preempt` | Transparent HTTP SSE replay once, in a fresh output-index range; nothing to abort | The SSE result completes the attempt; later turns skip WebSocket. Pending steering stays pending for soft preemption. |
| `SteerRejected` (`response.steer.failed` or local `confirm_accepted` error) | Permanent `ws_disabled` via `fallback_to_soft_preempt` | Open segment aborts with `"steered"`; no SSE replay; `ModelError::Indeterminate("native steer rejected before acceptance")` | Accepted inputs take priority; otherwise `!attempt_native_owner()` with pending input converts to soft `Steered`; if neither holds, normal error handling applies. No stale request is retried. |
| `SteerYielded` (unconfirmed in-flight steer at completion, steer send/connection failure while steering, non-steer upstream error while a steer is in flight, `peek_inputs` error) | Attempt-only `yield_attempt_to_soft_preempt`; `ws_disabled` remains false; the next attempt may still use WebSocket | Open segment aborts with `"steered"`; no SSE replay; `ModelError::Indeterminate("native steer yielded to soft preemption")` | `!attempt_native_owner()` with pending input (or any accepted inputs) converts to soft `Steered`; pending input goes to the next soft step; no stale request is retried. |
| `StreamDropped` / `Protocol` after output was delivered | Permanent `ws_disabled` via `fallback_to_soft_preempt` | Open segment aborts with `"stream_dropped"`; no SSE replay; `ModelError::Indeterminate("responses websocket stream ended after streamed output")` | Accepted inputs, if any, settle as soft `Steered`; otherwise normal model-error handling applies. |
| Definite upstream model error (`ResponsesWsError::Model`) | No permanent change; Framework attempt guard released before error handling | Open segment aborts with `"stream_dropped"`; no SSE replay; upstream error returned | Accepted inputs take priority; otherwise `!attempt_native_owner()` with pending input converts to soft `Steered`; otherwise normal Framework model-error handling/retry applies. |
| Request or steering payload exceeds the byte limit (`ContextOverflow`) | No permanent change; Framework attempt guard released before error handling | No SSE replay; returned as `ModelError::ContextOverflow`; an in-flight segment aborts with `"stream_dropped"` | Accepted inputs or pending host steering with no native owner settle as soft `Steered`; otherwise existing context-overflow recovery (only before output was emitted) applies. |
| Not eligible: `steer` is `None`, non-Responses/genai protocol, manual compaction, no channel, or already `ws_disabled`; or non-streaming (`ProtocolChatModel` with `streaming = false` yields; a host sink-less adapter should yield before the HTTP request) | Non-streaming yields attempt ownership only; no permanent change | No WebSocket attempt; ordinary HTTP SSE | Pending input is not consumed; the normal soft-steering path handles it. |

Fallback and transport boundaries:

- Transparent SSE replay happens only for dial/handshake/drop/protocol failures before any output was delivered, and only once; it resends the model request, so the provider may charge or observe both attempts even though the Framework treats the step as one logical call. Keep the switch off where duplicate attempts or added latency are unacceptable. A rejected steer, a yielded steer, or a failure after output is never replayed over SSE.
- The target uses the transport's `base_url` (`http://` becomes `ws://`, `https://` becomes `wss://`), `api_key` as a bearer token, configured headers, and `api_path` (default `responses`). `ResponsesWebSocketTarget.connect_timeout` drives the WebSocket handshake deadline and defaults to 5 seconds when absent; `ModelHttpClient::from_options` fills it from `ModelHttpClientOptions.connect_timeout`. Dialing uses `tokio-tungstenite` with rustls and webpki-roots; it does **not** inherit the reqwest proxy, custom CA/trust roots, or redirect policy. Explicit proxy/invalid-certificate settings from `from_options`, or an environment or system proxy (system proxy when the dependency feature is enabled) intercepting the target URL, make `responses_websocket_target` return `None`; the call then takes HTTP SSE immediately without a WebSocket attempt or 5-second handshake wait. Target evaluation uses the same reqwest/hyper-util matcher snapshot as HTTP (mapping `ws`/`wss` to `http`/`https`), which handles `NO_PROXY`/`no_proxy`, CGI suppression, and invalid proxy entries; only intercept presence is reported, and proxy URLs or credentials are not exposed, copied, or logged. `from_builder` cannot inspect explicit builder proxy/TLS policy, so it assumes no explicit proxy, valid certificates, and the 5-second default while still applying environment or system proxy detection. A host configuring an explicit proxy, custom trust roots, or invalid-certificate acceptance must build the client with `from_options`. One message or stream is capped at 16 MiB, with frames at 1 MiB.
- `ResponsesWebSocketPool` caches idle connections by run scope, base URL, model name, API path, and a credential fingerprint. `new` / `with_idle_timeout` configure expiry (default 300 seconds; up to 4 idle connections cached per key); `close`, `close_scope`, and `idle_len` manage and inspect the pool. `scope = None` opens a private connection that closes after the call. Only a completed response (including a native-steered successor) returns a connection to the pool; failed or dropped connections are evicted. A socket reused from the idle pool that fails with `StreamDropped` or `Protocol` before any output and with no steer activity is evicted and a fresh WebSocket is dialed once before the normal fallback matrix applies; any delivered output or steer involvement suppresses that fresh-socket retry (the failure still follows the matrix). Run-scoped pooling is host-owned: insert `ResponsesWebSocketPoolService(ResponsesWebSocketPool::new())` and `ResponsesWebSocketScope(run_scope)`, and release or drop those extensions when the run ends.
- Provider support varies and is not verified by the Framework. A rejected steer disables WebSocket for the run and hands pending input to soft preemption; a yielded steer releases only the current attempt and leaves WebSocket available to later attempts. Do not assume transparent SSE fallback after a rejection or yield. WebSocket pool diagnostics are limited to `idle_len()`; no WebSocket-specific metrics or traces are wired, so hosts should not assume telemetry coverage and should rely on their own logging plus the returned model errors.
- Native steering adds `previous_response_id` only to the in-flight `response.steer` (the active response id). It does not create cross-turn continuation; cross-turn `previous_response_id` / `response_input_items` remain host/product-supplied as before, with the same conservative policy. The WebSocket idle pool, rustls/webpki-roots TLS behavior, and pool limits described above are also unchanged.

Repository policy: the Framework does not add or keep test code (unit, integration, benchmark, or test-only helpers); changes are verified with `cargo check --workspace --all-targets`, `make lint`, and runtime smoke checks rather than test suites. Live provider support, proxy/custom trust roots, and cross-turn continuation still require deployment verification.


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
