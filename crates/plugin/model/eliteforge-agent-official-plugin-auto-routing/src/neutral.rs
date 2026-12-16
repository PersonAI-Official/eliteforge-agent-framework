use crate::{OrderedAutoRouter, StableAutoRouter};
use eliteforge_agent_core::*;

#[derive(Clone, Copy, Default)]
pub enum NeutralAutoRouteSelection {
    Ordered,
    #[default]
    Stable,
}

/// Provider-neutral chat router supporting session stickiness and optional
/// protocol preference without favouring any specific vendor.
#[derive(Default)]
pub struct NeutralChatAutoRouter {
    pub prefer_responses: bool,
    pub selection: NeutralAutoRouteSelection,
}

impl NeutralChatAutoRouter {
    /// Keep the current model first, then preserve or grow its context window
    /// before considering a smaller one.
    pub fn recovery_candidates(
        candidates: &[AutoRouteCandidate],
        current: &ModelRef,
        window: usize,
    ) -> Vec<AutoRouteCandidate> {
        recovery_candidates(candidates, current, window)
    }

    fn choose(
        &self,
        context: &AutoRouteContext<'_>,
        candidates: &[AutoRouteCandidate],
    ) -> Result<ModelRef, AgentError> {
        let mut pool = candidates.to_vec();
        if context.transient_failures == 0
            && let Some(previous) = context.previous
            && pool.iter().any(|c| &c.model == previous)
        {
            return Ok(previous.clone());
        }
        if self.prefer_responses && pool.iter().any(|c| c.protocol == "openai.responses") {
            pool.sort_by_key(|c| c.protocol != "openai.responses");
            if context.transient_failures == 0 {
                pool.retain(|c| c.protocol == "openai.responses");
            }
        }
        match self.selection {
            NeutralAutoRouteSelection::Ordered => {
                ChatAutoRouter::select(&OrderedAutoRouter, context, &pool)
            }
            NeutralAutoRouteSelection::Stable => {
                ChatAutoRouter::select(&StableAutoRouter, context, &pool)
            }
        }
    }
}

/// Keep the current model first, then preserve/grow its context window
/// before considering a smaller one, without vendor bias.
pub fn recovery_candidates(
    candidates: &[AutoRouteCandidate],
    current: &ModelRef,
    window: usize,
) -> Vec<AutoRouteCandidate> {
    let mut pool = candidates.to_vec();
    pool.sort_by_key(|candidate| {
        let size = candidate.context_window_tokens.unwrap_or_default();
        (
            candidate.model != *current,
            if size == window {
                0
            } else if size > window {
                1
            } else {
                2
            },
            candidate.model.clone(),
        )
    });
    pool
}

impl ChatAutoRouter for NeutralChatAutoRouter {
    fn select(
        &self,
        context: &AutoRouteContext<'_>,
        candidates: &[AutoRouteCandidate],
    ) -> Result<ModelRef, AgentError> {
        self.choose(context, candidates)
    }
}
