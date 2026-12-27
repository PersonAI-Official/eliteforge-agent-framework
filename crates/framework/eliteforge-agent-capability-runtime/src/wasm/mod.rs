//! Tier 2b WASI Preview 2 sandbox runtime.
//!
//! The WIT contract lives in `wit/tron-capability.wit`. Guest components
//! implement `tool-provider` and may only reach the host through the guarded
//! `http`, `external-account`, `storage` and `log` imports. Actual execution is
//! compiled only with the optional `wasm-runtime` Cargo feature; without it
//! the model types and manifest permission parsing are still available and
//! invocation returns a clear configuration error.

mod model;
pub use model::*;

#[cfg(feature = "wasm-runtime")]
pub mod runtime;
#[cfg(feature = "wasm-runtime")]
pub use runtime::*;

#[allow(unused_imports)]
use crate::{BackendInstance, RuntimeError, RuntimeResult};
use eliteforge_agent_core::{RunContext, ToolError, ToolOutput};
use serde_json::Value;

/// Invoke one guest-exported tool on behalf of the host.
///
/// This is the single host-facing entry for Tier 2b WASM tool calls: it
/// delegates to the same sandboxed runtime path as
/// [`BackendInstance::wasm_call_tool`] (cached per-instance store, linear
/// memory limit, fuel budget, epoch/wall-clock interruption, run cancellation
/// and the guarded HTTP host import). Callers must obtain the tool name from
/// [`BackendInstance::wasm_list_tools`] and validate arguments against the
/// advertised input schema. Guest errors map to [`ToolError::Failed`] or
/// [`ToolError::Indeterminate`] without retrying side-effecting calls.
///
/// Without the `wasm-runtime` feature this returns a clear configuration
/// error. Rebuild with `--features wasm-runtime` to execute Tier 2b WASM
/// capability packages.
pub async fn invoke_tool_for_host(
    instance: &BackendInstance,
    name: &str,
    arguments: Value,
    run_context: &RunContext,
) -> Result<ToolOutput, ToolError> {
    #[cfg(feature = "wasm-runtime")]
    {
        runtime::call_tool(instance, run_context, name, arguments).await
    }
    #[cfg(not(feature = "wasm-runtime"))]
    {
        let _ = (instance, name, arguments, run_context);
        Err(ToolError::Failed(WASM_UNAVAILABLE.into()))
    }
}

impl BackendInstance {
    /// True when the installed package declares `backend.kind == wasm`.
    pub fn has_wasm_backend(&self) -> bool {
        self.pack()
            .manifest
            .backend
            .as_ref()
            .is_some_and(|backend| backend.kind() == crate::BackendKind::Wasm)
    }

    /// Guest `tool-provider.list-tools` export for a WASM backend.
    ///
    /// Returns a configuration error when this is not a WASM package or the
    /// host was built without `wasm-runtime`.
    pub async fn wasm_list_tools(&self) -> RuntimeResult<Vec<WasmToolDefinition>> {
        #[cfg(feature = "wasm-runtime")]
        {
            runtime::list_tools(self).await
        }
        #[cfg(not(feature = "wasm-runtime"))]
        {
            let _ = self;
            Err(RuntimeError::Invalid(WASM_UNAVAILABLE.into()))
        }
    }

    /// Guest `tool-provider.call-tool` export for a WASM backend.
    ///
    /// Thin alias for [`invoke_tool_for_host`]: agent-driven tool calls and
    /// direct host-surface calls share one sandboxed implementation. Guest
    /// errors map to [`ToolError::Failed`] or [`ToolError::Indeterminate`]
    /// without retrying side-effecting calls.
    pub async fn wasm_call_tool(
        &self,
        run: &RunContext,
        name: &str,
        arguments: Value,
    ) -> Result<ToolOutput, ToolError> {
        invoke_tool_for_host(self, name, arguments, run).await
    }

    /// Drop the cached WASM sandbox for this instance (called by shutdown).
    pub fn release_wasm_sandbox(&self) {
        #[cfg(feature = "wasm-runtime")]
        runtime::release(&self.identity);
    }
}
