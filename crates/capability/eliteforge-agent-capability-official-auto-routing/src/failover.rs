use eliteforge_agent_core::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
};

/// One instance per run. Failure tracking and sticky selection survive step
/// changes and compatibility filtering; execution/retries stay in Framework.
pub struct RunScopedFailoverAutoRouter {
    pub max_transient_failures: usize,
    state: Mutex<SelectionState>,
}
impl Default for RunScopedFailoverAutoRouter {
    fn default() -> Self {
        Self {
            max_transient_failures: 2,
            state: Mutex::default(),
        }
    }
}
#[derive(Default)]
struct SelectionState {
    failed: BTreeSet<ModelRef>,
    current: Option<ModelRef>,
    retries: BTreeMap<String, usize>,
}
impl ChatAutoRouter for RunScopedFailoverAutoRouter {
    fn select(
        &self,
        context: &AutoRouteContext<'_>,
        candidates: &[AutoRouteCandidate],
    ) -> Result<ModelRef, AgentError> {
        if context.transient_failures > self.max_transient_failures {
            return Err(AgentError::I18n(I18nMessage::new(
                "framework.auto_route.error.fallback_limit_exceeded",
            )));
        }
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if context.transient_failures
            > state
                .retries
                .get(context.call_key)
                .copied()
                .unwrap_or_default()
            && let Some(previous) = context.previous
        {
            state.failed.insert(previous.clone());
        }
        state
            .retries
            .insert(context.call_key.into(), context.transient_failures);
        let selected = state
            .current
            .as_ref()
            .filter(|model| {
                !state.failed.contains(*model) && candidates.iter().any(|c| &c.model == *model)
            })
            .or_else(|| {
                candidates
                    .iter()
                    .map(|c| &c.model)
                    .find(|model| !state.failed.contains(*model))
            })
            .cloned()
            .ok_or_else(|| {
                AgentError::I18n(I18nMessage::new(
                    "framework.auto_route.error.no_compatible_candidates",
                ))
            })?;
        state.current = Some(selected.clone());
        Ok(selected)
    }
}

