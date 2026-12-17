//! Optional PersonAI integration. Account credentials remain owned by the host.

mod auto_routing;
mod connection;
mod context;
mod document_parsing;
mod embedding_candidates;
mod models;
mod realtime;
mod services;
mod speech;
pub use speech::PersonAiSpeechRecognitionModel;
mod sync;
mod tools;
pub use auto_routing::*;
pub use document_parsing::{PersonAiDocumentParsingIntent, personai_document_parse_mode};
pub use embedding_candidates::{
    PersonAiEmbeddingKind, PersonAiEmbeddingModel, personai_embedding_batch_limit,
    personai_embedding_candidates,
};

pub use connection::PersonAiConnection;
pub use context::{AccountContext, PersonAiContextHandle, PersonAiContextProvider};
pub use crab_serverapi as sdk;
pub use models::{
    PersonAiModels, personai_embedding_request_body, personai_generation_request_body,
};
pub use services::{PersonAiServices, detect_device_id, validate_device_id};
pub use sync::{PersonAiModelSync, PersonAiSyncStatus, SyncDomainStatus};
pub use tools::{
    PersonAiToolProvider, personai_tool_catalog, personai_tool_catalog_with_categories,
};

use async_trait::async_trait;
use eliteforge_agent_core::{
    CapabilityConfig, CapabilityPack, Plugin, PluginContext, PluginError, PluginReadyContext,
};
use eliteforge_agent_framework::{
    ModelCatalogRefreshService, ModelRuntime, ModelRuntimeService, ModelRuntimeUpdate,
};
use std::{sync::Arc, time::Duration};

/// Settings for an optional PersonAI connection. The host supplies live credentials.
#[derive(Clone)]
pub struct PersonAiConfig {
    pub server_base_url: String,
    pub connection_id: String,
    pub sync_interval: Duration,
    /// Responses-only models are absent from PersonAI's Chat model-list endpoint.
    pub responses_only_models: Vec<String>,
    /// Text embedding bindings are explicitly supplied by the host.
    pub embedding_models: Vec<String>,
    /// Host-verified models that accept text and images in the same embedding space.
    /// The public media catalog does not declare input modalities; never infer them from names.
    pub multimodal_embedding_models: Vec<String>,
}

impl PersonAiConfig {
    pub fn new(server_base_url: impl Into<String>) -> Self {
        Self {
            server_base_url: server_base_url.into(),
            connection_id: "personai".into(),
            sync_interval: Duration::from_secs(300),
            responses_only_models: Vec::new(),
            embedding_models: Vec::new(),
            multimodal_embedding_models: Vec::new(),
        }
    }
}

/// Attaches an initialized host connection without starting another synchronizer.
pub struct PersonAiCapabilityPack {
    connection: Arc<PersonAiConnection>,
    register_tools: bool,
    auto_routers: Option<eliteforge_agent_core::AutoRouters>,
}

impl PersonAiCapabilityPack {
    pub fn new(connection: Arc<PersonAiConnection>) -> Self {
        Self {
            connection,
            register_tools: true,
            auto_routers: None,
        }
    }

    /// Raw provider for composition with ToolDiscoveryPlugin. Install this provider
    /// through discovery and call `without_tools` to avoid duplicate registration.
    pub fn tools(&self) -> PersonAiToolProvider {
        PersonAiToolProvider::new(self.connection.clone())
    }

    /// Keep SDK services and model adapters, while the host registers `tools()`
    /// through its own shared discovery catalog or other ToolProvider composition.
    pub fn without_tools(mut self) -> Self {
        self.register_tools = false;
        self
    }
    /// Install selected routing implementations with the host's data source.
    pub fn with_auto_routers(mut self, routers: eliteforge_agent_core::AutoRouters) -> Self {
        self.auto_routers = Some(routers);
        self
    }

    /// Host access before this pack is moved into `FrameworkBuilder::capability_pack`.
    pub fn services(&self) -> Arc<PersonAiServices> {
        self.connection.services()
    }
    pub fn sync(&self) -> Arc<PersonAiModelSync> {
        self.connection.sync()
    }
}

impl CapabilityPack for PersonAiCapabilityPack {
    fn id(&self) -> &str {
        "framework.personai"
    }
    fn configuration(&self) -> &CapabilityConfig {
        &self.connection.config
    }
    fn plugins(&self) -> Vec<Arc<dyn Plugin>> {
        let mut plugins: Vec<Arc<dyn Plugin>> = vec![Arc::new(PersonAiPlugin {
            connection: self.connection.clone(),
            runtime: ModelRuntime::new(ModelRuntimeUpdate::new("", 0, vec![]))
                .expect("empty model runtime is valid"),
        })];
        if let Some(routers) = &self.auto_routers {
            plugins.push(Arc::new(
                eliteforge_agent_core::NamedAutoRoutersPlugin::new(
                    "capability.personai.auto-routers",
                    routers.clone(),
                ),
            ));
        }
        if self.register_tools {
            plugins.push(Arc::new(
                eliteforge_agent_official_plugin_tools_discovery::ToolDiscoveryPlugin::new()
                    .provider(self.tools()),
            ));
        }
        plugins
    }
}

struct PersonAiPlugin {
    connection: Arc<PersonAiConnection>,
    runtime: Arc<ModelRuntime>,
}

#[async_trait]
impl Plugin for PersonAiPlugin {
    fn id(&self) -> &str {
        "capability.personai"
    }

    async fn install(&self, plugin: &mut PluginContext<'_>) -> Result<(), PluginError> {
        if self.connection.is_closed() {
            return Err(PluginError::message("PersonAI connection is closed"));
        }
        plugin.provide(self.connection.clone())?;
        plugin.provide(self.connection.services.clone())?;
        plugin.provide(self.connection.models.clone())?;
        plugin.provide(self.connection.sync.clone())?;
        plugin.contribute(ModelCatalogRefreshService(self.connection.sync.clone()))?;
        plugin.provide(ModelRuntimeService(self.runtime.clone()))?;
        Ok(())
    }

    async fn ready(&self, plugin: &mut PluginReadyContext<'_>) -> Result<(), PluginError> {
        if self.connection.is_closed() {
            return Err(PluginError::message("PersonAI connection is closed"));
        }
        self.connection
            .sync
            .attach_runtime(&self.runtime)
            .map_err(PluginError::message)?;
        let sync = self.connection.sync.clone();
        let runtime = self.runtime.clone();
        plugin.on_cleanup(move || sync.detach_runtime(&runtime));
        Ok(())
    }
}
