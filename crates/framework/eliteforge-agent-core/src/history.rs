//! Public conversation history. Never contains provider-private model context.
//! Writers commit these records with execution checkpoints, not via event sinks.
use crate::*;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistoryStatus {
    Running,
    Waiting,
    Completed,
    Interrupted,
    Failed,
    Unknown,
    Planned,
    Approved,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum HistoryContentBlock {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
    },
    Json {
        value: Value,
    },
    Media {
        mime_type: String,
        source: MediaSource,
        name: Option<String>,
    },
    Resource {
        uri: String,
        mime_type: Option<String>,
        name: Option<String>,
        size_bytes: Option<u64>,
    },
}
pub fn history_content(content: &Content) -> Vec<HistoryContentBlock> {
    content
        .0
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => HistoryContentBlock::Text { text: text.clone() },
            ContentBlock::Json { value } => HistoryContentBlock::Json {
                value: value.clone(),
            },
            ContentBlock::Media { media } => HistoryContentBlock::Media {
                mime_type: media.mime_type.clone(),
                source: media.source.clone(),
                name: media.name.clone(),
            },
            ContentBlock::Resource { resource } => HistoryContentBlock::Resource {
                uri: resource.uri.clone(),
                mime_type: resource.mime_type.clone(),
                name: resource.name.clone(),
                size_bytes: resource.size_bytes,
            },
        })
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}
impl From<&Usage> for HistoryUsage {
    fn from(value: &Usage) -> Self {
        Self {
            input_tokens: value.input_tokens,
            output_tokens: value.output_tokens,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryMessage {
    #[serde(default)]
    pub annotations: Vec<MessageAnnotation>,
    #[serde(default)]
    pub requested_skills: Vec<String>,
    pub id: String,
    pub run_id: RunId,
    pub step_id: Option<String>,
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<MessageProvenance>,
    pub content: Vec<HistoryContentBlock>,
    pub structured: Option<Value>,
    pub status: HistoryStatus,
    pub created_at_ms: u64,
}
impl HistoryMessage {
    pub fn with_annotations(mut self, annotations: Vec<MessageAnnotation>) -> Self {
        self.annotations = annotations;
        self
    }
    pub fn with_provenance(mut self, provenance: Option<MessageProvenance>) -> Self {
        self.provenance = provenance;
        self
    }
    pub fn with_requested_skills(mut self, names: Vec<String>) -> Self {
        self.requested_skills = names;
        self
    }
    pub fn user(run_id: RunId, content: &Content) -> Self {
        Self {
            id: RunId::new_v4().to_string(),
            run_id,
            step_id: None,
            role: Role::User,
            phase: None,
            output_index: None,
            provenance: None,
            annotations: Vec::new(),
            requested_skills: Vec::new(),
            content: history_content(content),
            structured: None,
            status: HistoryStatus::Completed,
            created_at_ms: unix_time_ms(),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryStep {
    pub id: String,
    pub run_id: RunId,
    pub sequence: usize,
    pub attempt: usize,
    pub name: String,
    pub model: Option<ModelRef>,
    pub status: HistoryStatus,
    pub usage: Option<HistoryUsage>,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    /// Provider-reported token details (for example `cachedInputTokens` and
    /// `reasoningTokens`); stores index the well-known keys as columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}
impl HistoryStep {
    pub fn detail_u64(&self, key: &str) -> Option<u64> {
        self.detail
            .as_ref()
            .and_then(|detail| detail.get(key))
            .and_then(Value::as_u64)
    }
    pub fn cached_input_tokens(&self) -> Option<u64> {
        self.detail_u64("cachedInputTokens")
    }
    pub fn reasoning_tokens(&self) -> Option<u64> {
        self.detail_u64("reasoningTokens")
    }
}
/// Reverse of [`history_content`]: model-visible blocks only (reasoning stays
/// in the public projection).
pub fn model_content(blocks: &[HistoryContentBlock]) -> Content {
    Content(
        blocks
            .iter()
            .filter_map(|block| match block {
                HistoryContentBlock::Text { text } => {
                    Some(ContentBlock::Text { text: text.clone() })
                }
                HistoryContentBlock::Reasoning { .. } => None,
                HistoryContentBlock::Json { value } => Some(ContentBlock::Json {
                    value: value.clone(),
                }),
                HistoryContentBlock::Media {
                    mime_type,
                    source,
                    name,
                } => Some(ContentBlock::Media {
                    media: crate::MediaContent {
                        mime_type: mime_type.clone(),
                        source: source.clone(),
                        name: name.clone(),
                        estimated_tokens: None,
                    },
                }),
                HistoryContentBlock::Resource {
                    uri,
                    mime_type,
                    name,
                    size_bytes,
                } => Some(ContentBlock::Resource {
                    resource: crate::ResourceReference {
                        uri: uri.clone(),
                        mime_type: mime_type.clone(),
                        name: name.clone(),
                        size_bytes: *size_bytes,
                    },
                }),
            })
            .collect(),
    )
}
impl HistoryMessage {
    /// Provider-private context of a public message whose model content is the
    /// message content itself (user messages and streamed assistant segments).
    pub fn model_message(&self) -> Message {
        let mut message = Message::new(self.role, model_content(&self.content));
        message.phase = self.phase.clone();
        message.output_group_id = self.step_id.clone();
        message.annotations = self.annotations.clone();
        message.provenance = self.provenance.clone();
        message.structured = self.structured.clone();
        message
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryToolInvocation {
    /// Monotonic revision of this parent's batch state, shared with live snapshots.
    /// Decimal string avoids loss of precision in clients. Absent for atomic calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_revision: Option<String>,
    /// Batch parent displayed in conversation; children retain independent audit/approval identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<ToolBatchItem>,
    pub id: RunId,
    pub run_id: RunId,
    pub step_id: String,
    pub message_id: String,
    pub call_id: String,
    pub tool_id: String,
    pub tool_name: String,
    pub arguments: Value,
    pub status: HistoryStatus,
    pub content: Vec<HistoryContentBlock>,
    pub structured: Option<Value>,
    pub is_error: Option<bool>,
    pub result_reference: Option<HistoryContentBlock>,
    pub started_at_ms: Option<u64>,
    pub finished_at_ms: Option<u64>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryInteraction {
    pub id: RunId,
    pub run_id: RunId,
    pub invocation_id: Option<RunId>,
    pub prompt: Vec<HistoryContentBlock>,
    pub response_schema: Value,
    pub presentation: Option<Value>,
    pub response: Option<Value>,
    /// Sender of the committed answer, independent of the original run initiator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_provenance: Option<MessageProvenance>,
    pub expires_at_ms: Option<u64>,
}
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryRecords {
    pub steps: Vec<HistoryStep>,
    pub messages: Vec<HistoryMessage>,
    pub tool_invocations: Vec<HistoryToolInvocation>,
    pub interactions: Vec<HistoryInteraction>,
}
impl HistoryRecords {
    pub fn validate(&self, run_id: RunId) -> Result<(), StateError> {
        let mut ids = std::collections::HashSet::new();
        for step in &self.steps {
            if step.id.is_empty() || step.run_id != run_id || !ids.insert(&step.id) {
                return Err(StateError::Invalid("invalid history step identity".into()));
            }
        }
        ids.clear();
        for message in &self.messages {
            validate_annotations(&message.annotations).map_err(StateError::Invalid)?;
            if message.id.is_empty()
                || message.run_id != run_id
                || !matches!(message.role, Role::User | Role::Assistant)
                || !ids.insert(&message.id)
                || message
                    .step_id
                    .as_ref()
                    .is_some_and(|id| !self.steps.iter().any(|s| &s.id == id))
            {
                return Err(StateError::Invalid("invalid public history message".into()));
            }
        }
        let mut invocations = std::collections::HashSet::new();
        for tool in &self.tool_invocations {
            if tool.id.is_nil()
                || tool.run_id != run_id
                || !invocations.insert(tool.id)
                || !self
                    .messages
                    .iter()
                    .any(|m| m.id == tool.message_id && m.step_id.as_ref() == Some(&tool.step_id))
            {
                return Err(StateError::Invalid(
                    "invalid history tool invocation".into(),
                ));
            }
        }
        let mut batch_positions = std::collections::HashSet::new();
        for tool in &self.tool_invocations {
            if let Some(batch) = &tool.batch
                && (batch.invocation_id != tool.id
                    || batch.call_id != tool.call_id
                    || batch.index >= MAX_TOOL_BATCH_ITEMS
                    || !batch_positions.insert((batch.parent_invocation_id, batch.index))
                    || !self.tool_invocations.iter().any(|parent| {
                        parent.id == batch.parent_invocation_id
                            && parent.call_id == batch.parent_call_id
                            && parent.batch.is_none()
                            && parent.message_id == tool.message_id
                    }))
            {
                return Err(StateError::Invalid("invalid batch history identity".into()));
            }
        }
        invocations.clear();
        for interaction in &self.interactions {
            if interaction.id.is_nil()
                || interaction.run_id != run_id
                || !invocations.insert(interaction.id)
                || (interaction.response.is_none() && interaction.response_provenance.is_some())
            {
                return Err(StateError::Invalid("invalid history interaction".into()));
            }
        }
        Ok(())
    }
    pub fn validate_successor(&self, next: &Self) -> Result<(), StateError> {
        for old in &self.messages {
            let new = next
                .messages
                .iter()
                .find(|m| m.id == old.id)
                .ok_or_else(|| StateError::Invalid("history messages cannot be removed".into()))?;
            // A completed stream item may acquire metadata when the provider's
            // terminal response arrives, but its identity and content cannot change.
            let completed_metadata_update = if old.status == HistoryStatus::Completed
                && new.status == HistoryStatus::Completed
                && (old.phase.is_none() || old.phase == new.phase)
                && (old.structured.is_none() || old.structured == new.structured)
            {
                let mut enriched = old.clone();
                enriched.phase = new.phase.clone();
                enriched.structured = new.structured.clone();
                enriched == *new
            } else {
                false
            };
            if old.run_id != new.run_id
                || old.role != new.role
                || old.output_index != new.output_index
                || old.annotations != new.annotations
                || old.provenance != new.provenance
                || old.step_id != new.step_id
                || old.created_at_ms != new.created_at_ms
                || (old.status != HistoryStatus::Running
                    && old != new
                    && !completed_metadata_update)
            {
                return Err(StateError::Invalid(
                    "finished history messages are immutable".into(),
                ));
            }
        }
        for old in &self.tool_invocations {
            let new = next
                .tool_invocations
                .iter()
                .find(|t| t.id == old.id)
                .ok_or_else(|| {
                    StateError::Invalid("history invocations cannot be removed".into())
                })?;
            if old.run_id != new.run_id
                || old.step_id != new.step_id
                || old.message_id != new.message_id
                || old.call_id != new.call_id
                || old.batch != new.batch
                || (old.status != HistoryStatus::Planned
                    && (old.tool_id != new.tool_id || old.tool_name != new.tool_name))
                || old.arguments != new.arguments
                || (old.is_error.is_some() && old != new)
            {
                return Err(StateError::Invalid(
                    "history invocation identity/result is immutable".into(),
                ));
            }
        }
        for old in &self.steps {
            let new =
                next.steps.iter().find(|s| s.id == old.id).ok_or_else(|| {
                    StateError::Invalid("history attempts cannot be removed".into())
                })?;
            if old.run_id != new.run_id
                || old.sequence != new.sequence
                || old.attempt != new.attempt
                || old.started_at_ms != new.started_at_ms
                || (old.status != HistoryStatus::Running && old != new)
            {
                return Err(StateError::Invalid(
                    "history attempt identity/result is immutable".into(),
                ));
            }
        }
        for old in &self.interactions {
            let new = next
                .interactions
                .iter()
                .find(|i| i.id == old.id)
                .ok_or_else(|| {
                    StateError::Invalid("history interactions cannot be removed".into())
                })?;
            if old.run_id != new.run_id
                || old.invocation_id != new.invocation_id
                || old.prompt != new.prompt
                || old.response_schema != new.response_schema
                || old.presentation != new.presentation
                || old.expires_at_ms != new.expires_at_ms
                || (old.response.is_some() && old.response != new.response)
                || (old.response_provenance.is_some()
                    && old.response_provenance != new.response_provenance)
            {
                return Err(StateError::Invalid(
                    "history interaction identity/answer is immutable".into(),
                ));
            }
        }
        Ok(())
    }
    /// Merge one embedded execution into its parent's atomic commit.
    pub fn merge(&mut self, other: &Self) {
        macro_rules! merge {
            ($field:ident) => {
                for record in &other.$field {
                    if let Some(old) = self.$field.iter_mut().find(|r| r.id == record.id) {
                        *old = record.clone();
                    } else {
                        self.$field.push(record.clone());
                    }
                }
            };
        }
        merge!(steps);
        merge!(messages);
        merge!(tool_invocations);
        merge!(interactions);
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryRun {
    pub id: RunId,
    pub session_id: String,
    pub parent_run_id: Option<RunId>,
    pub root_run_id: RunId,
    pub status: HistoryStatus,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub error: Option<String>,
}
/// Cursor binds a session and a version. A concurrent mutation invalidates it;
/// clients reload the newest page instead of silently mixing read versions.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryCursor {
    pub session_id: String,
    pub version: String,
    pub before: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryQuery {
    pub limit: usize,
    pub cursor: Option<HistoryCursor>,
}
impl Default for HistoryQuery {
    fn default() -> Self {
        Self {
            limit: 20,
            cursor: None,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHistory {
    /// False for opaque/external runtimes whose context cannot be edited.
    pub can_delete_turns: bool,
    pub session_id: String,
    pub version: String,
    pub next_cursor: Option<HistoryCursor>,
    pub runs: Vec<HistoryRun>,
    pub records: HistoryRecords,
    pub pending_interactions: Vec<HistoryInteraction>,
    pub active_runs: Vec<HistoryRun>,
}
/// Aggregated token usage of one session's committed steps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummary {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub reasoning_tokens: u64,
    /// Finished model steps that reported usage.
    pub steps: u32,
    pub latest: Option<StepUsage>,
}
/// Usage and model of the most recent finished model step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepUsage {
    pub step_id: String,
    pub run_id: RunId,
    pub model: Option<ModelRef>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub finished_at_ms: Option<u64>,
}
impl UsageSummary {
    pub fn add_step(&mut self, step: &HistoryStep) {
        let Some(usage) = &step.usage else {
            return;
        };
        self.steps += 1;
        self.input_tokens = self.input_tokens.saturating_add(usage.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(usage.output_tokens);
        if let Some(tokens) = step.cached_input_tokens() {
            self.cached_input_tokens = self.cached_input_tokens.saturating_add(tokens);
        }
        if let Some(tokens) = step.reasoning_tokens() {
            self.reasoning_tokens = self.reasoning_tokens.saturating_add(tokens);
        }
    }
    pub fn consider_latest(&mut self, steps: &[HistoryStep]) {
        if let Some(step) = steps
            .iter()
            .filter(|step| step.usage.is_some() && step.finished_at_ms.is_some())
            .max_by_key(|step| (step.finished_at_ms, step.sequence, step.attempt))
        {
            let latest = StepUsage {
                step_id: step.id.clone(),
                run_id: step.run_id,
                model: step.model.clone(),
                input_tokens: step.usage.as_ref().map_or(0, |usage| usage.input_tokens),
                output_tokens: step.usage.as_ref().map_or(0, |usage| usage.output_tokens),
                cached_input_tokens: step.cached_input_tokens(),
                reasoning_tokens: step.reasoning_tokens(),
                finished_at_ms: step.finished_at_ms,
            };
            if self
                .latest
                .as_ref()
                .is_none_or(|current| current.finished_at_ms <= latest.finished_at_ms)
            {
                self.latest = Some(latest);
            }
        }
    }
}
#[async_trait]
pub trait HistoryStore: Send + Sync {
    /// Atomically hide a complete turn and remove it from future model context.
    /// Implementations must fence active writers and invalidate derived state.
    async fn delete_turn(
        &self,
        _session_id: &str,
        _root_run_id: RunId,
        _expected_version: &str,
    ) -> Result<String, StateError> {
        Err(StateError::Invalid(
            "history deletion is unavailable".into(),
        ))
    }

    /// Deleted execution identities for projections owned by other plugins.
    async fn deleted_runs(&self, _session_id: &str) -> Result<Vec<RunId>, StateError> {
        Ok(Vec::new())
    }

    /// Changes only when history is edited, for derived projection invalidation.
    async fn context_revision(&self, _session_id: &str) -> Result<String, StateError> {
        Ok("0".into())
    }

    /// Check references before admission; writers repeat this under their transaction.
    async fn validate_annotation_sources(
        &self,
        _session_id: &str,
        annotations: &[MessageAnnotation],
    ) -> Result<(), StateError>;

    /// Metadata only; does not read messages, tools or recovery checkpoints.
    async fn run(&self, _run_id: RunId) -> Result<HistoryRun, StateError>;
    /// Metadata in requested order, including duplicates. A missing run fails
    /// the lookup, just like `run`. All stores must implement one batch operation.
    async fn runs(&self, run_ids: &[RunId]) -> Result<Vec<HistoryRun>, StateError>;
    /// Reads only the requested session. Lineage is metadata, not permission to
    /// merge another session's transcript into this one.
    async fn read_session(
        &self,
        session_id: &str,
        query: HistoryQuery,
    ) -> Result<SessionHistory, StateError>;
    /// Bulk-write completed history without execution (session import, forking
    /// a session). Creates the session row when it is missing, stores the runs
    /// as terminal history of `session`, and upserts every record; messages
    /// enter the model context in `records` order. Active runs in the session
    /// make this fail with `Busy`.
    async fn import_history(
        &self,
        _session: SessionRecord,
        _runs: Vec<HistoryRun>,
        _records: crate::RunRecords,
    ) -> Result<(), StateError> {
        Err(StateError::Invalid("history import is unavailable".into()))
    }
    /// Everything one run has committed: public and private message records,
    /// tool calls with their model results, steps and interactions. Loops read
    /// this on resume instead of carrying records in their checkpoint.
    async fn run_records(&self, run_id: RunId) -> Result<crate::RunRecords, StateError>;
    /// Latest run per session whose kind is not a maintenance/summary kind,
    /// in input order; absent when a session has no such run. Child runs never
    /// replace the owning chat's run.
    async fn latest_non_summary_runs(
        &self,
        session_ids: &[String],
    ) -> Result<Vec<Option<HistoryRun>>, StateError>;
    /// Unanswered interaction counts keyed by session; sessions without
    /// pending input are absent.
    async fn pending_interaction_counts(
        &self,
        session_ids: &[String],
    ) -> Result<std::collections::BTreeMap<String, u32>, StateError>;
    /// `context_revision` for many sessions in input order, in one query.
    async fn context_revisions(&self, session_ids: &[String]) -> Result<Vec<String>, StateError> {
        let mut revisions = Vec::with_capacity(session_ids.len());
        for session in session_ids {
            revisions.push(self.context_revision(session).await?);
        }
        Ok(revisions)
    }
    /// Model of the latest committed step of each run, in input order; runs
    /// without a model step yield `None`.
    async fn latest_step_models(
        &self,
        run_ids: &[RunId],
    ) -> Result<Vec<Option<ModelRef>>, StateError> {
        let mut models = Vec::with_capacity(run_ids.len());
        for run in run_ids {
            models.push(
                self.run_records(*run)
                    .await?
                    .steps
                    .iter()
                    .max_by_key(|step| (step.sequence, step.attempt))
                    .and_then(|step| step.model.clone()),
            );
        }
        Ok(models)
    }
    /// Token totals over every committed step of each session in input order:
    /// `(input_tokens, output_tokens, cached_input_tokens, reasoning_tokens)`
    /// plus the latest step's usage and model, for usage panels without
    /// loading message history.
    async fn usage_summaries(
        &self,
        session_ids: &[String],
    ) -> Result<Vec<Option<UsageSummary>>, StateError> {
        let mut summaries = Vec::with_capacity(session_ids.len());
        for session in session_ids {
            let mut summary = None;
            let mut cursor = None;
            loop {
                let page = self
                    .read_session(
                        session,
                        HistoryQuery {
                            limit: 100,
                            cursor: cursor.clone(),
                        },
                    )
                    .await?;
                for run in &page.runs {
                    let records = match self.run_records(run.id).await {
                        Ok(records) => records,
                        Err(StateError::NotFound) => continue,
                        Err(error) => return Err(error),
                    };
                    let entry = summary.get_or_insert_with(UsageSummary::default);
                    for step in &records.steps {
                        entry.add_step(step);
                    }
                    entry.consider_latest(&records.steps);
                }
                match page.next_cursor {
                    Some(next) => cursor = Some(next),
                    None => break,
                }
            }
            summaries.push(summary);
        }
        Ok(summaries)
    }
}
pub struct HistoryStoreService(pub Arc<dyn HistoryStore>);
#[derive(Clone)]
pub struct HistoryService(pub Arc<dyn HistoryStore>);
impl HistoryService {
    pub async fn deleted_runs(&self, session_id: &str) -> Result<Vec<RunId>, StateError> {
        self.0.deleted_runs(session_id).await
    }
    pub async fn delete_turn(
        &self,
        session_id: &str,
        root_run_id: RunId,
        expected_version: &str,
    ) -> Result<String, StateError> {
        self.0
            .delete_turn(session_id, root_run_id, expected_version)
            .await
    }
    pub async fn context_revision(&self, session_id: &str) -> Result<String, StateError> {
        self.0.context_revision(session_id).await
    }

    pub async fn validate_annotation_sources(
        &self,
        session_id: &str,
        annotations: &[MessageAnnotation],
    ) -> Result<(), StateError> {
        self.0
            .validate_annotation_sources(session_id, annotations)
            .await
    }

    pub async fn run(&self, run_id: RunId) -> Result<HistoryRun, StateError> {
        self.0.run(run_id).await
    }
    pub async fn runs(&self, run_ids: &[RunId]) -> Result<Vec<HistoryRun>, StateError> {
        self.0.runs(run_ids).await
    }
    pub async fn import_history(
        &self,
        session: SessionRecord,
        runs: Vec<HistoryRun>,
        records: crate::RunRecords,
    ) -> Result<(), StateError> {
        self.0.import_history(session, runs, records).await
    }
    pub async fn run_records(&self, run_id: RunId) -> Result<crate::RunRecords, StateError> {
        self.0.run_records(run_id).await
    }
    pub async fn latest_non_summary_runs(
        &self,
        session_ids: &[String],
    ) -> Result<Vec<Option<HistoryRun>>, StateError> {
        self.0.latest_non_summary_runs(session_ids).await
    }
    pub async fn pending_interaction_counts(
        &self,
        session_ids: &[String],
    ) -> Result<std::collections::BTreeMap<String, u32>, StateError> {
        self.0.pending_interaction_counts(session_ids).await
    }
    pub async fn context_revisions(
        &self,
        session_ids: &[String],
    ) -> Result<Vec<String>, StateError> {
        self.0.context_revisions(session_ids).await
    }
    pub async fn latest_step_models(
        &self,
        run_ids: &[RunId],
    ) -> Result<Vec<Option<ModelRef>>, StateError> {
        self.0.latest_step_models(run_ids).await
    }
    pub async fn usage_summaries(
        &self,
        session_ids: &[String],
    ) -> Result<Vec<Option<UsageSummary>>, StateError> {
        self.0.usage_summaries(session_ids).await
    }
    pub async fn read_session(
        &self,
        session_id: &str,
        query: HistoryQuery,
    ) -> Result<SessionHistory, StateError> {
        let mut history = self.0.read_session(session_id, query).await?;
        crate::normalize_external_tool_history(&mut history.records.tool_invocations);
        for tool in &mut history.records.tool_invocations {
            if history.runs.iter().any(|run| {
                run.id == tool.run_id
                    && matches!(
                        run.status,
                        HistoryStatus::Completed
                            | HistoryStatus::Failed
                            | HistoryStatus::Interrupted
                            | HistoryStatus::Unknown
                    )
            }) {
                crate::finalize_external_tool_observation(tool);
            }
        }
        Ok(history)
    }
}
/// Reserved history step for context maintenance, independent of model attempts.
pub const CONTEXT_COMPACTION_STEP: &str = "framework.context.compaction";
/// Execution-local writer sharing the checkpoint's fencing and revision lock.
#[doc(hidden)]
#[async_trait]
pub trait HistoryCommitter: Send + Sync {
    async fn context_compaction(&self, _status: HistoryStatus) -> Result<(), StateError> {
        Ok(())
    }
    /// Commit one model attempt. `messages` are the attempt's assistant
    /// segments (public projection plus model context). When `response` is
    /// present the attempt completed: the committer backfills the provider's
    /// private `model_context`, structured output and `output_group_id` onto
    /// those segments, and records the response's tool calls under the
    /// `tool_parents` message until the batch completes (see
    /// [`crate::RunMessage::pending`]).
    async fn model_attempt(
        &self,
        step: HistoryStep,
        messages: Vec<crate::RunMessage>,
        response: Option<ChatResponse>,
        tool_parents: std::collections::BTreeMap<RunId, String>,
    ) -> Result<(), StateError>;
}
#[doc(hidden)]
#[derive(Clone)]
pub struct HistoryCommitterService(pub Arc<dyn HistoryCommitter>);
