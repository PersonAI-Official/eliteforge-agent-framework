//! MCP tools backed by the official Rust SDK.
//!
//! Plugins configure connections owned and closed by the Agent.
//! Remote tool failures remain typed results. Lost responses are indeterminate:
//! this adapter never retries an operation which may have produced side effects.
mod auth;
mod content_length;
mod elicitation;
mod resources;
mod skills;
use async_trait::async_trait;
pub use auth::McpHttpAuthProvider;
pub use elicitation::{
    MCP_ELICITATION_PRESENTATION_KIND, McpElicitationError, McpElicitationHandler,
    McpElicitationMode, McpElicitationPresentation, McpElicitationPrompt, McpElicitationRequest,
    McpMrtrMode, TronMcpClientHandler,
};
use eliteforge_agent_core::{
    AgentError, Content, ContentBlock, MediaContent, MediaSource, ResourceReference, RunContext,
    Tool, ToolBinding, ToolDescriptor, ToolError, ToolLease, ToolOutput, ToolProvider,
    ToolProviderService,
};
use eliteforge_agent_core::{Plugin, PluginContext, PluginError};
use http::{HeaderName, HeaderValue};
pub use resources::{McpResourceAction, McpResources};
pub use rmcp::model::{ElicitResult, ElicitationAction, InputResponses};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, RoleClient,
    model::{
        CallToolRequest, CallToolRequestParams, ClientRequest, InputRequest, InputRequiredResult,
        ListToolsRequest, PaginatedRequestParams, ProtocolVersion, ServerResult,
    },
    service::{Peer, PeerRequestOptions, RequestHandle, RunningService},
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
pub use skills::{
    MCP_SKILL_NAMESPACE_PREFIX, MCP_SKILLS_EXTENSION_ID, McpSkill, McpSkillCatalog,
    McpSkillDiagnostic, McpSkillFile, McpSkillProvider,
};
use std::{
    collections::{HashMap, HashSet},
    fmt,
    future::Future,
    path::PathBuf,
    pin::Pin,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use auth::DynamicAuthHttpClient;
use elicitation::{
    InFlightElicitations, mrtr_response_schema, run_elicitation, validate_elicitation_request,
};

#[derive(Clone, Copy, Default)]
pub struct McpDeclarationFactoryPlugin;

struct McpDeclarationFactory;

impl eliteforge_agent_capability_runtime::McpDeclarationPluginFactory for McpDeclarationFactory {
    fn create(
        &self,
        id: &str,
        declaration: &eliteforge_agent_capability_runtime::McpDeclaration,
        program: Option<PathBuf>,
        current_dir: PathBuf,
        namespace: String,
    ) -> Result<Arc<dyn Plugin>, PluginError> {
        let transport = match &declaration.transport {
            eliteforge_agent_capability_runtime::McpDeclarationTransport::Stdio {
                args, ..
            } => McpTransport::Stdio {
                program: program
                    .ok_or_else(|| PluginError::message("MCP stdio program is missing"))?,
                args: args.clone(),
                env: HashMap::new(),
                current_dir: Some(current_dir),
                inherit_env: true,
            },
            eliteforge_agent_capability_runtime::McpDeclarationTransport::Http { url } => {
                McpTransport::StreamableHttp {
                    url: url.clone(),
                    headers: HashMap::new(),
                    auth_provider: None,
                }
            }
        };
        let mut config = McpConfig::new(namespace, transport);
        // Host wiring (auth provider, elicitation handler, headless flag) is
        // supplied by the application when it builds a run-scoped connection;
        // declarations can only carry endpoint and policy data.
        config.fallback_url = declaration.fallback_url.clone();
        config.skills_enabled = declaration
            .skills
            .as_ref()
            .map(|skills| skills.enabled)
            .unwrap_or(true);
        Ok(Arc::new(McpToolsPlugin::new(id, config)))
    }
}

#[async_trait]
impl Plugin for McpDeclarationFactoryPlugin {
    fn id(&self) -> &str {
        eliteforge_agent_capability_runtime::MCP_DECLARATION_FACTORY_PLUGIN_ID
    }

    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        context.provide(
            eliteforge_agent_capability_runtime::McpDeclarationFactoryService(Arc::new(
                McpDeclarationFactory,
            )),
        )
    }
}

/// Secrets, command arguments and endpoints are deliberately omitted from Debug.
#[derive(Clone)]
pub enum McpTransport {
    Stdio {
        program: PathBuf,
        args: Vec<String>,
        env: HashMap<String, String>,
        current_dir: Option<PathBuf>,
        inherit_env: bool,
    },
    StreamableHttp {
        url: String,
        headers: HashMap<HeaderName, HeaderValue>,
        /// Dynamic bearer-token source resolved immediately before each HTTP
        /// request. The static `headers` must not also carry `authorization`.
        auth_provider: Option<Arc<dyn McpHttpAuthProvider>>,
    },
}
impl fmt::Debug for McpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Stdio { .. } => "Stdio { configuration: <private> }",
            Self::StreamableHttp { .. } => "StreamableHttp { configuration: <private> }",
        })
    }
}
/// Automatic detection only retries initialization on a fresh process, never a tool call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum McpStdioFraming {
    #[default]
    JsonLines,
    ContentLength,
    Auto,
}
#[derive(Clone)]
pub struct McpConfig {
    /// Stable connection namespace, used in tool IDs and model function names.
    pub namespace: String,
    pub transport: McpTransport,
    pub stdio_framing: McpStdioFraming,
    /// Time allowed to establish the transport and finish the MCP handshake
    /// (default 15s).
    pub connect_timeout: Duration,
    /// Active request time allowed for one request (default 60s). While an
    /// in-flight elicitation waits for a user, the countdown is paused and
    /// resumes with its remaining allowance after the answer.
    pub request_timeout: Duration,
    pub cancellation_timeout: Duration,
    pub close_timeout: Duration,
    pub max_pages: usize,
    pub max_tools: usize,
    pub max_result_bytes: usize,
    pub max_concurrent_requests: usize,
    /// Host callback used to present server-initiated (in-flight) elicitation
    /// requests. `None` means the client never declares elicitation support.
    pub elicitation: Option<Arc<dyn McpElicitationHandler>>,
    /// Upper bound for one elicitation wait. On expiry the client answers
    /// `cancel` and the server can finish the tool call.
    pub elicitation_timeout: Duration,
    /// Unattended run: never declare elicitation and use [`Self::fallback_url`]
    /// (for example Google's `/mcp/v1self`) when one is configured.
    pub headless: bool,
    /// Non-interactive endpoint used only while [`Self::headless`] is true.
    /// May be absolute or relative to the primary URL.
    pub fallback_url: Option<String>,
    /// Whether SEP-2640 skills are requested from this server.
    pub skills_enabled: bool,
    /// Maximum number of skills accepted from one server.
    pub max_skills: usize,
    /// How stateless `input_required` rounds are answered.
    pub mrtr_mode: McpMrtrMode,
    /// Maximum MRTR rounds for one `tools/call` (state-only retries and
    /// optional in-flight elicitation rounds share this budget).
    pub max_mrtr_rounds: usize,
}
impl fmt::Debug for McpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpConfig")
            .field("namespace", &self.namespace)
            .field("transport", &self.transport)
            .field("stdio_framing", &self.stdio_framing)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("cancellation_timeout", &self.cancellation_timeout)
            .field("close_timeout", &self.close_timeout)
            .field("max_pages", &self.max_pages)
            .field("max_tools", &self.max_tools)
            .field("max_result_bytes", &self.max_result_bytes)
            .field("max_concurrent_requests", &self.max_concurrent_requests)
            .field("elicitation", &self.elicitation.is_some())
            .field("elicitation_timeout", &self.elicitation_timeout)
            .field("headless", &self.headless)
            .field("fallback_url", &self.fallback_url.is_some())
            .field("skills_enabled", &self.skills_enabled)
            .field("max_skills", &self.max_skills)
            .field("mrtr_mode", &self.mrtr_mode)
            .field("max_mrtr_rounds", &self.max_mrtr_rounds)
            .finish()
    }
}
impl McpConfig {
    pub fn new(namespace: impl Into<String>, transport: McpTransport) -> Self {
        Self {
            namespace: namespace.into(),
            transport,
            stdio_framing: McpStdioFraming::JsonLines,
            // A cold Streamable HTTP connect can need DNS + TLS; 15s covers
            // slow networks without making an unreachable endpoint hang for
            // minutes. Hosts may still override this field.
            connect_timeout: Duration::from_secs(15),
            request_timeout: Duration::from_secs(60),
            cancellation_timeout: Duration::from_secs(2),
            close_timeout: Duration::from_secs(5),
            max_pages: 32,
            max_tools: 1024,
            max_result_bytes: 8 * 1024 * 1024,
            max_concurrent_requests: 16,
            elicitation: None,
            elicitation_timeout: Duration::from_secs(600),
            headless: false,
            fallback_url: None,
            skills_enabled: true,
            max_skills: 256,
            mrtr_mode: McpMrtrMode::Interaction,
            max_mrtr_rounds: 8,
        }
    }
    pub fn validate(&self) -> Result<(), McpError> {
        if !valid_name(&self.namespace)
            || self.namespace.len() > 24
            || [
                self.connect_timeout,
                self.request_timeout,
                self.cancellation_timeout,
                self.close_timeout,
                self.elicitation_timeout,
            ]
            .iter()
            .any(Duration::is_zero)
            || self.max_pages == 0
            || self.max_tools == 0
            || self.max_skills == 0
            || self.max_mrtr_rounds == 0
            || self.max_result_bytes == 0
            || self.max_concurrent_requests == 0
            || self.max_concurrent_requests > tokio::sync::Semaphore::MAX_PERMITS
        {
            return Err(McpError::Configuration);
        }
        if let McpTransport::StreamableHttp {
            url,
            headers,
            auth_provider,
        } = &self.transport
        {
            let parsed = reqwest::Url::parse(url).map_err(|_| McpError::Configuration)?;
            if !matches!(parsed.scheme(), "http" | "https")
                || !parsed.username().is_empty()
                || parsed.password().is_some()
                || parsed.fragment().is_some()
                || headers.keys().any(|name| {
                    matches!(
                        name.as_str(),
                        "host"
                            | "content-length"
                            | "content-type"
                            | "accept"
                            | "mcp-session-id"
                            | "mcp-protocol-version"
                    )
                })
                || (auth_provider.is_some()
                    && headers
                        .keys()
                        .any(|name| name.as_str().eq_ignore_ascii_case("authorization")))
            {
                return Err(McpError::Configuration);
            }
            if let Some(fallback) = &self.fallback_url {
                let resolved = parsed.join(fallback).map_err(|_| McpError::Configuration)?;
                if !matches!(resolved.scheme(), "http" | "https")
                    || resolved.host_str().is_none()
                    || !resolved.username().is_empty()
                    || resolved.password().is_some()
                    || resolved.fragment().is_some()
                {
                    return Err(McpError::Configuration);
                }
            }
        }
        Ok(())
    }

    /// The primary HTTP URL, or the fallback URL for a headless connection.
    fn effective_http_url(&self) -> Option<reqwest::Url> {
        let McpTransport::StreamableHttp { url, .. } = &self.transport else {
            return None;
        };
        let primary = reqwest::Url::parse(url).ok()?;
        if self.headless
            && let Some(fallback) = &self.fallback_url
            && let Ok(fallback) = primary.join(fallback)
        {
            return Some(fallback);
        }
        Some(primary)
    }

    fn http_auth_provider(&self) -> Option<Arc<dyn McpHttpAuthProvider>> {
        match &self.transport {
            McpTransport::StreamableHttp { auth_provider, .. } => auth_provider.clone(),
            McpTransport::Stdio { .. } => None,
        }
    }
}
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

/// Translate a `WWW-Authenticate` challenge into a structured host-facing error.
fn auth_challenge_error(base: &reqwest::Url, header: &str) -> McpError {
    let challenge = rmcp::transport::auth::WWWAuthenticateParams::parse(header, base);
    let is_insufficient_scope = challenge.is_insufficient_scope();
    let required_scopes = challenge
        .scope
        .as_deref()
        .map(|scope| {
            scope
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let resource_metadata = challenge.resource_metadata_url.map(|url| url.to_string());
    if is_insufficient_scope {
        McpError::InsufficientScope {
            required_scopes,
            resource_metadata,
            error_description: challenge.error_description,
        }
    } else {
        McpError::Unauthorized {
            error: challenge.error,
            error_description: challenge.error_description,
            resource_metadata,
        }
    }
}

fn auth_challenge_or_request(config: &McpConfig, error: &rmcp::service::ServiceError) -> McpError {
    if let Some(header) = error.auth_challenge()
        && let Some(base) = config.effective_http_url()
    {
        return auth_challenge_error(&base, header);
    }
    McpError::Request
}

fn initialize_error(config: &McpConfig, error: rmcp::service::ClientInitializeError) -> McpError {
    if let Some(header) = error.auth_challenge()
        && let Some(base) = config.effective_http_url()
    {
        return auth_challenge_error(&base, header);
    }
    McpError::Connection
}

/// Transport failures are intentionally sanitized: SDK errors can contain URLs,
/// headers or server-supplied text. Host authentication values are never logged.
#[derive(Debug, Clone, thiserror::Error)]
pub enum McpError {
    #[error("invalid MCP configuration")]
    Configuration,
    #[error("MCP connection failed")]
    Connection,
    #[error("MCP connection is closed")]
    Closed,
    #[error("MCP request cancelled")]
    Cancelled,
    #[error("MCP request timed out")]
    Timeout,
    #[error("MCP request failed")]
    Request,
    #[error("MCP response does not match the requested operation")]
    Protocol,
    #[error("MCP discovery exceeds configured limits or contains a cursor cycle")]
    DiscoveryLimit,
    #[error("MCP discovery contains duplicate or invalid tool names or schemas")]
    InvalidTool,
    #[error("MCP result exceeds configured size limit")]
    ResultLimit,
    #[error("MCP shutdown did not finish within its deadline")]
    Shutdown,
    /// The server challenged the request with `401 WWW-Authenticate`. The host
    /// should run the authorization flow (or refresh the bound credential) and
    /// then retry.
    #[error("MCP authorization required")]
    Unauthorized {
        /// OAuth `error` parameter from the challenge, when present.
        error: Option<String>,
        /// OAuth `error_description` parameter from the challenge.
        error_description: Option<String>,
        /// RFC 9728 protected-resource metadata URL from the challenge.
        resource_metadata: Option<String>,
    },
    /// The server returned `403 insufficient_scope` (or an equivalent
    /// `WWW-Authenticate` challenge). The host should request an incremental
    /// authorization for `required_scopes` and retry the operation.
    #[error("MCP authorization lacks required scopes")]
    InsufficientScope {
        /// Space-delimited `scope` challenge parameter split into entries.
        required_scopes: Vec<String>,
        /// RFC 9728 protected-resource metadata URL from the challenge.
        resource_metadata: Option<String>,
        /// OAuth `error_description` parameter from the challenge.
        error_description: Option<String>,
    },
    /// An elicitation form or URL was rejected by the client safety checks.
    #[error("MCP elicitation request is invalid or unsafe")]
    InvalidElicitation,
    /// A skill manifest did not satisfy the SEP-2640 structural rules.
    #[error("MCP skill manifest is invalid")]
    InvalidSkill,
    /// The server does not expose (or this connection did not declare) skills.
    #[error("MCP skills are not supported by this connection")]
    UnsupportedSkill,
    /// A skill file's bytes did not match the digest advertised in its manifest.
    #[error("MCP skill content does not match its SHA-256 digest")]
    SkillIntegrity,
    /// A requested skill resource was absent from the `resources/read` result.
    #[error("MCP skill resource was not found")]
    SkillResourceNotFound,
    /// The server returned an MRTR input request the client cannot present.
    #[error("MCP server returned an unsupported input request")]
    UnsupportedInputRequest,
}

/// Marker in `ToolOutput.structured.kind` for a structured MCP tool failure.
pub const MCP_TOOL_ERROR_KIND: &str = "mcp_tool_error";
/// [`McpToolFailure::code`] for a `403 insufficient_scope` result.
pub const MCP_TOOL_FAILURE_INSUFFICIENT_SCOPE: &str = "insufficient_scope";
/// [`McpToolFailure::code`] for a `401` authorization challenge.
pub const MCP_TOOL_FAILURE_AUTHORIZATION_REQUIRED: &str = "authorization_required";

/// Machine-readable authorization failure carried in `ToolOutput.structured`.
///
/// `call_tool` returns these as a normal (non-indeterminate) error result, so
/// hosts can emit a step-up authorization prompt without treating the remote
/// operation as ambiguous or replaying it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolFailure {
    /// [`MCP_TOOL_FAILURE_INSUFFICIENT_SCOPE`] or
    /// [`MCP_TOOL_FAILURE_AUTHORIZATION_REQUIRED`].
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_metadata: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_description: Option<String>,
}

/// Recognize a structured MCP authorization failure on a tool result.
pub fn mcp_tool_failure(output: &ToolOutput) -> Option<McpToolFailure> {
    let structured = output.structured.as_ref()?;
    if structured.get("kind").and_then(Value::as_str) != Some(MCP_TOOL_ERROR_KIND) {
        return None;
    }
    serde_json::from_value(structured.clone()).ok()
}

/// Parse the `InteractionResponse.value` of an MRTR `mcp_elicitation` prompt
/// into the `InputResponses` map accepted by [`McpClient::resume_tool_call`].
pub fn input_responses_from_value(value: Value) -> Result<InputResponses, McpError> {
    serde_json::from_value(value).map_err(|_| McpError::InvalidElicitation)
}

fn authorization_failure_output(error: &McpError) -> Option<ToolOutput> {
    let (code, required_scopes, resource_metadata, error_code, error_description) = match error {
        McpError::InsufficientScope {
            required_scopes,
            resource_metadata,
            error_description,
        } => (
            MCP_TOOL_FAILURE_INSUFFICIENT_SCOPE,
            required_scopes.clone(),
            resource_metadata.clone(),
            None,
            error_description.clone(),
        ),
        McpError::Unauthorized {
            error,
            error_description,
            resource_metadata,
        } => (
            MCP_TOOL_FAILURE_AUTHORIZATION_REQUIRED,
            Vec::new(),
            resource_metadata.clone(),
            error.clone(),
            error_description.clone(),
        ),
        _ => return None,
    };
    let failure = McpToolFailure {
        code: code.to_string(),
        message: error.to_string(),
        required_scopes,
        resource_metadata,
        error: error_code,
        error_description,
    };
    let mut structured = serde_json::to_value(&failure).ok()?;
    structured.as_object_mut()?.insert(
        "kind".into(),
        Value::String(MCP_TOOL_ERROR_KIND.to_string()),
    );
    let mut text = failure.message.clone();
    if !failure.required_scopes.is_empty() {
        text.push_str("; required scopes: ");
        text.push_str(&failure.required_scopes.join(" "));
    }
    let mut output = ToolOutput::error(text);
    output.structured = Some(structured);
    Some(output)
}

struct ChildTree(std::sync::Mutex<Option<u32>>);
impl ChildTree {
    async fn terminate(&self) {
        let pid = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(pid) = pid {
            #[cfg(unix)]
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
            #[cfg(windows)]
            {
                let _ = tokio::process::Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .output()
                    .await;
            }
        }
    }
}
impl Drop for ChildTree {
    fn drop(&mut self) {
        if let Some(pid) = self.0.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
            #[cfg(unix)]
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
            #[cfg(windows)]
            {
                let _ = std::process::Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            }
        }
    }
}
struct ClientInner {
    child_tree: ChildTree,
    config: McpConfig,
    peer: Peer<RoleClient>,
    running: Mutex<RunningService<RoleClient, TronMcpClientHandler>>,
    closed: CancellationToken,
    close_started: AtomicBool,
    close_outcome: std::sync::Mutex<Option<Result<(), McpError>>>,
    close_done: tokio::sync::Notify,
    permits: Arc<tokio::sync::Semaphore>,
    /// Pending server-initiated elicitations. While non-zero, request
    /// deadlines are paused so an open `tools/call` is not aborted while the
    /// user is still answering a form.
    in_flight: Arc<InFlightElicitations>,
}
impl Drop for ClientInner {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}
#[derive(Clone)]
pub struct McpClient(Arc<ClientInner>);
impl fmt::Debug for McpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpClient")
            .field("namespace", &self.0.config.namespace)
            .field("closed", &self.is_closed())
            .finish()
    }
}
impl McpClient {
    /// Prefer the newest MCP lifecycle (`server/discover` with per-request
    /// metadata). Servers which only implement the legacy `initialize`
    /// handshake fall back to the newest version that still defines it.
    fn lifecycle() -> ClientLifecycleMode {
        ClientLifecycleMode::Auto {
            preferred_versions: vec![ProtocolVersion::LATEST],
            legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
        }
    }

    pub async fn connect(config: McpConfig) -> Result<Self, McpError> {
        config.validate()?;
        if config.stdio_framing == McpStdioFraming::Auto
            && matches!(config.transport, McpTransport::Stdio { .. })
        {
            let mut probe = config.clone();
            probe.stdio_framing = McpStdioFraming::JsonLines;
            if let Ok(client) = Self::connect_once(probe).await {
                return Ok(client);
            }
            let mut legacy = config;
            legacy.stdio_framing = McpStdioFraming::ContentLength;
            return Self::connect_once(legacy).await;
        }
        let first = Self::connect_once(config.clone()).await;
        // Initialization is idempotent: one refresh may recover a stale token
        // presented during the handshake. A scope error is never refreshed away.
        if matches!(&first, Err(McpError::Unauthorized { .. }))
            && let Some(auth) = config.http_auth_provider()
            && auth.force_refresh().await.is_some()
        {
            return Self::connect_once(config).await;
        }
        first
    }
    async fn connect_once(config: McpConfig) -> Result<Self, McpError> {
        let closed = CancellationToken::new();
        let in_flight = Arc::new(InFlightElicitations::new());
        let handler = TronMcpClientHandler::new(
            // A headless run never advertises elicitation even if the host
            // still has an interactive handler configured for other runs.
            if config.headless {
                None
            } else {
                config.elicitation.clone()
            },
            config.elicitation_timeout,
            config.skills_enabled,
            closed.clone(),
            in_flight.clone(),
        );
        let mut tree = ChildTree(std::sync::Mutex::new(None));
        let running = match &config.transport {
            McpTransport::Stdio {
                program,
                args,
                env,
                current_dir,
                inherit_env,
            } => {
                let mut cmd = tokio::process::Command::new(program);
                cmd.args(args).kill_on_drop(true);
                #[cfg(unix)]
                cmd.process_group(0);
                if !inherit_env {
                    cmd.env_clear();
                }
                cmd.envs(env);
                if let Some(dir) = current_dir {
                    cmd.current_dir(dir);
                }
                if config.stdio_framing == McpStdioFraming::ContentLength {
                    Box::pin(Self::connect_stdio_content_length(
                        &config, handler, cmd, &mut tree,
                    ))
                    .await?
                } else {
                    Box::pin(Self::connect_stdio_json_lines(
                        &config, handler, cmd, &mut tree,
                    ))
                    .await?
                }
            }
            McpTransport::StreamableHttp {
                headers,
                auth_provider,
                ..
            } => {
                Box::pin(Self::connect_streamable_http(
                    &config,
                    handler,
                    headers,
                    auth_provider,
                ))
                .await?
            }
        };
        let peer = running.peer().clone();
        let permits = Arc::new(tokio::sync::Semaphore::new(config.max_concurrent_requests));
        Ok(Self(Arc::new(ClientInner {
            child_tree: tree,
            config,
            peer,
            running: Mutex::new(running),
            closed,
            close_started: AtomicBool::new(false),
            close_outcome: std::sync::Mutex::new(None),
            close_done: tokio::sync::Notify::new(),
            permits,
            in_flight,
        })))
    }
    /// Each transport handshake is its own boxed future: the connect boundary
    /// only ever holds a pointer to one of the three state machines.
    async fn connect_stdio_content_length(
        config: &McpConfig,
        handler: TronMcpClientHandler,
        cmd: tokio::process::Command,
        tree: &mut ChildTree,
    ) -> Result<RunningService<RoleClient, TronMcpClientHandler>, McpError> {
        let transport = content_length::ContentLengthTransport::spawn(cmd, config.max_result_bytes)
            .map_err(|_| McpError::Connection)?;
        *tree.0.get_mut().unwrap_or_else(|e| e.into_inner()) = transport.id();
        tokio::time::timeout(
            config.connect_timeout,
            handler.serve_with_lifecycle(transport, Self::lifecycle()),
        )
        .await
        .map_err(|_| McpError::Timeout)?
        .map_err(|error| initialize_error(config, error))
    }
    async fn connect_stdio_json_lines(
        config: &McpConfig,
        handler: TronMcpClientHandler,
        cmd: tokio::process::Command,
        tree: &mut ChildTree,
    ) -> Result<RunningService<RoleClient, TronMcpClientHandler>, McpError> {
        // Never inherit a server's stderr: it may contain credentials.
        let (transport, _) = TokioChildProcess::builder(cmd)
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| McpError::Connection)?;
        *tree.0.get_mut().unwrap_or_else(|e| e.into_inner()) = transport.id();
        tokio::time::timeout(
            config.connect_timeout,
            handler.serve_with_lifecycle(transport, Self::lifecycle()),
        )
        .await
        .map_err(|_| McpError::Timeout)?
        .map_err(|error| initialize_error(config, error))
    }
    async fn connect_streamable_http(
        config: &McpConfig,
        handler: TronMcpClientHandler,
        headers: &HashMap<HeaderName, HeaderValue>,
        auth_provider: &Option<Arc<dyn McpHttpAuthProvider>>,
    ) -> Result<RunningService<RoleClient, TronMcpClientHandler>, McpError> {
        let effective = config.effective_http_url().ok_or(McpError::Configuration)?;
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(config.connect_timeout)
            .build()
            .map_err(|_| McpError::Configuration)?;
        let transport_config = StreamableHttpClientTransportConfig::with_uri(effective.to_string())
            .custom_headers(headers.clone())
            .max_concurrent_requests(config.max_concurrent_requests)
            .control_request_timeout(config.cancellation_timeout)
            .max_sse_event_size(config.max_result_bytes)
            // Reinitialization can replay tool POSTs. Host decides recovery.
            .reinit_on_expired_session(false);
        let http = DynamicAuthHttpClient::new(http, auth_provider.clone());
        let transport = StreamableHttpClientTransport::with_client(http, transport_config);
        tokio::time::timeout(
            config.connect_timeout,
            handler.serve_with_lifecycle(transport, Self::lifecycle()),
        )
        .await
        .map_err(|_| McpError::Timeout)?
        .map_err(|error| initialize_error(config, error))
    }
    pub fn is_closed(&self) -> bool {
        self.0.closed.is_cancelled() || self.0.peer.is_transport_closed()
    }
    /// Protocol version negotiated with the server (for example
    /// `2026-07-28` or `2025-11-25`), once initialization completed.
    pub fn protocol_version(&self) -> Option<String> {
        self.0
            .peer
            .peer_info()
            .map(|info| info.protocol_version.as_str().to_owned())
    }
    /// Synchronous fallback. Use `close` to await transport/process cleanup.
    pub fn cancel(&self) {
        self.0.closed.cancel();
        if let Ok(running) = self.0.running.try_lock() {
            running.cancellation_token().cancel();
        }
    }
    /// Closes a shared connection for every clone. Idempotent and bounded.
    pub async fn close(&self) -> Result<(), McpError> {
        self.0.closed.cancel();
        if !self.0.close_started.swap(true, Ordering::AcqRel) {
            let inner = self.0.clone();
            tokio::spawn(async move {
                let result = {
                    let mut running = inner.running.lock().await;
                    match running.close_with_timeout(inner.config.close_timeout).await {
                        Ok(Some(
                            rmcp::service::QuitReason::Closed
                            | rmcp::service::QuitReason::Cancelled,
                        )) => Ok(()),
                        _ => Err(McpError::Shutdown),
                    }
                };
                inner.child_tree.terminate().await;
                *inner
                    .close_outcome
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(result);
                inner.close_done.notify_waiters();
            });
        }
        loop {
            let notified = self.0.close_done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(result) = self
                .0
                .close_outcome
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                return result;
            }
            notified.await;
        }
    }

    async fn request(
        &self,
        request: ClientRequest,
        cancelled: impl Future<Output = ()>,
        allow_auth_retry: bool,
    ) -> Result<ServerResult, McpError> {
        tokio::pin!(cancelled);
        let result = self.request_once(request.clone(), cancelled.as_mut()).await;
        // Only read-only/idempotent operations may replay after a 401. A
        // `tools/call` is never retried, even when its arguments look harmless.
        if allow_auth_retry
            && matches!(&result, Err(McpError::Unauthorized { .. }))
            && let Some(auth) = self.0.config.http_auth_provider()
            && auth.force_refresh().await.is_some()
        {
            return self.request_once(request, cancelled.as_mut()).await;
        }
        result
    }

    async fn request_once(
        &self,
        request: ClientRequest,
        mut cancelled: Pin<&mut impl Future<Output = ()>>,
    ) -> Result<ServerResult, McpError> {
        if self.is_closed() {
            return Err(McpError::Closed);
        }
        // Active request time only: time spent waiting for a user to answer an
        // in-flight elicitation is excluded, then the remaining allowance
        // resumes after the answer. `elicitation_timeout` separately bounds
        // each prompt, so this pause cannot last forever.
        let deadline = InFlightElicitations::wait_timeout(
            self.0.in_flight.clone(),
            self.0.config.request_timeout,
        );
        tokio::pin!(deadline);
        let permit = tokio::select! {
            biased;
            _ = cancelled.as_mut() => return Err(McpError::Cancelled),
            _ = self.0.closed.cancelled() => return Err(McpError::Closed),
            _ = &mut deadline => return Err(McpError::Timeout),
            permit = self.0.permits.clone().acquire_owned() => permit.map_err(|_| McpError::Closed)?,
        };
        let handle = tokio::select! {
            biased;
            _ = cancelled.as_mut() => return Err(McpError::Cancelled),
            _ = self.0.closed.cancelled() => return Err(McpError::Closed),
            _ = &mut deadline => return Err(McpError::Timeout),
            result = self.0.peer.send_request_with_option(request, PeerRequestOptions::no_options()) => match result {
                Ok(handle) => handle,
                Err(error) => return Err(auth_challenge_or_request(&self.0.config, &error)),
            },
        };
        let mut guard = RequestGuard {
            handle: Some(handle),
            permit: Some(permit),
            timeout: self.0.config.cancellation_timeout,
        };
        let response = tokio::select! {
            biased;
            _ = cancelled.as_mut() => Err(McpError::Cancelled),
            _ = self.0.closed.cancelled() => Err(McpError::Closed),
            _ = &mut deadline => Err(McpError::Timeout),
            result = &mut guard.handle.as_mut().expect("request handle exists").rx => {
                guard.handle.take();
                match result {
                    Ok(Ok(response)) => Ok(response),
                    Ok(Err(error)) => Err(auth_challenge_or_request(&self.0.config, &error)),
                    Err(_) => Err(McpError::Request),
                }
            }
        };
        if response.is_err() {
            guard.cancel().await;
        }
        response
    }
    pub async fn discover(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<Vec<ToolBinding>, McpError> {
        self.discover_until(cancellation.cancelled()).await
    }
    async fn discover_until(
        &self,
        cancelled: impl Future<Output = ()>,
    ) -> Result<Vec<ToolBinding>, McpError> {
        if self.is_closed() {
            return Err(McpError::Closed);
        }
        if self
            .0
            .peer
            .peer_info()
            .is_some_and(|info| info.capabilities.tools.is_none())
        {
            return Ok(self.resource_bindings());
        }
        tokio::pin!(cancelled);
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        let mut names = HashSet::new();
        let mut call_names = HashSet::new();
        let mut discovery_bytes = 0usize;
        let mut tools = Vec::new();
        for _ in 0..self.0.config.max_pages {
            let params = cursor
                .take()
                .map(|cursor| PaginatedRequestParams::default().with_cursor(Some(cursor)));
            let response = self
                .request(
                    params
                        .map_or_else(ListToolsRequest::default, ListToolsRequest::with_param)
                        .into(),
                    &mut cancelled,
                    true,
                )
                .await?;
            let ServerResult::ListToolsResult(page) = response else {
                return Err(McpError::Protocol);
            };
            discovery_bytes = discovery_bytes.saturating_add(
                serde_json::to_vec(&page)
                    .map_err(|_| McpError::Protocol)?
                    .len(),
            );
            if discovery_bytes > self.0.config.max_result_bytes {
                return Err(McpError::DiscoveryLimit);
            }
            if tools.len().saturating_add(page.tools.len()) > self.0.config.max_tools {
                return Err(McpError::DiscoveryLimit);
            }
            for remote in page.tools {
                let name = remote.name.to_string();
                let call_name = model_call_name(&self.0.config.namespace, &name);
                if name.is_empty()
                    || !names.insert(name.clone())
                    || !call_names.insert(call_name.clone())
                {
                    return Err(McpError::InvalidTool);
                }
                let schema = Value::Object((*remote.input_schema).clone());
                eliteforge_agent_core::compile_schema(&schema)
                    .map_err(|_| McpError::InvalidTool)?;
                let mut descriptor = ToolDescriptor::new(
                    format!("mcp/{}/{}", self.0.config.namespace, name),
                    call_name,
                    remote.description.as_deref().unwrap_or_default(),
                    schema,
                )
                .with_operation_kind(
                    match remote.annotations.as_ref().and_then(|a| a.read_only_hint) {
                        Some(true) => eliteforge_agent_core::ToolOperationKind::Query,
                        Some(false) => eliteforge_agent_core::ToolOperationKind::Command,
                        None => eliteforge_agent_core::ToolOperationKind::Unknown,
                    },
                );
                if self.0.config.elicitation.is_some() && !self.0.config.headless {
                    // Interactive MCP connections manage their own active request timeout
                    // (pausing while elicitation waits for the user) and per-prompt TTL,
                    // so the outer tool timeout must not kill an open confirmation.
                    descriptor =
                        descriptor.with_timeout_scope(eliteforge_agent_core::ToolTimeoutScope::Run);
                }
                // Server annotations are hints, not authority to grant parallel safety.
                tools.push(
                    ToolBinding::new(
                        descriptor,
                        McpTool {
                            client: self.clone(),
                            name,
                        },
                    )
                    .with_source(eliteforge_agent_core::ToolSource {
                        provider_id: Some(format!("mcp/{}", self.0.config.namespace)),
                        ..Default::default()
                    }),
                );
            }
            match page.next_cursor {
                None => {
                    for resource in self.resource_bindings() {
                        if !call_names.insert(resource.descriptor.call_name.clone()) {
                            return Err(McpError::InvalidTool);
                        }
                        tools.push(resource);
                    }
                    return Ok(tools);
                }
                Some(next)
                    if next.len() <= self.0.config.max_result_bytes
                        && seen_cursors.insert(next.clone()) =>
                {
                    cursor = Some(next)
                }
                Some(_) => return Err(McpError::DiscoveryLimit),
            }
        }
        Err(McpError::DiscoveryLimit)
    }
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        cancellation: &CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        self.call_until(name, arguments, cancellation.cancelled())
            .await
    }

    /// Continue a `tools/call` that paused on a stateless MRTR `input_required`.
    ///
    /// `input_responses` is the answer map keyed by request id (see the
    /// `presentation` of the paused [`ToolOutput`]); `request_state` is the
    /// opaque state from that presentation. The result may itself be another
    /// `ToolOutput::request_input` if the server needs more input.
    pub async fn resume_tool_call(
        &self,
        name: &str,
        arguments: Value,
        input_responses: InputResponses,
        request_state: Option<String>,
        cancellation: &CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        self.call_with(
            name,
            arguments,
            Some((input_responses, request_state)),
            cancellation.cancelled(),
        )
        .await
    }

    async fn call_until(
        &self,
        name: &str,
        arguments: Value,
        cancelled: impl Future<Output = ()>,
    ) -> Result<ToolOutput, ToolError> {
        self.call_with(name, arguments, None, cancelled).await
    }

    async fn call_with(
        &self,
        name: &str,
        arguments: Value,
        resume: Option<(InputResponses, Option<String>)>,
        cancelled: impl Future<Output = ()>,
    ) -> Result<ToolOutput, ToolError> {
        if self.is_closed() {
            return Err(ToolError::Failed(McpError::Closed.to_string()));
        }
        let args = arguments
            .as_object()
            .cloned()
            .ok_or_else(|| ToolError::Failed("MCP tool arguments must be a JSON object".into()))?;
        tokio::pin!(cancelled);
        let mut input_responses = resume.as_ref().map(|(responses, _)| responses.clone());
        let mut request_state = resume.and_then(|(_, state)| state);
        for _ in 0..self.0.config.max_mrtr_rounds {
            let mut params =
                CallToolRequestParams::new(name.to_owned()).with_arguments(args.clone());
            if let Some(responses) = input_responses.take() {
                params = params.with_input_responses(responses);
            }
            if let Some(state) = request_state.take() {
                params = params.with_request_state(state);
            }
            let request = CallToolRequest::new(params);
            let response = match self
                .request(request.into(), cancelled.as_mut(), false)
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    // An authorization failure is a definite rejection: never
                    // report it as an indeterminate side effect.
                    if let Some(output) = authorization_failure_output(&error) {
                        return Ok(output);
                    }
                    return Err(ToolError::Indeterminate(error.to_string()));
                }
            };
            match response {
                ServerResult::CallToolResult(result) => {
                    if serde_json::to_vec(&result)
                        .map_err(|_| ToolError::Indeterminate(McpError::Protocol.to_string()))?
                        .len()
                        > self.0.config.max_result_bytes
                    {
                        return Err(ToolError::Indeterminate(McpError::ResultLimit.to_string()));
                    }
                    return convert_result(result);
                }
                ServerResult::InputRequiredResult(result) => {
                    if serde_json::to_vec(&result)
                        .map_err(|_| ToolError::Indeterminate(McpError::Protocol.to_string()))?
                        .len()
                        > self.0.config.max_result_bytes
                    {
                        return Err(ToolError::Indeterminate(McpError::ResultLimit.to_string()));
                    }
                    let has_requests = result
                        .input_requests
                        .as_ref()
                        .is_some_and(|requests| !requests.is_empty());
                    if !has_requests {
                        // State-only round: the server asked for a retry with no
                        // new question. Bounded by the MRTR round budget.
                        let Some(state) = result.request_state else {
                            return Err(ToolError::Indeterminate(McpError::Protocol.to_string()));
                        };
                        request_state = Some(state);
                        continue;
                    }
                    if self.0.config.mrtr_mode == McpMrtrMode::InFlight
                        && !self.0.config.headless
                        && let Some(handler) = self.0.config.elicitation.clone()
                    {
                        // Drive the MRTR round now, through the same host UI as
                        // an in-flight `2025-11-25` elicitation request.
                        let mut responses = InputResponses::new();
                        for (id, request) in result.input_requests.unwrap_or_default() {
                            let InputRequest::Elicitation(request) = request else {
                                return Err(ToolError::Failed(
                                    McpError::UnsupportedInputRequest.to_string(),
                                ));
                            };
                            let elicitation = validate_elicitation_request(&request.params)
                                .map_err(|error| ToolError::Failed(error.to_string()))?;
                            // The tools/call request is still open while the
                            // user answers, so pause its deadline for exactly
                            // the lifetime of this prompt.
                            let _in_flight = self.0.in_flight.begin();
                            let outcome = match run_elicitation(
                                handler.clone(),
                                elicitation,
                                self.0.config.elicitation_timeout,
                                cancelled.as_mut(),
                            )
                            .await
                            {
                                Ok(result) => result,
                                // A timed-out prompt is answered with an MCP
                                // `cancel` result so the server can finish the
                                // call instead of leaving the round open.
                                Err(McpElicitationError::Timeout) => {
                                    ElicitResult::new(ElicitationAction::Cancel)
                                }
                                Err(error) => return Err(ToolError::Failed(error.to_string())),
                            };
                            responses.insert(
                                id,
                                serde_json::to_value(&outcome).map_err(|_| {
                                    ToolError::Failed(McpError::Protocol.to_string())
                                })?,
                            );
                        }
                        input_responses = Some(responses);
                        request_state = result.request_state;
                        continue;
                    }
                    return self.input_required_output(name, result);
                }
                ServerResult::CreateTaskResult(_) => {
                    return Err(ToolError::Failed(
                        "MCP task results are not supported".into(),
                    ));
                }
                _ => return Err(ToolError::Indeterminate(McpError::Protocol.to_string())),
            }
        }
        Err(ToolError::Failed(
            "MCP tool call exceeded the MRTR round limit".into(),
        ))
    }

    /// Map a stateless `input_required` result to a durable interaction.
    fn input_required_output(
        &self,
        name: &str,
        result: InputRequiredResult,
    ) -> Result<ToolOutput, ToolError> {
        let input_requests = result
            .input_requests
            .ok_or_else(|| ToolError::Indeterminate(McpError::Protocol.to_string()))?;
        let mut prompts = Vec::new();
        for (id, request) in input_requests {
            let InputRequest::Elicitation(request) = request else {
                return Err(ToolError::Failed(
                    McpError::UnsupportedInputRequest.to_string(),
                ));
            };
            let elicitation = validate_elicitation_request(&request.params)
                .map_err(|error| ToolError::Failed(error.to_string()))?;
            prompts.push(McpElicitationPrompt {
                id,
                request: elicitation,
            });
        }
        let ids = prompts
            .iter()
            .map(|prompt| prompt.id.as_str())
            .collect::<Vec<_>>();
        let schema = mrtr_response_schema(&ids);
        let mut prompt =
            format!("MCP server requires additional input before tool `{name}` can complete.");
        for entry in &prompts {
            prompt.push_str(&format!("\n- [{}] {}", entry.id, entry.request.message));
        }
        prompt.push_str(
            "\nRespond with an `inputResponses` object keyed by request id; each value has the shape `{action, content?}`.",
        );
        let presentation = McpElicitationPresentation::mrtr(
            self.0.config.namespace.clone(),
            name.to_owned(),
            prompts,
            result.request_state,
        );
        let presentation_value = serde_json::to_value(&presentation)
            .map_err(|_| ToolError::Failed(McpError::Protocol.to_string()))?;
        let mut interaction = eliteforge_agent_core::InteractionRequest::input(prompt, schema)
            .map_err(|error| ToolError::Failed(error.to_string()))?;
        interaction.presentation = Some(presentation_value.clone());
        let mut output = ToolOutput::text(
            "MCP server requires additional user input to complete this tool call.",
        );
        output.structured = Some(presentation_value);
        Ok(output.request_input(interaction))
    }
}
fn model_call_name(namespace: &str, remote_name: &str) -> String {
    let direct = format!("{namespace}__{remote_name}");
    if valid_name(remote_name) && direct.len() <= 64 {
        direct
    } else {
        // Stable mapping for names (including dots/Unicode/long names) that a
        // model function protocol cannot represent. The original stays on wire.
        let hash = Sha256::digest(remote_name.as_bytes());
        let digest: String = hash[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        format!("{namespace}__t_{digest}")
    }
}

struct RequestGuard {
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
    handle: Option<RequestHandle<RoleClient>>,
    timeout: Duration,
}
impl RequestGuard {
    fn start_cancel(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let handle = self.handle.take()?;
        let permit = self.permit.take();
        let timeout = self.timeout;
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        Some(runtime.spawn(async move {
            let _permit = permit;
            let _ = tokio::time::timeout(
                timeout,
                handle.cancel(Some("client operation cancelled".into())),
            )
            .await;
        }))
    }
    async fn cancel(&mut self) {
        if let Some(task) = self.start_cancel() {
            let _ = task.await;
        }
    }
}
impl Drop for RequestGuard {
    fn drop(&mut self) {
        drop(self.start_cancel());
    }
}
struct McpTool {
    client: McpClient,
    name: String,
}
#[async_trait]
impl Tool for McpTool {
    async fn call(&self, arguments: Value, context: &RunContext) -> Result<ToolOutput, ToolError> {
        self.client
            .call_until(&self.name, arguments, context.cancelled())
            .await
    }
}
#[async_trait]
impl ToolProvider for McpClient {
    async fn lease(&self, context: &RunContext) -> Result<ToolLease, AgentError> {
        self.discover_until(context.cancelled())
            .await
            .map(ToolLease::new)
            .map_err(|e| AgentError::ToolSetup(e.to_string()))
    }
}

fn convert_result(result: rmcp::model::CallToolResult) -> Result<ToolOutput, ToolError> {
    let mut blocks = Vec::new();
    for item in result.content {
        match item {
            rmcp::model::ContentBlock::Text(text) => {
                blocks.push(ContentBlock::Text { text: text.text })
            }
            rmcp::model::ContentBlock::Image(image) => blocks.push(ContentBlock::Media {
                media: MediaContent {
                    mime_type: image.mime_type,
                    source: MediaSource::Base64(image.data),
                    name: None,
                    estimated_tokens: None,
                },
            }),
            rmcp::model::ContentBlock::Audio(audio) => blocks.push(ContentBlock::Media {
                media: MediaContent {
                    mime_type: audio.mime_type,
                    source: MediaSource::Base64(audio.data),
                    name: None,
                    estimated_tokens: None,
                },
            }),
            rmcp::model::ContentBlock::ResourceLink(resource) => {
                blocks.push(ContentBlock::Resource {
                    resource: ResourceReference {
                        uri: resource.uri,
                        mime_type: resource.mime_type,
                        name: Some(resource.name),
                        size_bytes: resource.size,
                    },
                })
            }
            rmcp::model::ContentBlock::Resource(resource) => {
                // Keep the embedded envelope intact, including URI, MIME, and blob/text.
                blocks.push(ContentBlock::Json {
                    value: serde_json::to_value(resource)
                        .map_err(|_| ToolError::Indeterminate(McpError::Protocol.to_string()))?,
                });
            }
            _ => {
                return Err(ToolError::Indeterminate(
                    "unsupported MCP content type".into(),
                ));
            }
        }
    }
    Ok(ToolOutput {
        content: Content(blocks),
        structured: result.structured_content,
        is_error: result.is_error.unwrap_or(false),
        ..ToolOutput::default()
    })
}

/// Configures an Agent-owned MCP connection. Connect and close happen during
/// Agent build and shutdown; applications do not retain a separate client.
#[derive(Clone)]
pub struct McpToolsPlugin {
    id: String,
    config: Option<McpConfig>,
}
impl Default for McpToolsPlugin {
    /// Register an empty MCP tool source without opening a connection.
    fn default() -> Self {
        Self {
            id: "tools.mcp".into(),
            config: None,
        }
    }
}
impl McpToolsPlugin {
    pub fn new(id: impl Into<String>, config: McpConfig) -> Self {
        Self {
            id: id.into(),
            config: Some(config),
        }
    }
}

pub struct McpClientService {
    id: String,
    client: Option<McpClient>,
}

/// Inspect a configured MCP server through `agent.execute(DiscoverMcpTools { ... })`.
/// Tool execution itself goes through the Agent loop and its tool policies.
pub struct DiscoverMcpTools {
    pub plugin_id: String,
}
#[async_trait]
impl eliteforge_agent_core::AgentOperation for DiscoverMcpTools {
    type Service = McpClientService;
    type Output = Vec<ToolDescriptor>;
    fn select(&self, services: Vec<Arc<Self::Service>>) -> Result<Arc<Self::Service>, AgentError> {
        services
            .into_iter()
            .find(|s| s.id == self.plugin_id)
            .ok_or_else(|| {
                AgentError::InvalidConfiguration(format!(
                    "MCP plugin not installed: {}",
                    self.plugin_id
                ))
            })
    }
    async fn execute(
        self,
        service: Arc<Self::Service>,
        cancellation: CancellationToken,
    ) -> Result<Self::Output, AgentError> {
        let Some(client) = &service.client else {
            return Ok(Vec::new());
        };
        Ok(client
            .discover(&cancellation)
            .await
            .map_err(|e| AgentError::Run(e.to_string()))?
            .into_iter()
            .map(|tool| tool.descriptor)
            .collect())
    }
}

#[async_trait]
impl Plugin for McpToolsPlugin {
    fn id(&self) -> &str {
        &self.id
    }
    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        let Some(config) = &self.config else {
            context.contribute(McpClientService {
                id: self.id.clone(),
                client: None,
            })?;
            let provider: Arc<dyn ToolProvider> =
                Arc::new(eliteforge_agent_core::StaticToolProvider::default());
            context.contribute(ToolProviderService(provider.clone()))?;
            return context.contribute_extension(provider);
        };
        let client = McpClient::connect(config.clone())
            .await
            .map_err(|e| PluginError::message(e.to_string()))?;
        let cancel = client.clone();
        context.on_cleanup(move || cancel.cancel());
        let shutdown = client.clone();
        context
            .on_shutdown(move || async move { shutdown.close().await.map_err(|e| e.to_string()) });
        context.contribute(McpClientService {
            id: self.id.clone(),
            client: Some(client.clone()),
        })?;
        let provider: Arc<dyn ToolProvider> = Arc::new(client);
        context.contribute(ToolProviderService(provider.clone()))?;
        context.contribute_extension(provider)
    }
}
