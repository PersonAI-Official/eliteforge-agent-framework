//! PersonAI policies consume host metadata; they never read host storage directly.
use eliteforge_agent_core::*;
use eliteforge_agent_official_plugin_auto_routing::{OrderedAutoRouter, StableAutoRouter};

pub const PERSONAI_QUALITY: &str = "personai.quality";
pub const PERSONAI_PROVIDER: &str = "personai.provider";
pub use eliteforge_agent_official_plugin_auto_routing::RunScopedFailoverAutoRouter;

#[derive(Clone, Copy, Default)]
pub enum PersonAiAutoRouteSelection {
    Ordered,
    #[default]
    Stable,
}

/// Shared PersonAI policy for chat, embedding, and reranking routes.
/// Quality is explicit host data: unknown quality cannot pass a High-only filter.
#[derive(Default)]
pub struct PersonAiAutoRouter {
    pub high_quality_only: bool,
    pub prefer_responses: bool,
    pub selection: PersonAiAutoRouteSelection,
}
impl PersonAiAutoRouter {
    /// Keep the current model first, then preserve/grow its context window
    /// before considering a smaller one, without favouring any vendor.
    pub fn recovery_candidates(
        candidates: &[AutoRouteCandidate],
        current: &ModelRef,
        window: usize,
    ) -> Vec<AutoRouteCandidate> {
        eliteforge_agent_official_plugin_auto_routing::recovery_candidates(
            candidates, current, window,
        )
    }
    pub fn candidates(&self, candidates: &[AutoRouteCandidate]) -> Vec<AutoRouteCandidate> {
        candidates
            .iter()
            .filter(|candidate| {
                !self.high_quality_only
                    || !is_personai(candidate)
                    || candidate
                        .metadata
                        .get(PERSONAI_QUALITY)
                        .and_then(|v| v.as_str())
                        == Some("High")
                    || candidate
                        .metadata
                        .get("personai.quality_tiers")
                        .and_then(|v| v.as_array())
                        .is_some_and(|tiers| {
                            tiers.iter().any(|tier| {
                                tier.as_str()
                                    .is_some_and(|tier| tier.eq_ignore_ascii_case("high"))
                            })
                        })
            })
            .cloned()
            .collect()
    }
    fn choose(
        &self,
        context: &AutoRouteContext<'_>,
        candidates: &[AutoRouteCandidate],
    ) -> Result<ModelRef, AgentError> {
        let mut pool = self.candidates(candidates);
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
            PersonAiAutoRouteSelection::Ordered => {
                ChatAutoRouter::select(&OrderedAutoRouter, context, &pool)
            }
            PersonAiAutoRouteSelection::Stable => {
                ChatAutoRouter::select(&StableAutoRouter, context, &pool)
            }
        }
    }
}
fn is_personai(candidate: &AutoRouteCandidate) -> bool {
    candidate
        .metadata
        .get(PERSONAI_PROVIDER)
        .and_then(|v| v.as_bool())
        == Some(true)
}
macro_rules! implement {
    ($contract:ident) => {
        impl $contract for PersonAiAutoRouter {
            fn candidates(&self, candidates: &[AutoRouteCandidate]) -> Vec<AutoRouteCandidate> {
                PersonAiAutoRouter::candidates(self, candidates)
            }
            fn select(
                &self,
                context: &AutoRouteContext<'_>,
                candidates: &[AutoRouteCandidate],
            ) -> Result<ModelRef, AgentError> {
                self.choose(context, candidates)
            }
        }
    };
}
implement!(ChatAutoRouter);

/// Direct text generation has its own candidate policy and no conversation
/// assignment. Restrict PersonAI models to declared Middle/Low candidates
/// without filtering out non-PersonAI models supplied by the host.
#[derive(Default)]
pub struct PersonAiTextGenerationAutoRouter;
impl TextGenerationAutoRouter for PersonAiTextGenerationAutoRouter {
    fn candidates(&self, candidates: &[AutoRouteCandidate]) -> Vec<AutoRouteCandidate> {
        compatible_text_generation_candidates(candidates)
    }
    fn select(
        &self,
        context: &AutoRouteContext<'_>,
        candidates: &[AutoRouteCandidate],
    ) -> Result<ModelRef, AgentError> {
        TextGenerationAutoRouter::select(
            &OrderedAutoRouter,
            context,
            &compatible_text_generation_candidates(candidates),
        )
    }
}

fn compatible_text_generation_candidates(
    candidates: &[AutoRouteCandidate],
) -> Vec<AutoRouteCandidate> {
    let mut pool = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| {
            !is_personai(candidate) || text_generation_quality_rank(candidate).is_some()
        })
        .collect::<Vec<_>>();
    pool.sort_by_key(|(index, candidate)| {
        if is_personai(candidate) {
            (
                text_generation_quality_rank(candidate).unwrap_or(u8::MAX),
                Some(candidate.model.clone()),
                *index,
            )
        } else {
            (0, None, *index)
        }
    });
    pool.into_iter()
        .map(|(_, candidate)| candidate.clone())
        .collect()
}

/// PersonAI supplies only explicitly declared Middle/Low chat models to the
/// text-generation route. This never promotes unknown or High quality models.
pub fn personai_text_generation_candidates(
    candidates: &[AutoRouteCandidate],
) -> Vec<AutoRouteCandidate> {
    let mut pool = candidates
        .iter()
        .filter(|candidate| {
            is_personai(candidate) && text_generation_quality_rank(candidate).is_some()
        })
        .cloned()
        .collect::<Vec<_>>();
    pool.sort_by_key(|candidate| {
        (
            text_generation_quality_rank(candidate),
            candidate.model.clone(),
        )
    });
    pool
}
fn text_generation_quality_rank(candidate: &AutoRouteCandidate) -> Option<u8> {
    if let Some(quality) = candidate.metadata.get(PERSONAI_QUALITY) {
        return match quality.as_str() {
            Some("Middle") => Some(0),
            Some("Low") => Some(1),
            _ => None,
        };
    }
    let tiers = candidate
        .metadata
        .get("personai.quality_tiers")?
        .as_array()?;
    // Native discovery binds the lowest declared tier (see chat_quality).
    if tiers.iter().any(|tier| tier.as_str() == Some("low")) {
        Some(1)
    } else if tiers.iter().any(|tier| tier.as_str() == Some("middle")) {
        Some(0)
    } else {
        None
    }
}
impl TextEmbeddingAutoRouter for PersonAiAutoRouter {
    fn select(
        &self,
        context: &AutoRouteContext<'_>,
        candidates: &[AutoRouteCandidate],
    ) -> Result<ModelRef, AgentError> {
        self.choose(context, candidates)
    }
}
impl MultimodalEmbeddingAutoRouter for PersonAiAutoRouter {
    fn select(
        &self,
        context: &AutoRouteContext<'_>,
        candidates: &[AutoRouteCandidate],
    ) -> Result<ModelRef, AgentError> {
        self.choose(context, candidates)
    }
}
implement!(RerankAutoRouter);

