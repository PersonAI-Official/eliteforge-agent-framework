//! Shared session, goal-record and managed-run contracts. There is no
//! durable session event log: state changes are the records themselves.
use crate::*;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

pub fn lifecycle_time_ms() -> u64 {
    unix_time_ms()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SessionStatus {
    Active,
    Archived,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub title: String,
    pub status: SessionStatus,
    pub revision: u64,
    pub metadata: Value,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}
impl SessionRecord {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            id: RunId::new_v4().to_string(),
            title: title.into(),
            status: SessionStatus::Active,
            revision: 0,
            metadata: Value::Null,
            created_at_ms: lifecycle_time_ms(),
            updated_at_ms: lifecycle_time_ms(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum GoalStatus {
    Active,
    Paused,
    Blocked,
    Completed,
    Cancelled,
    Cleared,
}
impl GoalStatus {
    pub fn is_open(self) -> bool {
        matches!(self, Self::Active | Self::Paused | Self::Blocked)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalCriterion {
    pub id: String,
    pub text: String,
    pub completed: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalRecord {
    pub id: String,
    pub session_id: String,
    pub objective: String,
    pub status: GoalStatus,
    pub revision: u64,
    pub runs_used: u32,
    /// Maximum judged runs; zero means unlimited.
    pub max_runs: u32,
    pub criteria: Vec<GoalCriterion>,
    pub progress: Value,
    pub last_run_id: Option<RunId>,
    pub last_decision: Option<GoalDecision>,
    pub consecutive_failures: u32,
    pub required_input: Option<String>,
    pub reason: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}
impl GoalRecord {
    pub fn new(session_id: impl Into<String>, objective: impl Into<String>) -> Self {
        Self {
            id: RunId::new_v4().to_string(),
            session_id: session_id.into(),
            objective: objective.into(),
            status: GoalStatus::Active,
            revision: 0,
            runs_used: 0,
            max_runs: 0,
            criteria: vec![],
            progress: Value::Null,
            last_run_id: None,
            last_decision: None,
            consecutive_failures: 0,
            required_input: None,
            reason: None,
            created_at_ms: lifecycle_time_ms(),
            updated_at_ms: lifecycle_time_ms(),
        }
    }
    pub fn validate(&self) -> Result<(), StateError> {
        if self.id.trim().is_empty()
            || self.session_id.trim().is_empty()
            || self.objective.trim().is_empty()
            || self.objective.chars().count() > 8000
        {
            return Err(StateError::Invalid(
                "goal requires an identity and objective of at most 8000 characters".into(),
            ));
        }
        Ok(())
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum GoalVerdict {
    Continue,
    Completed,
    Blocked,
    NeedsUserInput,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GoalDecision {
    pub verdict: GoalVerdict,
    pub reason: String,
    pub next_input: Option<String>,
    #[serde(default)]
    pub progress: Value,
    #[serde(default)]
    pub required_input: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ManagedRunStatus {
    Running,
    Completed,
    AwaitingInput,
    Exhausted,
    Failed,
    Cancelled,
    RecoveryRequired,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedRun {
    pub id: RunId,
    pub session_id: String,
    pub execution_scope: String,
    pub conversation_branch: String,
    pub parent_run_id: Option<RunId>,
    pub root_run_id: RunId,
    pub goal_id: Option<String>,
    pub kind: String,
    pub status: ManagedRunStatus,
    pub result: Option<RunResult>,
    pub error: Option<String>,
    /// Trusted host metadata of the run. Terminal runs keep it here once their
    /// checkpoint is gone, so a resume can still attribute the result.
    #[serde(default)]
    pub host_metadata: RunHostMetadata,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub lease_until_ms: u64,
}
impl ManagedRun {
    /// Terminal statuses whose checkpoint no longer exists.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.status,
            ManagedRunStatus::Completed
                | ManagedRunStatus::Exhausted
                | ManagedRunStatus::Cancelled
                | ManagedRunStatus::Failed
        )
    }
}
#[crate::extension_point(single, adapter = crate::SessionLifecyclePlugin)]
#[async_trait]
pub trait SessionLifecycleStore: Send + Sync {
    async fn create_session(&self, session: SessionRecord) -> Result<SessionRecord, StateError>;
    async fn get_session(&self, id: &str) -> Result<SessionRecord, StateError>;
    async fn list_sessions(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SessionRecord>, StateError>;
    /// Selected sessions in input order; absent sessions yield `None`.
    async fn get_sessions(&self, ids: &[String]) -> Result<Vec<Option<SessionRecord>>, StateError>;
    async fn update_session(
        &self,
        session: SessionRecord,
        expected: u64,
    ) -> Result<SessionRecord, StateError>;
    async fn create_goal(&self, goal: GoalRecord) -> Result<GoalRecord, StateError>;
    async fn get_goal(&self, id: &str) -> Result<GoalRecord, StateError>;
    async fn active_goal(&self, session: &str) -> Result<Option<GoalRecord>, StateError>;
    async fn list_goals(&self, session: &str) -> Result<Vec<GoalRecord>, StateError>;
    /// Compare-and-set a goal. A change of `last_run_id` with a decision
    /// records one judgement for that run; judging the same run twice is a
    /// conflict. Runs that are already `FAILED`/`CANCELLED`/`EXHAUSTED`/
    /// `RECOVERY_REQUIRED` cannot be judged.
    async fn update_goal(&self, goal: GoalRecord, expected: u64) -> Result<GoalRecord, StateError>;
    /// Sessions from the input that currently own an open goal.
    async fn find_active_goal_sessions(
        &self,
        session_ids: &[String],
    ) -> Result<Vec<String>, StateError>;
    async fn register_run(&self, run: ManagedRun, resume: bool) -> Result<(), StateError>;
    async fn finish_run(&self, run: ManagedRun) -> Result<(), StateError>;
    async fn get_run(&self, id: RunId) -> Result<ManagedRun, StateError>;
    /// Read selected runs in input order, preserving duplicates and absent IDs.
    /// Adapters should override this compatibility fallback with a storage batch.
    /// The caller owns authorization; these are snapshots, not execution leases.
    async fn find_runs(&self, ids: &[RunId]) -> Result<Vec<Option<ManagedRun>>, StateError> {
        let mut runs = Vec::with_capacity(ids.len());
        for id in ids {
            runs.push(match self.get_run(*id).await {
                Ok(run) => Some(run),
                Err(StateError::NotFound) => None,
                Err(error) => return Err(error),
            });
        }
        Ok(runs)
    }
    async fn list_runs(&self, session: &str) -> Result<Vec<ManagedRun>, StateError>;
    async fn recover_expired_runs(&self) -> Result<usize, StateError>;
    async fn read_context(
        &self,
        session: &str,
        key: &str,
    ) -> Result<Option<(u64, Value)>, StateError>;
    /// One context key across many sessions, in input order; absent keys
    /// yield `None`. Lets hosts batch-assemble session projections without
    /// cross-store joins.
    async fn read_contexts(
        &self,
        session_ids: &[String],
        key: &str,
    ) -> Result<Vec<Option<(u64, Value)>>, StateError>;
    async fn write_context(
        &self,
        session: &str,
        key: &str,
        expected: Option<u64>,
        value: Value,
    ) -> Result<u64, StateError>;
    async fn attach_artifact(
        &self,
        session: &str,
        artifact: &str,
        owned: bool,
    ) -> Result<(), StateError>;
    /// Whether `session` currently owns a reference to `artifact`.
    ///
    /// Custom stores fail closed (`Ok(false)`) so artifact reads cannot succeed
    /// without an explicit ownership record. Storage adapters that keep
    /// `ef_session_artifacts` must answer the membership query.
    async fn has_artifact(&self, _session: &str, _artifact: &str) -> Result<bool, StateError> {
        Ok(false)
    }
}
pub struct SessionLifecycleStoreService(pub Arc<dyn SessionLifecycleStore>);
pub struct SessionLifecyclePlugin(pub Arc<dyn SessionLifecycleStore>);
impl SessionLifecyclePlugin {
    pub fn from_arc(store: Arc<dyn SessionLifecycleStore>) -> Self {
        Self(store)
    }
}
#[async_trait]
impl Plugin for SessionLifecyclePlugin {
    fn id(&self) -> &str {
        "framework.session-lifecycle"
    }
    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        context.provide(SessionLifecycleStoreService(self.0.clone()))?;
        context.contribute_extension(self.0.clone())
    }
}

#[derive(Clone)]
pub struct SessionService {
    pub store: Arc<dyn SessionLifecycleStore>,
    pub deletion: Arc<dyn SessionStore>,
}
impl SessionService {
    pub async fn create(&self, session: SessionRecord) -> Result<SessionRecord, StateError> {
        self.store.create_session(session).await
    }
    pub async fn get(&self, id: &str) -> Result<SessionRecord, StateError> {
        self.store.get_session(id).await
    }
    pub async fn list(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SessionRecord>, StateError> {
        self.store.list_sessions(after, limit).await
    }
    pub async fn update(
        &self,
        session: SessionRecord,
        expected: u64,
    ) -> Result<SessionRecord, StateError> {
        self.store.update_session(session, expected).await
    }
    pub async fn archive(&self, id: &str) -> Result<SessionRecord, StateError> {
        let mut session = self.get(id).await?;
        let revision = session.revision;
        session.status = SessionStatus::Archived;
        self.update(session, revision).await
    }
    pub async fn restore(&self, id: &str) -> Result<SessionRecord, StateError> {
        let mut session = self.get(id).await?;
        let revision = session.revision;
        session.status = SessionStatus::Active;
        self.update(session, revision).await
    }
    pub async fn delete(&self, id: &str) -> Result<bool, StateError> {
        self.deletion.delete_session(id).await
    }
    pub async fn read_context(
        &self,
        id: &str,
        key: &str,
    ) -> Result<Option<(u64, Value)>, StateError> {
        self.store.read_context(id, key).await
    }
    pub async fn read_contexts(
        &self,
        ids: &[String],
        key: &str,
    ) -> Result<Vec<Option<(u64, Value)>>, StateError> {
        self.store.read_contexts(ids, key).await
    }
    pub async fn write_context(
        &self,
        id: &str,
        key: &str,
        expected: Option<u64>,
        value: Value,
    ) -> Result<u64, StateError> {
        self.store.write_context(id, key, expected, value).await
    }
    pub async fn attach_artifact(
        &self,
        id: &str,
        artifact: &str,
        owned: bool,
    ) -> Result<(), StateError> {
        self.store.attach_artifact(id, artifact, owned).await
    }
    /// Whether the session owns a reference to the artifact (fail-closed).
    pub async fn has_artifact(&self, id: &str, artifact: &str) -> Result<bool, StateError> {
        self.store.has_artifact(id, artifact).await
    }
}

#[derive(Clone, Default)]
#[doc(hidden)]
pub struct SessionPersistenceFailure(pub Arc<std::sync::Mutex<Option<StateError>>>);
#[derive(Clone)]
pub struct RunQueryService(pub Arc<dyn SessionLifecycleStore>);
impl RunQueryService {
    pub async fn get(&self, id: RunId) -> Result<ManagedRun, StateError> {
        self.0.get_run(id).await
    }
    pub async fn list(&self, session: &str) -> Result<Vec<ManagedRun>, StateError> {
        self.0.list_runs(session).await
    }
}
