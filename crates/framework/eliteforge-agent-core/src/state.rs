//! Durable execution contracts. A checkpoint is only the loop's private
//! cursor; conversation, history and interaction records commit next to it as
//! an explicit delta and are never embedded in the checkpoint payload.
use crate::*;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{sync::Arc, time::Duration};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum ExecutionStatus {
    Running,
    Waiting,
    Completed,
    Cancelled,
    Failed,
}
impl ExecutionStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Failed)
    }
}

/// Persist intent before invoking any tool. Started without a durable result is
/// indeterminate after losing the executor; it is never an automatic retry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ToolExecutionState {
    Planned,
    Approved,
    WaitingApproval { interaction_id: RunId },
    Started,
    Finished(ToolOutput),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolExecution {
    pub invocation_id: RunId,
    pub tool_id: String,
    pub descriptor: ToolDescriptor,
    pub call: ToolCall,
    pub state: ToolExecutionState,
    /// The model addressed this call through the `tool_execute` gateway
    /// envelope; admission rewrote `call` to the inner tool's call. Old
    /// checkpoints deserialize to false.
    #[serde(default)]
    pub via_gateway: bool,
    /// Provider call whose result contains this independently admitted item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_item: Option<ToolBatchItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preparation: Option<ToolPreparation>,
    /// Whole-batch `offloaded_output` contract (`fileRef`) attached when the
    /// batch result exceeded its model-visible budget. Carried on the first
    /// item execution so the budgeted parent projection is re-derivable from
    /// executions after resume; absent on old checkpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_file_ref: Option<Value>,
    /// Retrieval hint for `batch_file_ref`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_retrieval_hint: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum InteractionKind {
    Input,
    Approval { invocation_id: RunId },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InteractionRequest {
    pub id: RunId,
    pub kind: InteractionKind,
    pub prompt: Content,
    pub response_schema: Value,
    /// UI data supplied by a tool; independent of any transport protocol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<Value>,
    pub expires_at_unix_ms: Option<u64>,
}

impl InteractionRequest {
    pub fn input(prompt: impl Into<Content>, response_schema: Value) -> Result<Self, AgentError> {
        compile_response_schema(&response_schema)?;
        Ok(Self {
            id: RunId::new_v4(),
            kind: InteractionKind::Input,
            prompt: prompt.into(),
            response_schema,
            presentation: None,
            expires_at_unix_ms: None,
        })
    }
    pub fn approval(invocation_id: RunId, prompt: impl Into<Content>) -> Self {
        Self {
            id: RunId::new_v4(),
            kind: InteractionKind::Approval { invocation_id },
            prompt: prompt.into(),
            response_schema: serde_json::json!({"type":"boolean"}),
            presentation: None,
            expires_at_unix_ms: None,
        }
    }
    pub fn validate_response(
        &self,
        response: &InteractionResponse,
        now_unix_ms: u64,
    ) -> Result<(), AgentError> {
        if response.interaction_id != self.id
            || self
                .expires_at_unix_ms
                .is_some_and(|expiry| now_unix_ms >= expiry)
        {
            return Err(AgentError::InvalidConfiguration(
                "stale, expired or mismatched interaction response".into(),
            ));
        }
        let validator = compile_response_schema(&self.response_schema)?;
        let errors: Vec<_> = validator
            .iter_errors(&response.value)
            .take(16)
            .map(|error| format!("{}: {}", error.instance_path(), error.schema_path()))
            .collect();
        if !errors.is_empty() {
            return Err(AgentError::InvalidConfiguration(format!(
                "interaction response does not match schema: {}",
                errors.join("; ")
            )));
        }
        if matches!(self.kind, InteractionKind::Approval { .. }) && !response.value.is_boolean() {
            return Err(AgentError::InvalidConfiguration(
                "approval requires an explicit boolean decision".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InteractionResponse {
    pub interaction_id: RunId,
    pub value: Value,
}

#[derive(Debug, Clone, Default)]
pub struct ResumeRequest {
    pub run_id: RunId,
    pub response: Option<InteractionResponse>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ToolPolicyDecision {
    Allow,
    Deny(String),
    RequireApproval(Content),
}

/// Admission of an original provider binding into the run's tool catalog.
/// Hiding only narrows initial exposure; rejection never discards lease resources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolBindingAdmission {
    Allow,
    Hidden,
    Exclude,
}

#[crate::extension_point(adapter = crate::ToolPolicyPlugin, contribute)]
#[async_trait]
pub trait ToolPolicy: Send + Sync {
    /// Apply host authorization before duplicate catalog detection. This does
    /// not execute a tool or request approval; evaluate remains authoritative
    /// for every invocation, including changes to live permissions.
    async fn admit_binding(
        &self,
        _binding: &ToolBinding,
        _run: &RunContext,
    ) -> Result<ToolBindingAdmission, AgentError> {
        Ok(ToolBindingAdmission::Allow)
    }

    /// Observe the final validated catalog after every admission policy has
    /// narrowed it. Hosts may project descriptor metadata; original executors
    /// and lease ownership remain unchanged.
    async fn catalog_ready(
        &self,
        _bindings: &[ToolBinding],
        _run: &RunContext,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn evaluate(
        &self,
        invocation: &ToolInvocationContext<'_>,
    ) -> Result<ToolPolicyDecision, AgentError>;
}

fn default_execution_scope() -> String {
    "main".into()
}

/// The active-state cursor of one run. It holds only the loop's private
/// state; stores delete it in the same transaction that moves the run to a
/// terminal status, so an idle installation keeps zero checkpoint rows.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    #[serde(default)]
    pub host_metadata: RunHostMetadata,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capability_versions: Vec<CapabilityVersionBinding>,
    pub schema_version: u32,
    pub run_id: RunId,
    pub session_id: String,
    #[serde(default = "default_execution_scope")]
    pub execution_scope: String,
    /// Conversation branch that owns this run's messages. Immutable per run.
    #[serde(default = "default_execution_scope")]
    pub branch: String,
    pub revision: u64,
    pub loop_id: String,
    pub loop_version: u32,
    pub status: ExecutionStatus,
    pub state: Value,
}

impl Checkpoint {
    pub fn with_host_metadata(mut self, request: &RunRequest) -> Self {
        self.host_metadata = request.host_metadata();
        self
    }
    pub fn with_execution_scope(mut self, scope: impl Into<String>) -> Self {
        self.execution_scope = scope.into();
        self
    }
    /// Branch this run's conversation messages belong to.
    pub fn with_branch(mut self, branch: impl Into<String>) -> Self {
        self.branch = branch.into();
        self
    }
    pub fn new(
        run_id: RunId,
        session_id: impl Into<String>,
        loop_id: impl Into<String>,
        loop_version: u32,
        state: Value,
    ) -> Self {
        Self {
            host_metadata: RunHostMetadata::default(),
            capability_versions: Vec::new(),
            schema_version: 1,
            run_id,
            session_id: session_id.into(),
            execution_scope: default_execution_scope(),
            branch: default_execution_scope(),
            revision: 0,
            loop_id: loop_id.into(),
            loop_version,
            status: ExecutionStatus::Running,
            state,
        }
    }
    pub fn validate(&self) -> Result<(), StateError> {
        if self.schema_version != 1 || self.loop_version == 0 {
            return Err(StateError::UnsupportedVersion);
        }
        if self.run_id.is_nil()
            || self.session_id.trim().is_empty()
            || self.execution_scope.trim().is_empty()
            || self.branch.trim().is_empty()
            || self.loop_id.trim().is_empty()
        {
            return Err(StateError::Invalid(
                "checkpoint identity must be nonempty".into(),
            ));
        }
        Ok(())
    }
    pub fn validate_successor(&self, next: &Self) -> Result<(), StateError> {
        next.validate()?;
        if self.run_id != next.run_id
            || self.session_id != next.session_id
            || self.execution_scope != next.execution_scope
            || self.branch != next.branch
            || self.host_metadata != next.host_metadata
            || self.loop_id != next.loop_id
            || self.loop_version != next.loop_version
        {
            return Err(StateError::Invalid(
                "checkpoint identity cannot change".into(),
            ));
        }
        if self.status.is_terminal() {
            return Err(StateError::Conflict);
        }
        Ok(())
    }
}

/// Stable fencing identity for one ownership period, not an in-process mutex.
/// `run_id`, `owner`, and `generation` stay unchanged across successful renewals.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionLease {
    pub run_id: RunId,
    pub owner: RunId,
    pub generation: u64,
    /// Informational expiry snapshot at claim/renew time. Stores must validate
    /// against their authoritative expiry/clock, not this possibly stale value.
    pub expires_at_unix_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, thiserror::Error)]
pub enum StateError {
    #[error("operation result is unknown: {0}")]
    Indeterminate(String),
    #[error("execution state not found")]
    NotFound,
    #[error("execution state revision or predecessor conflict")]
    Conflict,
    #[error("session or run already has an executor")]
    Busy,
    #[error("execution lease lost or expired")]
    LeaseLost,
    #[error("unsupported execution state version")]
    UnsupportedVersion,
    #[error("invalid execution state: {0}")]
    Invalid(String),
    #[error("execution storage error: {0}")]
    Backend(String),
}

/// Records written atomically with a checkpoint. Every item is an upsert by
/// identity; records absent from the delta stay untouched. Stores enforce the
/// same immutability rules as [`HistoryRecords::validate_successor`] against
/// their existing rows, and validate the whole delta against the run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunCommitDelta {
    /// Conversation messages in commit order (see [`RunMessage`]).
    pub messages: Vec<RunMessage>,
    pub steps: Vec<HistoryStep>,
    pub tool_calls: Vec<RunToolCall>,
    pub interactions: Vec<HistoryInteraction>,
}
impl RunCommitDelta {
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
            && self.steps.is_empty()
            && self.tool_calls.is_empty()
            && self.interactions.is_empty()
    }
    /// Self-contained checks. Cross-record references (a tool call's message or
    /// step committed in an earlier delta) are validated by the store against
    /// the run's merged records.
    pub fn validate(&self, run_id: RunId) -> Result<(), StateError> {
        let mut ids = std::collections::HashSet::new();
        for step in &self.steps {
            if step.id.is_empty() || step.run_id != run_id || !ids.insert(&step.id) {
                return Err(StateError::Invalid("invalid history step identity".into()));
            }
        }
        ids.clear();
        for message in &self.messages {
            validate_annotations(&message.history.annotations).map_err(StateError::Invalid)?;
            if message.history.id.is_empty()
                || message.history.run_id != run_id
                || !matches!(message.history.role, Role::User | Role::Assistant)
                || !ids.insert(&message.history.id)
                || matches!(message.context.role, Role::Tool)
                || message.context.tool_call_id.is_some()
            {
                return Err(StateError::Invalid(
                    "invalid commit message; tool results belong to tool call records".into(),
                ));
            }
        }
        let mut calls = std::collections::HashSet::new();
        for call in &self.tool_calls {
            if call.record.id.is_nil()
                || call.record.run_id != run_id
                || !calls.insert(call.record.id)
            {
                return Err(StateError::Invalid("invalid commit tool call".into()));
            }
            if let Some(result) = &call.model_result
                && (result.role != Role::Tool
                    || result.tool_call_id.as_deref() != Some(call.record.call_id.as_str()))
            {
                return Err(StateError::Invalid(
                    "model result must be the tool message of its call".into(),
                ));
            }
        }
        let mut interactions = std::collections::HashSet::new();
        for interaction in &self.interactions {
            if interaction.id.is_nil()
                || interaction.run_id != run_id
                || !interactions.insert(interaction.id)
                || (interaction.response.is_none() && interaction.response_provenance.is_some())
            {
                return Err(StateError::Invalid("invalid history interaction".into()));
            }
        }
        Ok(())
    }
}

/// One conversation message: its public display projection and the
/// provider-private model context of the same unit. `history.id` is the
/// storage identity. A message carrying tool calls must only enter the model
/// context (`in_model_context`) once every one of its calls has a committed
/// model result, so the projected transcript never has unpaired tool calls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunMessage {
    pub history: HistoryMessage,
    pub context: Message,
    pub in_model_context: bool,
}
impl RunMessage {
    pub fn in_context(history: HistoryMessage, context: Message) -> Self {
        Self {
            history,
            context,
            in_model_context: true,
        }
    }
    /// A message the UI shows now but the model does not see yet: a streamed
    /// segment before its response completes, or a carrier whose tool calls
    /// have no results. Promotion happens in the commit that completes them.
    pub fn pending(history: HistoryMessage, context: Message) -> Self {
        Self {
            history,
            context,
            in_model_context: false,
        }
    }
    pub fn id(&self) -> &str {
        &self.history.id
    }
}

/// A tool call's public record plus the exact `Role::Tool` message the model
/// receives for it. Batch children keep independent audit identity and carry
/// no model result; one result per provider call is attached to the parent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunToolCall {
    pub record: HistoryToolInvocation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_result: Option<Message>,
}

/// Everything a run has committed so far, read back for resume and audit.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRecords {
    pub messages: Vec<RunMessage>,
    pub steps: Vec<HistoryStep>,
    pub tool_calls: Vec<RunToolCall>,
    pub interactions: Vec<HistoryInteraction>,
}
impl RunRecords {
    pub fn message(&self, id: &str) -> Option<&RunMessage> {
        self.messages.iter().find(|m| m.id() == id)
    }
    pub fn message_mut(&mut self, id: &str) -> Option<&mut RunMessage> {
        self.messages.iter_mut().find(|m| m.id() == id)
    }
    pub fn tool_call(&self, id: RunId) -> Option<&RunToolCall> {
        self.tool_calls.iter().find(|t| t.record.id == id)
    }
    pub fn tool_call_mut(&mut self, id: RunId) -> Option<&mut RunToolCall> {
        self.tool_calls.iter_mut().find(|t| t.record.id == id)
    }
    pub fn tool_calls_mut(&mut self) -> impl Iterator<Item = &mut RunToolCall> {
        self.tool_calls.iter_mut()
    }
    /// Public history projection for framework history APIs.
    pub fn history(&self) -> HistoryRecords {
        HistoryRecords {
            steps: self.steps.clone(),
            messages: self.messages.iter().map(|m| m.history.clone()).collect(),
            tool_invocations: self.tool_calls.iter().map(|t| t.record.clone()).collect(),
            interactions: self.interactions.clone(),
        }
    }
}

/// Apply an upsert by identity: replace a matching record or append.
pub trait RunRecord: Clone + PartialEq {
    fn record_id(&self) -> String;
}
impl RunRecord for HistoryStep {
    fn record_id(&self) -> String {
        self.id.clone()
    }
}
impl RunRecord for RunMessage {
    fn record_id(&self) -> String {
        self.history.id.clone()
    }
}
impl RunRecord for RunToolCall {
    fn record_id(&self) -> String {
        self.record.id.to_string()
    }
}
impl RunRecord for HistoryInteraction {
    fn record_id(&self) -> String {
        self.id.to_string()
    }
}
pub fn upsert_record<T: RunRecord>(records: &mut Vec<T>, record: T) {
    match records
        .iter_mut()
        .find(|r| r.record_id() == record.record_id())
    {
        Some(existing) => *existing = record,
        None => records.push(record),
    }
}

#[crate::extension_point(single, adapter = crate::StateStorePlugin)]
#[async_trait]
pub trait StateStore: Send + Sync {
    /// Register a new run at revision zero. `previous_run` is the active run
    /// the caller observed in this execution scope, if any; the store rejects
    /// the create with `Busy` while any run is active in the scope and with
    /// `Conflict` when the active run differs from `previous_run`. The delta
    /// commits in the same transaction as the checkpoint.
    async fn create(
        &self,
        checkpoint: Checkpoint,
        delta: RunCommitDelta,
        previous_run: Option<RunId>,
    ) -> Result<Checkpoint, StateError>;
    async fn load(&self, run_id: RunId) -> Result<Checkpoint, StateError>;
    /// Active checkpoint of the main scope, if any run is still running or waiting.
    async fn latest(&self, session_id: &str) -> Result<Option<Checkpoint>, StateError>;
    /// Active checkpoint in one execution scope; scopes are independent heads.
    async fn latest_scope(
        &self,
        session_id: &str,
        scope: &str,
    ) -> Result<Option<Checkpoint>, StateError>;
    /// Acquire exclusive ownership with a newer fencing generation. Reclaiming
    /// an expired/released lease must fence its former owner, even if reused.
    async fn claim(
        &self,
        run_id: RunId,
        owner: RunId,
        ttl: Duration,
    ) -> Result<ExecutionLease, StateError>;
    /// Extend the live ownership period without changing its fencing identity.
    /// Earlier expiry snapshots remain valid for renew/commit/release. Check
    /// the store's authoritative expiry atomically; never revive a lost lease.
    async fn renew(
        &self,
        lease: &ExecutionLease,
        ttl: Duration,
    ) -> Result<ExecutionLease, StateError>;
    /// Validate fencing and revision, then commit the checkpoint and its delta
    /// atomically. A terminal checkpoint is deleted in this transaction.
    /// Return the committed revision. Never mutate a newer writer's state.
    async fn commit(
        &self,
        lease: &ExecutionLease,
        expected_revision: u64,
        next: Checkpoint,
        delta: RunCommitDelta,
    ) -> Result<Checkpoint, StateError>;
    /// Release only this fencing identity. Retrying after an uncertain outcome
    /// must not affect a newer owner; already released/lost leases may return
    /// `LeaseLost`, which the runtime treats as successful cleanup.
    async fn release(&self, lease: &ExecutionLease) -> Result<(), StateError>;
}

pub struct StateStoreService(pub Arc<dyn StateStore>);
pub struct StateStorePlugin(pub Arc<dyn StateStore>);
impl StateStorePlugin {
    pub fn new(store: impl StateStore + 'static) -> Self {
        Self(Arc::new(store))
    }

    pub fn from_arc(store: Arc<dyn StateStore>) -> Self {
        Self(store)
    }
}
#[async_trait]
impl Plugin for StateStorePlugin {
    fn id(&self) -> &str {
        "framework.state-store"
    }
    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        context.provide(StateStoreService(self.0.clone()))?;
        context.contribute_extension(self.0.clone())
    }
}

pub fn unix_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}
