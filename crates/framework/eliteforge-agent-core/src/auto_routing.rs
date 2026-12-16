//! Host-owned candidate data and replaceable automatic routing policies.
use crate::*;
use async_trait::async_trait;
use std::{collections::BTreeMap, sync::Arc};

/// Closed set of automatic routing operations exposed by the Framework.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutoRouteKind {
    Chat,
    TextGeneration,
    TextEmbedding,
    MultimodalEmbedding,
    Rerank,
    MultimodalRerank,
}

impl AutoRouteKind {
    /// Stable localization key for host-rendered labels.
    pub const fn i18n_key(self) -> &'static str {
        match self {
            Self::Chat => "framework.auto_route.chat",
            Self::TextGeneration => "framework.auto_route.text_generation",
            Self::TextEmbedding => "framework.auto_route.text_embedding",
            Self::MultimodalEmbedding => "framework.auto_route.multimodal_embedding",
            Self::Rerank => "framework.auto_route.rerank",
            Self::MultimodalRerank => "framework.auto_route.multimodal_rerank",
        }
    }
}

#[derive(Debug, Clone)]
pub struct AutoRouteCandidate {
    pub model: ModelRef,
    pub model_code: String,
    pub provider_id: String,
    pub input_modalities: Vec<Modality>,
    pub protocol: String,
    pub context_window_tokens: Option<usize>,
    /// Opaque policy data interpreted only by the installed router implementation.
    /// Framework dispatch never interprets supplier tags or quality rules.
    /// Contains no credentials or executable adapters.
    pub metadata: BTreeMap<String, serde_json::Value>,
}
impl AutoRouteCandidate {
    pub fn new(model: ModelRef) -> Self {
        Self {
            model_code: model.model.clone(),
            provider_id: model.connection.clone(),
            model,
            input_modalities: vec![Modality::Text],
            protocol: String::new(),
            context_window_tokens: None,
            metadata: BTreeMap::new(),
        }
    }
}

pub struct AutoRouteContext<'a> {
    pub operation: ModelOperation,
    pub stage: &'a str,
    /// Stable host scope (for example workspace/session/agent), never prompt text.
    pub affinity: &'a str,
    /// Invocation/stage/step identity, separate from stable session affinity.
    pub call_key: &'a str,
    pub previous: Option<&'a ModelRef>,
    pub transient_failures: usize,
}

/// Supply one bounded, authorized snapshot. Hosts may enrich or restrict the
/// available runtime candidates, but cannot grant access to unregistered models.
#[crate::extension_point]
pub trait AutoRouteDataSource: Send + Sync {
    fn candidates(
        &self,
        context: &AutoRouteContext<'_>,
        available: &[AutoRouteCandidate],
    ) -> Result<Vec<AutoRouteCandidate>, AgentError>;
}

macro_rules! router_contract {
    ($name:ident, $description:literal) => {
        #[doc = $description]
        #[crate::extension_point]
        pub trait $name: Send + Sync {
            fn candidates(&self, candidates: &[AutoRouteCandidate]) -> Vec<AutoRouteCandidate> {
                candidates.to_vec()
            }
            fn select(
                &self,
                context: &AutoRouteContext<'_>,
                candidates: &[AutoRouteCandidate],
            ) -> Result<ModelRef, AgentError>;
        }
    };
}
router_contract!(
    ChatAutoRouter,
    "Select a chat model. Model compatibility is enforced by the invoker."
);
router_contract!(
    TextGenerationAutoRouter,
    "Select a text-generation model independently of chat affinity and policies."
);
router_contract!(
    TextEmbeddingAutoRouter,
    "Unified embedding route. Input modalities are enforced by the invoker."
);
pub use self::TextEmbeddingAutoRouter as EmbeddingAutoRouter;
router_contract!(RerankAutoRouter, "Text reranking route.");
router_contract!(
    MultimodalRerankAutoRouter,
    "Multimodal reranking route, including text queries in the same candidate set."
);
router_contract!(
    MultimodalEmbeddingAutoRouter,
    "Select an embedding model from candidates for the requested input modalities."
);

/// Opt-in policies, independently replaceable by the host or a capability pack.
/// The host snapshot is passed unchanged to the selected policy; dispatch checks
/// candidate membership without applying supplier or business filters.
#[derive(Clone, Default)]
pub struct AutoRouters {
    pub source: Option<Arc<dyn AutoRouteDataSource>>,
    pub chat: Option<Arc<dyn ChatAutoRouter>>,
    pub text_generation: Option<Arc<dyn TextGenerationAutoRouter>>,
    pub embedding: Option<Arc<dyn TextEmbeddingAutoRouter>>,
    pub multimodal_embedding: Option<Arc<dyn MultimodalEmbeddingAutoRouter>>,
    pub rerank: Option<Arc<dyn RerankAutoRouter>>,
    pub multimodal_rerank: Option<Arc<dyn MultimodalRerankAutoRouter>>,
}
enum RouteKind {
    Default,
    MultimodalEmbedding,
    MultimodalRerank,
    TextGeneration,
}
impl AutoRouters {
    /// Resolve active routing policies from standard `#[extension_point]`
    /// registrations, with fallback to a legacy unique `AutoRouters` service.
    /// Later plugin registrations override earlier defaults; disabling or
    /// uninstalling an overriding pack restores the remaining plugin policies.
    pub fn from_registry(registry: &eliteforge_agent_plugin_core::ServiceRegistry) -> Self {
        let legacy = registry.get::<Self>();
        Self {
            source: registry
                .extensions::<dyn AutoRouteDataSource>()
                .into_iter()
                .last()
                .or_else(|| legacy.as_ref().and_then(|r| r.source.clone())),
            chat: registry
                .extensions::<dyn ChatAutoRouter>()
                .into_iter()
                .last()
                .or_else(|| legacy.as_ref().and_then(|r| r.chat.clone())),
            text_generation: registry
                .extensions::<dyn TextGenerationAutoRouter>()
                .into_iter()
                .last()
                .or_else(|| legacy.as_ref().and_then(|r| r.text_generation.clone())),
            embedding: registry
                .extensions::<dyn TextEmbeddingAutoRouter>()
                .into_iter()
                .last()
                .or_else(|| legacy.as_ref().and_then(|r| r.embedding.clone())),
            multimodal_embedding: registry
                .extensions::<dyn MultimodalEmbeddingAutoRouter>()
                .into_iter()
                .last()
                .or_else(|| legacy.as_ref().and_then(|r| r.multimodal_embedding.clone())),
            rerank: registry
                .extensions::<dyn RerankAutoRouter>()
                .into_iter()
                .last()
                .or_else(|| legacy.as_ref().and_then(|r| r.rerank.clone())),
            multimodal_rerank: registry
                .extensions::<dyn MultimodalRerankAutoRouter>()
                .into_iter()
                .last()
                .or_else(|| legacy.as_ref().and_then(|r| r.multimodal_rerank.clone())),
        }
    }

    pub fn contribute_to(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        if let Some(source) = &self.source {
            context.contribute_extension(source.clone())?;
        }
        if let Some(chat) = &self.chat {
            context.contribute_extension(chat.clone())?;
        }
        if let Some(text_generation) = &self.text_generation {
            context.contribute_extension(text_generation.clone())?;
        }
        if let Some(embedding) = &self.embedding {
            context.contribute_extension(embedding.clone())?;
        }
        if let Some(multimodal_embedding) = &self.multimodal_embedding {
            context.contribute_extension(multimodal_embedding.clone())?;
        }
        if let Some(rerank) = &self.rerank {
            context.contribute_extension(rerank.clone())?;
        }
        if let Some(multimodal_rerank) = &self.multimodal_rerank {
            context.contribute_extension(multimodal_rerank.clone())?;
        }
        Ok(())
    }

    pub fn select(
        &self,
        context: &AutoRouteContext<'_>,
        available: &[AutoRouteCandidate],
    ) -> Result<ModelRef, AgentError> {
        self.select_inner(context, available, RouteKind::Default)
    }
    pub fn select_text_generation(
        &self,
        context: &AutoRouteContext<'_>,
        available: &[AutoRouteCandidate],
    ) -> Result<ModelRef, AgentError> {
        if context.operation != ModelOperation::Chat {
            return Err(AgentError::I18n(I18nMessage::new(
                "framework.auto_route.error.text_generation_requires_chat",
            )));
        }
        self.select_inner(context, available, RouteKind::TextGeneration)
    }
    /// Select a multimodal embedding binding, including text queries in its shared space.
    pub fn select_multimodal_embedding(
        &self,
        context: &AutoRouteContext<'_>,
        available: &[AutoRouteCandidate],
    ) -> Result<ModelRef, AgentError> {
        if context.operation != ModelOperation::Embedding {
            return Err(AgentError::I18n(I18nMessage::new(
                "framework.auto_route.error.multimodal_embedding_requires_embedding",
            )));
        }
        self.select_inner(context, available, RouteKind::MultimodalEmbedding)
    }
    pub fn select_multimodal_rerank(
        &self,
        context: &AutoRouteContext<'_>,
        available: &[AutoRouteCandidate],
    ) -> Result<ModelRef, AgentError> {
        if context.operation != ModelOperation::Rerank {
            return Err(AgentError::I18n(I18nMessage::new(
                "framework.auto_route.error.multimodal_rerank_requires_rerank",
            )));
        }
        self.select_inner(context, available, RouteKind::MultimodalRerank)
    }
    fn select_inner(
        &self,
        context: &AutoRouteContext<'_>,
        available: &[AutoRouteCandidate],
        kind: RouteKind,
    ) -> Result<ModelRef, AgentError> {
        let candidates = match &self.source {
            Some(source) => source.candidates(context, available)?,
            None => available.to_vec(),
        };
        let available = available
            .iter()
            .map(|c| &c.model)
            .collect::<std::collections::BTreeSet<_>>();
        if candidates.iter().any(|c| !available.contains(&c.model)) {
            return Err(AgentError::I18n(I18nMessage::new(
                "framework.auto_route.error.source_returned_unavailable_model",
            )));
        }
        let selected = match context.operation {
            ModelOperation::Chat if matches!(kind, RouteKind::TextGeneration) => self
                .text_generation
                .as_ref()
                .ok_or_else(|| {
                    AgentError::I18n(I18nMessage::new(
                        "framework.auto_route.error.text_generation_router_missing",
                    ))
                })?
                .select(context, &candidates)?,
            ModelOperation::Chat => self
                .chat
                .as_ref()
                .ok_or_else(|| {
                    AgentError::I18n(I18nMessage::new(
                        "framework.auto_route.error.chat_router_missing",
                    ))
                })?
                .select(context, &candidates)?,
            ModelOperation::Embedding if matches!(kind, RouteKind::MultimodalEmbedding) => {
                match (&self.multimodal_embedding, &self.embedding) {
                    (Some(router), _) => router.select(context, &candidates)?,
                    (None, Some(router)) => router.select(context, &candidates)?,
                    _ => {
                        return Err(AgentError::I18n(I18nMessage::new(
                            "framework.auto_route.error.embedding_router_missing",
                        )));
                    }
                }
            }
            ModelOperation::Embedding => match (&self.embedding, &self.multimodal_embedding) {
                (Some(router), _) => router.select(context, &candidates)?,
                (None, Some(router)) => router.select(context, &candidates)?,
                _ => {
                    return Err(AgentError::I18n(I18nMessage::new(
                        "framework.auto_route.error.embedding_router_missing",
                    )));
                }
            },
            ModelOperation::Rerank if matches!(kind, RouteKind::MultimodalRerank) => {
                match (&self.multimodal_rerank, &self.rerank) {
                    (Some(router), _) => router.select(context, &candidates)?,
                    (None, Some(router)) => router.select(context, &candidates)?,
                    _ => {
                        return Err(AgentError::I18n(I18nMessage::new(
                            "framework.auto_route.error.rerank_router_missing",
                        )));
                    }
                }
            }
            ModelOperation::Rerank => match (&self.rerank, &self.multimodal_rerank) {
                (Some(router), _) => router.select(context, &candidates)?,
                (None, Some(router)) => router.select(context, &candidates)?,
                _ => {
                    return Err(AgentError::I18n(I18nMessage::new(
                        "framework.auto_route.error.rerank_router_missing",
                    )));
                }
            },
            _ => {
                return Err(AgentError::I18n(I18nMessage::new(
                    "framework.auto_route.error.operation_not_supported",
                )));
            }
        };
        if !candidates.iter().any(|c| c.model == selected) {
            return Err(AgentError::I18n(I18nMessage::new(
                "framework.auto_route.error.router_selected_unavailable_model",
            )));
        }
        Ok(selected)
    }
}

pub struct AutoRoutersPlugin(pub AutoRouters);
#[async_trait]
impl Plugin for AutoRoutersPlugin {
    fn id(&self) -> &str {
        "model.auto-routers"
    }
    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        self.0.contribute_to(context)?;
        if !context.services().contains::<AutoRouters>() {
            context.provide(self.0.clone())?;
        }
        Ok(())
    }
}

pub struct NamedAutoRoutersPlugin {
    id: String,
    routers: AutoRouters,
}
impl NamedAutoRoutersPlugin {
    pub fn new(id: impl Into<String>, routers: AutoRouters) -> Self {
        Self {
            id: id.into(),
            routers,
        }
    }
}
#[async_trait]
impl Plugin for NamedAutoRoutersPlugin {
    fn id(&self) -> &str {
        &self.id
    }
    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        self.routers.contribute_to(context)
    }
}

/// Adapts chat routing to Agent model selection. Explicit defaults/stages keep
/// their normal precedence; RunRequest.model is handled before this strategy.
pub struct ChatAutoRoutingStrategy {
    pub routers: AutoRouters,
    pub routing: ModelRouting,
}
#[async_trait]
impl ModelSelectionStrategy for ChatAutoRoutingStrategy {
    fn validate(&self, catalog: &ModelCatalog) -> Result<(), AgentError> {
        CatalogModelStrategy(self.routing.clone()).validate(catalog)
    }
    async fn select(
        &self,
        context: &ModelSelectionContext<'_>,
        catalog: &ModelCatalog,
    ) -> Result<ModelRef, AgentError> {
        if let Some(model) = self.routing.selected(ModelOperation::Chat, context.stage) {
            return Ok(model.clone());
        }
        let candidates = catalog
            .models()
            .into_iter()
            .filter_map(|model| {
                let descriptor = catalog.get(&model)?;
                Some(AutoRouteCandidate {
                    model_code: model.model.clone(),
                    provider_id: model.connection.clone(),
                    input_modalities: descriptor.input_modalities.clone(),
                    protocol: catalog.protocol(&model).unwrap_or_default().into(),
                    model,
                    context_window_tokens: descriptor.context_window_tokens,
                    metadata: descriptor.metadata.clone(),
                })
            })
            .collect::<Vec<_>>();
        let call_key = format!("{:?}", (context.stage, context.step));
        self.routers.select(
            &AutoRouteContext {
                operation: ModelOperation::Chat,
                stage: context.stage,
                affinity: &context.run.session_id,
                call_key: &call_key,
                previous: context.previous,
                transient_failures: context.transient_failures,
            },
            &candidates,
        )
    }
}
