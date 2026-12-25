//! In-process local tool implementations, with command tasks owned by the Agent.
//! Filesystem paths are confined to the configured root. Commands use literal
//! arguments and optional executable allowlists; this is not a process sandbox.

/// Tool extension implementation description owned by this plugin package.
pub const TOOL_IMPLEMENTATION_DESCRIPTION: &str =
    "Provides workspace-scoped filesystem, command and shared PTY capabilities.";

pub mod capture;
mod output_capture;
pub use output_capture::{
    CommandOutputCaptureMode, CommandOutputCaptureProvider, CommandOutputCaptureService,
    CommandOutputFile, CommandOutputPublish, CommandOutputWriter, explicit_capture_file_name,
};
mod coordinated_tools;
pub mod coordination;
mod edits;
mod filesystem;
mod patch_envelope;
pub use eliteforge_agent_process as process_tree;
pub mod pty;
mod pty_process;
pub mod pty_tools;
mod search;
mod sudo;
mod tasks;
pub use pty_process::PtyCommand;
pub use sudo::{SudoPassword, SudoPasswordProvider, SudoPasswordProviderService};
pub use tasks::{CommandTaskOutput, RunningCommandRecord};
pub mod text_patch;
mod tools;

use async_trait::async_trait;
use eliteforge_agent_core::{
    AgentError, Plugin, PluginContext, PluginError, RunContext, ToolLease, ToolProvider,
    ToolProviderPlugin,
};

pub use eliteforge_agent_core::{
    FileHandleRange, FileReferenceReader, FileReferenceReaderService, ReferencedFile,
    ResolvedFileHandle, WorkspaceFileAccess, WorkspaceFileAccessService,
};
pub use scope::scoped_workspace_file_access;
pub use eliteforge_agent_file_access::{ConfinedFile, ConfinedFileReader, FileSystemToolsConfig};
pub use filesystem::SystemCommandConfig;
mod command_shell;
pub use command_shell::default_shell_program;

/// Host authority resolved once per run lease, never supplied by model arguments.
/// Implementations must validate the run's tenant/session permissions before
/// returning a directory grant. Returning an error grants no filesystem tools.
#[async_trait]
pub trait FileSystemScopeProvider: Send + Sync {
    async fn resolve(&self, run: &RunContext) -> Result<FileSystemToolsConfig, AgentError>;
}

#[derive(Clone)]
enum FileSystemScope {
    Fixed(filesystem::FileSystemRoot),
    Host(std::sync::Arc<dyn FileSystemScopeProvider>),
}

impl FileSystemScope {
    async fn lease(&self, run: &RunContext) -> Result<filesystem::FileSystemRoot, AgentError> {
        match self {
            Self::Fixed(root) => Ok(root.clone()),
            Self::Host(provider) => Ok(filesystem::FileSystemRoot::new(
                provider.resolve(run).await?,
            )),
        }
    }
    fn fresh(&self) -> Self {
        match self {
            Self::Fixed(root) => Self::Fixed(root.fresh()),
            Self::Host(provider) => Self::Host(provider.clone()),
        }
    }
}

/// Inert catalog for host policy/configuration UIs. Uses the same descriptors
/// as execution, without opening files, starting commands or installing a plugin.
/// The catalog grants no authority; hosts must still select the corresponding packs.
pub fn local_tool_catalog() -> Vec<eliteforge_agent_core::ToolDescriptor> {
    local_tool_catalog_metadata()
        .into_iter()
        .map(|entry| entry.descriptor)
        .collect()
}

/// Complete registration inventory, independent of the current run's grant.
pub fn local_tool_catalog_metadata() -> Vec<eliteforge_agent_core::ToolCatalogEntry> {
    let root = filesystem::FileSystemRoot::new(FileSystemToolsConfig::new("."));
    tools::read_only_bindings(root.clone())
        .into_iter()
        .chain(tools::write_bindings(root))
        .chain(tools::system_command_bindings(
            SystemCommandConfig::new(),
            tasks::CommandTaskManager::default(),
        ))
        .map(|binding| binding.with_category(local_tool_category()).catalog_entry())
        .chain(
            pty_tools::terminal_tool_catalog()
                .into_iter()
                .map(|descriptor| eliteforge_agent_core::ToolCatalogEntry {
                    descriptor,
                    domain_code: Some("terminal".into()),
                    category: Some(local_tool_category()),
                }),
        )
        .collect()
}

fn local_tool_category() -> eliteforge_agent_core::ToolCategory {
    eliteforge_agent_core::ToolCategory::named("system.command", "System command tools")
}

/// Directory-confined file reading, listing and search.
#[derive(Clone)]
pub struct ReadOnlyFileSystemPlugin {
    filesystem: FileSystemScope,
    coordination: coordination::CoordinationSelection,
}

impl ReadOnlyFileSystemPlugin {
    pub fn new(config: FileSystemToolsConfig) -> Self {
        Self {
            filesystem: FileSystemScope::Fixed(filesystem::FileSystemRoot::new(config)),
            coordination: Default::default(),
        }
    }

    pub fn scoped(provider: std::sync::Arc<dyn FileSystemScopeProvider>) -> Self {
        Self {
            filesystem: FileSystemScope::Host(provider),
            coordination: Default::default(),
        }
    }
}

#[async_trait]
impl ToolProvider for ReadOnlyFileSystemPlugin {
    fn catalog_metadata(&self) -> Option<Vec<eliteforge_agent_core::ToolCatalogEntry>> {
        Some(
            local_tool_catalog_metadata()
                .into_iter()
                .filter(|entry| {
                    matches!(entry.domain_code.as_deref(), Some("fs" | "search"))
                        && entry.descriptor.operation_kind
                            == eliteforge_agent_core::ToolOperationKind::Query
                })
                .collect(),
        )
    }
    async fn lease(&self, run: &RunContext) -> Result<ToolLease, AgentError> {
        Ok(ToolLease::new(
            tools::read_only_bindings(
                self.filesystem
                    .lease(run)
                    .await?
                    .with_coordination(self.coordination.clone()),
            )
            .into_iter()
            .map(|tool| {
                tool.with_category(eliteforge_agent_core::ToolCategory::named(
                    "system.command",
                    "System command tools",
                ))
            })
            .collect(),
        ))
    }
}

#[async_trait]
impl Plugin for ReadOnlyFileSystemPlugin {
    fn id(&self) -> &str {
        "framework.filesystem.readonly.tools"
    }

    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        let coordination = coordination::CoordinationSelection::register(self.id(), context)?;
        ToolProviderPlugin::new(
            self.id(),
            Self {
                filesystem: self.filesystem.fresh(),
                coordination,
            },
        )
        .install(context)
        .await
    }
    async fn ready(
        &self,
        context: &mut eliteforge_agent_core::PluginReadyContext<'_>,
    ) -> Result<(), PluginError> {
        coordination::CoordinationSelection::ready_registered(self.id(), context);
        Ok(())
    }
}

/// Directory-confined text writes and patches.
#[derive(Clone)]
pub struct WriteFileSystemPlugin {
    filesystem: FileSystemScope,
    coordination: coordination::CoordinationSelection,
}

impl WriteFileSystemPlugin {
    pub fn new(config: FileSystemToolsConfig) -> Self {
        Self {
            filesystem: FileSystemScope::Fixed(filesystem::FileSystemRoot::new(config)),
            coordination: Default::default(),
        }
    }

    pub fn scoped(provider: std::sync::Arc<dyn FileSystemScopeProvider>) -> Self {
        Self {
            filesystem: FileSystemScope::Host(provider),
            coordination: Default::default(),
        }
    }
}

#[async_trait]
impl ToolProvider for WriteFileSystemPlugin {
    fn catalog_metadata(&self) -> Option<Vec<eliteforge_agent_core::ToolCatalogEntry>> {
        Some(
            local_tool_catalog_metadata()
                .into_iter()
                .filter(|entry| {
                    entry.domain_code.as_deref() == Some("fs")
                        && entry.descriptor.operation_kind
                            == eliteforge_agent_core::ToolOperationKind::Command
                })
                .collect(),
        )
    }
    async fn lease(&self, run: &RunContext) -> Result<ToolLease, AgentError> {
        Ok(ToolLease::new(
            tools::write_bindings(
                self.filesystem
                    .lease(run)
                    .await?
                    .with_coordination(self.coordination.clone()),
            )
            .into_iter()
            .map(|tool| {
                tool.with_category(eliteforge_agent_core::ToolCategory::named(
                    "system.command",
                    "System command tools",
                ))
            })
            .collect(),
        ))
    }
}

#[async_trait]
impl Plugin for WriteFileSystemPlugin {
    fn id(&self) -> &str {
        "framework.filesystem.write.tools"
    }

    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        let coordination = coordination::CoordinationSelection::register(self.id(), context)?;
        ToolProviderPlugin::new(
            self.id(),
            Self {
                filesystem: self.filesystem.fresh(),
                coordination,
            },
        )
        .install(context)
        .await
    }
    async fn ready(
        &self,
        context: &mut eliteforge_agent_core::PluginReadyContext<'_>,
    ) -> Result<(), PluginError> {
        coordination::CoordinationSelection::ready_registered(self.id(), context);
        Ok(())
    }
}

/// Literal command execution, task output polling and task cancellation.
#[derive(Clone)]
pub struct SystemCommandPlugin {
    config: SystemCommandConfig,
}

impl SystemCommandPlugin {
    pub fn new(config: SystemCommandConfig) -> Self {
        Self { config }
    }
}

struct SystemCommandTools {
    config: SystemCommandConfig,
    tasks: tasks::CommandTaskManager,
}

#[async_trait]
impl ToolProvider for SystemCommandTools {
    fn catalog_metadata(&self) -> Option<Vec<eliteforge_agent_core::ToolCatalogEntry>> {
        Some(
            local_tool_catalog_metadata()
                .into_iter()
                .filter(|entry| entry.domain_code.as_deref() == Some("command"))
                .collect(),
        )
    }
    async fn lease(&self, _: &RunContext) -> Result<ToolLease, AgentError> {
        Ok(ToolLease::new(
            tools::system_command_bindings(self.config.clone(), self.tasks.clone())
                .into_iter()
                .map(|tool| {
                    tool.with_category(eliteforge_agent_core::ToolCategory::named(
                        "system.command",
                        "System command tools",
                    ))
                })
                .collect(),
        ))
    }
}

#[async_trait]
impl Plugin for SystemCommandPlugin {
    fn id(&self) -> &str {
        "framework.system-command.tools"
    }

    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        let tasks = tasks::CommandTaskManager::default();
        let fallback_tasks = tasks.clone();
        context.on_cleanup(move || fallback_tasks.stop_all());
        let shutdown_tasks = tasks.clone();
        context.on_shutdown(move || async move { shutdown_tasks.shutdown().await });
        ToolProviderPlugin::new(
            self.id(),
            SystemCommandTools {
                config: self.config.clone(),
                tasks,
            },
        )
        .install(context)
        .await
    }
}

mod scope;
pub use scope::{
    LocalToolAuthorityRevision, LocalToolGrant, LocalToolScopeProvider, LocalToolScopeRevision,
    LocalToolScopeSnapshot, ScopedLocalToolsPlugin,
};

// Product-owned resource authority now lives in the core API re-exported above.

/// Optional host projection of command output while the initial invocation waits.
/// Results remain authoritative and cursor-readable; progress is presentation only.
pub trait CommandProgressSink: Send + Sync {
    fn chunk(&self, run: &RunContext, stream: &str, text: &str);
}
pub struct CommandProgressSinkService(pub std::sync::Arc<dyn CommandProgressSink>);

/// Shared host handle for listing and stopping background command tasks.
#[derive(Clone, Default)]
pub struct CommandTaskService(tasks::CommandTaskManager);

impl CommandTaskService {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn list_running(&self, session_id: &str) -> Vec<RunningCommandRecord> {
        self.0.list_running(session_id)
    }

    pub fn read_output(
        &self,
        session_id: &str,
        task_id: &str,
        stdout_cursor: u64,
        stderr_cursor: u64,
        max_bytes: usize,
    ) -> Result<CommandTaskOutput, eliteforge_agent_core::ToolError> {
        let task = self.0.get(session_id, task_id)?;
        Ok(task.view(stdout_cursor, stderr_cursor, max_bytes))
    }

    pub async fn stop(
        &self,
        session_id: &str,
        task_id: &str,
    ) -> Result<bool, eliteforge_agent_core::ToolError> {
        self.0.stop(session_id, task_id).await
    }

    pub fn stop_now(
        &self,
        session_id: &str,
        task_id: &str,
    ) -> Result<(), eliteforge_agent_core::ToolError> {
        self.0.stop_now(session_id, task_id)
    }

    pub fn detach(
        &self,
        session_id: &str,
        task_id: &str,
    ) -> Result<(), eliteforge_agent_core::ToolError> {
        self.0.make_permanent(session_id, task_id)
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        self.0.shutdown().await
    }

    pub async fn stop_run_owned(&self, session_id: &str) {
        self.0.stop_run_owned(session_id).await;
    }
}

/// Command completions pending delivery within one Agent run.
#[derive(Clone)]
pub struct CommandCompletions {
    session_id: String,
    tasks: std::sync::Arc<tokio::sync::Mutex<tokio::task::JoinSet<Option<serde_json::Value>>>>,
    suppressed: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    detached: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    changed: std::sync::Arc<tokio::sync::Notify>,
}

impl CommandCompletions {
    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            tasks: Default::default(),
            suppressed: Default::default(),
            detached: Default::default(),
            changed: Default::default(),
        }
    }

    pub fn suppress(&self, task_id: &str) {
        self.suppressed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(task_id.to_owned());
    }

    pub fn detach(&self, task_id: &str) {
        self.suppress(task_id);
        self.detached
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(task_id.to_owned());
        // Keep a permit if the waiter has not registered yet.
        self.changed.notify_one();
    }

    pub async fn wait_changed(&self) {
        self.changed.notified().await;
    }

    pub(crate) fn is_suppressed(&self, task_id: &str) -> bool {
        self.suppressed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(task_id)
    }

    /// Collect ready completions, optionally waiting for the first pending task.
    pub async fn drain(&self, wait: bool) -> Vec<serde_json::Value> {
        let mut tasks = self.tasks.lock().await;
        let mut completed = Vec::new();
        while let Some(result) = tasks.try_join_next() {
            if let Ok(Some(result)) = result {
                completed.push(result);
            }
        }
        if wait && completed.is_empty() {
            while let Some(result) = tasks.join_next().await {
                if let Ok(Some(result)) = result {
                    completed.push(result);
                    break;
                }
            }
        }
        completed
    }
}
