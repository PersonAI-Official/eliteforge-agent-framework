//! Target-independent model types and permission parsing for Tier 2b WASM
//! capability packages.
//!
//! These types exist even when the `wasm-runtime` Cargo feature is disabled so
//! hosts can inspect manifests, gate compatibility and surface a clear
//! "sandbox not compiled in" error.

use std::{collections::BTreeSet, sync::Arc};

use eliteforge_agent_core::{ToolOperationKind, ToolOutput};
use serde_json::Value;

use crate::{
    CapabilityPackManifest, ExternalAccountRequirement, HttpVariableProvider, RuntimeError,
    RuntimeResult, WasmLimits,
};

/// Message returned when a WASM backend is invoked but the host was built
/// without the optional sandbox.
pub const WASM_UNAVAILABLE: &str = "this host was built without the wasm-runtime feature; rebuild with --features wasm-runtime to execute Tier 2b WASM capability packages";

/// Manifest permission enabling `tron:capability/http` host calls.
pub const WASM_HTTP_REQUEST_PERMISSION: &str = "http.request";
/// Prefix of a manifest permission entry that allowlists one outbound host.
/// Example: `http.host:api.example.com`. Wildcards are rejected.
pub const WASM_HTTP_HOST_PERMISSION_PREFIX: &str = "http.host:";
/// Prefix of a manifest permission entry that allowlists one host-managed
/// encrypted variable for credential injection: `variable.use:<key>`.
/// Wildcards are rejected and names are matched exactly (case-sensitive).
pub const WASM_VARIABLE_USE_PERMISSION_PREFIX: &str = "variable.use:";
/// Manifest permission enabling redacted external-account summary queries and
/// external-account credential injection for the HTTP host import.
pub const WASM_EXTERNAL_ACCOUNT_PERMISSION: &str = "external_account.list";
/// Alias accepted for external-account credential injection.
pub const WASM_EXTERNAL_ACCOUNT_ACQUIRE_PERMISSION: &str = "external_account.acquire";
/// Manifest permission enabling the package-isolated KV read operations.
pub const WASM_STORAGE_READ_PERMISSION: &str = "storage.read";
/// Manifest permission enabling the package-isolated KV write operations.
pub const WASM_STORAGE_WRITE_PERMISSION: &str = "storage.write";
/// Manifest permission enabling structured, redacted guest logging.
pub const WASM_LOG_WRITE_PERMISSION: &str = "log.write";

/// Fixed per-request response cap of the WASM host HTTP import.
pub const WASM_HTTP_MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum wall-clock timeout a guest may request for one host HTTP call.
pub const WASM_HTTP_MAX_TIMEOUT_MS: u64 = 60_000;
/// Maximum size of one storage value written through the host import.
pub const WASM_STORAGE_MAX_VALUE_BYTES: usize = 64 * 1024;
/// Maximum number of storage keys exposed to a guest.
pub const WASM_STORAGE_MAX_KEYS: usize = 1024;
/// Maximum guest log message length accepted by the host.
pub const WASM_LOG_MAX_MESSAGE_BYTES: usize = 4096;

/// One tool advertised by the guest `tool-provider.list-tools` export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmToolDefinition {
    pub name: String,
    pub description: String,
    /// JSON Schema object (draft 2020-12); validated by the host before use.
    pub input_schema: Value,
    pub operation_kind: ToolOperationKind,
}

/// Outcome of a guest `call-tool` export.
#[derive(Debug, Clone, PartialEq)]
pub struct WasmToolCallResult {
    pub output: String,
    pub structured: Option<Value>,
}

impl WasmToolCallResult {
    /// Convert a guest result into the framework's tool output value.
    pub fn into_tool_output(self) -> ToolOutput {
        let mut output = ToolOutput::text(self.output);
        output.structured = self.structured;
        output
    }
}

/// Validate the bare host part of an `http.host:<host>` permission.
pub fn validate_http_host_permission(host: &str) -> Result<(), String> {
    let host = host.trim().trim_end_matches('.');
    if host.is_empty()
        || host.contains('/')
        || host.contains('@')
        || host.contains('*')
        || host.contains(' ')
        || host.contains(':')
    {
        return Err(
            "http.host permission must name a bare host (for example http.host:api.example.com)"
                .into(),
        );
    }
    Ok(())
}

/// Validate a variable key used in `variable.use:<key>`. Mirrors the host
/// variable-key rules: ASCII letters, digits, `_`, `-` or `.`, at most 128
/// characters. Wildcards are not accepted.
pub fn validate_variable_use_name(name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty()
        || name.len() > 128
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(
            "variable.use permission must name one variable key using ASCII letters, digits, '_', '-' or '.'"
                .into(),
        );
    }
    Ok(())
}

/// Validate one `manifest.permissions` entry. This is shared by manifest
/// validation and the WASM runtime so both accept/reject the same allowlist
/// syntax. Unknown entries are accepted for compatibility; recognized host and
/// variable allowlist entries must be well formed.
pub fn validate_permission_entry(entry: &str) -> Result<(), String> {
    let entry = entry.trim();
    if let Some(host) = entry.strip_prefix(WASM_HTTP_HOST_PERMISSION_PREFIX) {
        validate_http_host_permission(host)?;
    } else if let Some(variable) = entry.strip_prefix(WASM_VARIABLE_USE_PERMISSION_PREFIX) {
        validate_variable_use_name(variable)?;
    }
    Ok(())
}

/// True when `manifest.permissions` contains an exact `variable.use:<key>`
/// entry for `variable`.
pub fn variable_use_permitted<'a>(
    permissions: impl IntoIterator<Item = &'a str>,
    variable: &str,
) -> bool {
    permissions.into_iter().any(|entry| {
        entry
            .trim()
            .strip_prefix(WASM_VARIABLE_USE_PERMISSION_PREFIX)
            .map(str::trim)
            == Some(variable)
    })
}

/// Parsed manifest permissions for one WASM sandbox.
///
/// Only explicitly listed hosts are reachable; wildcard entries are rejected.
/// Host-managed variables are injected only when the exact key is allowlisted
/// by a `variable.use:<key>` permission. The guest never receives raw
/// credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WasmPermissions {
    pub http_request: bool,
    pub allowed_hosts: BTreeSet<String>,
    /// Host-managed variable keys explicitly allowlisted for credential
    /// injection by `variable.use:<key>` manifest permissions.
    pub allowed_variables: BTreeSet<String>,
    pub external_account: bool,
    pub storage_read: bool,
    pub storage_write: bool,
    pub log_write: bool,
}

impl WasmPermissions {
    /// Parse `manifest.permissions` entries. Unknown entries are ignored so a
    /// manifest can also list unrelated host capabilities.
    pub fn from_manifest(manifest: &CapabilityPackManifest) -> RuntimeResult<Self> {
        let mut permissions = Self::default();
        for entry in &manifest.permissions {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            if entry == WASM_HTTP_REQUEST_PERMISSION {
                permissions.http_request = true;
            } else if let Some(host) = entry.strip_prefix(WASM_HTTP_HOST_PERMISSION_PREFIX) {
                validate_http_host_permission(host).map_err(|message| {
                    RuntimeError::Invalid(format!("{message} (got `{entry}`)"))
                })?;
                let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
                permissions.allowed_hosts.insert(host);
            } else if let Some(variable) = entry.strip_prefix(WASM_VARIABLE_USE_PERMISSION_PREFIX) {
                validate_variable_use_name(variable).map_err(|message| {
                    RuntimeError::Invalid(format!("{message} (got `{entry}`)"))
                })?;
                permissions
                    .allowed_variables
                    .insert(variable.trim().to_owned());
            } else if entry == WASM_EXTERNAL_ACCOUNT_PERMISSION
                || entry == WASM_EXTERNAL_ACCOUNT_ACQUIRE_PERMISSION
            {
                permissions.external_account = true;
            } else if entry == WASM_STORAGE_READ_PERMISSION {
                permissions.storage_read = true;
            } else if entry == WASM_STORAGE_WRITE_PERMISSION {
                permissions.storage_write = true;
            } else if entry == WASM_LOG_WRITE_PERMISSION {
                permissions.log_write = true;
            }
        }
        // Declaring an allowed host is an explicit grant even if the author
        // omitted the generic marker.
        if !permissions.allowed_hosts.is_empty() {
            permissions.http_request = true;
        }
        Ok(permissions)
    }

    /// True when `variable.use:<key>` explicitly allowlists `variable`.
    pub fn allows_variable(&self, variable: &str) -> bool {
        self.allowed_variables.contains(variable)
    }
}

/// Log severity for `tron:capability/log`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WasmLogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

/// One structured, already-redacted guest log record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmLogRecord {
    pub level: WasmLogLevel,
    pub message: String,
    pub fields: Vec<(String, String)>,
}

/// Host log sink for guest `log.write` host calls. The default sink writes a
/// single structured JSON line to stderr.
pub trait WasmLogSink: Send + Sync {
    fn log(&self, record: &WasmLogRecord);
}

/// Default sink: structured JSON on stderr (never enables guest-controlled
/// format strings).
#[derive(Debug, Clone, Copy, Default)]
pub struct StderrWasmLogSink;

impl WasmLogSink for StderrWasmLogSink {
    fn log(&self, record: &WasmLogRecord) {
        let level = match record.level {
            WasmLogLevel::Debug => "debug",
            WasmLogLevel::Info => "info",
            WasmLogLevel::Warn => "warn",
            WasmLogLevel::Error => "error",
        };
        let line = serde_json::json!({
            "kind": "wasm_capability_log",
            "level": level,
            "message": record.message,
            "fields": record.fields,
        });
        eprintln!("{line}");
    }
}

/// Host configuration for one WASM sandbox instance.
#[derive(Clone)]
pub struct WasmSandboxConfig {
    pub pack_id: String,
    pub permissions: WasmPermissions,
    pub external_accounts: Vec<ExternalAccountRequirement>,
    pub limits: WasmLimits,
    /// Host-only opt-in for local loopback fixtures; never read from manifest.
    pub allow_loopback: bool,
    pub log_sink: Arc<dyn WasmLogSink>,
    pub variable_provider: Option<Arc<dyn HttpVariableProvider>>,
}

impl std::fmt::Debug for WasmSandboxConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmSandboxConfig")
            .field("pack_id", &self.pack_id)
            .field("permissions", &self.permissions)
            .field("external_accounts", &self.external_accounts)
            .field("limits", &self.limits)
            .field("allow_loopback", &self.allow_loopback)
            .finish()
    }
}

impl WasmSandboxConfig {
    /// Derive sandbox configuration from a validated manifest.
    pub fn from_manifest(manifest: &CapabilityPackManifest) -> RuntimeResult<Self> {
        let backend = manifest.backend.as_ref().ok_or_else(|| {
            RuntimeError::Invalid("this capability package has no backend".into())
        })?;
        let limits = backend
            .wasm_limits()
            .ok_or_else(|| {
                RuntimeError::Invalid(
                    "WASM sandbox configuration requires backend.kind == wasm".into(),
                )
            })?
            .clone();
        if limits.memory_mib == 0 || limits.memory_mib > crate::MAX_WASM_MEMORY_MIB {
            return Err(RuntimeError::Invalid(format!(
                "WASM memory limit must be between 1 and {} MiB",
                crate::MAX_WASM_MEMORY_MIB
            )));
        }
        if limits.fuel == 0 {
            return Err(RuntimeError::Invalid(
                "WASM fuel limit must be greater than zero".into(),
            ));
        }
        if limits.timeout_ms == 0 {
            return Err(RuntimeError::Invalid(
                "WASM timeout limit must be greater than zero".into(),
            ));
        }
        Ok(Self {
            pack_id: manifest.id.clone(),
            permissions: WasmPermissions::from_manifest(manifest)?,
            external_accounts: manifest.external_accounts.clone(),
            limits,
            allow_loopback: false,
            log_sink: Arc::new(StderrWasmLogSink),
            variable_provider: None,
        })
    }

    pub fn with_allow_loopback(mut self, allow: bool) -> Self {
        self.allow_loopback = allow;
        self
    }

    pub fn with_log_sink(mut self, sink: Arc<dyn WasmLogSink>) -> Self {
        self.log_sink = sink;
        self
    }

    pub fn with_variable_provider(mut self, provider: Arc<dyn HttpVariableProvider>) -> Self {
        self.variable_provider = Some(provider);
        self
    }

    /// True when `account_kind` is declared by the manifest.
    pub fn declares_account(&self, account_kind: &str) -> bool {
        self.external_accounts
            .iter()
            .any(|requirement| requirement.account_kind == account_kind)
    }
}
