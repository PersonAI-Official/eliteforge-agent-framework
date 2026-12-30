//! Native OpenAI Responses WebSocket transport with two-phase `response.steer`.
//!
//! One connection carries a streamed `response.create`. While a response is
//! active, pending host steering is *previewed* (`NativeSteerChannel::peek_inputs`),
//! encoded as Responses input items and sent as `response.steer`. Inputs are
//! confirmed locally only after the upstream emits `response.steer.accepted`.
//! A rejected, unconfirmed or dropped steer is never confirmed; the connection
//! is evicted, native steering is permanently disabled for the run through the
//! shared lifecycle, and the caller returns a recognizable error so generic
//! soft steering can take over. Confirmed inputs are recorded by the
//! framework's native channel wrapper; this layer never emits control events.
//!
//! A steered response ends with `response.incomplete` (`reason: "steered"`).
//! Its streamed message items are closed with `message_abort("steered")`, its
//! legacy reasoning carrier (when open) with `legacy_abort("steered")`, and a
//! successor response continues in a fresh output-index range, so message
//! identities never collide and the old segment never enters model context.
//! Only steer rejection and a steered incomplete use the `"steered"` reason;
//! ordinary drops and protocol errors close segments as `"stream_dropped"`.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eliteforge_agent_core as fw;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};

use crate::protocol::{
    parse_responses_response, parse_responses_stream_event, responses_event_type,
    responses_event_usage, responses_incomplete_reason, responses_response_id,
    responses_steer_input_items, responses_websocket_create_event, shift_response_output_indices,
};
use crate::{
    AgentModelConfig, ModelRequest, ModelResponse, ModelStreamEvent, ModelStreamEventKind,
    ModelTokenUsage, ResponsesWebSocketTarget, validate_request_headers,
};

/// Maximum accepted serialized bytes for one WS message / the whole stream.
pub const MAX_RESPONSES_WS_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_RESPONSES_WS_FRAME_BYTES: usize = 1024 * 1024;
const RESPONSES_WS_DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const RESPONSES_WS_DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const RESPONSES_WS_MAX_IDLE_PER_KEY: usize = 4;
const RESPONSES_WS_STEER_RETRY_BACKOFF: Duration = Duration::from_millis(50);

type ResponsesWsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;
type StreamSink = Arc<dyn Fn(ModelStreamEvent) + Send + Sync>;

/// Why a native WebSocket call fell back to HTTP SSE. None of these paths ever
/// confirms unaccepted steering input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponsesWsFallback {
    /// Dial/handshake failed: TLS, proxy, DNS, timeout or HTTP 400/404/426.
    HandshakeFailed,
    /// Upstream explicitly rejected native steering (`response.steer.failed`)
    /// or local confirmation failed. Native WS is disabled for the run.
    SteerRejected,
    /// This attempt yielded to generic soft preemption (for example an
    /// unconfirmed in-flight steer at completion, a send/connection failure
    /// while steering, or a non-steer upstream error). Ownership of the
    /// current attempt is released without disabling WS for later attempts.
    SteerYielded,
    /// The socket closed or failed before a completing response.
    StreamDropped,
    /// Malformed frame, request encoding or unexpected stream shape.
    Protocol,
}

/// Failure of one native Responses WebSocket session.
#[derive(Debug, Clone)]
pub enum ResponsesWsError {
    /// Replay through HTTP SSE. `delivered_output` reports whether anything
    /// was already pushed to the sink (the session has already emitted
    /// `message_abort` for any open segment). `next_output_index` is the first
    /// output index the SSE replay must use to avoid message-identity clashes.
    Fallback {
        kind: ResponsesWsFallback,
        delivered_output: bool,
        next_output_index: usize,
    },
    /// Definite upstream model failure; never replayed as SSE.
    Model(fw::ModelError),
    /// Request or steering payload exceeds the configured byte limit.
    ContextOverflow(String),
}

impl std::fmt::Display for ResponsesWsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fallback { kind, .. } => {
                write!(formatter, "responses websocket fallback: {kind:?}")
            }
            Self::Model(error) => write!(formatter, "{error}"),
            Self::ContextOverflow(message) => write!(formatter, "{message}"),
        }
    }
}
impl std::error::Error for ResponsesWsError {}

/// Run-scoped key that lets several model calls in one run share one Responses
/// WebSocket. Backends may place this in `fw::Extensions` (it reaches
/// `ChatRequest::extensions` and therefore `ProtocolChatModel`) or pass the
/// same string through [`ResponsesSteerOptions::scope`] on the direct client.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ResponsesWebSocketScope(pub String);
impl ResponsesWebSocketScope {
    pub fn new(scope: impl Into<String>) -> Self {
        Self(scope.into())
    }
}
impl From<String> for ResponsesWebSocketScope {
    fn from(scope: String) -> Self {
        Self(scope)
    }
}
impl From<&str> for ResponsesWebSocketScope {
    fn from(scope: &str) -> Self {
        Self(scope.to_owned())
    }
}

/// Pool handle that can be inserted into `fw::Extensions`.
#[derive(Clone)]
pub struct ResponsesWebSocketPoolService(pub ResponsesWebSocketPool);

/// Options for one native Responses WebSocket call.
#[derive(Clone)]
pub struct ResponsesSteerOptions {
    /// Two-phase steering bridge. `confirm_accepted` is called only after the
    /// upstream emits `response.steer.accepted`.
    pub channel: Arc<dyn fw::NativeSteerChannel>,
    /// Shared connection pool. `ResponsesWebSocketPool::default()` creates an
    /// isolated pool owned by this call when no run-scoped pool is supplied.
    pub pool: ResponsesWebSocketPool,
    /// Run-scoped pooling key. `None` keeps the connection private to this call
    /// and closes it when the call ends.
    pub scope: Option<String>,
}
impl ResponsesSteerOptions {
    pub fn new(
        channel: Arc<dyn fw::NativeSteerChannel>,
        pool: ResponsesWebSocketPool,
        scope: Option<String>,
    ) -> Self {
        Self {
            channel,
            pool,
            scope,
        }
    }
    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        self.scope = Some(scope.into());
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PoolKey {
    scope: String,
    base_url: String,
    model_name: String,
    api_path: String,
    /// Hash of credentials/headers only; raw secrets never enter the key.
    credential_fingerprint: String,
}
impl PoolKey {
    fn new(scope: &str, config: &AgentModelConfig, target: &ResponsesWebSocketTarget) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(target.api_key.as_bytes());
        hasher.update([0]);
        for (name, value) in &target.headers {
            hasher.update(name.as_bytes());
            hasher.update([b':']);
            hasher.update(value.as_bytes());
            hasher.update([0]);
        }
        Self {
            scope: scope.to_owned(),
            base_url: target.base_url.trim_end_matches('/').to_owned(),
            model_name: config.model_name.clone(),
            api_path: config
                .api_path
                .as_deref()
                .map(|path| path.trim().trim_matches('/').to_owned())
                .filter(|path| !path.is_empty())
                .unwrap_or_else(|| "responses".into()),
            credential_fingerprint: hex::encode(hasher.finalize()),
        }
    }
}

struct IdleConnection {
    stream: ResponsesWsStream,
    last_used: Instant,
}

struct PoolInner {
    idle: Mutex<HashMap<PoolKey, Vec<IdleConnection>>>,
    idle_timeout: Duration,
}

/// Pool of idle native Responses WebSocket connections keyed by run scope,
/// base URL, model name, API path and credential fingerprint.
///
/// A connection is checked out for exactly one model call and returned only
/// after `response.completed`. Failed, steered-away or dropped connections are
/// evicted (never returned). `close`/`close_scope` release run resources; a
/// dropped pool drops its idle sockets.
#[derive(Clone)]
pub struct ResponsesWebSocketPool {
    inner: Arc<PoolInner>,
}
impl Default for ResponsesWebSocketPool {
    fn default() -> Self {
        Self::new()
    }
}
impl ResponsesWebSocketPool {
    pub fn new() -> Self {
        Self::with_idle_timeout(RESPONSES_WS_DEFAULT_IDLE_TIMEOUT)
    }
    /// Create a standalone pool with a custom idle expiry.
    pub fn with_idle_timeout(idle_timeout: Duration) -> Self {
        Self {
            inner: Arc::new(PoolInner {
                idle: Mutex::new(HashMap::new()),
                idle_timeout,
            }),
        }
    }
    /// Close and drain every cached connection.
    pub async fn close(&self) {
        let connections = {
            let mut idle = self.inner.idle.lock().unwrap_or_else(|e| e.into_inner());
            idle.drain()
                .flat_map(|(_, entries)| entries.into_iter())
                .map(|entry| entry.stream)
                .collect::<Vec<_>>()
        };
        for mut stream in connections {
            let _ = tokio::time::timeout(Duration::from_secs(2), stream.close(None)).await;
        }
    }
    /// Close and drain every cached connection belonging to one run scope.
    pub async fn close_scope(&self, scope: &str) {
        let connections = {
            let mut idle = self.inner.idle.lock().unwrap_or_else(|e| e.into_inner());
            let keys = idle
                .keys()
                .filter(|key| key.scope == scope)
                .cloned()
                .collect::<Vec<_>>();
            keys.into_iter()
                .filter_map(|key| idle.remove(&key))
                .flat_map(|entries| entries.into_iter())
                .map(|entry| entry.stream)
                .collect::<Vec<_>>()
        };
        for mut stream in connections {
            let _ = tokio::time::timeout(Duration::from_secs(2), stream.close(None)).await;
        }
    }
    /// Number of idle connections currently cached (diagnostics only).
    pub fn idle_len(&self) -> usize {
        self.inner
            .idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(Vec::len)
            .sum()
    }
    /// Acquire a session for one call. `scope = None` bypasses the pool and
    /// returns a private connection that is closed when the call ends.
    pub async fn acquire(
        &self,
        scope: Option<&str>,
        config: &AgentModelConfig,
        target: &ResponsesWebSocketTarget,
    ) -> Result<ResponsesWebSocketSession, ResponsesWsError> {
        let key = scope.map(|scope| PoolKey::new(scope, config, target));
        if let Some(key) = &key
            && let Some(stream) = self.take_idle(key)
        {
            return Ok(ResponsesWebSocketSession {
                stream: Some(stream),
                target: target.clone(),
                return_slot: Some((self.clone(), key.clone())),
                reused: true,
            });
        }
        let stream = dial(config, target).await?;
        Ok(ResponsesWebSocketSession {
            stream: Some(stream),
            target: target.clone(),
            return_slot: key.map(|key| (self.clone(), key)),
            reused: false,
        })
    }
    fn take_idle(&self, key: &PoolKey) -> Option<ResponsesWsStream> {
        let mut idle = self.inner.idle.lock().unwrap_or_else(|e| e.into_inner());
        let (found, expired) = {
            let entries = idle.get_mut(key)?;
            let mut found = None;
            while let Some(entry) = entries.pop() {
                if entry.last_used.elapsed() <= self.inner.idle_timeout {
                    found = Some(entry.stream);
                    break;
                }
            }
            (found, entries.is_empty())
        };
        if expired {
            idle.remove(key);
        }
        found
    }
    fn release(&self, key: PoolKey, stream: ResponsesWsStream) {
        let mut idle = self.inner.idle.lock().unwrap_or_else(|e| e.into_inner());
        let entries = idle.entry(key).or_default();
        if entries.len() >= RESPONSES_WS_MAX_IDLE_PER_KEY {
            return;
        }
        entries.push(IdleConnection {
            stream,
            last_used: Instant::now(),
        });
    }
}

/// One native Responses WebSocket session (a pooled or private connection).
pub struct ResponsesWebSocketSession {
    stream: Option<ResponsesWsStream>,
    target: ResponsesWebSocketTarget,
    return_slot: Option<(ResponsesWebSocketPool, PoolKey)>,
    /// True when the socket came from the idle pool and may be half-open.
    reused: bool,
}
impl ResponsesWebSocketSession {
    /// Dial a fresh private connection (not registered in a pool).
    pub async fn connect(
        config: &AgentModelConfig,
        target: &ResponsesWebSocketTarget,
    ) -> Result<Self, ResponsesWsError> {
        let stream = dial(config, target).await?;
        Ok(Self {
            stream: Some(stream),
            target: target.clone(),
            return_slot: None,
            reused: false,
        })
    }

    /// Run one streamed response. Consumes the session: a completed response
    /// returns a healthy connection to its pool; any other exit drops the
    /// socket, which evicts the connection without confirming unaccepted input.
    pub async fn execute(
        mut self,
        config: &AgentModelConfig,
        request: &ModelRequest,
        sink: &StreamSink,
        channel: Option<Arc<dyn fw::NativeSteerChannel>>,
    ) -> Result<ModelResponse, ResponsesWsError> {
        let create_event = responses_websocket_create_event(config, request);
        let create_text = serde_json::to_string(&create_event).map_err(|_| {
            ResponsesWsError::Model(fw::ModelError::Fatal("invalid model request".into()))
        })?;
        if create_text.len() > self.target.max_request_bytes {
            return Err(ResponsesWsError::ContextOverflow(format!(
                "model request exceeds byte limit ({} > {} bytes)",
                create_text.len(),
                self.target.max_request_bytes
            )));
        }
        let mut state = WsState::new(self.target.max_request_bytes);
        let result = self
            .run_attempt(&create_text, sink, channel.clone(), &mut state)
            .await;
        let retry = self.reused
            && !state.steer_involved
            && matches!(
                &result,
                Err(ResponsesWsError::Fallback {
                    kind: ResponsesWsFallback::StreamDropped | ResponsesWsFallback::Protocol,
                    delivered_output: false,
                    ..
                })
            );
        if retry {
            // A pooled socket may have been closed by the peer while idle.
            // The half-open connection was evicted when its halves were dropped
            // by the failed attempt; dial once and retry before falling back.
            let stream = dial(config, &self.target).await?;
            self.stream = Some(stream);
            self.reused = false;
            let mut state = WsState::new(self.target.max_request_bytes);
            let result = self
                .run_attempt(&create_text, sink, channel, &mut state)
                .await;
            return match result {
                Ok(response) => {
                    self.release_to_pool();
                    Ok(response)
                }
                Err(error) => Err(error),
            };
        }
        match result {
            Ok(response) => {
                self.release_to_pool();
                Ok(response)
            }
            Err(error) => Err(error),
        }
    }

    async fn run_attempt(
        &mut self,
        create_text: &str,
        sink: &StreamSink,
        channel: Option<Arc<dyn fw::NativeSteerChannel>>,
        state: &mut WsState,
    ) -> Result<ModelResponse, ResponsesWsError> {
        let Some(stream) = self.stream.take() else {
            return Err(ResponsesWsError::Fallback {
                kind: ResponsesWsFallback::StreamDropped,
                delivered_output: false,
                next_output_index: 0,
            });
        };
        let (mut writer, mut reader) = stream.split();
        if writer
            .send(Message::text(create_text.to_owned()))
            .await
            .is_err()
        {
            return Err(state.fallback(ResponsesWsFallback::StreamDropped, sink));
        }
        let result = run_loop(state, channel.as_deref(), sink, &mut writer, &mut reader).await;
        match result {
            Ok(response) => {
                if let Ok(stream) = reader.reunite(writer) {
                    self.stream = Some(stream);
                }
                Ok(response)
            }
            Err(error) => Err(error),
        }
    }

    fn release_to_pool(&mut self) {
        if let Some((pool, key)) = self.return_slot.take()
            && let Some(stream) = self.stream.take()
        {
            pool.release(key, stream);
        }
    }
}

fn websocket_url(config: &AgentModelConfig, target: &ResponsesWebSocketTarget) -> Option<String> {
    let base = target.base_url.trim();
    if base.is_empty() {
        return None;
    }
    let base = base.trim_end_matches('/');
    let origin = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if base.starts_with("wss://") || base.starts_with("ws://") {
        base.to_owned()
    } else {
        return None;
    };
    let path = config
        .api_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .unwrap_or("responses")
        .trim_start_matches('/');
    if path.is_empty() {
        return None;
    }
    Some(format!("{origin}/{path}"))
}

async fn dial(
    config: &AgentModelConfig,
    target: &ResponsesWebSocketTarget,
) -> Result<ResponsesWsStream, ResponsesWsError> {
    let handshake_failed = || ResponsesWsError::Fallback {
        kind: ResponsesWsFallback::HandshakeFailed,
        delivered_output: false,
        next_output_index: 0,
    };
    validate_request_headers(&target.headers).map_err(|_| handshake_failed())?;
    let url = websocket_url(config, target).ok_or_else(handshake_failed)?;
    let mut request = url.into_client_request().map_err(|_| handshake_failed())?;
    if !target.api_key.is_empty() {
        let mut value = HeaderValue::from_str(&format!("Bearer {}", target.api_key))
            .map_err(|_| handshake_failed())?;
        value.set_sensitive(true);
        request.headers_mut().insert("authorization", value);
    }
    for (name, value) in &target.headers {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| handshake_failed())?;
        let mut value = HeaderValue::from_str(value).map_err(|_| handshake_failed())?;
        value.set_sensitive(true);
        request.headers_mut().insert(name, value);
    }
    let ws_config = WebSocketConfig::default()
        .max_message_size(Some(MAX_RESPONSES_WS_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_RESPONSES_WS_FRAME_BYTES));
    let handshake_timeout = target
        .connect_timeout
        .unwrap_or(RESPONSES_WS_DEFAULT_HANDSHAKE_TIMEOUT);
    match tokio::time::timeout(
        handshake_timeout,
        connect_async_with_config(request, Some(ws_config), true),
    )
    .await
    {
        Ok(Ok((stream, _response))) => Ok(stream),
        _ => Err(handshake_failed()),
    }
}

#[derive(Default)]
struct SegmentState {
    base: usize,
    max_provider_index: Option<usize>,
    message_indices: BTreeSet<usize>,
    saw_output: bool,
    /// Non-empty Reasoning/ReasoningSummary was emitted in this segment, so the
    /// legacy carrier is open and must be aborted with the segment.
    saw_reasoning: bool,
}
impl SegmentState {
    fn new(base: usize) -> Self {
        Self {
            base,
            ..Default::default()
        }
    }
    fn observe_index(&mut self, index: usize) {
        self.max_provider_index = Some(
            self.max_provider_index
                .map_or(index, |current| current.max(index)),
        );
    }
    /// First index for a following segment so it never reuses an aborted item.
    fn next_base(&self) -> usize {
        if self.saw_output {
            self.base
                .saturating_add(self.max_provider_index.unwrap_or(0))
                .saturating_add(1)
        } else {
            self.base
        }
    }
}

enum EventFlow {
    Continue,
    Completed(Box<ModelResponse>),
}

struct WsState {
    max_request_bytes: usize,
    total_bytes: usize,
    event_count: usize,
    active_response_id: Option<String>,
    segment: SegmentState,
    next_segment_base: usize,
    in_flight_steer: Option<usize>,
    /// Any steer was sent (or attempted) during this session; a half-open
    /// pooled connection must not be retried once steering was involved.
    steer_involved: bool,
    /// An accepted steer awaits its `response.incomplete`/successor boundary.
    /// Further steering must not reuse the response id that is already ending.
    awaiting_steer_boundary: bool,
    steered_segment: bool,
    emitted: bool,
    usage: Option<ModelTokenUsage>,
    steer_backoff_until: Option<tokio::time::Instant>,
}
impl WsState {
    fn new(max_request_bytes: usize) -> Self {
        Self {
            max_request_bytes,
            total_bytes: 0,
            event_count: 0,
            active_response_id: None,
            segment: SegmentState::new(0),
            next_segment_base: 0,
            in_flight_steer: None,
            steer_involved: false,
            awaiting_steer_boundary: false,
            steered_segment: false,
            emitted: false,
            usage: None,
            steer_backoff_until: None,
        }
    }

    fn emit(&mut self, sink: &StreamSink, event: ModelStreamEvent) {
        self.emitted = true;
        sink(event);
    }

    /// Close the current segment's streamed message items (and its open legacy
    /// reasoning carrier) with the real abort reason, then move following
    /// output to a fresh output-index range. A successor (or an SSE replay)
    /// never reuses an aborted item's index.
    fn abort_current_segment(&mut self, sink: &StreamSink, reason: &str) {
        let indices = std::mem::take(&mut self.segment.message_indices);
        for index in indices {
            self.emit(sink, ModelStreamEvent::message_abort(index, reason));
        }
        // Reasoning-only segments never open a message item; close their
        // legacy carrier so the old thinking card cannot stay open or bleed
        // into the next segment.
        if self.segment.saw_reasoning {
            self.emit(sink, ModelStreamEvent::legacy_abort(reason));
        }
        let next_base = self.segment.next_base();
        self.next_segment_base = next_base;
        self.segment = SegmentState::new(next_base);
        self.active_response_id = None;
        self.steered_segment = true;
    }

    fn fallback(&mut self, kind: ResponsesWsFallback, sink: &StreamSink) -> ResponsesWsError {
        let reason = match kind {
            ResponsesWsFallback::SteerRejected | ResponsesWsFallback::SteerYielded => "steered",
            ResponsesWsFallback::HandshakeFailed
            | ResponsesWsFallback::StreamDropped
            | ResponsesWsFallback::Protocol => "stream_dropped",
        };
        self.abort_current_segment(sink, reason);
        ResponsesWsError::Fallback {
            kind,
            delivered_output: self.emitted,
            next_output_index: self.next_segment_base,
        }
    }

    fn merge_usage(&mut self, usage: ModelTokenUsage) {
        self.usage = Some(match self.usage.take() {
            Some(previous) => previous.merge(usage),
            None => usage,
        });
    }

    async fn handle_event(
        &mut self,
        event: &Value,
        sink: &StreamSink,
        channel: Option<&dyn fw::NativeSteerChannel>,
    ) -> Result<EventFlow, ResponsesWsError> {
        let first_event = self.event_count == 0;
        self.event_count = self.event_count.saturating_add(1);
        let event_type = responses_event_type(event).unwrap_or_default();
        match event_type {
            "response.steer.accepted" => {
                if let Some(count) = self.in_flight_steer.take() {
                    let Some(channel) = channel else {
                        return Err(self.fallback(ResponsesWsFallback::Protocol, sink));
                    };
                    match channel.confirm_accepted(count).await {
                        Ok(_) => {
                            // Confirmed inputs are recorded by the framework's
                            // NativeSteerChannel wrapper; never emit a control
                            // event to the host sink.
                        }
                        Err(_) => {
                            // The upstream accepted, but local confirmation
                            // failed; native WS is now permanently rejected for
                            // the run.
                            return Err(self.fallback(ResponsesWsFallback::SteerRejected, sink));
                        }
                    }
                    self.awaiting_steer_boundary = true;
                }
                return Ok(EventFlow::Continue);
            }
            "response.steer.failed" => {
                // Never confirm. The inputs remain pending for soft steering.
                self.in_flight_steer = None;
                return Err(self.fallback(ResponsesWsFallback::SteerRejected, sink));
            }
            "response.created" => {
                let id = responses_response_id(event).map(str::to_owned);
                self.awaiting_steer_boundary = false;
                if self.steered_segment {
                    // Segment state was already advanced when the old one was
                    // aborted; this response.created is its successor.
                    self.steered_segment = false;
                } else if let (Some(id), Some(previous)) = (&id, &self.active_response_id)
                    && id != previous
                {
                    // A new response id without a steered incomplete boundary:
                    // close the old segment so its ids cannot collide.
                    self.abort_current_segment(sink, "stream_dropped");
                    self.steered_segment = false;
                }
                self.active_response_id = id;
                return Ok(EventFlow::Continue);
            }
            "response.incomplete" => {
                if responses_incomplete_reason(event) == Some("steered") {
                    self.awaiting_steer_boundary = false;
                    if let Some(usage) = responses_event_usage(event) {
                        self.merge_usage(usage);
                    }
                    // The old message items are aborted (never ended) and the
                    // successor will stream into a fresh index range. A still
                    // unconfirmed in-flight steer is intentionally left as-is:
                    // it is resolved only by an accepted event or fails at the
                    // next completion/disconnect.
                    self.abort_current_segment(sink, "steered");
                    return Ok(EventFlow::Continue);
                }
                let error =
                    crate::client::stream_failure(event, first_event).unwrap_or_else(|| {
                        fw::ModelError::Indeterminate("model stream incomplete".into())
                    });
                self.abort_current_segment(sink, "stream_dropped");
                return Err(ResponsesWsError::Model(error));
            }
            "response.completed" => {
                if self.in_flight_steer.is_some() {
                    // Steer was sent but never accepted/confirmed: zero-loss.
                    return Err(self.fallback(ResponsesWsFallback::SteerYielded, sink));
                }
                let body = event
                    .get("response")
                    .cloned()
                    .unwrap_or_else(|| event.clone());
                let Some(mut response) = parse_responses_response(&body) else {
                    return Err(self.fallback(ResponsesWsFallback::Protocol, sink));
                };
                // Only the completing successor segment is returned. Earlier
                // steered segments were aborted and stay out of model context.
                shift_response_output_indices(&mut response, self.segment.base);
                response.token_usage = match (response.token_usage, self.usage) {
                    (Some(final_usage), Some(previous)) => Some(previous.merge(final_usage)),
                    (Some(usage), None) | (None, Some(usage)) => Some(usage),
                    (None, None) => None,
                };
                if response.response_id.is_none() {
                    response.response_id = responses_response_id(event)
                        .map(str::to_owned)
                        .or_else(|| self.active_response_id.clone());
                }
                return Ok(EventFlow::Completed(Box::new(response)));
            }
            "error" | "response.failed" => {
                if self.in_flight_steer.is_some() {
                    return Err(self.fallback(ResponsesWsFallback::SteerYielded, sink));
                }
                let error =
                    crate::client::stream_failure(event, first_event).unwrap_or_else(|| {
                        fw::ModelError::Indeterminate(
                            "model stream failed before completion".into(),
                        )
                    });
                self.abort_current_segment(sink, "stream_dropped");
                return Err(ResponsesWsError::Model(error));
            }
            _ => {}
        }
        if event.get("error").is_some_and(|error| !error.is_null()) {
            if self.in_flight_steer.is_some() {
                return Err(self.fallback(ResponsesWsFallback::SteerYielded, sink));
            }
            let error = crate::client::stream_failure(event, first_event).unwrap_or_else(|| {
                fw::ModelError::Indeterminate("model stream failed before completion".into())
            });
            self.abort_current_segment(sink, "stream_dropped");
            return Err(ResponsesWsError::Model(error));
        }
        let Some(mut delta) = parse_responses_stream_event(event) else {
            return Ok(EventFlow::Continue);
        };
        let kind = delta.kind;
        let mapped = match delta.output_index {
            Some(index) => {
                self.segment.observe_index(index);
                Some(self.segment.base.saturating_add(index))
            }
            None if kind == ModelStreamEventKind::Text => {
                // Keep unindexed text inside this segment so a steered segment
                // has a stable message identity to abort.
                self.segment.observe_index(0);
                Some(self.segment.base)
            }
            None => None,
        };
        delta.output_index = mapped;
        if matches!(
            kind,
            ModelStreamEventKind::MessageEnd | ModelStreamEventKind::ToolBoundary
        ) {
            // Defer segment completion and tool boundaries to the terminal
            // response handling in ModelInvoker: a segment that gets steered
            // must be aborted (never finished first), and a boundary emitted by
            // an aborted segment must not delay successor message delivery.
            return Ok(EventFlow::Continue);
        }
        match kind {
            ModelStreamEventKind::MessageStart => {
                if let Some(index) = mapped {
                    self.segment.message_indices.insert(index);
                }
                self.segment.saw_output = true;
            }
            ModelStreamEventKind::Text => {
                if let Some(index) = mapped {
                    self.segment.message_indices.insert(index);
                }
                if !delta.delta.is_empty() {
                    self.segment.saw_output = true;
                }
            }
            ModelStreamEventKind::Reasoning | ModelStreamEventKind::ReasoningSummary => {
                if !delta.delta.is_empty() {
                    self.segment.saw_output = true;
                    self.segment.saw_reasoning = true;
                }
            }
            ModelStreamEventKind::ToolCallDelta
            | ModelStreamEventKind::ToolBoundary
            | ModelStreamEventKind::MessageEnd
            | ModelStreamEventKind::MessageAbort => {}
        }
        self.emit(sink, delta);
        Ok(EventFlow::Continue)
    }
}

async fn wait_for_steer(channel: Option<&dyn fw::NativeSteerChannel>) {
    match channel {
        Some(channel) => channel.wait_for_pending().await,
        None => std::future::pending::<()>().await,
    }
}

async fn run_loop(
    state: &mut WsState,
    channel: Option<&dyn fw::NativeSteerChannel>,
    sink: &StreamSink,
    writer: &mut SplitSink<ResponsesWsStream, Message>,
    reader: &mut SplitStream<ResponsesWsStream>,
) -> Result<ModelResponse, ResponsesWsError> {
    loop {
        let can_steer = channel.is_some()
            && state.active_response_id.is_some()
            && state.in_flight_steer.is_none()
            && !state.awaiting_steer_boundary
            && state.steer_backoff_until.is_none();
        let backoff = state.steer_backoff_until;
        tokio::select! {
            biased;
            _ = wait_for_steer(channel), if can_steer => {
                let Some(channel) = channel else { continue; };
                let inputs = match channel.peek_inputs().await {
                    Ok(inputs) => inputs,
                    Err(_) => return Err(state.fallback(ResponsesWsFallback::SteerYielded, sink)),
                };
                if inputs.is_empty() {
                    // A wake-up without pending input must not gate frame reads.
                    state.steer_backoff_until = Some(tokio::time::Instant::now() + RESPONSES_WS_STEER_RETRY_BACKOFF);
                    continue;
                }
                let items = match responses_steer_input_items(&inputs) {
                    Ok(items) => items,
                    Err(_) => return Err(state.fallback(ResponsesWsFallback::Protocol, sink)),
                };
                let Some(active) = state.active_response_id.clone() else { continue; };
                let payload = json!({
                    "type": "response.steer",
                    "previous_response_id": active,
                    "input": items,
                });
                let text = match serde_json::to_string(&payload) {
                    Ok(text) => text,
                    Err(_) => return Err(state.fallback(ResponsesWsFallback::Protocol, sink)),
                };
                if text.len() > state.max_request_bytes {
                    state.abort_current_segment(sink, "stream_dropped");
                    return Err(ResponsesWsError::ContextOverflow(format!(
                        "model steering request exceeds byte limit ({} > {} bytes)",
                        text.len(),
                        state.max_request_bytes
                    )));
                }
                state.steer_involved = true;
                if writer.send(Message::text(text)).await.is_err() {
                    // The steer never left the socket; never confirm it.
                    return Err(state.fallback(ResponsesWsFallback::SteerYielded, sink));
                }
                state.in_flight_steer = Some(inputs.len());
            }
            _ = async move {
                if let Some(deadline) = backoff {
                    tokio::time::sleep_until(deadline).await;
                }
            }, if backoff.is_some() => {
                state.steer_backoff_until = None;
            }
            message = reader.next() => {
                let Some(message) = message else {
                    let kind = if state.in_flight_steer.is_some() {
                        ResponsesWsFallback::SteerYielded
                    } else {
                        ResponsesWsFallback::StreamDropped
                    };
                    return Err(state.fallback(kind, sink));
                };
                match message {
                    Ok(Message::Text(text)) => {
                        if !state.accept_incoming(text.len()) {
                            return Err(state.fallback(ResponsesWsFallback::Protocol, sink));
                        }
                        let value: Value = match serde_json::from_str(text.as_str()) {
                            Ok(value) => value,
                            Err(_) => return Err(state.fallback(ResponsesWsFallback::Protocol, sink)),
                        };
                        if let EventFlow::Completed(response) = state.handle_event(&value, sink, channel).await? {
                            return Ok(*response);
                        }
                    }
                    Ok(Message::Binary(bytes)) => {
                        if !state.accept_incoming(bytes.len()) {
                            return Err(state.fallback(ResponsesWsFallback::Protocol, sink));
                        }
                        let value: Value = match serde_json::from_slice(&bytes) {
                            Ok(value) => value,
                            Err(_) => return Err(state.fallback(ResponsesWsFallback::Protocol, sink)),
                        };
                        if let EventFlow::Completed(response) = state.handle_event(&value, sink, channel).await? {
                            return Ok(*response);
                        }
                    }
                    Ok(Message::Ping(payload)) => {
                        let _ = writer.send(Message::Pong(payload)).await;
                    }
                    Ok(Message::Pong(_)) => {}
                    Ok(Message::Close(_)) => {
                        let kind = if state.in_flight_steer.is_some() {
                            ResponsesWsFallback::SteerYielded
                        } else {
                            ResponsesWsFallback::StreamDropped
                        };
                        return Err(state.fallback(kind, sink));
                    }
                    Ok(Message::Frame(_)) => {}
                    Err(_) => {
                        let kind = if state.in_flight_steer.is_some() {
                            ResponsesWsFallback::SteerYielded
                        } else {
                            ResponsesWsFallback::StreamDropped
                        };
                        return Err(state.fallback(kind, sink));
                    }
                }
            }
        }
    }
}

impl WsState {
    fn accept_incoming(&mut self, len: usize) -> bool {
        self.total_bytes = self.total_bytes.saturating_add(len);
        self.total_bytes <= MAX_RESPONSES_WS_MESSAGE_BYTES
    }
}
