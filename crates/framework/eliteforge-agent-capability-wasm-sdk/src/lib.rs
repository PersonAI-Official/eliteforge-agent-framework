//! Rust SDK for Tier 2b WASI Preview 2 capability packages.
//!
//! A Tier 2b package is a single `wasm32-wasip2` component that implements the
//! `tron:capability@1.0.0` WIT world exported by
//! `eliteforge-agent-capability-runtime/wit/tron-capability.wit`. The host
//! sandboxes the component with wasmtime (fuel, epoch timeout, linear-memory
//! limits, no filesystem and no inherited environment) and exposes the
//! guest-exported `tool-provider` as ordinary in-process tools.
//!
//! Minimal package:
//!
//! ```ignore
//! use eliteforge_agent_capability_wasm_sdk::*;
//!
//! #[derive(Default)]
//! struct MyPack;
//!
//! impl CapabilityPackage for MyPack {
//!     fn list_tools(&self) -> Result<Vec<ToolDefinition>, String> {
//!         Ok(vec![ToolDefinition {
//!             name: "echo".into(),
//!             description: "Echo a message".into(),
//!             input_schema: r#"{"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false}"#.into(),
//!             operation_kind: OperationKind::Query,
//!         }])
//!     }
//!     fn call_tool(&self, name: &str, arguments_json: &str) -> Result<ToolResult, ToolError> {
//!         let args: serde_json::Value = serde_json::from_str(arguments_json)
//!             .map_err(|e| ToolError::failed(e.to_string()))?;
//!         Ok(ToolResult::text(args["text"].as_str().unwrap_or_default()))
//!     }
//! }
//!
//! export_capability!(MyPack);
//! ```
//!
//! Build the package with `cargo build --target wasm32-wasip2 --release` and
//! ship the resulting `.wasm` under `wasm/<pack>.wasm` in a manifest with
//! `"platform": "any"`, `"runtime": "wasm"` and
//! `"backend": {"kind": "wasm", "module": "wasm/<pack>.wasm", "wit_version": "1.0.0"}`.
//! The scaffold helper writes that layout for you.

#![cfg_attr(target_arch = "wasm32", allow(dead_code))]

/// Version of the `tron:capability` WIT contract implemented by this SDK.
pub const WIT_VERSION: &str = "1.0.0";

/// WIT package name understood by the Tier 2b host sandbox.
pub const WIT_PACKAGE: &str = "tron:capability@1.0.0";

/// Generated guest bindings for the `tron:capability@1.0.0` world.
///
/// Only available when compiling for a WASM target; host builds use the plain
/// Rust model types re-exported at the crate root.
#[cfg(target_arch = "wasm32")]
pub mod bindings {
    wit_bindgen::generate!({
        path: "../eliteforge-agent-capability-runtime/wit",
        world: "capability",
        pub_export_macro: true,
        generate_all,
    });
}

/// Side-effect class declared for a guest tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OperationKind {
    #[default]
    Query,
    Command,
}

/// One tool exported by the guest `tool-provider`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDefinition {
    /// Stable tool name unique inside the package.
    pub name: String,
    pub description: String,
    /// JSON Schema (draft 2020-12) serialized as a JSON string.
    pub input_schema: String,
    pub operation_kind: OperationKind,
}

/// Successful result of a `call-tool` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResult {
    /// Model-facing text content.
    pub output: String,
    /// Optional structured JSON payload serialized as a JSON string.
    pub structured: Option<String>,
}

impl ToolResult {
    pub fn text(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            structured: None,
        }
    }
    pub fn json(value: serde_json::Value) -> Self {
        let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
        Self {
            output: text,
            structured: Some(value.to_string()),
        }
    }
    pub fn with_structured(mut self, value: serde_json::Value) -> Self {
        self.structured = Some(value.to_string());
        self
    }
}

/// Structured failure returned by `call-tool`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolError {
    pub message: String,
    /// True when the operation may already have produced side effects and must
    /// not be retried automatically.
    pub indeterminate: bool,
}

impl ToolError {
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            indeterminate: false,
        }
    }
    pub fn indeterminate(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            indeterminate: true,
        }
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ToolError {}

/// Implement this trait on your component type and export it with
/// [`export_capability!`].
pub trait CapabilityPackage: Default + Send + Sync + 'static {
    /// Return the model-visible tool inventory. Called by the host on each run
    /// lease (and must be deterministic).
    fn list_tools(&self) -> Result<Vec<ToolDefinition>, String>;
    /// Invoke one tool. `arguments_json` is the JSON-encoded arguments object
    /// already validated by the host against the matching input schema.
    fn call_tool(&self, name: &str, arguments_json: &str) -> Result<ToolResult, ToolError>;
}

/// Export a [`CapabilityPackage`] implementation as the component's
/// `tron:capability/tool-provider` guest.
///
/// The type must implement `Default + CapabilityPackage`.
#[cfg(target_arch = "wasm32")]
#[macro_export]
macro_rules! export_capability {
    ($ty:ident) => {
        impl $crate::bindings::exports::tron::capability::tool_provider::Guest for $ty {
            fn list_tools(
            ) -> Result<Vec<$crate::bindings::tron::capability::types::ToolDefinition>, String>
            {
                <$ty as $crate::CapabilityPackage>::list_tools(&<$ty>::default()).map(|tools| {
                    tools
                        .into_iter()
                        .map(|tool| $crate::bindings::tron::capability::types::ToolDefinition {
                            name: tool.name,
                            description: tool.description,
                            input_schema: tool.input_schema,
                            operation_kind: match tool.operation_kind {
                                $crate::OperationKind::Query => {
                                    $crate::bindings::tron::capability::types::OperationKind::Query
                                }
                                $crate::OperationKind::Command => {
                                    $crate::bindings::tron::capability::types::OperationKind::Command
                                }
                            },
                        })
                        .collect()
                })
            }

            fn call_tool(
                name: String,
                arguments_json: String,
            ) -> Result<
                $crate::bindings::tron::capability::types::ToolResult,
                $crate::bindings::tron::capability::types::ToolError,
            > {
                <$ty as $crate::CapabilityPackage>::call_tool(
                    &<$ty>::default(),
                    &name,
                    &arguments_json,
                )
                .map(|result| $crate::bindings::tron::capability::types::ToolResult {
                    output: result.output,
                    structured: result.structured,
                })
                .map_err(|error| $crate::bindings::tron::capability::types::ToolError {
                    message: error.message,
                    indeterminate: error.indeterminate,
                })
            }
        }

        $crate::bindings::export!($ty with_types_in $crate::bindings);
    };
}

/// Typed guest-side bindings and convenience wrappers for the four host
/// imports. All calls are mediated by the host sandbox: `http` enforces the
/// manifest allowlist and injects credentials, `external-account` yields
/// redacted summaries only, `storage` is package-isolated and `log` is
/// structured and secret-redacted.
///
/// Only available when compiling for a WASM target.
#[cfg(target_arch = "wasm32")]
pub mod host {
    pub use crate::bindings::tron::capability::types::{
        AccountSummary, CredentialBinding, ExternalAccountCredential, HttpMethod, HttpRequest,
        HttpResponse, LogLevel, LogRecord, VariableCredential,
    };
    pub use crate::bindings::tron::capability::{external_account, http, log, storage};

    /// Issue a guarded `GET` request (allowlisted hosts only; no redirects).
    pub fn http_get(url: &str) -> Result<HttpResponse, String> {
        http::request(&HttpRequest {
            method: HttpMethod::Get,
            url: url.to_owned(),
            headers: Vec::new(),
            body: None,
            timeout_ms: None,
            credential: None,
        })
    }

    /// Issue a guarded `POST` with a JSON body; `credential` is resolved by the
    /// host and injected on the final outbound request.
    pub fn http_post_json(
        url: &str,
        body_json: &str,
        credential: Option<CredentialBinding>,
    ) -> Result<HttpResponse, String> {
        http::request(&HttpRequest {
            method: HttpMethod::Post,
            url: url.to_owned(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: Some(body_json.to_owned()),
            timeout_ms: None,
            credential,
        })
    }

    /// Emit a structured info log line (host-redacted).
    pub fn log_info(message: &str) {
        let _ = log::write(&LogRecord {
            level: LogLevel::Info,
            message: message.to_owned(),
            fields: Vec::new(),
        });
    }

    /// Emit a structured error log line (host-redacted).
    pub fn log_error(message: &str) {
        let _ = log::write(&LogRecord {
            level: LogLevel::Error,
            message: message.to_owned(),
            fields: Vec::new(),
        });
    }

    /// Read one package-isolated storage value.
    pub fn storage_get(key: &str) -> Result<Option<Vec<u8>>, String> {
        storage::get(key)
    }

    /// Write one package-isolated storage value (host enforces size/key limits).
    pub fn storage_set(key: &str, value: &[u8]) -> Result<(), String> {
        storage::set(key, value)
    }

    /// Convert a host `HttpResponse` JSON body into `serde_json::Value`.
    pub fn response_json(response: &HttpResponse) -> Result<serde_json::Value, String> {
        serde_json::from_str(&response.body).map_err(|error| error.to_string())
    }

    /// Build a `CredentialBinding` that injects a host external-account token.
    pub fn external_account_credential(account_kind: &str, scopes: &[&str]) -> CredentialBinding {
        CredentialBinding::ExternalAccount(ExternalAccountCredential {
            account_kind: account_kind.to_owned(),
            scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
        })
    }

    /// Build a `CredentialBinding` that injects a host-managed variable.
    pub fn variable_credential(variable: &str, header: &str, prefix: &str) -> CredentialBinding {
        CredentialBinding::Variable(VariableCredential {
            variable: variable.to_owned(),
            header: header.to_owned(),
            prefix: prefix.to_owned(),
        })
    }
}

pub mod scaffold;

pub use scaffold::{ScaffoldOptions, scaffold_capability_pack};
