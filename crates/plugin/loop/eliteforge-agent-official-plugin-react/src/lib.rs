use crate::engine::ModelExecutionEngine;
use async_trait::async_trait;
use eliteforge_agent_core::*;
use std::sync::Arc;

mod engine;
mod react_support;
mod state;

pub struct ReactPlugin;

#[async_trait]
impl Plugin for ReactPlugin {
    fn id(&self) -> &str {
        "official.loop.react"
    }

    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        let implementation: Arc<dyn AgentLoop> = Arc::new(ReactLoop);
        context.contribute(LoopService(implementation.clone()))?;
        context.contribute_extension(implementation)
    }
}

struct ReactLoop;

#[async_trait]
impl AgentLoop for ReactLoop {
    fn execution_kind(&self) -> &str {
        "REACT"
    }
    fn supports_resume(&self) -> bool {
        true
    }
    fn requires_interactions(&self) -> bool {
        true
    }
    fn supports_tool_policy(&self) -> bool {
        true
    }
    fn requires_model(&self) -> bool {
        true
    }
    fn requires_state(&self) -> bool {
        true
    }
    fn cooperative_cancellation(&self) -> bool {
        true
    }

    async fn run(
        &self,
        request: &RunRequest,
        context: &RunContext,
        services: &AgentServices,
    ) -> Result<RunResult, AgentError> {
        ModelExecutionEngine::new()
            .run_react(request, context, services)
            .await
    }
}
