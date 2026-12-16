//! Provider-neutral automatic routing plugin implementations.
//! Hosts supply authorized candidates; Framework owns dispatch.
use async_trait::async_trait;
use eliteforge_agent_core::*;
use std::sync::Arc;

mod failover;
pub use failover::RunScopedFailoverAutoRouter;
mod neutral;
pub use neutral::{NeutralAutoRouteSelection, NeutralChatAutoRouter, recovery_candidates};
mod round_robin;
pub use round_robin::RoundRobinAutoRouter;

/// Use host candidate order, advancing only on transient failures.
pub struct OrderedAutoRouter;
/// Stable assignment by affinity and model identity, independent of input order.
pub struct StableAutoRouter;

fn ordered(
    context: &AutoRouteContext<'_>,
    candidates: &[AutoRouteCandidate],
) -> Result<ModelRef, AgentError> {
    candidates
        .get(context.transient_failures)
        .map(|c| c.model.clone())
        .ok_or_else(exhausted)
}

fn stable(
    context: &AutoRouteContext<'_>,
    candidates: &[AutoRouteCandidate],
) -> Result<ModelRef, AgentError> {
    if context.transient_failures == 0
        && let Some(previous) = context.previous
        && candidates.iter().any(|c| &c.model == previous)
    {
        return Ok(previous.clone());
    }
    let mut pool = candidates.iter().collect::<Vec<_>>();
    pool.sort_by_key(|c| {
        (
            std::cmp::Reverse(score(context.affinity, &c.model)),
            c.model.clone(),
        )
    });
    pool.into_iter()
        .skip(context.transient_failures)
        .find(|c| context.transient_failures == 0 || context.previous != Some(&c.model))
        .map(|c| c.model.clone())
        .ok_or_else(exhausted)
}

pub(crate) fn exhausted() -> AgentError {
    AgentError::I18n(I18nMessage::new(
        "framework.auto_route.error.no_remaining_candidates",
    ))
}

fn score(affinity: &str, model: &ModelRef) -> u64 {
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in [affinity, &model.connection, &model.model]
        .into_iter()
        .flat_map(|part| part.bytes().chain([0xff]))
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

macro_rules! implement {
    ($router:ident, $select:ident) => {
        impl TextGenerationAutoRouter for $router {
            fn select(
                &self,
                context: &AutoRouteContext<'_>,
                candidates: &[AutoRouteCandidate],
            ) -> Result<ModelRef, AgentError> {
                $select(context, candidates)
            }
        }
        impl ChatAutoRouter for $router {
            fn select(
                &self,
                context: &AutoRouteContext<'_>,
                candidates: &[AutoRouteCandidate],
            ) -> Result<ModelRef, AgentError> {
                $select(context, candidates)
            }
        }
        impl TextEmbeddingAutoRouter for $router {
            fn select(
                &self,
                context: &AutoRouteContext<'_>,
                candidates: &[AutoRouteCandidate],
            ) -> Result<ModelRef, AgentError> {
                $select(context, candidates)
            }
        }
        impl MultimodalRerankAutoRouter for $router {
            fn select(
                &self,
                context: &AutoRouteContext<'_>,
                candidates: &[AutoRouteCandidate],
            ) -> Result<ModelRef, AgentError> {
                $select(context, candidates)
            }
        }
        impl RerankAutoRouter for $router {
            fn select(
                &self,
                context: &AutoRouteContext<'_>,
                candidates: &[AutoRouteCandidate],
            ) -> Result<ModelRef, AgentError> {
                $select(context, candidates)
            }
        }
        impl MultimodalEmbeddingAutoRouter for $router {
            fn select(
                &self,
                context: &AutoRouteContext<'_>,
                candidates: &[AutoRouteCandidate],
            ) -> Result<ModelRef, AgentError> {
                $select(context, candidates)
            }
        }
    };
}
implement!(OrderedAutoRouter, ordered);
implement!(StableAutoRouter, stable);

/// Standard plugin registering provider-neutral automatic routing extensions
/// into the `PluginContainer` extension registry.
pub struct AutoRoutingPlugin {
    id: String,
    routers: AutoRouters,
}

impl AutoRoutingPlugin {
    pub const DEFAULT_ID: &'static str = "official.plugin.auto-routing";

    pub fn new(routers: AutoRouters) -> Self {
        Self::named(Self::DEFAULT_ID, routers)
    }

    pub fn named(id: impl Into<String>, routers: AutoRouters) -> Self {
        Self {
            id: id.into(),
            routers,
        }
    }

    pub fn default_routers() -> AutoRouters {
        let fallback = Arc::new(StableAutoRouter);
        AutoRouters {
            source: None,
            chat: Some(Arc::new(NeutralChatAutoRouter {
                prefer_responses: true,
                selection: NeutralAutoRouteSelection::Stable,
            })),
            text_generation: Some(fallback.clone()),
            embedding: Some(fallback.clone()),
            multimodal_embedding: Some(fallback.clone()),
            rerank: Some(fallback.clone()),
            multimodal_rerank: Some(fallback),
        }
    }
}

impl Default for AutoRoutingPlugin {
    fn default() -> Self {
        Self::new(Self::default_routers())
    }
}

#[async_trait]
impl Plugin for AutoRoutingPlugin {
    fn id(&self) -> &str {
        &self.id
    }

    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        self.routers.contribute_to(context)
    }
}
