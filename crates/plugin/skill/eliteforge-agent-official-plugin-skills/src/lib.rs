//! Standard Agent Skills integration.
//!
//! The default provider discovers system-level and local `SKILL.md` directories.
//! It contributes fixed guidance as an instruction and skill metadata as
//! lower-trust user data. Tools load full skill instructions and resources only
//! when selected.

mod filesystem;
mod tools;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::PathBuf,
    path::{Component, Path},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use eliteforge_agent_core::{
    AgentError, ContextBlock, ContextContributor, ContextContributorService, ContextInput,
    ContextSourceKind, ManagedDeveloperPrompts, Message, Plugin, PluginContext, PluginError,
    PluginReadyContext, RunContext, RunMiddleware, RunNext, RunResult, RunSkillProviders,
    SkillCatalog, SkillDetail, SkillProvider, SkillResource, SkillSummary, ToolLease, ToolProvider,
    ToolProviderService,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;

pub use filesystem::{FileSystemSkillProvider, FileSystemSkillsConfig};

static EMBEDDED_SKILLS_TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);
const DEFAULT_SKILLS_GUIDANCE: &str = include_str!("../prompts/skills-guidance.txt");

/// Restricts the catalog made available to one Agent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SkillSelection {
    /// Every valid discovered skill is available.
    #[default]
    All,
    /// Only these skill names are available. An empty set intentionally exposes
    /// no skills; unknown names fail before model dispatch for that execution.
    Only(BTreeSet<String>),
}

/// Official plugin that presents one [`SkillProvider`] through context and
/// tools. A custom provider can replace the file-system implementation without
/// changing the Agent loop or tool contracts.
pub struct SkillsPlugin {
    provider: Option<Arc<dyn SkillProvider>>,
    selection: SkillSelection,
}

impl Clone for SkillsPlugin {
    fn clone(&self) -> Self {
        Self {
            provider: self.provider.clone(),
            selection: self.selection.clone(),
        }
    }
}

impl Default for SkillsPlugin {
    fn default() -> Self {
        Self::filesystem(FileSystemSkillsConfig::default())
    }
}

impl SkillsPlugin {
    /// Expose skills contributed by capability packages without a filesystem source.
    pub fn sources_only() -> Self {
        Self {
            provider: None,
            selection: SkillSelection::All,
        }
    }

    /// Use a custom provider, such as one backed by an application RAG index.
    pub fn new(provider: impl SkillProvider + 'static) -> Self {
        Self::from_arc(Arc::new(provider))
    }

    /// Use an already shared custom provider.
    pub fn from_arc(provider: Arc<dyn SkillProvider>) -> Self {
        Self {
            provider: Some(provider),
            selection: SkillSelection::All,
        }
    }

    /// Expose skills contributed by selected capability packages without adding
    /// a filesystem source of its own.
    /// Use the standard filesystem provider with explicit directory settings.
    pub fn filesystem(config: FileSystemSkillsConfig) -> Self {
        Self::new(FileSystemSkillProvider::new(config))
    }

    /// Restrict this Agent to a subset of discovered skills.
    pub fn only_skills<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.selection = SkillSelection::Only(names.into_iter().map(Into::into).collect());
        self
    }

    /// Re-enable every discovered skill after a previous [`Self::only_skills`].
    pub fn all_skills(mut self) -> Self {
        self.selection = SkillSelection::All;
        self
    }

    /// Access the configured provider for application diagnostics or reuse.
    pub fn provider(&self) -> Arc<dyn SkillProvider> {
        self.provider
            .clone()
            .unwrap_or_else(|| Arc::new(EmptySkillProvider))
    }

    /// Static tool catalog metadata exposed by this plugin without building a
    /// plugin container or running async initialization.
    pub fn catalog_metadata() -> Vec<eliteforge_agent_core::ToolCatalogEntry> {
        tools::catalog_metadata()
    }
}

#[async_trait]
impl Plugin for SkillsPlugin {
    fn id(&self) -> &str {
        "skills.default"
    }

    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        let runtime = Arc::new(SkillsRuntime::new(self.selection.clone()));
        context.provide(SkillsRuntimeService(runtime.clone()))?;
        context.provide(eliteforge_agent_core::ExplicitSkillSelectionSupport)?;
        context.provide(eliteforge_agent_core::CapabilitySkillRuntimeMarker)?;
        if let Some(provider) = &self.provider {
            context.contribute_extension(provider.clone())?;
        }
        let endpoint = Arc::new(SkillsEndpoint { runtime });
        let context_provider: Arc<dyn ContextContributor> = endpoint.clone();
        let tool_provider: Arc<dyn ToolProvider> = endpoint.clone();
        let run_middleware: Arc<dyn RunMiddleware> = endpoint;
        let guidance: Arc<dyn ContextContributor> = Arc::new(SkillsGuidance);
        context.contribute(ContextContributorService(guidance.clone()))?;
        context.contribute_extension(guidance)?;
        context.contribute(ContextContributorService(context_provider.clone()))?;
        context.contribute_extension(context_provider)?;
        context.contribute(ToolProviderService(tool_provider.clone()))?;
        context.contribute_extension(tool_provider)?;
        context.contribute(eliteforge_agent_core::RunMiddlewareService(
            run_middleware.clone(),
        ))?;
        context.contribute_extension(run_middleware)
    }

    async fn ready(&self, context: &mut PluginReadyContext<'_>) -> Result<(), PluginError> {
        let mut providers: Vec<(String, Arc<dyn SkillProvider>)> = context
            .services()
            .extension_providers::<dyn SkillProvider>()
            .into_iter()
            .map(str::to_owned)
            .zip(context.extensions::<dyn SkillProvider>())
            .collect();
        for registration in context
            .services()
            .all::<eliteforge_agent_core::CapabilitySkillSourceRegistration>()
        {
            let directory = match &registration.source {
                eliteforge_agent_core::CapabilitySkillSource::Directory(path) => path.clone(),
                eliteforge_agent_core::CapabilitySkillSource::Embedded(bundle) => {
                    let root = registration.resource_root.as_deref().ok_or_else(|| {
                        PluginError::message(format!(
                            "capability package `{}` embeds skills; configure a skill resource root",
                            registration.pack_id
                        ))
                    })?;
                    prepare_embedded_skills(root, &registration.pack_id, bundle)?
                }
            };
            providers.push((
                format!("capability-pack:{}", registration.pack_id),
                Arc::new(FileSystemSkillProvider::new(
                    FileSystemSkillsConfig::new()
                        .without_system_directory()
                        .with_local_directory(directory),
                )),
            ));
        }
        context
            .services()
            .get::<SkillsRuntimeService>()
            .ok_or_else(|| PluginError::message("skills runtime service is missing"))?
            .0
            .set_provider(Arc::new(AggregatedSkillProvider::new(providers)))
    }
}

struct SkillsRuntimeService(Arc<SkillsRuntime>);

struct SkillsRuntime {
    provider: RwLock<Option<Arc<dyn SkillProvider>>>,
    selection: SkillSelection,
    snapshots: Mutex<SelectedSkillsSnapshots>,
}

struct SelectedSkills {
    access: Option<BTreeSet<String>>,
    catalog: SkillCatalog,
    skills: BTreeMap<String, SkillSummary>,
    /// The immutable provider snapshot for this run: every skill name maps to
    /// the provider that owns it, so `load` and `read_resource` never mix
    /// providers from another run.
    routes: BTreeMap<String, Arc<dyn SkillProvider>>,
    /// Every provider that contributed to this snapshot, including providers
    /// whose catalog was empty. Released together when the run ends.
    providers: Vec<Arc<dyn SkillProvider>>,
    /// Run-scoped providers captured at snapshot creation. Later calls on the
    /// same logical run must present the identical set.
    run_providers: Vec<(String, Arc<dyn SkillProvider>)>,
    loaded: Mutex<BTreeMap<String, BTreeSet<String>>>,
}

type SelectedSkillsSlot = Arc<OnceCell<Arc<SelectedSkills>>>;
type SelectedSkillsSnapshots = HashMap<eliteforge_agent_core::RunId, SelectedSkillsSlot>;

fn run_provider_list(context: &RunContext) -> Vec<(String, Arc<dyn SkillProvider>)> {
    context
        .extensions
        .get::<RunSkillProviders>()
        .map(|providers| providers.providers.clone())
        .unwrap_or_default()
}

fn same_run_providers(
    left: &[(String, Arc<dyn SkillProvider>)],
    right: &[(String, Arc<dyn SkillProvider>)],
) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|((left_id, left), (right_id, right))| {
                left_id == right_id && Arc::ptr_eq(left, right)
            })
}

impl SkillsRuntime {
    fn new(selection: SkillSelection) -> Self {
        Self {
            provider: RwLock::new(None),
            selection,
            snapshots: Mutex::new(HashMap::new()),
        }
    }

    fn set_provider(&self, provider: Arc<dyn SkillProvider>) -> Result<(), PluginError> {
        let mut slot = self
            .provider
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_some() {
            return Err(PluginError::message(
                "skills runtime is already initialized",
            ));
        }
        *slot = Some(provider);
        Ok(())
    }

    fn provider(&self) -> Result<Arc<dyn SkillProvider>, AgentError> {
        self.provider
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .ok_or_else(|| AgentError::InvalidConfiguration("skills runtime is not ready".into()))
    }

    async fn snapshot(&self, context: &RunContext) -> Result<Arc<SelectedSkills>, AgentError> {
        let run_id = context.run_id;
        let access = context
            .extensions
            .get::<eliteforge_agent_core::SkillAccess>()
            .map(|access| access.names.clone());
        let current = run_provider_list(context);
        let mut stale = None;
        let slot = {
            let mut snapshots = self
                .snapshots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // A host that re-materializes run-scoped providers for a resumed
            // logical run (for example a fresh MCP connection after an
            // `ask_user` pause) supplies new provider instances. Rebuild the
            // snapshot from them instead of routing through released clients.
            let replace = snapshots
                .get(&run_id)
                .and_then(|slot| slot.get())
                .is_some_and(|snapshot| !same_run_providers(&snapshot.run_providers, &current));
            if replace {
                stale = snapshots
                    .remove(&run_id)
                    .and_then(|slot| slot.get().cloned());
            }
            snapshots
                .entry(run_id)
                .or_insert_with(|| Arc::new(OnceCell::new()))
                .clone()
        };
        if let Some(stale) = stale {
            // Providers that are still part of the current snapshot keep their
            // run state; only dropped/replaced instances are released.
            let kept = current
                .iter()
                .map(|(_, provider)| provider.clone())
                .collect::<Vec<_>>();
            let dropped = stale
                .providers
                .iter()
                .filter(|provider| !kept.iter().any(|current| Arc::ptr_eq(current, provider)))
                .cloned()
                .collect::<Vec<_>>();
            self.release_providers(&dropped, context);
        }
        let snapshot = slot
            .get_or_try_init(|| async { self.build_snapshot(context).await.map(Arc::new) })
            .await?;
        if snapshot.access != access {
            return Err(AgentError::InvalidConfiguration(
                "skill permissions changed for an existing logical run".into(),
            ));
        }
        Ok(snapshot.clone())
    }

    /// Build the immutable per-run snapshot from the host-global provider and
    /// every provider in `RunContext.extensions::<RunSkillProviders>()`.
    ///
    /// All catalogs are merged before selection and `SkillAccess` filtering so
    /// run-scoped skills are governed by the same permission and duplicate-name
    /// rules as host skills.
    async fn build_snapshot(&self, context: &RunContext) -> Result<SelectedSkills, AgentError> {
        let run_providers = run_provider_list(context);
        let mut providers: Vec<(String, Arc<dyn SkillProvider>)> =
            vec![("host".to_string(), self.provider()?)];
        for (provider_id, provider) in &run_providers {
            if provider_id.trim().is_empty() {
                return Err(AgentError::InvalidConfiguration(
                    "run skill provider id must not be empty".into(),
                ));
            }
            providers.push((provider_id.clone(), provider.clone()));
        }

        let mut catalog = SkillCatalog::default();
        let mut routes = BTreeMap::new();
        let mut owners = BTreeMap::new();
        let mut snapshot_providers = Vec::new();
        for (provider_id, provider) in &providers {
            let source = provider.catalog(context).await?;
            catalog.diagnostics.extend(source.diagnostics);
            snapshot_providers.push(provider.clone());
            for skill in source.skills {
                let name = skill.name.clone();
                if name.trim().is_empty() {
                    return Err(AgentError::InvalidConfiguration(
                        "SkillProvider returned a skill with an empty name".into(),
                    ));
                }
                if let Some(existing) = owners.insert(name.clone(), provider_id.clone()) {
                    return Err(AgentError::InvalidConfiguration(format!(
                        "skill `{name}` is provided by both `{existing}` and `{provider_id}`"
                    )));
                }
                routes.insert(name, provider.clone());
                catalog.skills.push(skill);
            }
        }
        catalog
            .skills
            .sort_by(|left, right| left.name.cmp(&right.name));

        let mut skills: BTreeMap<String, SkillSummary> = match &self.selection {
            SkillSelection::All => catalog
                .skills
                .iter()
                .map(|skill| (skill.name.clone(), skill.clone()))
                .collect(),
            SkillSelection::Only(names) => {
                let missing = names
                    .iter()
                    .filter(|name| !routes.contains_key(*name))
                    .cloned()
                    .collect::<Vec<_>>();
                if !missing.is_empty() {
                    return Err(AgentError::InvalidConfiguration(format!(
                        "configured skills were not discovered: {}",
                        missing.join(", ")
                    )));
                }
                names
                    .iter()
                    .filter_map(|name| {
                        catalog
                            .skills
                            .iter()
                            .find(|skill| &skill.name == name)
                            .cloned()
                            .map(|skill| (name.clone(), skill))
                    })
                    .collect()
            }
        };
        if let Some(access) = context
            .extensions
            .get::<eliteforge_agent_core::SkillAccess>()
        {
            skills.retain(|name, _| access.allows(name));
            catalog.skills.retain(|skill| access.allows(&skill.name));
        }
        routes.retain(|name, _| skills.contains_key(name));
        Ok(SelectedSkills {
            access: context
                .extensions
                .get::<eliteforge_agent_core::SkillAccess>()
                .map(|access| access.names.clone()),
            catalog,
            skills,
            routes,
            providers: snapshot_providers,
            run_providers,
            loaded: Mutex::new(BTreeMap::new()),
        })
    }

    async fn load(&self, context: &RunContext, name: &str) -> Result<SkillDetail, AgentError> {
        let snapshot = self.snapshot(context).await?;
        let expected = snapshot.skills.get(name).cloned().ok_or_else(|| {
            AgentError::Run(format!("skill `{name}` is not enabled for this execution"))
        })?;
        let route = snapshot.routes.get(name).cloned().ok_or_else(|| {
            AgentError::Run(format!("skill `{name}` is not enabled for this execution"))
        })?;
        let mut detail = route.load(context, name).await?;
        if detail.skill.name != name {
            return Err(AgentError::Run(format!(
                "SkillProvider returned details for `{}` while `{name}` was requested",
                detail.skill.name
            )));
        }
        let mut files = BTreeSet::new();
        for file in &detail.files {
            if validate_resource_path(&file.path).is_err() || !files.insert(file.path.clone()) {
                return Err(AgentError::Run(format!(
                    "SkillProvider returned an invalid resource list for `{name}`"
                )));
            }
        }
        // The metadata shown to the model remains the immutable execution
        // snapshot even when a custom provider decorates its loaded document.
        detail.skill = expected;
        snapshot
            .loaded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(name.to_owned(), files);
        Ok(detail)
    }

    async fn read_resource(
        &self,
        context: &RunContext,
        name: &str,
        path: &str,
    ) -> Result<SkillResource, AgentError> {
        let snapshot = self.snapshot(context).await?;
        if !snapshot.skills.contains_key(name) {
            return Err(AgentError::Run(format!(
                "skill `{name}` is not enabled for this execution"
            )));
        }
        validate_resource_path(path)?;
        let was_loaded = snapshot
            .loaded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(name);
        if !was_loaded {
            // Build the authorized resource index internally without returning
            // the skill document to the model as an extra tool result.
            self.load(context, name).await?;
        }
        let listed = {
            let loaded = snapshot
                .loaded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(files) = loaded.get(name) else {
                return Err(AgentError::Run(format!(
                    "resource index is unavailable for skill `{name}`"
                )));
            };
            files.contains(path)
        };
        if !listed {
            return Err(AgentError::Run(format!(
                "resource `{path}` is not listed by loaded skill `{name}`"
            )));
        }
        let route = snapshot.routes.get(name).cloned().ok_or_else(|| {
            AgentError::Run(format!("skill `{name}` is not enabled for this execution"))
        })?;
        let resource = route.read_resource(context, name, path).await?;
        if resource.skill_name != name || resource.path != path {
            return Err(AgentError::Run(format!(
                "SkillProvider returned a different resource while `{name}/{path}` was requested"
            )));
        }
        Ok(resource)
    }

    async fn diagnostics(
        &self,
        context: &RunContext,
    ) -> Result<Vec<eliteforge_agent_core::SkillDiagnostic>, AgentError> {
        Ok(self.snapshot(context).await?.catalog.diagnostics.clone())
    }

    fn release(&self, context: &RunContext) {
        let removed = self
            .snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&context.run_id)
            .and_then(|slot| slot.get().cloned());
        let mut candidates: Vec<Arc<dyn SkillProvider>> = Vec::new();
        if let Ok(provider) = self.provider() {
            candidates.push(provider);
        }
        if let Some(snapshot) = removed {
            candidates.extend(snapshot.providers.iter().cloned());
        }
        if let Some(run_providers) = context.extensions.get::<RunSkillProviders>() {
            candidates.extend(run_providers.providers.iter().map(|(_, p)| p.clone()));
        }
        self.release_providers(&candidates, context);
    }

    /// Release each distinct provider once, preserving first-seen order.
    fn release_providers(&self, providers: &[Arc<dyn SkillProvider>], context: &RunContext) {
        let mut released: Vec<Arc<dyn SkillProvider>> = Vec::new();
        for provider in providers {
            if released
                .iter()
                .any(|previous| Arc::ptr_eq(previous, provider))
            {
                continue;
            }
            provider.release(context);
            released.push(provider.clone());
        }
    }
}

/// A `SkillProvider` that combines selected package sources into one stable
/// per-run catalog. Name collisions are rejected before a model can load an
/// ambiguous skill.
#[derive(Clone)]
pub struct AggregatedSkillProvider {
    providers: Vec<(String, Arc<dyn SkillProvider>)>,
    snapshots: Arc<Mutex<AggregateSnapshots>>,
}

type AggregateSnapshotSlot = Arc<OnceCell<Arc<AggregateSnapshot>>>;
type AggregateSnapshots = HashMap<eliteforge_agent_core::RunId, AggregateSnapshotSlot>;

struct AggregateSnapshot {
    catalog: SkillCatalog,
    routes: BTreeMap<String, Arc<dyn SkillProvider>>,
}

impl AggregatedSkillProvider {
    pub fn new(providers: Vec<(String, Arc<dyn SkillProvider>)>) -> Self {
        Self {
            providers,
            snapshots: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    async fn snapshot(&self, context: &RunContext) -> Result<Arc<AggregateSnapshot>, AgentError> {
        let slot = self
            .snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(context.run_id)
            .or_insert_with(|| Arc::new(OnceCell::new()))
            .clone();
        let providers = self.providers.clone();
        let snapshot = slot
            .get_or_try_init(|| async move {
                let mut catalog = SkillCatalog::default();
                let mut routes = BTreeMap::new();
                let mut owners = BTreeMap::new();
                for (provider_id, provider) in providers {
                    let source_catalog = provider.catalog(context).await?;
                    catalog.diagnostics.extend(source_catalog.diagnostics);
                    for skill in source_catalog.skills {
                        let name = skill.name.clone();
                        if let Some(existing) = owners.insert(name.clone(), provider_id.clone()) {
                            return Err(AgentError::InvalidConfiguration(format!(
                                "skill `{name}` is provided by both `{existing}` and `{provider_id}`"
                            )));
                        }
                        routes.insert(name, provider.clone());
                        catalog.skills.push(skill);
                    }
                }
                catalog.skills.sort_by(|left, right| left.name.cmp(&right.name));
                Ok::<_, AgentError>(Arc::new(AggregateSnapshot { catalog, routes }))
            })
            .await?;
        Ok(snapshot.clone())
    }
}

#[async_trait]
impl SkillProvider for AggregatedSkillProvider {
    async fn catalog(&self, context: &RunContext) -> Result<SkillCatalog, AgentError> {
        Ok(self.snapshot(context).await?.catalog.clone())
    }

    async fn load(&self, context: &RunContext, name: &str) -> Result<SkillDetail, AgentError> {
        let snapshot = self.snapshot(context).await?;
        let provider = snapshot.routes.get(name).ok_or_else(|| {
            AgentError::Run(format!(
                "skill `{name}` is not available from the selected providers"
            ))
        })?;
        provider.load(context, name).await
    }

    async fn read_resource(
        &self,
        context: &RunContext,
        name: &str,
        path: &str,
    ) -> Result<SkillResource, AgentError> {
        let snapshot = self.snapshot(context).await?;
        let provider = snapshot.routes.get(name).ok_or_else(|| {
            AgentError::Run(format!(
                "skill `{name}` is not available from the selected providers"
            ))
        })?;
        provider.read_resource(context, name, path).await
    }

    fn release(&self, context: &RunContext) {
        self.snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&context.run_id);
        let mut released = Vec::<Arc<dyn SkillProvider>>::new();
        for (_, provider) in &self.providers {
            if released
                .iter()
                .any(|previous| Arc::ptr_eq(previous, provider))
            {
                continue;
            }
            provider.release(context);
            released.push(provider.clone());
        }
    }
}

struct EmptySkillProvider;

#[async_trait]
impl SkillProvider for EmptySkillProvider {
    async fn catalog(&self, _: &RunContext) -> Result<SkillCatalog, AgentError> {
        Ok(SkillCatalog::default())
    }

    async fn load(&self, _: &RunContext, name: &str) -> Result<SkillDetail, AgentError> {
        Err(AgentError::Run(format!("skill `{name}` is not available")))
    }

    async fn read_resource(
        &self,
        _: &RunContext,
        name: &str,
        _: &str,
    ) -> Result<SkillResource, AgentError> {
        Err(AgentError::Run(format!("skill `{name}` is not available")))
    }
}

fn prepare_embedded_skills(
    resource_root: &Path,
    pack_id: &str,
    bundle: &eliteforge_agent_core::EmbeddedCapabilitySkills,
) -> Result<PathBuf, PluginError> {
    if bundle.files.is_empty() || bundle.content_hash.trim().is_empty() {
        return Err(PluginError::message(format!(
            "capability package `{pack_id}` has an empty embedded skills bundle"
        )));
    }
    let content_digest = embedded_content_digest(bundle)?;
    if is_sha256_digest(bundle.content_hash)
        && !bundle.content_hash.eq_ignore_ascii_case(&content_digest)
    {
        return Err(PluginError::message(format!(
            "embedded skills content digest for capability package `{pack_id}` does not match its files"
        )));
    }
    let destination = resource_root
        .join("capability-packs")
        .join(safe_cache_component(pack_id))
        .join(&content_digest)
        .join("skills");
    match fs::metadata(&destination) {
        Ok(metadata) if metadata.is_dir() => return Ok(destination),
        Ok(_) => {
            return Err(PluginError::message(format!(
                "embedded skills destination `{}` is not a directory",
                destination.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(PluginError::message(format!(
                "inspect embedded skills destination `{}` failed: {error}",
                destination.display()
            )));
        }
    }

    let parent = destination.parent().ok_or_else(|| {
        PluginError::message("embedded skills destination has no parent directory")
    })?;
    fs::create_dir_all(parent).map_err(|error| {
        PluginError::message(format!(
            "create embedded skills cache directory `{}` failed: {error}",
            parent.display()
        ))
    })?;
    let temporary = create_embedded_skills_temporary(parent, &content_digest)?;

    let write_result = (|| -> Result<(), PluginError> {
        for file in bundle.files {
            let relative = safe_skill_path(file.path)?;
            let output = temporary.join(relative);
            let output_parent = output.parent().ok_or_else(|| {
                PluginError::message(format!("embedded skill path `{}` has no parent", file.path))
            })?;
            fs::create_dir_all(output_parent).map_err(|error| {
                PluginError::message(format!(
                    "create embedded skill resource directory `{}` failed: {error}",
                    output_parent.display()
                ))
            })?;
            fs::write(&output, file.contents).map_err(|error| {
                PluginError::message(format!(
                    "write embedded skill resource `{}` failed: {error}",
                    output.display()
                ))
            })?;
        }
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_dir_all(&temporary);
        return Err(error);
    }

    match fs::rename(&temporary, &destination) {
        Ok(()) => Ok(destination),
        Err(_) if destination.is_dir() => {
            let _ = fs::remove_dir_all(&temporary);
            Ok(destination)
        }
        Err(error) => {
            let _ = fs::remove_dir_all(&temporary);
            Err(PluginError::message(format!(
                "publish embedded skills directory `{}` failed: {error}",
                destination.display()
            )))
        }
    }
}

fn create_embedded_skills_temporary(
    parent: &Path,
    content_digest: &str,
) -> Result<PathBuf, PluginError> {
    for _ in 0..128 {
        let sequence = EMBEDDED_SKILLS_TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(
            ".skills-{}-{}-{sequence}",
            std::process::id(),
            content_digest
        ));
        match fs::create_dir(&temporary) {
            Ok(()) => return Ok(temporary),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(PluginError::message(format!(
                    "create temporary embedded skills directory `{}` failed: {error}",
                    temporary.display()
                )));
            }
        }
    }
    Err(PluginError::message(format!(
        "create a unique temporary embedded skills directory below `{}` failed after 128 attempts",
        parent.display()
    )))
}

fn safe_skill_path(path: &str) -> Result<&Path, PluginError> {
    let path = Path::new(path);
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(PluginError::message(format!(
            "embedded skill resource path `{}` is not a normal relative path",
            path.display()
        )));
    }
    Ok(path)
}

fn embedded_content_digest(
    bundle: &eliteforge_agent_core::EmbeddedCapabilitySkills,
) -> Result<String, PluginError> {
    let mut files = bundle.files.iter().collect::<Vec<_>>();
    files.sort_by(|left, right| left.path.cmp(right.path));

    let mut paths = BTreeSet::new();
    let mut digest = Sha256::new();
    for file in files {
        safe_skill_path(file.path)?;
        if !paths.insert(file.path) {
            return Err(PluginError::message(format!(
                "embedded skill resource path `{}` is declared more than once",
                file.path
            )));
        }
        digest.update(file.path.as_bytes());
        digest.update([0_u8]);
        digest.update(file.contents);
        digest.update([0_u8]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn is_sha256_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f' | b'A'..=b'F'))
}

fn safe_cache_component(value: &str) -> String {
    value
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn validate_resource_path(path: &str) -> Result<(), AgentError> {
    if path.trim() != path || path.is_empty() || Path::new(path).is_absolute() {
        return Err(AgentError::Run(
            "skill resource path must be a normal relative path".into(),
        ));
    }
    if Path::new(path)
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(AgentError::Run(
            "skill resource path must be a normal relative path".into(),
        ));
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ContextSkill<'a> {
    name: &'a str,
    description: &'a str,
}

#[derive(Clone)]
struct SkillsGuidance;
#[async_trait]
impl ContextContributor for SkillsGuidance {
    fn kind(&self) -> ContextSourceKind {
        ContextSourceKind::Instruction
    }
    fn block_id(&self) -> &str {
        "skills.guidance"
    }
    fn layout_metadata(&self) -> eliteforge_agent_core::ContextBlockMetadata {
        eliteforge_agent_core::ContextBlockMetadata::keyed(
            "plugin.skills.context.instructions.name",
            "plugin.skills.context.instructions.description",
        )
        .with_update_mode(eliteforge_agent_core::ContextBlockUpdateMode::Fixed)
        .with_compression(eliteforge_agent_core::ContextCompressionMetadata::keep())
    }
    async fn contribute(&self, input: &ContextInput<'_>) -> Result<ContextBlock, AgentError> {
        let guidance = ManagedDeveloperPrompts::resolve(
            input.run,
            "skills.guidance",
            DEFAULT_SKILLS_GUIDANCE.trim(),
        )?;
        Ok(ContextBlock::instructions(
            self.block_id(),
            vec![Message::system(guidance)],
        ))
    }
}

struct SkillsEndpoint {
    runtime: Arc<SkillsRuntime>,
}

#[async_trait]
impl ContextContributor for SkillsEndpoint {
    fn supports_requested_skills(&self) -> bool {
        true
    }
    fn kind(&self) -> ContextSourceKind {
        ContextSourceKind::Data
    }
    fn block_id(&self) -> &str {
        "skills.catalog"
    }
    fn layout_metadata(&self) -> eliteforge_agent_core::ContextBlockMetadata {
        eliteforge_agent_core::ContextBlockMetadata::keyed(
            "plugin.skills.context.catalog.name",
            "plugin.skills.context.catalog.description",
        )
        .with_update_mode(eliteforge_agent_core::ContextBlockUpdateMode::Replace)
    }
    fn default_block_config(&self) -> Option<eliteforge_agent_core::ContextBlockConfig> {
        Some(eliteforge_agent_core::ContextBlockConfig::new(
            self.block_id(),
            eliteforge_agent_core::BlockBudget::tokens(8192),
        ))
    }
    async fn contribute(&self, input: &ContextInput<'_>) -> Result<ContextBlock, AgentError> {
        let context = input.run;
        let snapshot = self.runtime.snapshot(context).await?;
        let requested = context
            .extensions
            .get::<eliteforge_agent_core::RequestedSkills>()
            .map(|selected| selected.names())
            .unwrap_or_default();
        let mut explicit = Vec::new();
        for name in &requested {
            // load rechecks the immutable permission snapshot and the current provider grants.
            explicit.push(self.runtime.load(context, name).await?);
        }
        if snapshot.skills.is_empty() && explicit.is_empty() {
            return Ok(ContextBlock {
                id: self.block_id().into(),
                messages: Vec::new(),
                trust: eliteforge_agent_core::ContextTrust::Data,
                source_version: None,
            });
        }
        let skills = snapshot
            .skills
            .values()
            .map(|skill| ContextSkill {
                name: &skill.name,
                description: &skill.description,
            })
            .collect::<Vec<_>>();
        let metadata = serialize_catalog_for_context(&skills)?;
        let mut messages = vec![Message::user(format!(
            "<available_skills>{metadata}</available_skills>"
        ))];
        if !explicit.is_empty() {
            let explicit = serde_json::to_string(&explicit)
                .map_err(|_| AgentError::Run("serialize requested skills failed".into()))?
                .replace('&', "\\u0026")
                .replace('<', "\\u003c")
                .replace('>', "\\u003e");
            messages.push(Message::user(format!(
                "<requested_skills>{explicit}</requested_skills>"
            )));
        }
        Ok(ContextBlock {
            id: self.block_id().into(),
            messages,
            trust: eliteforge_agent_core::ContextTrust::Data,
            source_version: None,
        })
    }
}

fn serialize_catalog_for_context(skills: &[ContextSkill<'_>]) -> Result<String, AgentError> {
    serde_json::to_string(skills)
        .map(|catalog| {
            catalog
                .replace('&', "\\u0026")
                .replace('<', "\\u003c")
                .replace('>', "\\u003e")
        })
        .map_err(|_| AgentError::Run("serialize skill metadata for model context failed".into()))
}

#[async_trait]
impl ToolProvider for SkillsEndpoint {
    fn catalog_metadata(&self) -> Option<Vec<eliteforge_agent_core::ToolCatalogEntry>> {
        Some(tools::catalog_metadata())
    }
    async fn lease(&self, context: &RunContext) -> Result<ToolLease, AgentError> {
        let snapshot = self.runtime.snapshot(context).await?;
        Ok(ToolLease::new(tools::bindings(
            self.runtime.clone(),
            !snapshot.skills.is_empty(),
            true,
        )))
    }
}

#[async_trait]
impl RunMiddleware for SkillsEndpoint {
    async fn intercept(
        &self,
        request: &eliteforge_agent_core::RunRequest,
        context: &RunContext,
        next: RunNext<'_>,
    ) -> Result<RunResult, AgentError> {
        let admission = async {
            if request.resume.is_some()
                && let Some(state) = next.services.state.as_deref()
            {
                let saved = state.load(context.run_id).await?;
                if let Some(value) = saved.state.get("request") {
                    let saved_request: eliteforge_agent_core::RunRequest =
                        serde_json::from_value(value.clone())
                            .map_err(|_| AgentError::Run("invalid saved skill selection".into()))?;
                    if let Some(selected) = context
                        .extensions
                        .get::<eliteforge_agent_core::RequestedSkills>()
                    {
                        selected.extend(&saved_request.requested_skills)?;
                    }
                }
            }
            let names = context
                .extensions
                .get::<eliteforge_agent_core::RequestedSkills>()
                .map(|selected| selected.names())
                .unwrap_or_else(|| request.requested_skills.clone());
            for name in names {
                self.runtime.load(context, &name).await?;
            }
            Ok::<(), AgentError>(())
        }
        .await;
        let result = match admission {
            Ok(()) => next.run().await,
            Err(error) => Err(error),
        };
        let retain_snapshot = result.as_ref().is_ok_and(|result| {
            matches!(
                &result.status,
                eliteforge_agent_core::RunStatus::AwaitingInput
            )
        });
        if !retain_snapshot {
            self.runtime.release(context);
        }
        result
    }
}
