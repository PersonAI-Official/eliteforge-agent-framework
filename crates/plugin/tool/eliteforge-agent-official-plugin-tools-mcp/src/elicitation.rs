//! Dual-mode MCP elicitation support.
//!
//! * In-flight (MCP `2025-06-18` / `2025-11-25`): the server sends an
//!   `elicitation/create` request while `tools/call` is still open. The client
//!   handler validates it, delegates to the host's [`McpElicitationHandler`],
//!   and returns the user's [`ElicitResult`] on the same connection.
//! * Stateless MRTR (MCP `2026-07-28`): the server answers `tools/call` with
//!   `input_required`. [`crate::McpClient`] turns that into a durable
//!   `InteractionRequest` whose presentation lets the host render the same
//!   form / URL cards, then resumes with `inputResponses` + `requestState`.
//!
//! Validation lives here, before anything reaches a model or a UI: form
//! schemas are restricted to flat primitive properties and may not ask for
//! credentials; URL elicitation must point at an HTTPS origin.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use rmcp::{
    ClientHandler,
    model::{
        ClientCapabilities, ClientConfig, ElicitRequestParams, ElicitResult, ElicitationAction,
        ElicitationCapability, ErrorData, FormElicitationCapability, Implementation, JsonObject,
        UrlElicitationCapability,
    },
    service::{RequestContext, RoleClient},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::{McpError, skills::MCP_SKILLS_EXTENSION_ID};

/// Marker stored in `InteractionRequest.presentation.kind` for MRTR prompts.
pub const MCP_ELICITATION_PRESENTATION_KIND: &str = "mcp_elicitation";

/// Connection-wide count of elicitation prompts currently waiting for a user.
///
/// A server-initiated `elicitation/create` is answered on the same connection
/// that carries the still-open `tools/call`. That call's ordinary request
/// timeout must not fire while the user is filling in the form, so
/// [`crate::McpClient`] pauses its request deadline whenever this count is
/// non-zero. It is shared by [`TronMcpClientHandler`] (in-flight protocol
/// mode) and the MRTR in-flight driver.
#[derive(Default)]
pub(crate) struct InFlightElicitations {
    pending: AtomicUsize,
    changed: tokio::sync::Notify,
}

impl InFlightElicitations {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Mark one prompt as pending and return a guard that clears it on every
    /// exit path (answer, timeout, cancellation, error, panic unwind).
    pub(crate) fn begin(self: &Arc<Self>) -> InFlightElicitationGuard {
        self.pending.fetch_add(1, Ordering::SeqCst);
        self.changed.notify_waiters();
        InFlightElicitationGuard {
            activity: Arc::clone(self),
        }
    }

    pub(crate) fn pending(&self) -> usize {
        self.pending.load(Ordering::SeqCst)
    }

    fn finish(&self) {
        let _ = self
            .pending
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |pending| {
                pending.checked_sub(1)
            });
        self.changed.notify_waiters();
    }

    /// Wait up to `timeout` of *active* request time.
    ///
    /// Time spent with at least one elicitation prompt pending for the user is
    /// excluded from the countdown: the deadline is paused while the user
    /// decides and resumes with the remaining allowance afterwards. The
    /// `Notify` registration happens before every `pending` re-check so a
    /// transition cannot slip between the check and the await.
    pub(crate) async fn wait_timeout(activity: Arc<Self>, timeout: Duration) {
        let mut remaining = timeout;
        loop {
            if activity.pending() > 0 {
                let changed = activity.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if activity.pending() == 0 {
                    continue;
                }
                changed.await;
                continue;
            }

            let started = tokio::time::Instant::now();
            let changed = activity.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if activity.pending() > 0 {
                remaining = remaining.saturating_sub(started.elapsed());
                continue;
            }
            tokio::select! {
                biased;
                _ = &mut changed => {
                    remaining = remaining.saturating_sub(started.elapsed());
                    // A transition to pending is handled at the top of the
                    // loop at the same instant, so no timeout is charged for
                    // the pause.
                }
                _ = tokio::time::sleep(remaining) => return,
            }
        }
    }
}

/// RAII guard for one pending elicitation.
pub(crate) struct InFlightElicitationGuard {
    activity: Arc<InFlightElicitations>,
}

impl Drop for InFlightElicitationGuard {
    fn drop(&mut self) {
        self.activity.finish();
    }
}

/// How a stateless `2026-07-28` `input_required` answer is collected.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpMrtrMode {
    /// Pause through `ToolOutput::request_input(InteractionRequest)`: the
    /// framework persists the prompt and resumes after an `agent.answer`.
    ///
    /// The framework does not replay the original `tools/call` after an input
    /// answer, so a host choosing this mode must continue the call with
    /// [`crate::McpClient::resume_tool_call`] itself (or keep the run open).
    #[default]
    Interaction,
    /// Complete `input_required` rounds inside the open `tools/call` by
    /// delegating each prompt to the configured [`McpElicitationHandler`].
    /// Hosts with an in-flight elicitation UI get MRTR support with no
    /// additional interaction plumbing.
    InFlight,
}

/// The two MCP elicitation modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpElicitationMode {
    /// Ask the user to complete a restricted JSON Schema form.
    Form,
    /// Send the user to an HTTPS URL to finish the interaction.
    Url,
}

/// A validated elicitation request handed to the host.
///
/// The same transport-neutral shape is used for in-flight requests and for
/// MRTR `input_required` prompts (where it is wrapped with an `id` in
/// [`McpElicitationPrompt`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpElicitationRequest {
    pub mode: McpElicitationMode,
    /// Human-readable explanation supplied by the server.
    pub message: String,
    /// Flat object schema for form mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_schema: Option<Value>,
    /// HTTPS URL for URL mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// `scheme://host[:port]` of [`Self::url`], safe to show as the target Origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Server-supplied URL elicitation id (empty on `2026-07-28`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elicitation_id: Option<String>,
}

/// One prompt inside an MRTR `inputRequests` map.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpElicitationPrompt {
    /// Server-assigned key, used as the key in the response `inputResponses` map.
    pub id: String,
    #[serde(flatten)]
    pub request: McpElicitationRequest,
}

/// `InteractionRequest.presentation` payload for stateless MRTR prompts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpElicitationPresentation {
    /// Always [`MCP_ELICITATION_PRESENTATION_KIND`].
    pub kind: String,
    /// Always `"mrtr"` for the durable pause/resume flow.
    pub protocol: String,
    /// MCP connection namespace of the tool.
    pub namespace: String,
    /// Remote (wire) tool name originally requested by the model.
    pub tool: String,
    /// Validated prompts. An answer uses the `id` as the `inputResponses` key.
    pub requests: Vec<McpElicitationPrompt>,
    /// Opaque server state that must be echoed back verbatim on resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_state: Option<String>,
}

impl McpElicitationPresentation {
    pub fn mrtr(
        namespace: impl Into<String>,
        tool: impl Into<String>,
        requests: Vec<McpElicitationPrompt>,
        request_state: Option<String>,
    ) -> Self {
        Self {
            kind: MCP_ELICITATION_PRESENTATION_KIND.to_string(),
            protocol: "mrtr".to_string(),
            namespace: namespace.into(),
            tool: tool.into(),
            requests,
            request_state,
        }
    }

    /// Parse this presentation from an `InteractionRequest`, if it is one of
    /// ours. Unknown or malformed payloads return `None`.
    pub fn from_interaction(request: &eliteforge_agent_core::InteractionRequest) -> Option<Self> {
        let value = request.presentation.as_ref()?;
        if value.get("kind").and_then(Value::as_str) != Some(MCP_ELICITATION_PRESENTATION_KIND) {
            return None;
        }
        serde_json::from_value(value.clone()).ok()
    }
}

/// Host implementation that presents an elicitation to a user and waits for
/// their answer.
///
/// The future is awaited on the MCP client service task. It is safe (and
/// expected) to wait for an external UI response; the in-flight `tools/call`
/// stays open until this returns. `cancellation` is cancelled when the MCP
/// connection closes, the server cancels the request, or the configured
/// elicitation timeout elapses — implementations should drop their pending
/// entry and release any waiter when it fires.
#[async_trait]
pub trait McpElicitationHandler: Send + Sync {
    async fn elicit(
        &self,
        request: McpElicitationRequest,
        cancellation: CancellationToken,
    ) -> Result<ElicitResult, McpElicitationError>;
}

/// Failure modes of a host elicitation implementation.
#[derive(Debug, Clone, thiserror::Error)]
pub enum McpElicitationError {
    #[error("MCP elicitation was cancelled")]
    Cancelled,
    #[error("MCP elicitation timed out")]
    Timeout,
    #[error("MCP elicitation failed: {0}")]
    Failed(String),
}

/// The [`ClientHandler`] installed on every MCP connection.
///
/// It declares elicitation modes only when a host handler is configured, and
/// declares the SEP-2640 skills extension unless skills were explicitly
/// disabled. Headless connections never advertise elicitation.
#[derive(Clone)]
pub struct TronMcpClientHandler {
    pub(crate) elicitation: Option<Arc<dyn McpElicitationHandler>>,
    pub(crate) elicitation_timeout: Duration,
    pub(crate) skills_enabled: bool,
    pub(crate) closed: CancellationToken,
    pub(crate) in_flight: Arc<InFlightElicitations>,
}

impl TronMcpClientHandler {
    pub(crate) fn new(
        elicitation: Option<Arc<dyn McpElicitationHandler>>,
        elicitation_timeout: Duration,
        skills_enabled: bool,
        closed: CancellationToken,
        in_flight: Arc<InFlightElicitations>,
    ) -> Self {
        Self {
            elicitation,
            elicitation_timeout,
            skills_enabled,
            closed,
            in_flight,
        }
    }
}

impl ClientHandler for TronMcpClientHandler {
    fn get_info(&self) -> ClientConfig {
        let mut capabilities = ClientCapabilities::default();
        if self.elicitation.is_some() {
            capabilities.elicitation = Some(
                ElicitationCapability::new()
                    .with_form(FormElicitationCapability::new())
                    .with_url(UrlElicitationCapability::new()),
            );
        }
        if self.skills_enabled {
            let mut extensions = BTreeMap::new();
            extensions.insert(MCP_SKILLS_EXTENSION_ID.to_string(), JsonObject::new());
            capabilities.extensions = Some(extensions);
        }
        ClientConfig::new(
            capabilities,
            Implementation::new("tron", env!("CARGO_PKG_VERSION")),
        )
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        let Some(handler) = self.elicitation.clone() else {
            return Ok(ElicitResult::new(ElicitationAction::Decline));
        };
        let request = validate_elicitation_request(&request)
            .map_err(|_| ErrorData::invalid_params("invalid MCP elicitation request", None))?;

        // The enclosing tools/call must not hit its request deadline while a
        // person is still deciding. The guard lives until this handler returns
        // (answer, timeout, cancellation or connection close).
        let _in_flight = self.in_flight.begin();
        let cancelled = async {
            tokio::select! {
                _ = context.ct.cancelled() => {}
                _ = self.closed.cancelled() => {}
            }
        };
        match run_elicitation(handler, request, self.elicitation_timeout, cancelled).await {
            Ok(result) => Ok(result),
            Err(McpElicitationError::Failed(message)) => {
                Err(ErrorData::internal_error(message, None))
            }
            // Timeout, connection close, server cancellation, and an explicit
            // host cancellation all mean "cancel this interaction" to the server.
            Err(McpElicitationError::Cancelled | McpElicitationError::Timeout) => {
                Ok(ElicitResult::new(ElicitationAction::Cancel))
            }
        }
    }
}

/// Present one validated elicitation to the host with a bounded wait.
///
/// Shared by the in-flight `create_elicitation` handler and the stateless MRTR
/// driver so both paths enforce identical timeout and cancellation semantics.
pub(crate) async fn run_elicitation(
    handler: Arc<dyn McpElicitationHandler>,
    request: McpElicitationRequest,
    timeout: Duration,
    cancelled: impl std::future::Future<Output = ()>,
) -> Result<ElicitResult, McpElicitationError> {
    // The handler gets its own token so it can release a pending entry when
    // the wait below is abandoned for any reason.
    let cancellation = CancellationToken::new();
    let elicit = handler.elicit(request, cancellation.clone());
    tokio::pin!(elicit);
    tokio::pin!(cancelled);
    let stop = tokio::select! {
        biased;
        result = &mut elicit => {
            return match result {
                Ok(result) => Ok(result),
                Err(error) => {
                    cancellation.cancel();
                    Err(error)
                }
            };
        }
        _ = &mut cancelled => McpElicitationError::Cancelled,
        _ = tokio::time::sleep(timeout) => McpElicitationError::Timeout,
    };
    // Tell the host handler to drop its pending waiter (for example remove
    // the hub's one-shot entry) and give it a short, bounded chance to observe
    // that signal before this future is dropped. A handler that ignores
    // cancellation cannot hold the tool call open past this grace period.
    cancellation.cancel();
    let _ = tokio::time::timeout(Duration::from_millis(500), &mut elicit).await;
    Err(stop)
}

/// Validate a wire elicitation request and convert it to the host-facing shape.
pub(crate) fn validate_elicitation_request(
    request: &ElicitRequestParams,
) -> Result<McpElicitationRequest, McpError> {
    match request {
        ElicitRequestParams::FormElicitationParams {
            message,
            requested_schema,
            ..
        } => {
            let schema =
                serde_json::to_value(requested_schema).map_err(|_| McpError::InvalidElicitation)?;
            validate_form_schema(&schema)?;
            Ok(McpElicitationRequest {
                mode: McpElicitationMode::Form,
                message: message.clone(),
                requested_schema: Some(schema),
                url: None,
                origin: None,
                elicitation_id: None,
            })
        }
        ElicitRequestParams::UrlElicitationParams {
            message,
            url,
            elicitation_id,
            ..
        } => {
            let parsed = reqwest::Url::parse(url).map_err(|_| McpError::InvalidElicitation)?;
            if parsed.scheme() != "https"
                || parsed.host_str().is_none()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
            {
                return Err(McpError::InvalidElicitation);
            }
            Ok(McpElicitationRequest {
                mode: McpElicitationMode::Url,
                message: message.clone(),
                requested_schema: None,
                url: Some(parsed.to_string()),
                origin: Some(parsed.origin().ascii_serialization()),
                elicitation_id: (!elicitation_id.is_empty()).then(|| elicitation_id.clone()),
            })
        }
        // The SDK enum is non-exhaustive: unknown future modes are never
        // forwarded to the host.
        _ => Err(McpError::InvalidElicitation),
    }
}

/// Credential field names that must never appear in an elicitation form.
///
/// Terms are matched against whole words (or a contiguous run of adjacent
/// words), never as arbitrary substrings. Words are split on non-alphanumeric
/// separators, camelCase/PascalCase boundaries and letter/digit boundaries, so
/// `api_key`, `apiKey`, `API-KEY` and `apikey` all resolve to adjacent
/// `api`+`key` words. Ordinary names such as `root_path`, `addressName`,
/// `business_name`, `className` or `tokenizer` therefore pass, while
/// `otp_code`, `cardSecurityCode`, `cvv`, `access_token` and `password` do not.
const SENSITIVE_FIELD_TERMS: &[&str] = &[
    "password",
    "passwords",
    "passwd",
    "passphrase",
    "passcode",
    "secret",
    "secrets",
    "clientsecret",
    "token",
    "tokens",
    "accesstoken",
    "refreshtoken",
    "idtoken",
    "authtoken",
    "bearertoken",
    "sessiontoken",
    "apikey",
    "accesskey",
    "privatekey",
    "secretkey",
    "sshkey",
    "credential",
    "credentials",
    "authorization",
    "authorizationcode",
    "bearer",
    "cookie",
    "otp",
    "otpcode",
    "totp",
    "hotp",
    "mfa",
    "mfacode",
    "onetimecode",
    "onetimepassword",
    "verificationcode",
    "securitycode",
    "authcode",
    "recoverycode",
    "backupcode",
    "ssn",
    "ssnnumber",
    "cvv",
    "cvv2",
    "cvc",
    "csc",
    "cardcvv",
    "cardsecuritycode",
    "cardnumber",
    "creditcard",
    "creditcardnumber",
    "pincode",
    "pinnumber",
];

/// Split a field name into lowercase words.
///
/// Handles `_`/`-`/space separators, camelCase/PascalCase boundaries
/// (`accessToken`, `APIKey`, `OTPCode`) and letter/digit transitions (`cvv2`).
fn field_words(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    for part in name.split(|character: char| !character.is_alphanumeric()) {
        let chars = part.chars().collect::<Vec<_>>();
        if chars.is_empty() {
            continue;
        }
        let mut start = 0usize;
        for index in 1..chars.len() {
            let previous = chars[index - 1];
            let current = chars[index];
            let camel_boundary = current.is_uppercase()
                && (previous.is_lowercase()
                    || previous.is_numeric()
                    || (previous.is_uppercase()
                        && chars.get(index + 1).is_some_and(|next| next.is_lowercase())));
            let digit_boundary = current.is_numeric() != previous.is_numeric()
                && (current.is_numeric() || previous.is_numeric());
            if camel_boundary || digit_boundary {
                words.push(
                    chars[start..index]
                        .iter()
                        .collect::<String>()
                        .to_lowercase(),
                );
                start = index;
            }
        }
        words.push(chars[start..].iter().collect::<String>().to_lowercase());
    }
    words
}

fn is_sensitive_field_name(name: &str) -> bool {
    let words = field_words(name);
    for start in 0..words.len() {
        // Up to four adjacent words cover compounds such as
        // `cardSecurityCode` and `oneTimeVerificationCode` without reverting
        // to substring matching inside a single word.
        let mut joined = String::new();
        for word in words.iter().skip(start).take(4) {
            joined.push_str(word);
            if SENSITIVE_FIELD_TERMS.contains(&joined.as_str())
                || joined
                    .strip_suffix('s')
                    .is_some_and(|singular| SENSITIVE_FIELD_TERMS.contains(&singular))
            {
                return true;
            }
        }
    }
    false
}

/// Elicitation forms must remain one flat object of primitive properties.
/// Nested objects, arrays, references and credential fields are rejected.
fn validate_form_schema(schema: &Value) -> Result<(), McpError> {
    let object = schema.as_object().ok_or(McpError::InvalidElicitation)?;
    if object.get("type").and_then(Value::as_str) != Some("object") {
        return Err(McpError::InvalidElicitation);
    }
    let properties = object
        .get("properties")
        .and_then(Value::as_object)
        .ok_or(McpError::InvalidElicitation)?;
    for (name, property) in properties {
        if name.trim().is_empty() || is_sensitive_field_name(name) {
            return Err(McpError::InvalidElicitation);
        }
        let property = property.as_object().ok_or(McpError::InvalidElicitation)?;
        if property.keys().any(|key| {
            matches!(
                key.as_str(),
                "properties"
                    | "items"
                    | "additionalProperties"
                    | "patternProperties"
                    | "$ref"
                    | "$defs"
                    | "definitions"
                    | "oneOf"
                    | "anyOf"
                    | "allOf"
                    | "not"
            )
        }) {
            return Err(McpError::InvalidElicitation);
        }
        if property.get("writeOnly").and_then(Value::as_bool) == Some(true)
            || property.get("format").and_then(Value::as_str) == Some("password")
        {
            return Err(McpError::InvalidElicitation);
        }
        if !matches!(
            property.get("type").and_then(Value::as_str),
            Some("string" | "number" | "integer" | "boolean")
        ) {
            return Err(McpError::InvalidElicitation);
        }
    }
    if let Some(required) = object.get("required") {
        let required = required.as_array().ok_or(McpError::InvalidElicitation)?;
        for name in required {
            let name = name.as_str().ok_or(McpError::InvalidElicitation)?;
            if !properties.contains_key(name) {
                return Err(McpError::InvalidElicitation);
            }
        }
    }
    Ok(())
}

/// JSON Schema for the `InteractionRequest.response_schema` of an MRTR prompt.
///
/// The answer value is an `inputResponses` object keyed by request id, where
/// each entry looks like a serialized `ElicitResult`: `{action, content?}`.
pub(crate) fn mrtr_response_schema(ids: &[&str]) -> Value {
    let mut properties = Map::new();
    for id in ids {
        properties.insert(
            (*id).to_string(),
            json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["accept", "decline", "cancel"] },
                    "content": {}
                }
            }),
        );
    }
    json!({
        "type": "object",
        "required": ids,
        "properties": properties,
    })
}
