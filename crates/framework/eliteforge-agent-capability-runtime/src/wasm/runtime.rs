//! WASI Preview 2 sandbox execution (feature `wasm-runtime`).
//!
//! One [`WasmBackend`] owns a compiled `tron:capability@1.0.0` component and a
//! wasmtime [`Store`] with WASI Preview 2, fuel, epoch interruption and a
//! linear-memory [`StoreLimits`] cap. Guest imports are implemented by
//! `WasmHostState` and are the only way a component can reach the host:
//!
//! * `tron:capability/http` — guarded outbound HTTP with host-injected
//!   credentials, allowlisted hosts, disabled redirects and SSRF blocking;
//! * `tron:capability/external-account` — redacted account summaries only;
//! * `tron:capability/storage` — package-isolated bounded key/value storage;
//! * `tron:capability/log` — structured, secret-redacted host logging.
//!
//! The guest never sees an access token, the host filesystem, environment
//! variables or a raw socket: WASI networking is explicitly disabled and
//! `wasi:http` is intentionally not linked.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, OnceLock},
    time::{Duration, Instant},
};

use eliteforge_agent_core::{RunContext, ToolError, ToolOperationKind, ToolOutput};
use reqwest::{
    Method, Url,
    header::{HeaderName, HeaderValue},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use wasmtime::component::{Component, HasSelf, Linker, ResourceTable};
use wasmtime::{Config, Engine, Store, StoreLimits, StoreLimitsBuilder, UpdateDeadline};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use super::{
    WASM_HTTP_MAX_RESPONSE_BYTES, WASM_HTTP_MAX_TIMEOUT_MS, WASM_LOG_MAX_MESSAGE_BYTES,
    WASM_STORAGE_MAX_KEYS, WASM_STORAGE_MAX_VALUE_BYTES, WasmLogLevel, WasmLogRecord, WasmLogSink,
    WasmSandboxConfig, WasmToolCallResult, WasmToolDefinition,
};
use crate::{
    BackendInstance, HttpCredentialSpec, HttpGuardPolicy, InstanceIdentity, RuntimeError,
    RuntimeResult, redact_sensitive_text, send_guarded_http, validate_guarded_url,
};

mod bindings {
    wasmtime::component::bindgen!({
        path: "wit",
        world: "capability",
        imports: { default: async },
        exports: { default: async },
    });
}

use bindings::tron::capability::types as wit_types;

/// Interval at which the epoch ticker advances wasmtime's epoch counter.
const EPOCH_TICK: Duration = Duration::from_millis(10);

/// Registry of live WASM sandboxes keyed by instance identity. Entries are
/// removed on `BackendInstance::shutdown` / `release_wasm_sandbox`.
static BACKENDS: OnceLock<StdMutex<BTreeMap<InstanceIdentity, Arc<WasmBackend>>>> = OnceLock::new();

fn registry() -> &'static StdMutex<BTreeMap<InstanceIdentity, Arc<WasmBackend>>> {
    BACKENDS.get_or_init(|| StdMutex::new(BTreeMap::new()))
}

/// State stored in the wasmtime `Store`; also implements every guest-visible
/// host import trait.
struct WasmHostState {
    run: Option<RunContext>,
    /// Absolute wall-clock deadline of the active invocation, checked by the
    /// epoch callback so a spinning guest is interrupted on time while still
    /// yielding regularly to the async executor (for run cancellation).
    deadline: Option<Instant>,
    config: WasmSandboxConfig,
    data_dir: PathBuf,
    wasi: WasiCtx,
    table: ResourceTable,
    limits: StoreLimits,
}

impl WasiView for WasmHostState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

struct WasmInstance {
    store: Store<WasmHostState>,
    bindings: bindings::Capability,
}

impl WasmInstance {
    /// Arm the per-invocation budgets (fuel and wall-clock deadline) before
    /// calling into the guest. The epoch callback yields to the async executor
    /// at each tick so `tokio::select!` can observe run cancellation, and
    /// returns `Interrupt` once the absolute deadline has elapsed.
    fn arm(&mut self, limits: &crate::WasmLimits) -> RuntimeResult<()> {
        self.store
            .set_fuel(limits.fuel)
            .map_err(|error| RuntimeError::Invalid(format!("WASM fuel setup failed: {error}")))?;
        self.store.data_mut().deadline =
            Some(Instant::now() + Duration::from_millis(limits.timeout_ms.max(1)));
        // Re-arm the deadline in single-tick steps; the callback below decides
        // whether to yield again or interrupt based on the absolute deadline.
        self.store.set_epoch_deadline(1);
        Ok(())
    }

    /// Clear the per-invocation run context and wall-clock deadline so they
    /// can never leak into the next guest call made on a cached store.
    fn disarm(&mut self) {
        let data = self.store.data_mut();
        data.run = None;
        data.deadline = None;
    }
}

/// Which wasmtime execution budget stopped a guest call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WasmBudget {
    EpochTimeout,
    Fuel,
}

/// RAII lease that attaches the active [`RunContext`] to host imports and
/// clears it on every exit path (success, guest error, trap, timeout,
/// cancellation or panic unwinding).
struct WasmRunLease<'a> {
    instance: &'a mut WasmInstance,
}

impl Drop for WasmRunLease<'_> {
    fn drop(&mut self) {
        self.instance.disarm();
    }
}

/// Result of one `call-tool` invocation before host-side conversion.
enum WasmCallOutcome {
    Guest(Result<wit_types::ToolResult, wit_types::ToolError>),
    Cancelled,
    TimedOut,
    Trapped {
        budget: Option<WasmBudget>,
        message: String,
    },
}

/// Compiled, sandboxed Tier 2b component plus its persistent wasmtime store.
pub struct WasmBackend {
    engine: Engine,
    component: Component,
    config: WasmSandboxConfig,
    data_dir: PathBuf,
    instance: tokio::sync::Mutex<Option<WasmInstance>>,
}

impl std::fmt::Debug for WasmBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmBackend")
            .field("pack_id", &self.config.pack_id)
            .field("limits", &self.config.limits)
            .finish()
    }
}

impl WasmBackend {
    /// Compile a WASI Preview 2 component and set up its sandboxed runtime.
    pub fn new(
        config: WasmSandboxConfig,
        module_bytes: &[u8],
        data_dir: PathBuf,
    ) -> RuntimeResult<Self> {
        let mut wasmtime_config = Config::new();
        wasmtime_config.async_support(true);
        wasmtime_config.wasm_component_model(true);
        wasmtime_config.consume_fuel(true);
        wasmtime_config.epoch_interruption(true);
        wasmtime_config.wasm_backtrace(false);
        wasmtime_config.wasm_backtrace_details(wasmtime::WasmBacktraceDetails::Disable);
        let engine = Engine::new(&wasmtime_config)
            .map_err(|error| RuntimeError::Invalid(format!("WASM engine setup failed: {error}")))?;
        let component = Component::new(&engine, module_bytes).map_err(|error| {
            RuntimeError::Invalid(format!("WASM component is invalid: {error:#}"))
        })?;
        Self::spawn_epoch_ticker(&engine);
        Ok(Self {
            engine,
            component,
            config,
            data_dir,
            instance: tokio::sync::Mutex::new(None),
        })
    }

    /// wasmtime checks the epoch counter at loop back-edges; a small host
    /// thread advances it so the per-call deadline interrupts endless guests.
    fn spawn_epoch_ticker(engine: &Engine) {
        let weak = engine.weak();
        let _ = std::thread::Builder::new()
            .name("tron-wasm-epoch".into())
            .spawn(move || {
                while let Some(engine) = weak.upgrade() {
                    std::thread::sleep(EPOCH_TICK);
                    engine.increment_epoch();
                }
            });
    }

    /// Instantiate the component (including any `start` function) under the
    /// same configured budgets as a tool call.
    ///
    /// A malicious or buggy `start` that spins can therefore neither hold the
    /// instance mutex forever nor escape the wall-clock/fuel limits: `arm()`
    /// has set an absolute deadline and fuel before instantiation begins, the
    /// epoch callback yields each tick and interrupts once the deadline is
    /// reached, and the whole instantiate future is itself wrapped in a
    /// timeout below. On failure/timeout the half-built store is dropped and
    /// the next call retries a fresh instance.
    async fn instantiate(&self) -> RuntimeResult<WasmInstance> {
        let mut linker: Linker<WasmHostState> = Linker::new(&self.engine);
        wasmtime_wasi::p2::add_to_linker_async(&mut linker).map_err(|error| {
            RuntimeError::Invalid(format!("WASM WASI linker setup failed: {error}"))
        })?;
        bindings::Capability::add_to_linker::<WasmHostState, HasSelf<WasmHostState>>(
            &mut linker,
            |state| state,
        )
        .map_err(|error| {
            RuntimeError::Invalid(format!("WASM host import linker setup failed: {error}"))
        })?;

        let mut wasi_builder = WasiCtxBuilder::new();
        // Hard sandbox: no args, no environment, no preopened directories and
        // no network access. The defaults also deny all socket addresses, but
        // we turn the capabilities off explicitly for defense in depth.
        wasi_builder.allow_tcp(false);
        wasi_builder.allow_udp(false);
        wasi_builder.allow_ip_name_lookup(false);
        let wasi = wasi_builder.build();

        let memory_bytes = (self.config.limits.memory_mib as usize).saturating_mul(1024 * 1024);
        let limits = StoreLimitsBuilder::new()
            .memory_size(memory_bytes)
            .instances(16)
            .memories(8)
            .tables(16)
            .table_elements(100_000)
            .trap_on_grow_failure(true)
            .build();
        let timeout = Duration::from_millis(self.config.limits.timeout_ms.max(1));
        let state = WasmHostState {
            run: None,
            deadline: Some(Instant::now() + timeout),
            config: self.config.clone(),
            data_dir: self.data_dir.clone(),
            wasi,
            table: ResourceTable::new(),
            limits,
        };
        let mut store = Store::new(&self.engine, state);
        store.limiter(|state| &mut state.limits);
        store.epoch_deadline_callback(|context| {
            if context
                .data()
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                Ok(UpdateDeadline::Interrupt)
            } else {
                // Yield back to the async executor so cancellation, timeouts
                // and other tasks can run; re-check after one epoch tick.
                Ok(UpdateDeadline::Yield(1))
            }
        });
        // Budgets must be live *before* the start function runs; otherwise a
        // `start` loop would keep yielding through the epoch callback with no
        // deadline/fuel and hold the instance mutex indefinitely.
        store
            .set_fuel(self.config.limits.fuel)
            .map_err(|error| RuntimeError::Invalid(format!("WASM fuel setup failed: {error}")))?;
        store.set_epoch_deadline(1);
        let bindings = match tokio::time::timeout(
            timeout,
            bindings::Capability::instantiate_async(&mut store, &self.component, &linker),
        )
        .await
        {
            Ok(Ok(bindings)) => bindings,
            Ok(Err(error)) => {
                // Classify before rewriting so epoch/fuel start traps are
                // reported with the right budget message.
                return Err(self.trap_error("component instantiation", &error));
            }
            Err(_) => {
                return Err(RuntimeError::Invalid(format!(
                    "WASM component instantiation timed out after {} ms",
                    self.config.limits.timeout_ms
                )));
            }
        };
        // The store's deadline is replaced by `arm()` for the following
        // exported call; the start phase had its own full timeout/fuel budget.
        Ok(WasmInstance { store, bindings })
    }

    pub async fn list_tools(&self) -> RuntimeResult<Vec<WasmToolDefinition>> {
        let mut guard = self.instance.lock().await;
        if guard.is_none() {
            *guard = Some(self.instantiate().await?);
        }
        // Move the store out of the cache for the duration of the guest call:
        // if this future is dropped (or the task panics) while awaiting, the
        // possibly poisoned store is dropped with it instead of staying in
        // `guard` for the next invocation. Only a clean guest return puts the
        // instance back.
        let mut instance = guard.take().expect("WASM instance initialized");
        instance.arm(&self.config.limits)?;
        let deadline = Duration::from_millis(self.config.limits.timeout_ms);
        let result = {
            let provider = instance.bindings.tron_capability_tool_provider();
            tokio::time::timeout(deadline, provider.call_list_tools(&mut instance.store)).await
        };
        let tools = match result {
            Err(_) => {
                // A cancelled async call can leave the store in an undefined
                // state; `instance` is dropped here so the next call gets a
                // clean instance.
                return Err(RuntimeError::Invalid(format!(
                    "WASM tool listing timed out after {} ms",
                    self.config.limits.timeout_ms
                )));
            }
            Ok(Err(error)) => {
                // Do not reuse a store after any guest trap.
                return Err(self.trap_error("tool listing", &error));
            }
            Ok(Ok(result)) => {
                // A guest-level result (success or declared error) leaves the
                // store in a clean state; keep it for the next invocation.
                // The per-invocation deadline belongs to this call only, so
                // clear it before the instance returns to the cache.
                instance.disarm();
                *guard = Some(instance);
                match result {
                    Ok(tools) => tools,
                    Err(error) => {
                        return Err(RuntimeError::Invalid(format!(
                            "WASM guest rejected tool listing: {}",
                            redact_sensitive_text(&error, &[])
                        )));
                    }
                }
            }
        };
        if tools.len() > 256 {
            return Err(RuntimeError::Invalid(
                "WASM guest advertised more than 256 tools".into(),
            ));
        }
        let mut names = BTreeSet::new();
        let mut definitions = Vec::with_capacity(tools.len());
        for tool in tools {
            if tool.name.trim().is_empty()
                || tool.name.len() > 128
                || !tool
                    .name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
            {
                return Err(RuntimeError::Invalid(
                    "WASM guest advertised an invalid tool name".into(),
                ));
            }
            if !names.insert(tool.name.clone()) {
                return Err(RuntimeError::Invalid(format!(
                    "WASM guest advertised duplicate tool `{}`",
                    tool.name
                )));
            }
            if tool.description.len() > 16 * 1024 || tool.input_schema.len() > 128 * 1024 {
                return Err(RuntimeError::Invalid(format!(
                    "WASM tool `{}` metadata exceeds host limits",
                    tool.name
                )));
            }
            let schema: Value = serde_json::from_str(&tool.input_schema).map_err(|_| {
                RuntimeError::Invalid(format!(
                    "WASM tool `{}` inputSchema is not valid JSON",
                    tool.name
                ))
            })?;
            let schema = if schema.is_null() {
                serde_json::json!({"type": "object"})
            } else {
                schema
            };
            if !schema.is_object() {
                return Err(RuntimeError::Invalid(format!(
                    "WASM tool `{}` inputSchema must be a JSON object",
                    tool.name
                )));
            }
            eliteforge_agent_core::compile_schema(&schema).map_err(|error| {
                RuntimeError::Invalid(format!(
                    "WASM tool `{}` inputSchema is invalid: {error}",
                    tool.name
                ))
            })?;
            let operation_kind = match tool.operation_kind {
                wit_types::OperationKind::Query => ToolOperationKind::Query,
                wit_types::OperationKind::Command => ToolOperationKind::Command,
            };
            definitions.push(WasmToolDefinition {
                name: tool.name,
                description: tool.description,
                input_schema: schema,
                operation_kind,
            });
        }
        Ok(definitions)
    }

    pub async fn call_tool(
        &self,
        run: &RunContext,
        name: &str,
        arguments: Value,
    ) -> Result<ToolOutput, ToolError> {
        let arguments_json = serde_json::to_string(&arguments)
            .map_err(|_| ToolError::Failed("tool arguments cannot be serialized".into()))?;
        let mut guard = self.instance.lock().await;
        if guard.is_none() {
            // Component start runs inside `instantiate()`; it yields at each
            // epoch tick and is bounded by its own timeout/fuel, so this
            // select can also abort it on run cancellation. Dropping the
            // future drops the half-built store and leaves `guard` as None so
            // the next call retries a fresh instance.
            let instantiate = self.instantiate();
            tokio::pin!(instantiate);
            let instance = tokio::select! {
                biased;
                _ = run.cancellation.cancelled() => {
                    return Err(ToolError::Indeterminate(format!(
                        "WASM tool `{name}` was cancelled while the component was starting; the operation may have started"
                    )));
                }
                result = &mut instantiate => match result {
                    Ok(instance) => instance,
                    Err(error) => return Err(ToolError::Failed(error.to_string())),
                },
            };
            *guard = Some(instance);
        }
        // Move the store out of the cache for the duration of the guest call:
        // if this future is dropped (or the task panics) while awaiting, the
        // possibly poisoned store is dropped with it instead of staying in
        // `guard` for the next invocation. Only a clean guest return puts the
        // instance back.
        let mut instance = guard.take().expect("WASM instance initialized");
        // The store is only borrowed inside this block. `WasmRunLease`'s Drop
        // clears the host-import `run` on every exit path (including early
        // returns, traps and cancellation) before the store is discarded.
        let outcome = {
            let lease = WasmRunLease {
                instance: &mut instance,
            };
            lease.instance.store.data_mut().run = Some(run.clone());
            if let Err(error) = lease.instance.arm(&self.config.limits) {
                return Err(ToolError::Failed(error.to_string()));
            }
            let instance = &mut *lease.instance;
            let provider = instance.bindings.tron_capability_tool_provider();
            let deadline = Duration::from_millis(self.config.limits.timeout_ms);
            let call = provider.call_call_tool(&mut instance.store, name, &arguments_json);
            tokio::select! {
                biased;
                _ = run.cancellation.cancelled() => WasmCallOutcome::Cancelled,
                result = tokio::time::timeout(deadline, call) => match result {
                    Err(_) => WasmCallOutcome::TimedOut,
                    Ok(Err(error)) => {
                        let (budget, message) = self.classify_trap(&error);
                        WasmCallOutcome::Trapped { budget, message }
                    }
                    Ok(Ok(result)) => WasmCallOutcome::Guest(result),
                }
            }
        };
        let outcome = match outcome {
            WasmCallOutcome::Guest(outcome) => {
                // A clean guest return (tool result or declared guest error)
                // leaves the store reusable; only this path caches it again.
                *guard = Some(instance);
                outcome
            }
            WasmCallOutcome::TimedOut => {
                // An interrupted async call leaves the store in an undefined
                // state; `instance` is dropped here so the next call gets a
                // fresh instance.
                return Err(ToolError::Indeterminate(format!(
                    "WASM tool `{name}` timed out after {} ms; the operation may have started",
                    self.config.limits.timeout_ms
                )));
            }
            WasmCallOutcome::Cancelled => {
                // The async call was dropped mid-flight; its store state is not
                // trustworthy and the command may already have started.
                return Err(ToolError::Indeterminate(format!(
                    "WASM tool `{name}` was cancelled because the run was cancelled; the operation may have started"
                )));
            }
            WasmCallOutcome::Trapped { budget, message } => {
                // Any trap (epoch/fuel/OOM/panic/unreachable/...) may have
                // poisoned the store; never reuse it. A fresh instance is
                // instantiated on the next invocation.
                let reason = match budget {
                    Some(WasmBudget::EpochTimeout) => format!(
                        "WASM tool `{name}` exceeded its {} ms wall-clock budget: {message}",
                        self.config.limits.timeout_ms
                    ),
                    Some(WasmBudget::Fuel) => format!(
                        "WASM tool `{name}` exhausted its {} fuel budget: {message}",
                        self.config.limits.fuel
                    ),
                    None => format!("WASM tool `{name}` trapped: {message}"),
                };
                return Err(ToolError::Indeterminate(reason));
            }
        };
        match outcome {
            Ok(tool_result) => {
                let structured = match tool_result.structured {
                    None => None,
                    Some(raw) => Some(serde_json::from_str::<Value>(&raw).map_err(|_| {
                        ToolError::Failed(
                            "WASM tool returned a malformed structured JSON payload".into(),
                        )
                    })?),
                };
                if tool_result.output.len() > 8 * 1024 * 1024 {
                    return Err(ToolError::Failed(
                        "WASM tool output exceeds the 8 MiB host limit".into(),
                    ));
                }
                Ok(WasmToolCallResult {
                    output: tool_result.output,
                    structured,
                }
                .into_tool_output())
            }
            Err(error) => {
                let message = redact_sensitive_text(&error.message, &[]);
                if error.indeterminate {
                    Err(ToolError::Indeterminate(message))
                } else {
                    Err(ToolError::Failed(message))
                }
            }
        }
    }

    /// Classify a wasmtime trap before rewriting it. The rewritten message
    /// retains the original trap text, so epoch/fuel detection never depends
    /// on the human-readable prefix we prepend.
    fn classify_trap(&self, error: &wasmtime::Error) -> (Option<WasmBudget>, String) {
        let text = error.to_string();
        let budget = if text.contains("epoch") || text.contains("interrupt") {
            Some(WasmBudget::EpochTimeout)
        } else if text.contains("fuel") {
            Some(WasmBudget::Fuel)
        } else {
            None
        };
        let redacted = redact_sensitive_text(&text, &[]);
        let message = match budget {
            Some(WasmBudget::EpochTimeout) => format!(
                "epoch interruption after the {} ms wall-clock budget (trap: {redacted})",
                self.config.limits.timeout_ms
            ),
            Some(WasmBudget::Fuel) => format!(
                "fuel exhausted after the {} fuel budget (trap: {redacted})",
                self.config.limits.fuel
            ),
            None => redacted,
        };
        (budget, message)
    }

    fn trap_error(&self, operation: &str, error: &wasmtime::Error) -> RuntimeError {
        let (_, message) = self.classify_trap(error);
        RuntimeError::Invalid(format!("WASM {operation} failed: {message}"))
    }
}

fn backend_config(instance: &BackendInstance) -> RuntimeResult<WasmSandboxConfig> {
    WasmSandboxConfig::from_manifest(&instance.pack().manifest)
}

async fn backend_for(instance: &BackendInstance) -> RuntimeResult<Arc<WasmBackend>> {
    if instance.is_retired() {
        return Err(RuntimeError::Invalid(
            "capability instance is retired or reconfiguring".into(),
        ));
    }
    if !instance.has_wasm_backend() {
        return Err(RuntimeError::Invalid(
            "this capability package does not use a WASM backend".into(),
        ));
    }
    let identity = instance.identity.clone();
    {
        let map = registry().lock().unwrap_or_else(|error| error.into_inner());
        if instance.is_retired() {
            return Err(RuntimeError::Invalid(
                "capability instance is retired or reconfiguring".into(),
            ));
        }
        if let Some(existing) = map.get(&identity).cloned() {
            return Ok(existing);
        }
    }
    let manifest = &instance.pack().manifest;
    let module = manifest
        .backend
        .as_ref()
        .and_then(|backend| backend.wasm_module())
        .ok_or_else(|| RuntimeError::Invalid("WASM backend has no module path".into()))?;
    let bytes = instance.read_resource(module)?;
    let config = backend_config(instance)?;
    let data_dir = instance.data_directory()?;
    let backend = Arc::new(WasmBackend::new(config, &bytes, data_dir)?);
    let mut map = registry().lock().unwrap_or_else(|error| error.into_inner());
    // Re-check under the global registry lock: a concurrent shutdown may have
    // retired the instance while the component was being compiled. Returning
    // here drops the fresh backend (and with it the epoch ticker) instead of
    // inserting it into `BACKENDS` for an already-retired instance.
    if instance.is_retired() {
        return Err(RuntimeError::Invalid(
            "capability instance is retired or reconfiguring".into(),
        ));
    }
    Ok(map
        .entry(identity)
        .or_insert_with(|| backend.clone())
        .clone())
}

pub async fn list_tools(instance: &BackendInstance) -> RuntimeResult<Vec<WasmToolDefinition>> {
    // Hold a usage lease for the whole call so package removal/update cannot
    // race with a compilation or a guest execution.
    let _lease = instance.occupy("wasm_tool_list", "list wasm tools")?;
    if instance.is_retired() {
        return Err(RuntimeError::Invalid(
            "capability instance is retired or reconfiguring".into(),
        ));
    }
    let backend = backend_for(instance).await?;
    backend.list_tools().await
}

/// Single WASM tool-call implementation: hold the invocation lease, apply the
/// sandbox policy and call the guest export.
///
/// Both [`BackendInstance::wasm_call_tool`] and the host-facing
/// [`invoke_tool_for_host`](crate::invoke_tool_for_host) entry funnel through
/// here, so agent-driven and host-surface calls share the same cached store,
/// fuel/wall-clock budgets, cancellation handling and guarded HTTP imports.
pub(crate) async fn call_tool(
    instance: &BackendInstance,
    run: &RunContext,
    name: &str,
    arguments: Value,
) -> Result<ToolOutput, ToolError> {
    let _lease = instance
        .occupy("wasm_tool_call", name)
        .map_err(|error| ToolError::Failed(error.to_string()))?;
    if instance.is_retired() {
        return Err(ToolError::Failed(
            "capability instance is retired or reconfiguring".into(),
        ));
    }
    let backend = backend_for(instance)
        .await
        .map_err(|error| ToolError::Failed(error.to_string()))?;
    backend.call_tool(run, name, arguments).await
}

/// Install a run-scoped [`WasmLogSink`] override for guest `log.write` calls.
///
/// The sink is stored in `run.extensions` and takes precedence over the
/// sandbox default ([`super::StderrWasmLogSink`]) for every WASM tool call
/// made with that [`RunContext`]. This is equivalent to inserting an
/// `Arc<dyn WasmLogSink>` into `run.extensions` directly.
pub fn set_wasm_log_sink(run: &mut RunContext, sink: Arc<dyn WasmLogSink>) {
    run.extensions.insert(sink);
}

/// Drop the cached sandbox for an instance (called from `BackendInstance::shutdown`).
pub fn release(identity: &InstanceIdentity) {
    registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(identity);
}

// ---------------------------------------------------------------------------
// Guest-visible host imports (`tron:capability/*`)
// ---------------------------------------------------------------------------

impl bindings::tron::capability::types::Host for WasmHostState {}

impl bindings::tron::capability::http::Host for WasmHostState {
    async fn request(
        &mut self,
        request: wit_types::HttpRequest,
    ) -> Result<wit_types::HttpResponse, String> {
        let permissions = &self.config.permissions;
        if !permissions.http_request || permissions.allowed_hosts.is_empty() {
            return Err(
                "manifest.permissions does not grant outbound HTTP (add http.request and http.host:<host>)"
                    .into(),
            );
        }
        let run = self
            .run
            .clone()
            .ok_or_else(|| "no active run context for WASM HTTP request".to_string())?;
        let method = match request.method {
            wit_types::HttpMethod::Get => Method::GET,
            wit_types::HttpMethod::Post => Method::POST,
            wit_types::HttpMethod::Put => Method::PUT,
            wit_types::HttpMethod::Patch => Method::PATCH,
            wit_types::HttpMethod::Delete => Method::DELETE,
        };
        let url = Url::parse(&request.url).map_err(|_| "invalid URL".to_string())?;
        let timeout_ms = request
            .timeout_ms
            .map(u64::from)
            .unwrap_or(30_000)
            .clamp(1, WASM_HTTP_MAX_TIMEOUT_MS)
            .min(self.config.limits.timeout_ms.max(1));
        let policy = HttpGuardPolicy::new(
            permissions.allowed_hosts.iter().cloned(),
            WASM_HTTP_MAX_RESPONSE_BYTES,
        )
        .with_allow_loopback(self.config.allow_loopback)
        .with_timeout(Duration::from_millis(timeout_ms));
        validate_guarded_url(&policy, &url)?;
        let mut headers = Vec::with_capacity(request.headers.len());
        for (name, value) in &request.headers {
            let header = HeaderName::from_bytes(name.trim().as_bytes())
                .map_err(|_| "invalid request header name".to_string())?;
            if crate::is_forbidden_request_header(&header) {
                return Err(format!(
                    "request header `{}` is not permitted; use credential bindings",
                    header.as_str()
                ));
            }
            let value = HeaderValue::from_str(value)
                .map_err(|_| "invalid request header value".to_string())?;
            headers.push((header, value));
        }
        let credential_spec = match request.credential {
            None => None,
            Some(wit_types::CredentialBinding::ExternalAccount(credential)) => {
                let account_kind = credential.account_kind;
                if !permissions.external_account {
                    return Err(
                        "manifest.permissions does not grant external_account.list for credential injection"
                            .into(),
                    );
                }
                let requirement = self
                    .config
                    .external_accounts
                    .iter()
                    .find(|requirement| requirement.account_kind == account_kind)
                    .ok_or_else(|| {
                        format!(
                            "external account kind `{account_kind}` is not declared in manifest.external_accounts"
                        )
                    })?;
                if credential
                    .scopes
                    .iter()
                    .any(|scope| !requirement.scopes.contains(scope))
                {
                    return Err(format!(
                        "requested scopes are not declared for external account kind `{account_kind}` in manifest.external_accounts"
                    ));
                }
                Some(HttpCredentialSpec::ExternalAccount {
                    account_kind,
                    scopes: credential.scopes,
                    required: true,
                })
            }
            Some(wit_types::CredentialBinding::Variable(credential)) => {
                // The guest may name any variable at runtime: only an explicit
                // `variable.use:<key>` manifest permission authorizes resolving
                // and injecting that host secret. Check before any provider
                // lookup or HTTP dispatch.
                if !permissions.allows_variable(&credential.variable) {
                    return Err(format!(
                        "credential variable `{}` is not allowlisted by manifest.permissions (add `variable.use:{}`)",
                        credential.variable, credential.variable
                    ));
                }
                Some(HttpCredentialSpec::Variable {
                    variable: credential.variable,
                    header: credential.header,
                    prefix: credential.prefix,
                })
            }
        };
        let credential = match credential_spec {
            None => None,
            Some(spec) => {
                spec.resolve(&run, self.config.variable_provider.as_ref())
                    .await?
            }
        };
        let secrets: Vec<String> = credential
            .as_ref()
            .map(|value| vec![value.value.expose().to_owned()])
            .unwrap_or_default();
        let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let response = send_guarded_http(
            &policy,
            &run,
            method,
            url,
            headers,
            request.body.map(String::into_bytes),
            credential,
        )
        .await
        .map_err(|error| redact_sensitive_text(&error, &secret_refs))?;
        let body = String::from_utf8(response.body)
            .map_err(|_| "response body is not UTF-8 text".to_string())?;
        Ok(wit_types::HttpResponse {
            status: response.status,
            headers: response.headers,
            body,
            truncated: false,
        })
    }
}

impl bindings::tron::capability::external_account::Host for WasmHostState {
    async fn list_accounts(
        &mut self,
        account_kind: String,
    ) -> Result<Vec<wit_types::AccountSummary>, String> {
        if !self.config.permissions.external_account {
            return Err("manifest.permissions does not grant external_account.list".into());
        }
        if !self.config.declares_account(&account_kind) {
            return Err(format!(
                "external account kind `{account_kind}` is not declared in manifest.external_accounts"
            ));
        }
        let run = self
            .run
            .clone()
            .ok_or_else(|| "no active run context for external account query".to_string())?;
        let broker = run
            .extensions
            .get::<Arc<dyn crate::ExternalAccountBroker>>()
            .map(|broker| (*broker).clone())
            .ok_or_else(|| "external account service is not installed for this run".to_string())?;
        let accounts = broker
            .list_accounts(&run, &account_kind)
            .await
            .map_err(|error| format!("external account listing failed: {error}"))?;
        Ok(accounts
            .into_iter()
            .map(|account| wit_types::AccountSummary {
                account_code: account.account_code,
                account_kind: account.account_kind,
                display_name: account.display_name,
                display_label: account.display_label,
                is_default: account.is_default,
                status: account.status,
            })
            .collect())
    }
}

impl bindings::tron::capability::storage::Host for WasmHostState {
    async fn get(&mut self, key: String) -> Result<Option<Vec<u8>>, String> {
        self.require_storage_read()?;
        let path = self.storage_bin_path(&key)?;
        match std::fs::read(&path) {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err("storage read failed".into()),
        }
    }

    async fn set(&mut self, key: String, value: Vec<u8>) -> Result<(), String> {
        self.require_storage_write()?;
        if value.len() > WASM_STORAGE_MAX_VALUE_BYTES {
            return Err(format!(
                "storage value exceeds the {WASM_STORAGE_MAX_VALUE_BYTES} byte limit"
            ));
        }
        let directory = self.storage_dir();
        std::fs::create_dir_all(&directory).map_err(|_| "storage write failed".to_string())?;
        let bin = self.storage_bin_path(&key)?;
        if !bin.exists() && self.storage_key_count(&directory)? >= WASM_STORAGE_MAX_KEYS {
            return Err(format!(
                "storage key limit ({WASM_STORAGE_MAX_KEYS}) reached"
            ));
        }
        let key_file = self.storage_key_path(&key);
        std::fs::write(&key_file, key.as_bytes())
            .map_err(|_| "storage write failed".to_string())?;
        std::fs::write(&bin, &value).map_err(|_| "storage write failed".to_string())?;
        Ok(())
    }

    async fn delete(&mut self, key: String) -> Result<bool, String> {
        self.require_storage_write()?;
        self.validate_storage_key(&key)?;
        let bin = self.storage_bin_path(&key)?;
        let existed = bin.exists();
        match std::fs::remove_file(&bin) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("storage delete failed".into()),
        }
        let _ = std::fs::remove_file(self.storage_key_path(&key));
        Ok(existed)
    }

    async fn list_keys(&mut self, prefix: String) -> Result<Vec<String>, String> {
        self.require_storage_read()?;
        self.validate_storage_prefix(&prefix)?;
        let directory = self.storage_dir();
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err("storage listing failed".into()),
        };
        let mut keys = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("key") {
                continue;
            }
            let Ok(raw) = std::fs::read(&path) else {
                continue;
            };
            let Ok(key) = String::from_utf8(raw) else {
                continue;
            };
            if key.starts_with(&prefix) {
                keys.push(key);
            }
            if keys.len() > WASM_STORAGE_MAX_KEYS {
                break;
            }
        }
        keys.sort();
        keys.truncate(WASM_STORAGE_MAX_KEYS);
        Ok(keys)
    }
}

impl WasmHostState {
    /// Log sink for the active guest call: a run-scoped
    /// `Arc<dyn WasmLogSink>` installed in `RunContext.extensions` overrides
    /// the sandbox default for the lifetime of that run.
    fn log_sink(&self) -> Arc<dyn WasmLogSink> {
        self.run
            .as_ref()
            .and_then(|run| run.extensions.get::<Arc<dyn WasmLogSink>>())
            .map(|sink| (*sink).clone())
            .unwrap_or_else(|| self.config.log_sink.clone())
    }
    fn require_storage_read(&self) -> Result<(), String> {
        if self.config.permissions.storage_read {
            Ok(())
        } else {
            Err("manifest.permissions does not grant storage.read".into())
        }
    }
    fn require_storage_write(&self) -> Result<(), String> {
        if self.config.permissions.storage_write {
            Ok(())
        } else {
            Err("manifest.permissions does not grant storage.write".into())
        }
    }
    fn storage_dir(&self) -> PathBuf {
        self.data_dir.join("wasm-storage")
    }
    fn validate_storage_key(&self, key: &str) -> Result<(), String> {
        if key.is_empty()
            || key.len() > 128
            || key.contains("..")
            || !key.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':' | b'/')
            })
        {
            return Err("storage key is invalid".into());
        }
        Ok(())
    }
    fn validate_storage_prefix(&self, prefix: &str) -> Result<(), String> {
        if prefix.len() > 128
            || !prefix.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':' | b'/')
            })
        {
            return Err("storage key prefix is invalid".into());
        }
        Ok(())
    }
    fn storage_hash(key: &str) -> String {
        let digest = Sha256::digest(key.as_bytes());
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }
    fn storage_bin_path(&self, key: &str) -> Result<PathBuf, String> {
        self.validate_storage_key(key)?;
        Ok(self
            .storage_dir()
            .join(format!("{}.bin", Self::storage_hash(key))))
    }
    fn storage_key_path(&self, key: &str) -> PathBuf {
        self.storage_dir()
            .join(format!("{}.key", Self::storage_hash(key)))
    }
    fn storage_key_count(&self, directory: &Path) -> Result<usize, String> {
        let entries =
            std::fs::read_dir(directory).map_err(|_| "storage access failed".to_string())?;
        Ok(entries
            .flatten()
            .filter(|entry| {
                entry.path().extension().and_then(|value| value.to_str()) == Some("bin")
            })
            .count())
    }
}

impl bindings::tron::capability::log::Host for WasmHostState {
    async fn write(&mut self, record: wit_types::LogRecord) -> Result<(), String> {
        if !self.config.permissions.log_write {
            return Err("manifest.permissions does not grant log.write".into());
        }
        if record.message.len() > WASM_LOG_MAX_MESSAGE_BYTES || record.fields.len() > 32 {
            return Err("log record exceeds host limits".into());
        }
        let sanitize = |text: &str, limit: usize| -> String {
            let mut cleaned = redact_sensitive_text(text, &[]);
            if cleaned.len() > limit {
                let mut end = limit;
                while end > 0 && !cleaned.is_char_boundary(end) {
                    end -= 1;
                }
                cleaned.truncate(end);
            }
            cleaned
        };
        let level = match record.level {
            wit_types::LogLevel::Debug => WasmLogLevel::Debug,
            wit_types::LogLevel::Info => WasmLogLevel::Info,
            wit_types::LogLevel::Warn => WasmLogLevel::Warn,
            wit_types::LogLevel::Error => WasmLogLevel::Error,
        };
        let entry = WasmLogRecord {
            level,
            message: sanitize(&record.message, 2048),
            fields: record
                .fields
                .into_iter()
                .map(|(key, value)| (sanitize(&key, 128), sanitize(&value, 512)))
                .collect(),
        };
        self.log_sink().log(&entry);
        Ok(())
    }
}
