use crate::{RuntimeError, RuntimeResult};
use eliteforge_agent_external_account::{
    ExternalAccountRequirement, OAUTH2_ENGINE_EXTENSION, OAuth2ProviderSpec,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const CAPABILITY_PROTOCOL_VERSION: u32 = 1;
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionCategory {
    Execution,
    Model,
    Tools,
    Account,
    Context,
    Storage,
    Middleware,
    Observation,
    Custom,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Multiplicity {
    Single,
    Multiple,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionContract {
    pub id: String,
    pub owner: String,
    pub version: semver::Version,
    pub category: ExtensionCategory,
    pub multiplicity: Multiplicity,
}
impl ExtensionContract {
    /// Host-side binding semantics; the existing protocol representation stays
    /// compatible with package manifests written before shared Frameworks.
    pub fn binding(&self) -> eliteforge_agent_core::ExtensionBinding {
        if self.multiplicity == Multiplicity::Single {
            return eliteforge_agent_core::ExtensionBinding::Shared;
        }
        match self.id.as_str() {
            "framework.agent-loop"
            | "framework.model-selection"
            | "framework.context-assembler"
            | "framework.context-budget"
            | "framework.context-reducer"
            | "framework.media-hydrator"
            | OAUTH2_ENGINE_EXTENSION => eliteforge_agent_core::ExtensionBinding::SelectOne,
            _ => eliteforge_agent_core::ExtensionBinding::Contributions,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionImplementation {
    pub id: String,
    pub extension: String,
    pub contract: semver::VersionReq,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub metadata: serde_json::Value,
}
/// Runtime class of a capability pack, introduced as a purely additive field
/// under `manifest_version: 1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackRuntimeKind {
    /// `manifest.json` only (plus optional `skills/` and static `pages/`).
    Declarative,
    /// One `wasm32-wasip2` component shared by every platform.
    Wasm,
    /// A platform-specific native executable.
    Native,
}

/// Backend discriminator projected by [`BackendEntrypoint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    Native,
    Wasm,
}

/// Default WASM linear-memory allowance in MiB.
pub const DEFAULT_WASM_MEMORY_MIB: u64 = 64;
/// Upper bound accepted for a WASM component's linear memory.
pub const MAX_WASM_MEMORY_MIB: u64 = 256;
/// Default WASM fuel budget for one tool invocation.
pub const DEFAULT_WASM_FUEL: u64 = 10_000_000;
/// Default wall-clock timeout for one WASM invocation.
pub const DEFAULT_WASM_TIMEOUT_MS: u64 = 30_000;
/// Version of the Tier 2b WIT contract assumed when a manifest omits it.
pub const DEFAULT_WASM_WIT_VERSION: &str = "1.0.0";
/// Default response-body cap for a declarative HTTP tool (1 MiB).
pub const DEFAULT_HTTP_RESPONSE_LIMIT_BYTES: usize = 1_048_576;
/// Upper bound accepted for a declarative HTTP tool response body (16 MiB).
pub const MAX_HTTP_RESPONSE_LIMIT_BYTES: usize = 16 * 1024 * 1024;

fn default_wasm_memory_mib() -> u64 {
    DEFAULT_WASM_MEMORY_MIB
}
fn default_wasm_fuel() -> u64 {
    DEFAULT_WASM_FUEL
}
fn default_wasm_timeout_ms() -> u64 {
    DEFAULT_WASM_TIMEOUT_MS
}
fn default_wit_version() -> String {
    DEFAULT_WASM_WIT_VERSION.to_owned()
}
fn default_http_response_limit_bytes() -> usize {
    DEFAULT_HTTP_RESPONSE_LIMIT_BYTES
}
fn default_true() -> bool {
    true
}
fn default_authorization_header() -> String {
    "Authorization".to_owned()
}
fn default_bearer_prefix() -> String {
    "Bearer ".to_owned()
}

/// Resource limits a Tier 2b WASM component may consume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WasmLimits {
    /// Linear-memory allowance in MiB. Defaults to 64 and must not exceed 256.
    #[serde(default = "default_wasm_memory_mib")]
    pub memory_mib: u64,
    /// Fuel budget for one tool invocation.
    #[serde(default = "default_wasm_fuel")]
    pub fuel: u64,
    /// Wall-clock timeout for one tool invocation in milliseconds.
    #[serde(default = "default_wasm_timeout_ms")]
    pub timeout_ms: u64,
}

impl Default for WasmLimits {
    fn default() -> Self {
        Self {
            memory_mib: DEFAULT_WASM_MEMORY_MIB,
            fuel: DEFAULT_WASM_FUEL,
            timeout_ms: DEFAULT_WASM_TIMEOUT_MS,
        }
    }
}

impl WasmLimits {
    /// Validate the resource-limit bounds shared by manifest validation and
    /// sandbox construction, so both reject the same values with the same
    /// error.
    pub fn validate(&self) -> RuntimeResult<()> {
        if self.memory_mib == 0 || self.memory_mib > MAX_WASM_MEMORY_MIB {
            return Err(RuntimeError::Invalid(format!(
                "WASM memory_mib limit must be between 1 and {MAX_WASM_MEMORY_MIB} MiB"
            )));
        }
        if self.fuel == 0 {
            return Err(RuntimeError::Invalid(
                "WASM fuel limit must be greater than zero".into(),
            ));
        }
        if self.timeout_ms == 0 {
            return Err(RuntimeError::Invalid(
                "WASM timeout_ms limit must be greater than zero".into(),
            ));
        }
        Ok(())
    }
}

/// Where a capability package's execution comes from.
///
/// Legacy native manifests (for example `tron.computer-use`) omit `kind`;
/// deserialization treats a missing `kind` as [`BackendKind::Native`] and
/// accepts `{"executables": {...}, "args": [...]}` unchanged.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BackendEntrypoint {
    Native {
        /// Platform triple (or legacy `native`) to package-relative executable path.
        #[serde(default)]
        executables: BTreeMap<String, String>,
        #[serde(default)]
        args: Vec<String>,
    },
    Wasm {
        /// Package-relative path of the WASI Preview 2 component, ending in `.wasm`.
        module: String,
        /// Version of the `tron:capability` WIT contract the component implements.
        wit_version: String,
        #[serde(default)]
        limits: WasmLimits,
    },
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBackendEntrypoint {
    #[serde(default)]
    kind: Option<BackendKind>,
    #[serde(default)]
    executables: Option<BTreeMap<String, String>>,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    module: Option<String>,
    #[serde(default)]
    wit_version: Option<String>,
    #[serde(default)]
    limits: Option<WasmLimits>,
}

impl<'de> Deserialize<'de> for BackendEntrypoint {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;
        let raw = RawBackendEntrypoint::deserialize(deserializer)?;
        match raw.kind.unwrap_or(BackendKind::Native) {
            BackendKind::Native => {
                if raw.module.is_some() || raw.wit_version.is_some() || raw.limits.is_some() {
                    return Err(D::Error::custom(
                        "native backend must not declare wasm module fields",
                    ));
                }
                Ok(Self::Native {
                    executables: raw.executables.unwrap_or_default(),
                    args: raw.args.unwrap_or_default(),
                })
            }
            BackendKind::Wasm => {
                if raw.executables.is_some() || raw.args.is_some() {
                    return Err(D::Error::custom(
                        "wasm backend must not declare native executables or args",
                    ));
                }
                let module = raw
                    .module
                    .ok_or_else(|| D::Error::missing_field("module"))?;
                Ok(Self::Wasm {
                    module,
                    wit_version: raw.wit_version.unwrap_or_else(default_wit_version),
                    limits: raw.limits.unwrap_or_default(),
                })
            }
        }
    }
}

impl BackendEntrypoint {
    pub fn kind(&self) -> BackendKind {
        match self {
            Self::Native { .. } => BackendKind::Native,
            Self::Wasm { .. } => BackendKind::Wasm,
        }
    }

    /// Native executable map, absent for a WASM backend.
    pub fn executables(&self) -> Option<&BTreeMap<String, String>> {
        match self {
            Self::Native { executables, .. } => Some(executables),
            Self::Wasm { .. } => None,
        }
    }

    /// Legacy argument list, empty for a WASM backend.
    pub fn args(&self) -> &[String] {
        match self {
            Self::Native { args, .. } => args,
            Self::Wasm { .. } => &[],
        }
    }

    /// Package-relative executable for one platform key, when this is a native backend.
    pub fn native_executable(&self, platform: &str) -> Option<&str> {
        self.executables()?.get(platform).map(String::as_str)
    }

    /// Package-relative WASM module, when this is a WASM backend.
    pub fn wasm_module(&self) -> Option<&str> {
        match self {
            Self::Wasm { module, .. } => Some(module),
            Self::Native { .. } => None,
        }
    }

    /// Limits of a WASM backend.
    pub fn wasm_limits(&self) -> Option<&WasmLimits> {
        match self {
            Self::Wasm { limits, .. } => Some(limits),
            Self::Native { .. } => None,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageDependency {
    pub id: String,
    pub version: semver::VersionReq,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageDescriptor {
    pub id: String,
    pub title: String,
    pub plugin: String,
    pub entry: String,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default)]
    pub topics: Vec<String>,
}
/// Elicitation policy of one declared MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum McpElicitationPolicy {
    /// Interactive chats keep elicitation enabled; headless runs use
    /// `fallback_url` when one is declared.
    #[default]
    Auto,
    /// Never declare elicitation support.
    Disabled,
    /// Use `fallback_url` and disable elicitation whenever the run is headless.
    FallbackOnHeadless,
}

/// Whether SEP-2640 Skills exposed by one MCP server join the run context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpSkillsPolicy {
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for McpSkillsPolicy {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Authentication binding of one MCP server declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum McpAuthDeclaration {
    /// No authentication.
    None,
    /// Static bearer credential configured by the host (never in the manifest).
    BearerStatic,
    /// Bind to a connected external account of `account_kind`.
    ExternalAccount {
        #[serde(rename = "accountKind", alias = "account_kind")]
        account_kind: String,
        #[serde(default)]
        scopes: Vec<String>,
    },
    /// Standard MCP OAuth 2.1 discovery and dynamic client registration.
    #[serde(rename = "mcp_oauth")]
    McpOAuth {
        #[serde(default)]
        scopes: Vec<String>,
        #[serde(default)]
        resource: Option<String>,
        #[serde(rename = "clientId", alias = "client_id", default)]
        client_id: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpDeclaration {
    pub id: String,
    #[serde(flatten)]
    pub transport: McpDeclarationTransport,
    /// Non-interactive endpoint (for example Google's `/mcp/v1self`) used
    /// when elicitation is unavailable or the run is headless.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_url: Option<String>,
    /// Elicitation policy; absent behaves as [`McpElicitationPolicy::Auto`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elicitation: Option<McpElicitationPolicy>,
    /// SEP-2640 Skills policy; absent behaves as enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<McpSkillsPolicy>,
    /// Authentication binding; absent behaves as [`McpAuthDeclaration::None`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<McpAuthDeclaration>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
pub enum McpDeclarationTransport {
    Stdio {
        program: String,
        #[serde(default)]
        args: Vec<String>,
    },
    Http {
        url: String,
    },
}

/// HTTP verb of a declarative HTTP tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum DeclarativeHttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

/// Side-effect class of a declarative HTTP tool. `Query` tools are read-only;
/// `Command` tools mutate remote state and the host may ask for confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DeclarativeHttpOperationKind {
    #[default]
    Query,
    Command,
}

/// Mapping of one query/body parameter to tool input or a constant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclarativeHttpParameterMapping {
    /// JSON Pointer (for example `/query`) or a top-level field name in the
    /// validated tool input. Mutually exclusive with `constant`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    /// Fixed value independent of model input. Mutually exclusive with `input`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constant: Option<String>,
    /// Reject the call when an `input` mapping resolves to no value.
    #[serde(default)]
    pub required: bool,
}

/// Host-injected credential for a declarative HTTP tool. The secret never
/// enters model context and is only placed on the final outbound request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DeclarativeHttpCredentialBinding {
    /// Bearer token minted from a connected external account.
    ExternalAccount {
        #[serde(rename = "accountKind", alias = "account_kind")]
        account_kind: String,
        #[serde(default)]
        scopes: Vec<String>,
        #[serde(default = "default_true")]
        required: bool,
    },
    /// Host-managed encrypted variable injected into a request header.
    Variable {
        variable: String,
        #[serde(default = "default_authorization_header")]
        header: String,
        #[serde(default = "default_bearer_prefix")]
        prefix: String,
    },
}

/// Declarative remote REST tool materialized by the Tier 1 HTTP plugin. The
/// model never chooses the host: `url_template` and `allowed_hosts` are
/// provider-authored and validated before any request is issued.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeclarativeHttpToolDeclaration {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub method: DeclarativeHttpMethod,
    #[serde(alias = "url_template")]
    pub url_template: String,
    #[serde(alias = "allowed_hosts")]
    pub allowed_hosts: Vec<String>,
    #[serde(default, alias = "input_schema")]
    pub input_schema: serde_json::Value,
    #[serde(default, alias = "query_mapping")]
    pub query_mapping: BTreeMap<String, DeclarativeHttpParameterMapping>,
    #[serde(default, alias = "body_mapping")]
    pub body_mapping: BTreeMap<String, DeclarativeHttpParameterMapping>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(
        default = "default_http_response_limit_bytes",
        alias = "response_limit_bytes"
    )]
    pub response_limit_bytes: usize,
    #[serde(default)]
    pub credential: Option<DeclarativeHttpCredentialBinding>,
    #[serde(default, alias = "operation_kind")]
    pub operation_kind: DeclarativeHttpOperationKind,
    #[serde(default, alias = "call_name")]
    pub call_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityPackManifest {
    /// Inert provider-owned tool catalogue, including localized display resources.
    /// Publishing metadata never registers executors or grants tool permissions.
    #[serde(default)]
    pub tools: Vec<eliteforge_agent_core::ToolCatalogEntry>,
    pub manifest_version: u32,
    pub id: String,
    pub name: String,
    /// Provider-authored summary for catalog cards, keyed by locale tag
    /// (`zh-CN`, `en`). Hosts pick the closest match and fall back to the
    /// README or their own text when it is absent.
    #[serde(default)]
    pub description: BTreeMap<String, String>,
    /// Market category code the pack files under (for example
    /// `productivity`); hosts list locally imported packs under it too.
    #[serde(default)]
    pub category: Option<String>,
    /// Capability tier platform: `"any"` or a `<os>-<arch>` key such as
    /// `macos-aarch64`. Declared together with `runtime`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    /// Capability tier runtime class. Absent for legacy manifests written
    /// before the three-tier model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<PackRuntimeKind>,
    pub version: semver::Version,
    pub framework: semver::VersionReq,
    #[serde(default)]
    pub dependencies: Vec<PackageDependency>,
    #[serde(default)]
    pub backend: Option<BackendEntrypoint>,
    #[serde(default)]
    pub plugins: Vec<String>,
    #[serde(default)]
    pub extension_points: Vec<ExtensionContract>,
    #[serde(default)]
    pub implementations: Vec<ExtensionImplementation>,
    #[serde(default)]
    pub pages: Vec<PageDescriptor>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub mcp: Vec<McpDeclaration>,
    /// Declarative HTTP tool declarations materialized by the Tier 1 HTTP plugin.
    #[serde(default)]
    pub http_tools: Vec<DeclarativeHttpToolDeclaration>,
    #[serde(default)]
    pub resources: Vec<String>,
    #[serde(default)]
    pub permissions: Vec<String>,
    /// OAuth2 providers declared for this package's `framework.oauth2-engine` implementations.
    #[serde(default)]
    pub oauth2_providers: Vec<OAuth2ProviderSpec>,
    /// External account kinds and scopes the Host API may hand to this package.
    #[serde(default)]
    pub external_accounts: Vec<ExternalAccountRequirement>,
    #[serde(default)]
    pub config_schema: serde_json::Value,
}

/// Validates a capability tier platform value.
///
/// `"any"` marks a cross-platform pack. Everything else must be one of the
/// supported `<os>-<arch>` keys.
pub fn validate_platform(platform: &str) -> RuntimeResult<()> {
    if platform == "any" {
        return Ok(());
    }
    let Some((os, arch)) = platform.split_once('-') else {
        return Err(RuntimeError::Invalid(format!(
            "invalid capability platform `{platform}`: expected `any` or `<os>-<arch>`"
        )));
    };
    if !matches!(os, "macos" | "windows" | "linux" | "wsl") || !matches!(arch, "aarch64" | "x86_64")
    {
        return Err(RuntimeError::Invalid(format!(
            "invalid capability platform `{platform}`: expected one of macos/windows/linux/wsl with aarch64/x86_64"
        )));
    }
    Ok(())
}

pub fn validate_id(id: &str) -> RuntimeResult<()> {
    if id.is_empty()
        || id.starts_with('.')
        || id.len() > 128
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c))
    {
        return Err(RuntimeError::Invalid(format!(
            "invalid capability identity: {id}"
        )));
    }
    Ok(())
}
fn https_url(url: &str) -> RuntimeResult<()> {
    let parsed = reqwest::Url::parse(url).map_err(|e| RuntimeError::Invalid(e.to_string()))?;
    if parsed.scheme() != "https" {
        return Err(RuntimeError::Invalid(
            "OAuth2 endpoints must use https".into(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(RuntimeError::Invalid(
            "OAuth2 endpoints must not embed credentials".into(),
        ));
    }
    Ok(())
}
pub fn safe_relative(path: &str) -> RuntimeResult<std::path::PathBuf> {
    let path = std::path::Path::new(path);
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
        || path.to_string_lossy().contains('\\')
        || path.to_string_lossy().contains(':')
        || path.to_string_lossy().contains('\0')
        || path.components().any(|component| {
            let name = component.as_os_str().to_string_lossy();
            let stem = name
                .split('.')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            name.ends_with(['.', ' '])
                || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                || (stem.is_ascii()
                    && stem.len() == 4
                    && matches!(&stem[..3], "COM" | "LPT")
                    && matches!(stem.as_bytes()[3], b'1'..=b'9'))
        })
    {
        return Err(RuntimeError::Invalid(
            "resource must be a safe relative path".into(),
        ));
    }
    Ok(path.to_path_buf())
}
impl CapabilityPackManifest {
    pub fn validate(&self) -> RuntimeResult<()> {
        validate_id(&self.id)?;
        if self.manifest_version != 1
            || !self
                .framework
                .matches(&semver::Version::parse(env!("CARGO_PKG_VERSION")).expect("crate version"))
        {
            return Err(RuntimeError::Invalid(
                "unsupported manifest or framework version".into(),
            ));
        }
        self.validate_tier()?;
        for permission in &self.permissions {
            crate::permissions::validate_permission_entry(permission).map_err(|message| {
                RuntimeError::Invalid(format!(
                    "invalid manifest permission {permission:?}: {message}"
                ))
            })?;
        }
        let mut ids = std::collections::HashSet::new();
        for id in self
            .plugins
            .iter()
            .chain(self.implementations.iter().map(|v| &v.id))
            .chain(self.pages.iter().map(|v| &v.id))
            .chain(self.mcp.iter().map(|v| &v.id))
        {
            validate_id(id)?;
            if !ids.insert(id) {
                return Err(RuntimeError::Invalid(format!(
                    "duplicate contribution: {id}"
                )));
            }
        }
        let mut tool_ids = std::collections::HashSet::new();
        let mut call_names = std::collections::HashSet::new();
        for tool in &self.tools {
            validate_id(&tool.descriptor.id)?;
            if tool.descriptor.call_name.is_empty()
                || !tool_ids.insert(&tool.descriptor.id)
                || !call_names.insert(&tool.descriptor.call_name)
            {
                return Err(RuntimeError::Invalid(
                    "duplicate or invalid tool catalog identity".into(),
                ));
            }
        }
        let mut contracts = std::collections::HashSet::new();
        for contract in &self.extension_points {
            validate_id(&contract.id)?;
            if (contract.owner != self.id && !self.plugins.contains(&contract.owner))
                || contract.id.starts_with("framework.")
                || !contracts.insert(&contract.id)
            {
                return Err(RuntimeError::Invalid(
                    "extension contracts must belong to their defining capability package".into(),
                ));
            }
        }
        for implementation in &self.implementations {
            validate_id(&implementation.extension)?;
            for dependency in &implementation.dependencies {
                validate_id(dependency)?;
            }
        }
        for mcp in &self.mcp {
            match &mcp.transport {
                McpDeclarationTransport::Stdio { program, .. } => {
                    safe_relative(program)?;
                    if mcp.fallback_url.is_some() {
                        return Err(RuntimeError::Invalid(format!(
                            "stdio MCP declaration {} must not declare fallback_url; fallback_url is only valid for http transport",
                            mcp.id
                        )));
                    }
                }
                McpDeclarationTransport::Http { url } => {
                    validate_mcp_url(url)?;
                    if let Some(fallback) = &mcp.fallback_url {
                        validate_mcp_url(fallback)?;
                    }
                }
            }
            if let Some(McpAuthDeclaration::ExternalAccount { account_kind, .. }) = &mcp.auth {
                validate_id(account_kind)?;
            }
        }
        let mut http_tool_ids = std::collections::HashSet::new();
        for tool in &self.http_tools {
            validate_http_tool(tool)?;
            // Declarative tools name one variable statically; it must still be
            // covered by an explicit `variable.use:<key>` manifest permission so
            // manifest validation and the WASM runtime enforce the same
            // allowlist. The managed HTTP plugin repeats this check at install.
            if let Some(DeclarativeHttpCredentialBinding::Variable { variable, .. }) =
                &tool.credential
            {
                let variable = variable.trim();
                if !crate::wasm::variable_use_permitted(
                    self.permissions.iter().map(String::as_str),
                    variable,
                ) {
                    return Err(RuntimeError::Invalid(format!(
                        "HTTP tool {} variable credential `{variable}` requires manifest permission `variable.use:{variable}`",
                        tool.id
                    )));
                }
            }
            if !http_tool_ids.insert(&tool.id) {
                return Err(RuntimeError::Invalid(format!(
                    "duplicate HTTP tool declaration: {}",
                    tool.id
                )));
            }
        }
        let mut providers = std::collections::HashSet::new();
        for provider in &self.oauth2_providers {
            validate_id(&provider.id)?;
            validate_id(&provider.account_kind)?;
            if !providers.insert(&provider.id) {
                return Err(RuntimeError::Invalid(
                    "duplicate OAuth2 provider declaration".into(),
                ));
            }
            if !provider.client_id.trim().is_empty() {
                return Err(RuntimeError::Invalid(
                    "OAuth2 provider manifests must not embed clientId; credentials are supplied by the host"
                        .into(),
                ));
            }
            if provider.client_secret.is_some() {
                return Err(RuntimeError::Invalid(
                    "OAuth2 provider manifests must not embed clientSecret; credentials are supplied by the host"
                        .into(),
                ));
            }
            for url in [
                Some(&provider.authorization_url),
                Some(&provider.token_url),
                provider.revocation_url.as_ref(),
                provider.userinfo_url.as_ref(),
            ]
            .into_iter()
            .flatten()
            {
                https_url(url)?;
            }
        }
        let mut account_kinds = std::collections::HashSet::new();
        for requirement in &self.external_accounts {
            validate_id(&requirement.account_kind)?;
            if !account_kinds.insert(&requirement.account_kind) {
                return Err(RuntimeError::Invalid(
                    "duplicate external account requirement".into(),
                ));
            }
            if requirement.required && requirement.scopes.is_empty() {
                return Err(RuntimeError::Invalid(
                    "required external accounts must declare scopes".into(),
                ));
            }
        }
        let mut dependencies = std::collections::HashSet::new();
        for dependency in &self.dependencies {
            validate_id(&dependency.id)?;
            if dependency.id == self.id || !dependencies.insert(&dependency.id) {
                return Err(RuntimeError::Invalid(
                    "self or duplicate package dependency".into(),
                ));
            }
        }
        if let Some(BackendEntrypoint::Native { executables, .. }) = &self.backend
            && executables.is_empty()
        {
            return Err(RuntimeError::Invalid(
                "backend must declare a platform executable".into(),
            ));
        }
        for path in self
            .skills
            .iter()
            .map(String::as_str)
            .chain(self.resources.iter().map(String::as_str))
            .chain(self.pages.iter().map(|p| p.entry.as_str()))
            .chain(
                self.backend
                    .iter()
                    .flat_map(|b| b.executables().into_iter().flat_map(|map| map.values()))
                    .map(String::as_str),
            )
            .chain(self.backend.iter().filter_map(|b| b.wasm_module()))
        {
            safe_relative(path)?;
        }
        if !self.implementations.is_empty() && self.backend.is_none() {
            return Err(RuntimeError::Invalid(
                "external implementations require a backend".into(),
            ));
        }
        Ok(())
    }

    /// Validates the additive three-tier model while keeping legacy manifests
    /// (no `platform` and no `runtime`) valid.
    fn validate_tier(&self) -> RuntimeResult<()> {
        match (self.platform.as_deref(), self.runtime) {
            (None, None) => {
                if matches!(self.backend, Some(BackendEntrypoint::Wasm { .. })) {
                    return Err(RuntimeError::Invalid(
                        "a wasm backend requires runtime: wasm and platform: any".into(),
                    ));
                }
                Ok(())
            }
            (Some(platform), Some(runtime)) => {
                validate_platform(platform)?;
                match runtime {
                    PackRuntimeKind::Declarative => {
                        if platform != "any" {
                            return Err(RuntimeError::Invalid(
                                "declarative packs require platform: any".into(),
                            ));
                        }
                        if self.backend.is_some() {
                            return Err(RuntimeError::Invalid(
                                "declarative packs must not declare a backend".into(),
                            ));
                        }
                    }
                    PackRuntimeKind::Wasm => {
                        if platform != "any" {
                            return Err(RuntimeError::Invalid(
                                "wasm packs require platform: any".into(),
                            ));
                        }
                        if !self.implementations.is_empty() {
                            return Err(RuntimeError::Invalid(
                                "wasm packs must not declare implementations".into(),
                            ));
                        }
                        let Some(BackendEntrypoint::Wasm {
                            module,
                            wit_version,
                            limits,
                        }) = &self.backend
                        else {
                            return Err(RuntimeError::Invalid(
                                "wasm packs require a wasm backend entrypoint".into(),
                            ));
                        };
                        if !module.ends_with(".wasm") {
                            return Err(RuntimeError::Invalid(
                                "wasm backend module must end with .wasm".into(),
                            ));
                        }
                        safe_relative(module)?;
                        if wit_version.trim().is_empty() {
                            return Err(RuntimeError::Invalid(
                                "wasm backend must declare a wit_version".into(),
                            ));
                        }
                        limits.validate()?;
                    }
                    PackRuntimeKind::Native => {
                        if platform == "any" {
                            return Err(RuntimeError::Invalid(
                                "native packs require a concrete platform, not any".into(),
                            ));
                        }
                        let Some(BackendEntrypoint::Native { executables, .. }) = &self.backend
                        else {
                            return Err(RuntimeError::Invalid(
                                "native packs require a native backend entrypoint".into(),
                            ));
                        };
                        if executables.is_empty() {
                            return Err(RuntimeError::Invalid(
                                "native backend must declare at least one platform executable"
                                    .into(),
                            ));
                        }
                    }
                }
                Ok(())
            }
            _ => Err(RuntimeError::Invalid(
                "platform and runtime must be declared together".into(),
            )),
        }
    }
}

fn validate_mcp_url(url: &str) -> RuntimeResult<()> {
    let url = reqwest::Url::parse(url).map_err(|e| RuntimeError::Invalid(e.to_string()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(RuntimeError::Invalid("unsupported MCP URL".into()));
    }
    Ok(())
}

fn validate_http_tool(tool: &DeclarativeHttpToolDeclaration) -> RuntimeResult<()> {
    validate_id(&tool.id)?;
    if tool.name.trim().is_empty() {
        return Err(RuntimeError::Invalid(
            "HTTP tool must declare a name".into(),
        ));
    }
    if tool.allowed_hosts.is_empty() {
        return Err(RuntimeError::Invalid(format!(
            "HTTP tool {} must declare allowedHosts",
            tool.id
        )));
    }
    let mut allowed = std::collections::HashSet::new();
    for host in &tool.allowed_hosts {
        let host = host.trim();
        if host.is_empty()
            || host.contains('/')
            || host.contains(':')
            || host.contains('@')
            || host.contains('*')
            || host.chars().any(char::is_whitespace)
        {
            return Err(RuntimeError::Invalid(format!(
                "HTTP tool {} allowedHosts must contain bare host names",
                tool.id
            )));
        }
        allowed.insert(host.to_ascii_lowercase());
    }
    let url = reqwest::Url::parse(&tool.url_template).map_err(|error| {
        RuntimeError::Invalid(format!(
            "HTTP tool {} has an invalid urlTemplate: {error}",
            tool.id
        ))
    })?;
    if url.scheme() != "https" {
        return Err(RuntimeError::Invalid(format!(
            "HTTP tool {} urlTemplate must use https",
            tool.id
        )));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(RuntimeError::Invalid(format!(
            "HTTP tool {} urlTemplate must not embed credentials",
            tool.id
        )));
    }
    let host = url.host_str().ok_or_else(|| {
        RuntimeError::Invalid(format!("HTTP tool {} urlTemplate has no host", tool.id))
    })?;
    if !allowed.contains(&host.to_ascii_lowercase()) {
        return Err(RuntimeError::Invalid(format!(
            "HTTP tool {} urlTemplate host {host} is not listed in allowedHosts",
            tool.id
        )));
    }
    if !tool.input_schema.is_null() && !tool.input_schema.is_object() {
        return Err(RuntimeError::Invalid(format!(
            "HTTP tool {} inputSchema must be a JSON object",
            tool.id
        )));
    }
    if tool.response_limit_bytes == 0 || tool.response_limit_bytes > MAX_HTTP_RESPONSE_LIMIT_BYTES {
        return Err(RuntimeError::Invalid(format!(
            "HTTP tool {} responseLimitBytes must be between 1 and {MAX_HTTP_RESPONSE_LIMIT_BYTES}",
            tool.id
        )));
    }
    for header in tool.headers.keys() {
        let name = header.trim().to_ascii_lowercase();
        if name.is_empty()
            || name
                .bytes()
                .any(|byte| !(byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'))
        {
            return Err(RuntimeError::Invalid(format!(
                "HTTP tool {} has an invalid header name `{header}`",
                tool.id
            )));
        }
        let header_name =
            reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                RuntimeError::Invalid(format!(
                    "HTTP tool {} has an invalid header name `{header}`",
                    tool.id
                ))
            })?;
        if crate::is_forbidden_request_header(&header_name) {
            return Err(RuntimeError::Invalid(format!(
                "HTTP tool {} may not set header `{name}` directly; use a credential binding",
                tool.id
            )));
        }
    }
    for (section, mapping) in [
        ("queryMapping", &tool.query_mapping),
        ("bodyMapping", &tool.body_mapping),
    ] {
        for (key, value) in mapping {
            if key.trim().is_empty() {
                return Err(RuntimeError::Invalid(format!(
                    "HTTP tool {} {section} has an empty key",
                    tool.id
                )));
            }
            match (value.input.as_deref(), value.constant.as_deref()) {
                (Some(input), None) if !input.trim().is_empty() => {}
                (None, Some(_)) => {}
                _ => {
                    return Err(RuntimeError::Invalid(format!(
                        "HTTP tool {} {section} entry `{key}` must set exactly one of input or constant",
                        tool.id
                    )));
                }
            }
        }
    }
    if let Some(credential) = &tool.credential {
        match credential {
            DeclarativeHttpCredentialBinding::ExternalAccount {
                account_kind,
                scopes,
                required,
            } => {
                validate_id(account_kind)?;
                if *required && scopes.is_empty() {
                    return Err(RuntimeError::Invalid(format!(
                        "HTTP tool {} required external account credential must declare scopes",
                        tool.id
                    )));
                }
            }
            DeclarativeHttpCredentialBinding::Variable {
                variable, header, ..
            } => {
                if variable.trim().is_empty() || header.trim().is_empty() {
                    return Err(RuntimeError::Invalid(format!(
                        "HTTP tool {} variable credential requires a variable name and header",
                        tool.id
                    )));
                }
                crate::wasm::validate_variable_use_name(variable).map_err(|message| {
                    RuntimeError::Invalid(format!(
                        "HTTP tool {} variable credential: {message}",
                        tool.id
                    ))
                })?;
                let header_name = reqwest::header::HeaderName::from_bytes(
                    header.trim().as_bytes(),
                )
                .map_err(|_| {
                    RuntimeError::Invalid(format!(
                        "HTTP tool {} variable credential has an invalid header name `{header}`",
                        tool.id
                    ))
                })?;
                // Host-injected credential headers may be end-to-end headers
                // such as Authorization or Cookie, but never framing/hop-by-hop
                // headers. Static headers keep the stricter guard above.
                if crate::is_forbidden_credential_header(&header_name) {
                    return Err(RuntimeError::Invalid(format!(
                        "HTTP tool {} variable credential may not use transport/framing header `{header}`",
                        tool.id
                    )));
                }
            }
        }
    }
    Ok(())
}
/// Stable built-in protocol contracts, independent of Rust TypeId and source paths.
pub fn framework_extension_contracts() -> Vec<ExtensionContract> {
    use ExtensionCategory::*;
    let groups = [
        (Execution, vec!["agent-loop"]),
        (
            Model,
            vec![
                "chat-model",
                "model-discovery",
                "model-selection",
                "token-estimator",
                "embedding",
                "rerank",
                "image",
                "video",
                "speech-recognition",
                "speech-synthesis",
                "realtime",
                "content-detection",
            ],
        ),
        (Tools, vec!["tool-provider", "tool-policy"]),
        (Account, vec!["oauth2-engine"]),
        (
            Context,
            vec![
                "context-provider",
                "context-contributor",
                "context-assembler",
                "context-budget",
                "context-reducer",
                "skills",
                "long-term-memory",
            ],
        ),
        (
            Storage,
            vec!["conversation-store", "state-store", "interaction-store"],
        ),
        (
            Middleware,
            vec![
                "run-middleware",
                "model-middleware",
                "tool-middleware",
                "lifecycle-hook",
            ],
        ),
        (Observation, vec!["event-sink", "run-output"]),
    ];
    let mut contracts: Vec<_> = groups
        .into_iter()
        .flat_map(|(category, ids)| {
            ids.into_iter().map(move |id| ExtensionContract {
                id: format!("framework.{id}"),
                owner: "framework".into(),
                version: semver::Version::new(1, 0, 0),
                category: category.clone(),
                multiplicity: if matches!(
                    id,
                    "conversation-store" | "state-store" | "interaction-store" | "long-term-memory"
                ) {
                    Multiplicity::Single
                } else {
                    Multiplicity::Multiple
                },
            })
        })
        .collect();
    for id in ["context.summary-store", "context.artifact-store"] {
        contracts.push(ExtensionContract {
            id: id.into(),
            owner: "context".into(),
            version: semver::Version::new(1, 0, 0),
            category: Storage,
            multiplicity: Multiplicity::Single,
        });
    }
    contracts
}
