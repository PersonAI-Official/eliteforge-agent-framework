//! Automatic routing policies. Hosts supply data; the Framework owns dispatch.
use eliteforge_agent_core::*;
use std::sync::Arc;
mod failover;
pub use failover::RunScopedFailoverAutoRouter;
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
fn exhausted() -> AgentError {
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

/// Explicit installation: no policy silently replaces an existing selection.
pub struct AutoRoutingCapabilityPack(pub AutoRouters);
impl CapabilityPack for AutoRoutingCapabilityPack {
    fn id(&self) -> &str {
        "auto-routing"
    }
    fn configuration(&self) -> &CapabilityConfig {
        &()
    }
    fn plugins(&self) -> Vec<Arc<dyn Plugin>> {
        vec![Arc::new(AutoRoutersPlugin(self.0.clone()))]
    }
}

