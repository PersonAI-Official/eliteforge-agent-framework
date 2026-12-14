//! Optional goal orchestration over any native Agent loop.
use async_trait::async_trait;
use eliteforge_agent_continuation::{
    ContinuationDecision, ContinuationLoop, ContinuationPolicy, ContinuationRequest,
    ContinuationStep,
};
use eliteforge_agent_core::*;
use eliteforge_agent_framework::{Agent, Framework};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::Mutex;

pub const GOAL_LOOP_ID: &str = "official.loop.goal";
const DEFAULT_GOAL_JUDGE_PROMPT: &str = include_str!("../prompts/goal-judge.txt");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalEvidence {
    pub goal: GoalRecord,
    pub run_id: RunId,
    pub output: Content,
    pub steps: usize,
}

#[async_trait]
pub trait GoalPolicy: Send + Sync {
    async fn evaluate(
        &self,
        evidence: &GoalEvidence,
        parent: &RunContext,
    ) -> Result<GoalDecision, AgentError>;
}

#[derive(Clone)]
pub struct GoalService(pub Arc<dyn SessionLifecycleStore>);

impl GoalService {
    pub async fn set(&self, goal: GoalRecord) -> Result<GoalRecord, StateError> {
        goal.validate()?;
        self.0.create_goal(goal).await
    }

    pub async fn get(&self, id: &str) -> Result<GoalRecord, StateError> {
        self.0.get_goal(id).await
    }

    pub async fn active(&self, session: &str) -> Result<Option<GoalRecord>, StateError> {
        self.0.active_goal(session).await
    }

    pub async fn list(&self, session: &str) -> Result<Vec<GoalRecord>, StateError> {
        self.0.list_goals(session).await
    }

    pub async fn update(&self, goal: GoalRecord, expected: u64) -> Result<GoalRecord, StateError> {
        goal.validate()?;
        let mut prior = self.get(&goal.id).await?;
        if !prior.status.is_open()
            || prior.revision != expected
            || goal.revision != expected
            || goal.session_id != prior.session_id
        {
            return Err(StateError::Conflict);
        }
        prior.objective = goal.objective;
        prior.max_runs = goal.max_runs;
        prior.criteria = goal.criteria;
        if prior.status == GoalStatus::Active
            && prior.max_runs != 0
            && prior.runs_used >= prior.max_runs
        {
            prior.status = GoalStatus::Paused;
            prior.reason = Some("run_limit".into());
        }
        self.save(prior, expected, "GOAL_UPDATED", Value::Null)
            .await
    }

    async fn save(
        &self,
        goal: GoalRecord,
        expected: u64,
        kind: &str,
        payload: Value,
    ) -> Result<GoalRecord, StateError> {
        let mut event = SessionEvent::new(&goal.session_id, kind, payload);
        event.goal_id = Some(goal.id.clone());
        event.run_id = goal.last_run_id;
        self.0.update_goal(goal, expected, event).await
    }

    pub async fn transition(
        &self,
        id: &str,
        expected: u64,
        status: GoalStatus,
        reason: Option<String>,
    ) -> Result<GoalRecord, StateError> {
        let mut goal = self.get(id).await?;
        if (!goal.status.is_open() && status != GoalStatus::Cleared)
            || goal.revision != expected
            || status == GoalStatus::Completed
        {
            return Err(StateError::Conflict);
        }
        if status == GoalStatus::Active && goal.max_runs != 0 && goal.runs_used >= goal.max_runs {
            return Err(StateError::Conflict);
        }
        if status == GoalStatus::Active {
            goal.consecutive_failures = 0;
        }
        goal.status = status;
        goal.reason = reason;
        goal.required_input = None;
        self.save(
            goal,
            expected,
            "GOAL_STATE_CHANGED",
            serde_json::to_value(status).map_err(|error| StateError::Invalid(error.to_string()))?,
        )
        .await
    }

    pub async fn decide(
        &self,
        id: &str,
        expected: u64,
        run: RunId,
        decision: GoalDecision,
    ) -> Result<GoalRecord, StateError> {
        let mut goal = self.get(id).await?;
        if goal.revision != expected || goal.status != GoalStatus::Active {
            return Err(StateError::Conflict);
        }
        if goal.last_run_id == Some(run) {
            return Err(StateError::Conflict);
        }
        if decision.reason.trim().is_empty()
            || (decision.verdict == GoalVerdict::Continue
                && decision
                    .next_input
                    .as_ref()
                    .is_none_or(|input| input.trim().is_empty()))
        {
            return Err(StateError::Invalid(
                "goal verdict needs a reason and continuation needs input".into(),
            ));
        }
        let no_progress = goal.last_decision.as_ref().is_some_and(|last| {
            last.next_input == decision.next_input && last.progress == decision.progress
        });
        goal.runs_used = goal.runs_used.saturating_add(1);
        goal.status = match decision.verdict {
            GoalVerdict::Completed => GoalStatus::Completed,
            GoalVerdict::Blocked | GoalVerdict::NeedsUserInput => GoalStatus::Blocked,
            GoalVerdict::Continue
                if no_progress || (goal.max_runs != 0 && goal.runs_used >= goal.max_runs) =>
            {
                GoalStatus::Paused
            }
            GoalVerdict::Continue => GoalStatus::Active,
        };
        goal.reason = Some(if no_progress && goal.status == GoalStatus::Paused {
            "no_progress".into()
        } else if goal.status == GoalStatus::Paused {
            "run_limit".into()
        } else {
            decision.reason.clone()
        });
        goal.required_input = decision.required_input.clone();
        goal.progress = decision.progress.clone();
        goal.last_run_id = Some(run);
        goal.last_decision = Some(decision.clone());
        goal.consecutive_failures = 0;
        self.save(
            goal,
            expected,
            "GOAL_JUDGED",
            serde_json::to_value(decision)
                .map_err(|error| StateError::Invalid(error.to_string()))?,
        )
        .await
    }

    pub async fn judgement_failed(
        &self,
        id: &str,
        expected: u64,
        reason: String,
    ) -> Result<GoalRecord, StateError> {
        let mut goal = self.get(id).await?;
        if goal.status != GoalStatus::Active || goal.revision != expected {
            return Err(StateError::Conflict);
        }
        goal.consecutive_failures = goal.consecutive_failures.saturating_add(1);
        if goal.consecutive_failures >= 3 {
            goal.status = GoalStatus::Paused;
        }
        goal.reason = Some(reason.clone());
        self.save(goal, expected, "GOAL_JUDGE_FAILED", Value::String(reason))
            .await
    }
}

/// Register once on Framework, alongside the worker's selected loop.
pub struct GoalPlugin;
#[async_trait]
impl Plugin for GoalPlugin {
    fn id(&self) -> &str {
        "official.plugin.goal"
    }
    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        let driver: Arc<dyn AgentLoop> = Arc::new(GoalDriverLoop);
        context.contribute(LoopService(driver.clone()))?;
        context.contribute_extension(driver)
    }
}
struct GoalDriverLoop;
#[async_trait]
impl AgentLoop for GoalDriverLoop {
    fn execution_kind(&self) -> &str {
        "CONTINUATION"
    }
    fn requires_conversations(&self) -> bool {
        false
    }
    fn supports_steering(&self) -> bool {
        false
    }
    fn requires_state(&self) -> bool {
        true
    }
    // All tool execution is delegated to a separately bound, validated Agent.
    fn supports_tool_policy(&self) -> bool {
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
        ContinuationLoop.run(request, context, services).await
    }
}

/// Default judge uses the same controlled model pipeline and shared budget.
#[derive(Default)]
pub struct ModelGoalPolicy {
    pub model: Option<ModelRef>,
}
#[async_trait]
impl GoalPolicy for ModelGoalPolicy {
    async fn evaluate(
        &self,
        evidence: &GoalEvidence,
        parent: &RunContext,
    ) -> Result<GoalDecision, AgentError> {
        let services = parent
            .extensions
            .get::<ScopedAgentServices>()
            .ok_or(AgentError::MissingService("scoped model services"))?;
        let models = services
            .0
            .models
            .as_ref()
            .ok_or(AgentError::MissingService("ChatExecutor"))?;
        let model = self
            .model
            .clone()
            .or_else(|| parent.model.clone())
            .or_else(|| models.catalog().models().into_iter().next())
            .ok_or(AgentError::MissingService("goal judge model"))?;
        let request = ChatRequest {
            options: GenerationOptions::default(),
            tools: vec![],
            extensions: Extensions::default(),
            messages: vec![
                Message::system(ManagedDeveloperPrompts::resolve(
                    parent,
                    "agent.goal-judge",
                    DEFAULT_GOAL_JUDGE_PROMPT.trim(),
                )?)
                .with_instruction_origin(InstructionOrigin::Plugin),
                Message::user(
                    serde_json::to_string(evidence).map_err(|e| AgentError::Run(e.to_string()))?,
                ),
            ],
        };
        let response = models
            .invoke_auxiliary(&model, request, "goal_judge", parent.limits(), parent)
            .await?;
        if !response.tool_calls.is_empty() {
            return Err(AgentError::Run("goal judge returned tool calls".into()));
        }
        let value = match response.structured {
            Some(value) => value,
            None => serde_json::from_str(&response.content.text())
                .map_err(|e| AgentError::Run(format!("invalid goal judgement: {e}")))?,
        };
        serde_json::from_value(value)
            .map_err(|e| AgentError::Run(format!("invalid goal verdict: {e}")))
    }
}

struct LastExecution {
    id: RunId,
    result: RunResult,
}
struct ManagedGoalPolicy {
    worker: Agent,
    request: RunRequest,
    goals: GoalService,
    goal_id: String,
    policy: Arc<dyn GoalPolicy>,
    last: Mutex<LastExecution>,
}
#[async_trait]
impl ContinuationPolicy for ManagedGoalPolicy {
    fn continues_after_child_limit(&self) -> bool {
        true
    }
    async fn evaluate(
        &self,
        _: &Value,
        parent: &RunContext,
    ) -> Result<ContinuationDecision, AgentError> {
        for _ in 0..3 {
            parent.check_cancelled()?;
            let goal = self.goals.get(&self.goal_id).await?;
            if goal.status != GoalStatus::Active {
                return Ok(ContinuationDecision::Complete);
            }
            let last = self.last.lock().await;
            let evidence = GoalEvidence {
                goal: goal.clone(),
                run_id: last.id,
                output: last.result.content.clone(),
                steps: last.result.steps,
            };
            drop(last);
            let judgement = tokio::select! {
                biased;
                _ = parent.cancellation.cancelled() => Err(AgentError::Cancelled),
                _ = tokio::time::sleep_until(parent.deadline) => Err(AgentError::Cancelled),
                result = self.policy.evaluate(&evidence, parent) => result,
            };
            let decision = match judgement {
                Ok(decision) => decision,
                Err(error) if matches!(error.primary(), AgentError::Cancelled) => {
                    return Err(error);
                }
                Err(error) => {
                    self.goals
                        .judgement_failed(&self.goal_id, goal.revision, error.to_string())
                        .await?;
                    continue;
                }
            };
            let applied = match self
                .goals
                .decide(&self.goal_id, goal.revision, evidence.run_id, decision)
                .await
            {
                Ok(goal) => goal,
                Err(StateError::Invalid(reason)) => {
                    self.goals
                        .judgement_failed(&self.goal_id, goal.revision, reason)
                        .await?;
                    continue;
                }
                Err(StateError::Conflict) => return Ok(ContinuationDecision::Complete),
                Err(error) => return Err(error.into()),
            };
            if applied.status != GoalStatus::Active {
                return Ok(ContinuationDecision::Complete);
            }
            return Ok(ContinuationDecision::Continue(
                json!({"input":applied.last_decision.and_then(|d|d.next_input),"revision":applied.revision}),
            ));
        }
        Ok(ContinuationDecision::Complete)
    }
    async fn execute(
        &self,
        next: Value,
        parent: &RunContext,
    ) -> Result<ContinuationStep, AgentError> {
        let goal = self.goals.get(&self.goal_id).await?;
        if goal.status != GoalStatus::Active
            || next.get("revision").and_then(Value::as_u64) != Some(goal.revision)
        {
            return Err(StateError::Conflict.into());
        }
        let input = next
            .get("input")
            .and_then(Value::as_str)
            .ok_or_else(|| AgentError::Run("goal continuation input missing".into()))?;
        let mut request = self.request.clone();
        request.input = input.into();
        request.resume = None;
        request.run_id = None;
        request.execution_scope = None;
        request.conversation_branch = Some("main".into());
        request.goal_id = Some(self.goal_id.clone());
        if let Some(session) = self.last.lock().await.result.external_session.clone() {
            request.extensions.insert(session);
        }
        let handle = self
            .worker
            .start_continuation_owned(request, parent)
            .await?;
        let id = handle.run_id();
        let result = handle.wait().await?;
        let step = ContinuationStep {
            state: json!({"run_id":id}),
            content: result.content.clone(),
            interactions: result.interactions.clone(),
            status: result.status.clone(),
        };
        if result.status != RunStatus::Completed {
            let goal = self.goals.get(&self.goal_id).await?;
            if goal.status == GoalStatus::Active {
                self.goals
                    .transition(
                        &self.goal_id,
                        goal.revision,
                        GoalStatus::Paused,
                        Some("execution_requires_attention".into()),
                    )
                    .await?;
            }
        }
        *self.last.lock().await = LastExecution { id, result };
        Ok(step)
    }
    async fn budget_exhausted(&self, _: &Value, _: &RunContext) -> Result<(), AgentError> {
        let goal = self.goals.get(&self.goal_id).await?;
        if goal.status == GoalStatus::Active {
            self.goals
                .transition(
                    &self.goal_id,
                    goal.revision,
                    GoalStatus::Paused,
                    Some("continuation_budget_exhausted".into()),
                )
                .await?;
        }
        Ok(())
    }
}

/// Resolves persisted goal operations from the selected Framework session store.
pub trait GoalFrameworkExt {
    fn goals(&self) -> Result<GoalService, AgentError>;
}

impl GoalFrameworkExt for Framework {
    fn goals(&self) -> Result<GoalService, AgentError> {
        Ok(GoalService(self.sessions()?.store))
    }
}

/// Optional host-facing goal coordination API. Install [`GoalPlugin`] first.
#[async_trait]
pub trait GoalAgentExt {
    async fn run_to_goal(
        &self,
        request: RunRequest,
        goal_id: &str,
        policy: Arc<dyn GoalPolicy>,
    ) -> Result<RunResult, AgentError>;
}

#[async_trait]
impl GoalAgentExt for Agent {
    /// Run one admitted task, then judge and continue its goal.
    /// Dropping this future cancels the owned current execution.
    async fn run_to_goal(
        &self,
        mut request: RunRequest,
        goal_id: &str,
        policy: Arc<dyn GoalPolicy>,
    ) -> Result<RunResult, AgentError> {
        let framework = self.framework();
        let goals = framework.goals()?;
        let goal = goals.get(goal_id).await?;
        if goal.session_id != request.session_id || goal.status != GoalStatus::Active {
            return Err(StateError::Conflict.into());
        }
        let _goal_admission = framework.admit_exclusive_operation(format!("goal:{goal_id}"))?;
        // Keep the worker binding stable across judgement and child admissions.
        let (mut selection, _binding) = self.pin_selection(format!("goal:{goal_id}"))?;
        selection.agent_loop = Some(GOAL_LOOP_ID.into());
        selection.tool_providers = Some(vec![]);
        selection.tools = Some(vec![]);
        selection.outputs = Some(vec![]);
        // Validate the driver before executing any work.
        let driver = framework.agent(selection).build().await?;
        let execution = async {
            request.goal_id = Some(goal_id.into());
            let handle = self.start(request.clone())?;
            let id = handle.run_id;
            let control = self.control(&handle)?;
            let initial = self.wait(handle).await?;
            if initial.status != RunStatus::Completed {
                let current = goals.get(goal_id).await?;
                if current.status == GoalStatus::Active {
                    goals
                        .transition(
                            goal_id,
                            current.revision,
                            GoalStatus::Paused,
                            Some("initial_execution_requires_attention".into()),
                        )
                        .await?;
                }
                return Ok(initial);
            }
            let observation = self.execution_snapshot(&control, &initial)?;
            let managed = Arc::new(ManagedGoalPolicy {
                worker: self.clone(),
                request: request.clone(),
                goals: goals.clone(),
                goal_id: goal_id.into(),
                policy,
                last: Mutex::new(LastExecution {
                    id,
                    result: initial,
                }),
            });
            let mut continuation = RunRequest::new(&request.session_id, "");
            continuation.goal_id = Some(goal_id.into());
            continuation.extensions.insert(RunLineageOverride {
                parent_run_id: id,
                root_run_id: framework.runs()?.get(id).await?.root_run_id,
            });
            continuation.model = request.model.clone();
            if let Err(error) = (ContinuationRequest {
                policy: managed.clone(),
                initial_state: json!({"run_id":id}),
                initial_execution: observation,
                max_rounds: goal.max_runs as usize,
            })
            .attach(&mut continuation)
            {
                let goal = goals.get(goal_id).await?;
                if goal.status == GoalStatus::Active {
                    goals
                        .transition(
                            goal_id,
                            goal.revision,
                            GoalStatus::Paused,
                            Some(error.to_string()),
                        )
                        .await?;
                }
                return Err(error);
            }
            let execution = driver.run(continuation).await;
            if let Err(error) = execution {
                let goal = goals.get(goal_id).await?;
                if goal.status == GoalStatus::Active {
                    goals
                        .transition(
                            goal_id,
                            goal.revision,
                            GoalStatus::Paused,
                            Some(error.to_string()),
                        )
                        .await?;
                }
                return Err(error);
            }
            Ok(managed.last.lock().await.result.clone())
        }
        .await;
        driver.close().await;
        execution
    }
}
