//! Durable ReAct model and tool execution state.
use eliteforge_agent_core::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) enum ReactCursor {
    Model,
    Tools {
        assistant: Box<Message>,
        executions: Vec<ToolExecution>,
        /// Storage identity of the step message carrying the provider's tool
        /// calls. It enters the model context once every call has a result.
        #[serde(default)]
        message_id: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ReactState {
    pub(super) request: RunRequest,
    pub(super) steps: usize,
    #[serde(default)]
    pub(super) phase_continuations: usize,
    pub(super) tool_calls: usize,
    #[serde(default)]
    pub(super) tool_batch_limit_reached: bool,
    pub(super) cursor: ReactCursor,
    /// Complete provider response committed with public history before the loop
    /// advances. Recovery consumes it without dispatching the model again.
    #[serde(default)]
    pub(super) pending_model_response: Option<ChatResponse>,
    pub(super) visible_tools: BTreeSet<String>,
    #[serde(default)]
    pub(super) revoked_tools: BTreeSet<String>,
    pub(super) interactions: Vec<InteractionRequest>,
    pub(super) answers: Vec<InteractionResponse>,
    pub(super) output: Content,
    pub(super) structured: Option<serde_json::Value>,
    pub(super) usage: Usage,
    pub(super) budget_usage: Usage,
    #[serde(default)]
    pub(super) child_runs: usize,
    pub(super) outcome: Option<RunStatus>,
}

impl ReactState {
    pub(super) fn interaction_publications(&self) -> Vec<InteractionPublication> {
        self.interactions
            .iter()
            .map(|request| {
                let tool_call = match &self.cursor {
                    ReactCursor::Tools { executions, .. } => executions
                        .iter()
                        .find(|execution| match &request.kind {
                            InteractionKind::Approval { invocation_id } => {
                                execution.invocation_id == *invocation_id
                            }
                            InteractionKind::Input => matches!(
                                &execution.state,
                                ToolExecutionState::Finished(output)
                                    if matches!(
                                        &output.effect,
                                        ToolEffect::RequestInput(input) if input.id == request.id
                                    )
                            ),
                        })
                        .map(|execution| execution.call.clone()),
                    ReactCursor::Model => None,
                };
                InteractionPublication {
                    request: request.clone(),
                    tool_call,
                }
            })
            .collect()
    }
}
