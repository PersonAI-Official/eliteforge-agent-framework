use crate::*;
use async_trait::async_trait;
use eliteforge_agent_context_contracts::*;
use eliteforge_agent_core::*;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, OnceLock},
};

pub const MCP_DECLARATION_FACTORY_PLUGIN_ID: &str = "framework.mcp-declaration-factory";

/// Creates the plugin implementation for an MCP server declared by a package.
pub trait McpDeclarationPluginFactory: Send + Sync {
    fn create(
        &self,
        id: &str,
        declaration: &McpDeclaration,
        program: Option<PathBuf>,
        current_dir: PathBuf,
        namespace: String,
    ) -> Result<Arc<dyn Plugin>, PluginError>;
}

pub struct McpDeclarationFactoryService(pub Arc<dyn McpDeclarationPluginFactory>);

/// Plugin id of the Tier 1 declaration factory that materializes `http_tools`.
pub const HTTP_DECLARATION_FACTORY_PLUGIN_ID: &str = "framework.http-declaration-factory";

/// Manifest-declared authority available to a declarative HTTP tool.
#[derive(Debug, Clone, Default)]
pub struct HttpDeclarationContext {
    pub pack_id: String,
    pub namespace: String,
    pub permissions: Vec<String>,
    pub external_accounts: Vec<ExternalAccountRequirement>,
}

/// Creates the in-process plugin for one `http_tools` manifest declaration.
pub trait HttpDeclarationPluginFactory: Send + Sync {
    fn create(
        &self,
        id: &str,
        declaration: &DeclarativeHttpToolDeclaration,
        context: &HttpDeclarationContext,
    ) -> Result<Arc<dyn Plugin>, PluginError>;
}

pub struct HttpDeclarationFactoryService(pub Arc<dyn HttpDeclarationPluginFactory>);

/// Immutable selection declaration. Each Agent build creates fresh runtime resources.
#[derive(Clone)]
pub struct ManagedCapabilityPack {
    manager: CapabilityPackManager,
    pack: InstalledCapabilityPack,
    scope: String,
    namespace: String,
    configuration_version: String,
    configuration: Value,
    selected: BTreeSet<String>,
    selected_plugins: BTreeSet<String>,
    selected_pages: BTreeSet<String>,
    selected_mcp: BTreeSet<String>,
    selected_skills: BTreeSet<String>,
    included: Vec<Arc<dyn CapabilityPack>>,
}
impl CapabilityPackManager {
    /// Select an exact installed version. Installing a newer version never changes this value.
    pub fn select(
        &self,
        package: &str,
        requirement: &semver::VersionReq,
        scope: impl Into<String>,
        configuration_version: impl Into<String>,
        configuration: Value,
    ) -> RuntimeResult<ManagedCapabilityPack> {
        self.select_configured(
            package,
            requirement,
            scope,
            BTreeMap::from([(
                package.into(),
                CapabilityPackageConfiguration {
                    version: configuration_version.into(),
                    value: configuration,
                    contributions: None,
                },
            )]),
        )
    }
    /// Configure each package independently; dependencies do not inherit the
    /// root package's configuration or implementation choices.
    pub fn select_configured(
        &self,
        package: &str,
        requirement: &semver::VersionReq,
        scope: impl Into<String>,
        configurations: BTreeMap<String, CapabilityPackageConfiguration>,
    ) -> RuntimeResult<ManagedCapabilityPack> {
        let packs = self.resolve(package, requirement)?;
        let scope = scope.into();
        if configurations
            .keys()
            .any(|id| !packs.iter().any(|pack| &pack.manifest.id == id))
        {
            return Err(RuntimeError::Invalid(
                "configuration references a package outside the dependency graph".into(),
            ));
        }
        let mut root = None;
        let mut included: Vec<Arc<dyn CapabilityPack>> = Vec::new();
        for pack in packs {
            let config = configurations
                .get(&pack.manifest.id)
                .cloned()
                .unwrap_or_default();
            let mut selection = ManagedCapabilityPack {
                manager: self.clone(),
                selected_plugins: pack.manifest.plugins.iter().cloned().collect(),
                selected_pages: pack
                    .manifest
                    .pages
                    .iter()
                    .map(|page| page.id.clone())
                    .collect(),
                selected_mcp: pack
                    .manifest
                    .mcp
                    .iter()
                    .map(|server| server.id.clone())
                    .collect(),
                selected_skills: pack.manifest.skills.iter().cloned().collect(),
                selected: pack
                    .manifest
                    .implementations
                    .iter()
                    .map(|i| i.id.clone())
                    .collect(),
                pack,
                scope: scope.clone(),
                namespace: scope.clone(),
                configuration_version: config.version,
                configuration: config.value,
                included: Vec::new(),
            };
            if let Some(contributions) = config.contributions {
                selection = selection.contributions(contributions)?;
            }
            if selection.pack.manifest.id == package {
                root = Some(selection);
            } else {
                included.push(Arc::new(selection));
            }
        }
        let mut root =
            root.ok_or_else(|| RuntimeError::Invalid("missing selected package".into()))?;
        root.included = included;
        Ok(root)
    }
}
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CapabilityPackageConfiguration {
    pub version: String,
    pub value: Value,
    pub contributions: Option<CapabilityContributionSelection>,
}
impl Default for CapabilityPackageConfiguration {
    fn default() -> Self {
        Self {
            version: "default".into(),
            value: Value::Null,
            contributions: None,
        }
    }
}
impl ManagedCapabilityPack {
    /// Optional lists select contributions independently; omitted lists keep the
    /// existing selection. Dependency implementations are added transitively.
    pub fn contributions(
        mut self,
        selection: CapabilityContributionSelection,
    ) -> RuntimeResult<Self> {
        fn choose(
            current: &mut BTreeSet<String>,
            ids: Option<Vec<String>>,
            available: BTreeSet<String>,
        ) -> RuntimeResult<()> {
            if let Some(ids) = ids {
                let ids: BTreeSet<_> = ids.into_iter().collect();
                if !ids.is_subset(&available) {
                    return Err(RuntimeError::Invalid(
                        "unknown contribution in selection".into(),
                    ));
                }
                *current = ids;
            }
            Ok(())
        }
        choose(
            &mut self.selected_plugins,
            selection.plugins,
            self.pack.manifest.plugins.iter().cloned().collect(),
        )?;
        choose(
            &mut self.selected_pages,
            selection.pages,
            self.pack
                .manifest
                .pages
                .iter()
                .map(|p| p.id.clone())
                .collect(),
        )?;
        choose(
            &mut self.selected_mcp,
            selection.mcp,
            self.pack
                .manifest
                .mcp
                .iter()
                .map(|p| p.id.clone())
                .collect(),
        )?;
        choose(
            &mut self.selected_skills,
            selection.skills,
            self.pack.manifest.skills.iter().cloned().collect(),
        )?;
        if let Some(ids) = selection.implementations {
            self = self.implementations(ids)?;
        }
        Ok(self)
    }
    pub fn implementations(
        mut self,
        selected: impl IntoIterator<Item = impl Into<String>>,
    ) -> RuntimeResult<Self> {
        let selected: BTreeSet<String> = selected.into_iter().map(Into::into).collect();
        if selected.iter().any(|id| {
            !self
                .pack
                .manifest
                .implementations
                .iter()
                .any(|i| &i.id == id)
        }) {
            return Err(RuntimeError::Invalid(
                "selection contains unknown implementation".into(),
            ));
        }
        let mut selected = selected;
        loop {
            let previous = selected.len();
            for declaration in &self.pack.manifest.implementations {
                if selected.contains(&declaration.id) {
                    for dependency in &declaration.dependencies {
                        if self
                            .pack
                            .manifest
                            .implementations
                            .iter()
                            .any(|i| &i.id == dependency)
                        {
                            selected.insert(dependency.clone());
                        }
                        if self.pack.manifest.plugins.contains(dependency) {
                            self.selected_plugins.insert(dependency.clone());
                        }
                        if self
                            .pack
                            .manifest
                            .mcp
                            .iter()
                            .any(|server| &server.id == dependency)
                        {
                            self.selected_mcp.insert(dependency.clone());
                        }
                    }
                }
            }
            if selected.len() == previous {
                break;
            }
        }
        self.selected = selected;
        Ok(self)
    }
    pub fn installed(&self) -> &InstalledCapabilityPack {
        &self.pack
    }
    pub fn scope(&self) -> &str {
        &self.scope
    }
}
impl CapabilityPack for ManagedCapabilityPack {
    fn requires_skills_runtime(&self) -> bool {
        self.pack
            .manifest
            .implementations
            .iter()
            .any(|i| self.selected.contains(&i.id) && i.extension == "framework.skills")
    }
    fn preflight(&self) -> Result<(), AgentError> {
        self.manager
            .validate_versions(&[PackVersionRequirement {
                package: self.pack.manifest.id.clone(),
                version: self.pack.manifest.version.clone(),
                digest: self.pack.digest.clone(),
            }])
            .map_err(|e| AgentError::InvalidConfiguration(e.to_string()))?;
        if !self.pack.manifest.config_schema.is_null() {
            let schema = jsonschema::options()
                .should_validate_formats(true)
                .build(&self.pack.manifest.config_schema)
                .map_err(|e| AgentError::InvalidConfiguration(e.to_string()))?;
            if !schema.is_valid(&self.configuration) {
                return Err(AgentError::InvalidConfiguration(format!(
                    "configuration does not match schema for {}",
                    self.id()
                )));
            }
        }
        Ok(())
    }
    fn id(&self) -> &str {
        &self.pack.manifest.id
    }
    fn configuration(&self) -> &CapabilityConfig {
        &self.configuration
    }
    fn for_framework_scope(&self, scope: &str) -> Option<Arc<dyn CapabilityPack>> {
        let mut selected = self.clone();
        selected.scope = format!("{}:{scope}", self.namespace);
        selected.included = selected
            .included
            .iter()
            .map(|pack| {
                pack.for_framework_scope(scope)
                    .unwrap_or_else(|| pack.clone())
            })
            .collect();
        Some(Arc::new(selected))
    }
    fn included_packs(&self) -> Vec<Arc<dyn CapabilityPack>> {
        self.included.clone()
    }
    fn skill_sources(&self) -> Vec<CapabilitySkillSource> {
        self.pack
            .manifest
            .skills
            .iter()
            .filter(|source| self.selected_skills.contains(*source))
            .map(|relative| CapabilitySkillSource::directory(self.pack.path.join(relative)))
            .collect()
    }
    fn version_bindings(&self) -> Vec<CapabilityVersionBinding> {
        vec![CapabilityVersionBinding {
            package: self.id().into(),
            version: self.pack.manifest.version.to_string(),
            digest: self.pack.digest.clone(),
        }]
    }
    fn protect_task(&self, run: RunId) -> futures::future::BoxFuture<'_, Result<(), AgentError>> {
        let manager = self.manager.clone();
        let pin = DurablePackPin {
            id: format!(
                "{}.{run}.{}",
                crate::manager::hash(self.namespace.as_bytes()),
                self.id()
            ),
            scope: self.namespace.clone(),
            versions: vec![PackVersionRequirement {
                package: self.id().into(),
                version: self.pack.manifest.version.clone(),
                digest: self.pack.digest.clone(),
            }],
        };
        Box::pin(async move {
            tokio::task::spawn_blocking(move || manager.pin(pin))
                .await
                .map_err(|e| AgentError::Run(e.to_string()))?
                .map_err(|e| AgentError::Run(e.to_string()))
        })
    }
    fn release_task(&self, run: RunId) -> futures::future::BoxFuture<'_, Result<(), AgentError>> {
        let manager = self.manager.clone();
        let id = format!(
            "{}.{run}.{}",
            crate::manager::hash(self.namespace.as_bytes()),
            self.id()
        );
        Box::pin(async move {
            tokio::task::spawn_blocking(move || manager.unpin(&id))
                .await
                .map_err(|e| AgentError::Run(e.to_string()))?
                .map_err(|e| AgentError::Run(e.to_string()))
        })
    }
    fn plugins(&self) -> Vec<Arc<dyn Plugin>> {
        let runtime_id = format!("{}.runtime", self.id());
        let shared = Arc::new(SelectedRuntime {
            selection: self.clone(),
            instance: OnceLock::new(),
        });
        let mut plugins: Vec<Arc<dyn Plugin>> = vec![Arc::new(RuntimePlugin {
            id: runtime_id.clone(),
            runtime: shared.clone(),
        })];
        for plugin in &self.pack.manifest.plugins {
            if !self.selected_plugins.contains(plugin) {
                continue;
            }
            plugins.push(Arc::new(DeclaredPlugin {
                id: plugin.clone(),
                runtime_id: runtime_id.clone(),
            }));
        }
        for declaration in &self.pack.manifest.mcp {
            if !self.selected_mcp.contains(&declaration.id) {
                continue;
            }
            plugins.push(Arc::new(ManagedMcpPlugin {
                id: declaration.id.clone(),
                runtime_id: runtime_id.clone(),
                runtime: shared.clone(),
                declaration: declaration.clone(),
            }));
        }
        for declaration in &self.pack.manifest.implementations {
            if self.selected.contains(&declaration.id) {
                plugins.push(Arc::new(RemoteMemberPlugin {
                    declaration: declaration.clone(),
                    runtime_id: runtime_id.clone(),
                    runtime: shared.clone(),
                }));
            }
        }
        for declaration in &self.pack.manifest.http_tools {
            plugins.push(Arc::new(ManagedHttpPlugin {
                id: declaration.id.clone(),
                runtime_id: runtime_id.clone(),
                pack_id: self.pack.manifest.id.clone(),
                namespace: self.namespace.clone(),
                permissions: self.pack.manifest.permissions.clone(),
                external_accounts: self.pack.manifest.external_accounts.clone(),
                declaration: declaration.clone(),
            }));
        }
        if self
            .pack
            .manifest
            .backend
            .as_ref()
            .is_some_and(|backend| backend.kind() == BackendKind::Wasm)
        {
            plugins.push(Arc::new(WasmToolProviderPlugin {
                id: format!("{}.wasm-tools", self.id()),
                runtime_id: runtime_id.clone(),
                runtime: shared.clone(),
            }));
        }
        plugins
    }
}
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CapabilityContributionSelection {
    pub implementations: Option<Vec<String>>,
    pub plugins: Option<Vec<String>>,
    pub pages: Option<Vec<String>>,
    pub mcp: Option<Vec<String>>,
    pub skills: Option<Vec<String>>,
}

struct SelectedRuntime {
    selection: ManagedCapabilityPack,
    instance: OnceLock<Arc<BackendInstance>>,
}
impl SelectedRuntime {
    fn instance(&self) -> Result<Arc<BackendInstance>, PluginError> {
        self.instance
            .get()
            .cloned()
            .ok_or_else(|| PluginError::message("package runtime has not installed"))
    }
}
struct RuntimePlugin {
    id: String,
    runtime: Arc<SelectedRuntime>,
}
#[async_trait]
impl Plugin for RuntimePlugin {
    fn id(&self) -> &str {
        &self.id
    }
    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        let selection = &self.runtime.selection;
        let instance = BackendInstance::new_selected(
            selection.manager.clone(),
            selection.pack.clone(),
            &selection.scope,
            &selection.configuration_version,
            selection.configuration.clone(),
            selection.selected.clone(),
        )
        .map_err(|e| PluginError::message(e.to_string()))?;
        instance
            .select_plugins(selection.selected_plugins.clone())
            .map_err(|e| PluginError::message(e.to_string()))?;
        instance
            .select_pages(selection.selected_pages.clone())
            .map_err(|e| PluginError::message(e.to_string()))?;
        *instance
            .data_scope
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = selection.namespace.clone();
        self.runtime
            .instance
            .set(instance.clone())
            .map_err(|_| PluginError::message("runtime reused across builds"))?;
        let fallback = instance.clone();
        context.on_cleanup(move || {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = fallback.shutdown().await;
                });
            }
        });
        context.contribute(CapabilityInstanceService(vec![instance.clone()]))?;
        context.on_shutdown(
            move || async move { instance.shutdown().await.map_err(|e| e.to_string()) },
        );
        Ok(())
    }
    async fn ready(&self, _: &mut PluginReadyContext<'_>) -> Result<(), PluginError> {
        let selection = &self.runtime.selection;
        if selection
            .pack
            .manifest
            .backend
            .as_ref()
            .is_some_and(|backend| backend.kind() == crate::BackendKind::Native)
            && (!selection.selected.is_empty()
                || !selection.selected_plugins.is_empty()
                || !selection.selected_pages.is_empty())
        {
            self.runtime
                .instance()?
                .peer()
                .await
                .map_err(|e| PluginError::message(e.to_string()))?;
        }
        Ok(())
    }
}
struct DeclaredPlugin {
    id: String,
    runtime_id: String,
}
#[async_trait]
impl Plugin for DeclaredPlugin {
    fn id(&self) -> &str {
        &self.id
    }
    fn dependencies(&self) -> Vec<String> {
        vec![self.runtime_id.clone()]
    }
    async fn install(&self, _: &mut PluginContext<'_>) -> Result<(), PluginError> {
        Ok(())
    }
}
struct RemoteMemberPlugin {
    declaration: ExtensionImplementation,
    runtime_id: String,
    runtime: Arc<SelectedRuntime>,
}
/// Cross-process custom contracts are explicit stable IDs; no Rust Any crosses the wire.
pub struct RemoteExtensionService(pub RemoteImplementation);
#[async_trait]
impl Plugin for RemoteMemberPlugin {
    fn id(&self) -> &str {
        &self.declaration.id
    }
    fn dependencies(&self) -> Vec<String> {
        let mut dependencies = self.declaration.dependencies.clone();
        dependencies.push(self.runtime_id.clone());
        dependencies
    }
    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        let implementation = Arc::new(RemoteImplementation {
            instance: self.runtime.instance()?,
            declaration: self.declaration.clone(),
        });
        context.contribute(RemoteExtensionService((*implementation).clone()))?;
        macro_rules! unique {
            ($service:ident,$contract:ident) => {{
                let binding: Arc<dyn $contract> = implementation.clone();
                context.provide($service(binding.clone()))?;
                context.contribute_extension(binding)
            }};
        }
        macro_rules! multiple {
            ($service:ident,$contract:ident) => {{
                let binding: Arc<dyn $contract> = implementation.clone();
                context.contribute($service(binding.clone()))?;
                context.contribute_extension(binding)
            }};
        }
        macro_rules! model {
            ($service:ident,$contract:ident) => {{
                let model: ModelRef =
                    serde_json::from_value(self.declaration.metadata["model"].clone())
                        .map_err(|e| PluginError::message(e.to_string()))?;
                let binding: Arc<dyn $contract> = implementation.clone();
                let mut registration = $service::new(model, binding.clone());
                if let Some(protocol) = self.declaration.metadata["protocol"].as_str() {
                    registration = registration.protocol(protocol);
                }
                if let Some(capabilities) = self.declaration.metadata.get("capabilities") {
                    registration = registration.capabilities(
                        serde_json::from_value(capabilities.clone())
                            .map_err(|e| PluginError::message(e.to_string()))?,
                    );
                }
                context.contribute(registration)?;
                context.contribute_extension(binding)
            }};
        }
        match self.declaration.extension.as_str() {
            "framework.agent-loop" => multiple!(LoopService, AgentLoop),
            "framework.oauth2-engine" => multiple!(OAuth2EngineService, OAuth2Engine),
            "framework.chat-model" => {
                let connection = self.declaration.metadata["connection"]
                    .as_str()
                    .ok_or_else(|| {
                        PluginError::message("chat implementation needs connection metadata")
                    })?;
                let mut models: Vec<ModelDescriptor> =
                    serde_json::from_value(self.declaration.metadata["models"].clone())
                        .map_err(|e| PluginError::message(e.to_string()))?;
                if let Some(discovery_id) = self.declaration.metadata["discovery"].as_str() {
                    let declaration = self
                        .runtime
                        .selection
                        .pack
                        .manifest
                        .implementations
                        .iter()
                        .find(|i| {
                            i.id == discovery_id
                                && i.extension == "framework.model-discovery"
                                && self.runtime.selection.selected.contains(&i.id)
                        })
                        .ok_or_else(|| {
                            PluginError::message("missing selected discovery implementation")
                        })?;
                    models = RemoteImplementation {
                        instance: implementation.instance.clone(),
                        declaration: declaration.clone(),
                    }
                    .discover()
                    .await
                    .map_err(|e| PluginError::message(e.to_string()))?;
                }
                let adapter: Arc<dyn ChatModel> = implementation.clone();
                let mut binding = ModelConnection::new(connection, adapter.clone(), models);
                if let Some(estimator_id) = self.declaration.metadata["token_estimator"].as_str() {
                    let declaration = self
                        .runtime
                        .selection
                        .pack
                        .manifest
                        .implementations
                        .iter()
                        .find(|i| {
                            i.id == estimator_id
                                && i.extension == "framework.token-estimator"
                                && self.runtime.selection.selected.contains(&i.id)
                        })
                        .ok_or_else(|| {
                            PluginError::message("missing token estimator implementation")
                        })?;
                    binding = binding.with_token_estimator(Arc::new(RemoteImplementation {
                        instance: implementation.instance.clone(),
                        declaration: declaration.clone(),
                    }));
                }
                context.contribute(ModelConnectionService(binding))?;
                context.contribute_extension(adapter)
            }
            "framework.model-discovery" => {
                context.contribute_extension::<dyn ModelDiscovery>(implementation)
            }
            "framework.model-selection" => multiple!(ModelStrategyService, ModelSelectionStrategy),
            "framework.token-estimator" => Ok(()),
            "framework.embedding" => model!(EmbeddingModelService, EmbeddingModel),
            "framework.rerank" => model!(RerankModelService, RerankModel),
            "framework.image" => model!(ImageGenerationModelService, ImageGenerationModel),
            "framework.video" => model!(VideoGenerationModelService, VideoGenerationModel),
            "framework.speech-recognition" => {
                model!(SpeechRecognitionModelService, SpeechRecognitionModel)
            }
            "framework.speech-synthesis" => {
                model!(SpeechSynthesisModelService, SpeechSynthesisModel)
            }
            "framework.realtime" => model!(RealtimeModelService, RealtimeModel),
            "framework.content-detection" => {
                model!(ContentDetectionModelService, ContentDetectionModel)
            }
            "framework.tool-provider" => multiple!(ToolProviderService, ToolProvider),
            "framework.tool-policy" => multiple!(ToolPolicyService, ToolPolicy),
            "framework.context-provider" => {
                multiple!(ContextContributorService, ContextContributor)
            }
            "framework.context-contributor" => {
                multiple!(ContextContributorService, ContextContributor)
            }
            "framework.context-assembler" => multiple!(ContextAssemblerService, ContextAssembler),
            "framework.context-budget" => {
                multiple!(ContextBudgetPolicyService, ContextBudgetPolicy)
            }
            "framework.context-reducer" => {
                if self.declaration.metadata["global_history"] == false {
                    context.contribute_extension::<dyn ContextReducer>(implementation)
                } else {
                    multiple!(ContextReducerService, ContextReducer)
                }
            }
            "framework.skills" => context.contribute_extension::<dyn SkillProvider>(implementation),
            "framework.long-term-memory" => unique!(LongTermMemoryService, LongTermMemory),
            "framework.conversation-store" => unique!(ConversationStoreService, ConversationStore),
            "framework.state-store" => unique!(StateStoreService, StateStore),
            "context.summary-store" => unique!(SummaryStoreService, SummaryStore),
            "context.artifact-store" => unique!(ArtifactStoreService, ArtifactStore),
            "framework.interaction-store" => unique!(InteractionStoreService, InteractionStore),
            "framework.run-middleware" => multiple!(RunMiddlewareService, RunMiddleware),
            "framework.model-middleware" => multiple!(ModelMiddlewareService, ModelMiddleware),
            "framework.tool-middleware" => multiple!(ToolMiddlewareService, ToolMiddleware),
            "framework.lifecycle-hook" => multiple!(RunLifecycleHookService, RunLifecycleHook),
            "framework.event-sink" => {
                let sink: Arc<dyn EventSink> =
                    RemoteObservationSink::new((*implementation).clone());
                context.contribute(EventService(sink.clone()))?;
                context.contribute_extension(sink)
            }
            "framework.run-output" => {
                let factory: Arc<dyn RunOutputFactory> =
                    Arc::new(RemoteOutputFactory((*implementation).clone()));
                context.contribute(RunOutputService(factory.clone()))?;
                context.contribute_extension(factory)?;
                let sink: Arc<dyn EventSink> =
                    Arc::new(RemoteOutputSink((*implementation).clone()));
                context.contribute(EventService(sink))
            }
            extension if !extension.starts_with("framework.") => Ok(()),
            extension => Err(PluginError::message(format!(
                "unsupported framework contract: {extension}"
            ))),
        }
    }
}
#[derive(Clone)]
pub struct RemoteExtensionCall {
    pub implementation: String,
    pub operation: String,
    pub params: Value,
}
#[async_trait]
impl AgentOperation for RemoteExtensionCall {
    type Service = RemoteExtensionService;
    type Output = Value;
    fn select(&self, services: Vec<Arc<Self::Service>>) -> Result<Arc<Self::Service>, AgentError> {
        services
            .into_iter()
            .find(|service| service.0.declaration.id == self.implementation)
            .ok_or_else(|| {
                AgentError::InvalidConfiguration("remote implementation not selected".into())
            })
    }
    async fn execute(
        self,
        service: Arc<Self::Service>,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> Result<Value, AgentError> {
        tokio::select! {_ = cancellation.cancelled()=>Err(AgentError::Cancelled), result=service.0.invoke(&self.operation,self.params)=>result.map_err(|e|match e { RuntimeError::Indeterminate(message)=>AgentError::Indeterminate(message),error=>AgentError::Run(error.to_string()) })}
    }
}

/// Iterate over the active (non-retired) instances in registration order.
fn active_instances(
    instances: &[Arc<BackendInstance>],
) -> impl Iterator<Item = &Arc<BackendInstance>> {
    instances.iter().filter(|instance| !instance.is_retired())
}

/// Pick the active instance with the highest semver version for `pack_id`.
///
/// Several versions of the same package can be installed and selected at the
/// same time; the host resolves a pack to its highest installed version, so
/// the runtime directory does the same instead of returning whichever
/// instance happens to be registered first. Ties on the highest version keep
/// the first registered instance.
fn latest_instance_for_pack(
    instances: &[Arc<BackendInstance>],
    pack_id: &str,
) -> Option<Arc<BackendInstance>> {
    active_instances(instances)
        .filter(|instance| instance.identity.package == pack_id)
        .fold(
            None,
            |latest: Option<&Arc<BackendInstance>>, candidate| match latest {
                Some(current) if current.identity.version >= candidate.identity.version => latest,
                _ => Some(candidate),
            },
        )
        .cloned()
}

pub struct CapabilityInstanceService(pub Vec<Arc<BackendInstance>>);
impl CapabilityInstanceService {
    /// Iterate over the active (non-retired) instances held by this
    /// contribution.
    pub fn active(&self) -> impl Iterator<Item = &Arc<BackendInstance>> {
        active_instances(&self.0)
    }
    /// Find the active instance with the highest semver version belonging to
    /// `pack_id` in this contribution.
    pub fn find_by_pack_id(&self, pack_id: &str) -> Option<Arc<BackendInstance>> {
        latest_instance_for_pack(&self.0, pack_id)
    }
    /// Directory view of the active (non-retired) instances held by this
    /// contribution.
    pub fn directory(&self) -> CapabilityInstanceDirectory {
        CapabilityInstanceDirectory(self.active().cloned().collect())
    }
}
pub struct ListCapabilityInstances;
#[async_trait]
impl AgentOperation for ListCapabilityInstances {
    type Service = CapabilityInstanceService;
    type Output = Vec<InstanceIdentity>;
    fn select(&self, services: Vec<Arc<Self::Service>>) -> Result<Arc<Self::Service>, AgentError> {
        if services.is_empty() {
            return Err(AgentError::MissingService("CapabilityInstanceService"));
        }
        Ok(Arc::new(CapabilityInstanceService(
            services.into_iter().flat_map(|s| s.0.clone()).collect(),
        )))
    }
    async fn execute(
        self,
        service: Arc<Self::Service>,
        _: tokio_util::sync::CancellationToken,
    ) -> Result<Self::Output, AgentError> {
        Ok(service
            .active()
            .map(|instance| instance.identity.clone())
            .collect())
    }
}
pub struct CapabilityInstanceDirectory(pub Vec<Arc<BackendInstance>>);
impl CapabilityInstanceDirectory {
    /// Build a directory from a live Framework service registry snapshot.
    ///
    /// `RuntimePlugin` contributes one [`CapabilityInstanceService`] per
    /// selected capability package instance, so this gathers every active
    /// instance visible to the Framework without extra wiring.
    pub fn from_services(
        registry: &eliteforge_agent_plugin_core::ServiceRegistry,
    ) -> CapabilityInstanceDirectory {
        let mut instances = Vec::new();
        for service in registry.all::<CapabilityInstanceService>() {
            instances.extend(service.active().cloned());
        }
        CapabilityInstanceDirectory(instances)
    }
    /// Iterate over the active (non-retired) instances in the directory.
    pub fn active(&self) -> impl Iterator<Item = &Arc<BackendInstance>> {
        active_instances(&self.0)
    }
    /// Find the active (non-retired) instance with the highest semver version
    /// belonging to `pack_id`.
    pub fn find_by_pack_id(&self, pack_id: &str) -> Option<Arc<BackendInstance>> {
        latest_instance_for_pack(&self.0, pack_id)
    }
}

struct ManagedMcpPlugin {
    id: String,
    runtime_id: String,
    runtime: Arc<SelectedRuntime>,
    declaration: McpDeclaration,
}
#[async_trait]
impl Plugin for ManagedMcpPlugin {
    fn id(&self) -> &str {
        &self.id
    }
    fn dependencies(&self) -> Vec<String> {
        vec![
            self.runtime_id.clone(),
            MCP_DECLARATION_FACTORY_PLUGIN_ID.into(),
        ]
    }
    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        let instance = self.runtime.instance()?;
        let (program, current_dir) = match &self.declaration.transport {
            McpDeclarationTransport::Stdio { program, .. } => {
                let program =
                    self.runtime.selection.pack.path.join(
                        safe_relative(program).map_err(|e| PluginError::message(e.to_string()))?,
                    );
                (
                    Some(program),
                    instance
                        .data_directory()
                        .map_err(|e| PluginError::message(e.to_string()))?,
                )
            }
            McpDeclarationTransport::Http { .. } => (
                None,
                instance
                    .data_directory()
                    .map_err(|e| PluginError::message(e.to_string()))?,
            ),
        };
        let namespace = format!("p_{}", &crate::manager::hash(self.id.as_bytes())[..16]);
        let factory = context
            .services()
            .get::<McpDeclarationFactoryService>()
            .ok_or_else(|| PluginError::message("MCP declaration factory plugin is missing"))?;
        let plugin =
            factory
                .0
                .create(&self.id, &self.declaration, program, current_dir, namespace)?;
        plugin.install(context).await
    }
}

/// Owns one `http_tools` declaration and delegates materialization to the
/// Tier 1 HTTP declaration factory service.
struct ManagedHttpPlugin {
    id: String,
    runtime_id: String,
    pack_id: String,
    namespace: String,
    permissions: Vec<String>,
    external_accounts: Vec<ExternalAccountRequirement>,
    declaration: DeclarativeHttpToolDeclaration,
}
#[async_trait]
impl Plugin for ManagedHttpPlugin {
    fn id(&self) -> &str {
        &self.id
    }
    fn dependencies(&self) -> Vec<String> {
        vec![
            self.runtime_id.clone(),
            HTTP_DECLARATION_FACTORY_PLUGIN_ID.into(),
        ]
    }
    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        if let Some(DeclarativeHttpCredentialBinding::Variable { variable, .. }) =
            &self.declaration.credential
        {
            let variable = variable.trim();
            if !crate::wasm::variable_use_permitted(
                self.permissions.iter().map(String::as_str),
                variable,
            ) {
                return Err(PluginError::message(format!(
                    "HTTP tool {} variable credential `{variable}` requires manifest permission `variable.use:{variable}`",
                    self.id
                )));
            }
        }
        let factory = context
            .services()
            .get::<HttpDeclarationFactoryService>()
            .ok_or_else(|| PluginError::message("HTTP declaration factory plugin is missing"))?;
        let declaration_context = HttpDeclarationContext {
            pack_id: self.pack_id.clone(),
            namespace: self.namespace.clone(),
            permissions: self.permissions.clone(),
            external_accounts: self.external_accounts.clone(),
        };
        let plugin = factory
            .0
            .create(&self.id, &self.declaration, &declaration_context)?;
        plugin.install(context).await
    }
}

/// Installs the guest-exported `tool-provider` of a Tier 2b WASM package as an
/// ordinary in-process [`ToolProvider`].
struct WasmToolProviderPlugin {
    id: String,
    runtime_id: String,
    runtime: Arc<SelectedRuntime>,
}
#[async_trait]
impl Plugin for WasmToolProviderPlugin {
    fn id(&self) -> &str {
        &self.id
    }
    fn dependencies(&self) -> Vec<String> {
        vec![self.runtime_id.clone()]
    }
    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        let instance = self.runtime.instance()?;
        let provider: Arc<dyn ToolProvider> = Arc::new(WasmToolProvider {
            instance,
            namespace: self.id.trim_end_matches(".wasm-tools").to_owned(),
        });
        context.contribute(ToolProviderService(provider.clone()))?;
        context.contribute_extension(provider)
    }
}

pub struct WasmToolProvider {
    instance: Arc<BackendInstance>,
    namespace: String,
}
impl WasmToolProvider {
    fn model_call_name(&self, name: &str) -> String {
        use sha2::Digest;
        let sanitized: String = name
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        let direct = format!("{}__{}", self.namespace, sanitized);
        if !sanitized.is_empty() && direct.len() <= 64 {
            return direct;
        }
        let digest = sha2::Sha256::digest(name.as_bytes());
        let short: String = digest[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        format!("{}__t_{short}", self.namespace)
    }
}
#[async_trait]
impl ToolProvider for WasmToolProvider {
    async fn lease(&self, _: &RunContext) -> Result<ToolLease, AgentError> {
        let definitions = self
            .instance
            .wasm_list_tools()
            .await
            .map_err(|error| AgentError::Run(error.to_string()))?;
        let mut names = BTreeSet::new();
        let mut call_names = BTreeSet::new();
        let mut tools = Vec::with_capacity(definitions.len());
        for definition in definitions {
            if definition.name.is_empty() || !names.insert(definition.name.clone()) {
                return Err(AgentError::Run(
                    "WASM tool provider returned a duplicate or empty tool name".into(),
                ));
            }
            let call_name = self.model_call_name(&definition.name);
            if !call_names.insert(call_name.clone()) {
                return Err(AgentError::Run(
                    "WASM tool provider returned colliding model call names".into(),
                ));
            }
            let descriptor = ToolDescriptor::new(
                format!("wasm/{}/{}", self.namespace, definition.name),
                call_name,
                definition.description,
                definition.input_schema,
            )
            .with_operation_kind(definition.operation_kind);
            tools.push(
                ToolBinding::new(
                    descriptor,
                    WasmToolExecutor {
                        instance: self.instance.clone(),
                        name: definition.name,
                    },
                )
                .with_domain_code(self.namespace.clone())
                .with_source(ToolSource {
                    provider_id: Some(self.namespace.clone()),
                    plugin_id: Some(format!("{}.wasm-tools", self.namespace)),
                    pack_id: Some(self.namespace.clone()),
                    ..Default::default()
                }),
            );
        }
        Ok(ToolLease::new(tools))
    }
}

struct WasmToolExecutor {
    instance: Arc<BackendInstance>,
    name: String,
}
#[async_trait]
impl Tool for WasmToolExecutor {
    async fn call(&self, arguments: Value, context: &RunContext) -> Result<ToolOutput, ToolError> {
        self.instance
            .wasm_call_tool(context, &self.name, arguments)
            .await
    }
}
