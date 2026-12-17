//! Normalized records of one run: steps, tool calls, interactions and
//! messages. `StateStore::create`/`commit` are the only framework write path;
//! every application validates the merged records (existing rows ∪ delta) with
//! the public `HistoryRecords` rules before a single row changes.
use crate::runs::*;
use eliteforge_agent_core::*;
use rusqlite::{Connection, params_from_iter};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::collections::HashSet;

pub(crate) const STEP_COLUMNS: &str = "id,run_id,session_id,position,sequence,attempt,name,model_json,status,input_tokens,output_tokens,cached_input_tokens,reasoning_tokens,detail_json,started_at_ms,finished_at_ms";
pub(crate) const TOOL_COLUMNS: &str = "id,run_id,session_id,step_id,message_id,position,batch_parent_id,batch_index,batch_revision,call_id,tool_id,tool_name,raw_call_name,raw_arguments_json,arguments_json,status,is_error,result_content_json,result_structured_json,result_reference_json,model_result_override_json,started_at_ms,finished_at_ms,model_result_public";
/// Tool rows are read with their batch parent's provider call id, so the
/// immutable `ToolBatchItem` identity round-trips without a duplicate column.
pub(crate) const TOOL_SELECT: &str = "SELECT t.id,t.run_id,t.session_id,t.step_id,t.message_id,t.position,t.batch_parent_id,t.batch_index,t.batch_revision,t.call_id,t.tool_id,t.tool_name,t.raw_call_name,t.raw_arguments_json,t.arguments_json,t.status,t.is_error,t.result_content_json,t.result_structured_json,t.result_reference_json,t.model_result_override_json,t.started_at_ms,t.finished_at_ms,t.model_result_public,p.call_id FROM ef_tool_calls t LEFT JOIN ef_tool_calls p ON p.id=t.batch_parent_id";
/// Tool calls read in message order, then the issuing call before its batch
/// children, then by stored position. A child's position is its batch index,
/// which restarts at zero per parent, so position alone may sort it first.
const TOOL_ORDER: &str = "(SELECT m.seq FROM ef_messages m WHERE m.id=t.message_id),CASE WHEN t.batch_parent_id IS NULL THEN 0 ELSE 1 END,t.position";
pub(crate) const INTERACTION_COLUMNS: &str = "id,session_id,run_id,invocation_id,position,kind,status,tool_call_json,prompt_json,response_schema_json,presentation_json,response_json,response_provenance_json,expires_at_ms,created_at_ms,answered_at_ms";
/// `seq` is allocated from the session counter; rows of one branch order by it.
pub(crate) const MESSAGE_COLUMNS: &str = "seq,id,session_id,branch,run_id,step_id,role,status,phase,output_group_id,output_index,instruction_origin,content_json,reasoning_json,structured_json,annotations_json,requested_skills_json,provenance_json,model_context_json,in_model_context,created_at_ms";
/// Everything after `seq`; `message_values` binds these in order.
const MESSAGE_INSERT_COLUMNS: &str = "seq,id,session_id,branch,run_id,step_id,role,status,phase,output_group_id,output_index,instruction_origin,content_json,reasoning_json,structured_json,annotations_json,requested_skills_json,provenance_json,model_context_json,in_model_context,created_at_ms";

/// Allocate the next message order key of a session inside the caller's
/// transaction (see `next_run_ordinal`).
pub(crate) fn next_message_seq(tx: &Connection, session: &str) -> Result<i64, StateError> {
    tx.execute(
        "UPDATE ef_sessions SET message_seq=message_seq+1 WHERE id=?1 AND deleted_at_ms IS NULL",
        [session],
    )
    .map_err(crate::schema::sql)?;
    tx.query_row(
        "SELECT message_seq FROM ef_sessions WHERE id=?1 AND deleted_at_ms IS NULL",
        [session],
        |row| row.get(0),
    )
    .map_err(crate::schema::sql)
}

pub(crate) const PENDING: &str = "PENDING";
pub(crate) const ANSWERED: &str = "ANSWERED";
pub(crate) const CLOSED: &str = "CLOSED";

fn value(text: &str) -> rusqlite::types::Value {
    rusqlite::types::Value::Text(text.to_owned())
}
fn optional_json(value: Option<&Value>) -> Result<Option<String>, StateError> {
    value.map(encode).transpose()
}
fn index(value: Option<usize>) -> Result<Option<i64>, StateError> {
    value
        .map(|v| {
            i64::try_from(v).map_err(|_| StateError::Invalid("index exceeds storage range".into()))
        })
        .transpose()
}
fn text(value: &Value) -> Result<String, StateError> {
    serde_json::to_string(value)
        .map_err(|_| StateError::Invalid("value cannot be serialized".into()))
}
fn json_of(value: Option<&impl Serialize>) -> Result<Option<String>, StateError> {
    value.map(encode).transpose()
}
fn row_decode<T: DeserializeOwned>(raw: Option<String>) -> rusqlite::Result<Option<T>> {
    raw.map(|raw| serde_json::from_str(&raw))
        .transpose()
        .map_err(|_| rusqlite::Error::InvalidQuery)
}
fn row_enum<T: DeserializeOwned>(raw: String) -> rusqlite::Result<T> {
    serde_json::from_str(&format!("\"{raw}\"")).map_err(|_| rusqlite::Error::InvalidQuery)
}
fn row_id(raw: String) -> rusqlite::Result<RunId> {
    RunId::parse_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)
}
fn row_u64(raw: i64) -> rusqlite::Result<u64> {
    u64::try_from(raw).map_err(|_| rusqlite::Error::InvalidQuery)
}
fn collect<T>(
    rows: rusqlite::MappedRows<'_, impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>>,
) -> Result<Vec<T>, StateError> {
    rows.map(|row| row.map_err(crate::schema::sql)).collect()
}
/// Qualify a column list with a table alias for joined reads.
pub(crate) fn qualify(alias: &str, columns: &str) -> String {
    columns
        .split(',')
        .map(|column| format!("{alias}.{column}"))
        .collect::<Vec<_>>()
        .join(",")
}
fn next_position(tx: &Connection, table: &str, run_id: RunId) -> Result<i64, StateError> {
    tx.query_row(
        &format!("SELECT COALESCE(MAX(position),-1)+1 FROM {table} WHERE run_id=?1"),
        [run_id.to_string()],
        |row| row.get(0),
    )
    .map_err(crate::schema::sql)
}

// ---------------------------------------------------------------------------
// Steps
// ---------------------------------------------------------------------------
#[derive(Clone)]
pub(crate) struct StepRow {
    pub position: i64,
    pub step: HistoryStep,
}
impl FromRow for StepRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let cached = row.get::<_, Option<i64>>(11)?;
        let reasoning = row.get::<_, Option<i64>>(12)?;
        let usage = match (
            row.get::<_, Option<i64>>(9)?,
            row.get::<_, Option<i64>>(10)?,
        ) {
            (None, None) => None,
            (input, output) => Some(HistoryUsage {
                input_tokens: input.map(row_u64).transpose()?.unwrap_or(0),
                output_tokens: output.map(row_u64).transpose()?.unwrap_or(0),
            }),
        };
        // Indexed token columns are authoritative; keep every other detail field.
        let mut detail: Option<Value> = row_decode(row.get(13)?)?;
        if cached.is_some() || reasoning.is_some() {
            let value = detail
                .take()
                .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
            let Value::Object(mut map) = value else {
                return Err(rusqlite::Error::InvalidQuery);
            };
            if let Some(cached) = cached {
                map.insert("cachedInputTokens".into(), Value::from(row_u64(cached)?));
            }
            if let Some(reasoning) = reasoning {
                map.insert("reasoningTokens".into(), Value::from(row_u64(reasoning)?));
            }
            detail = Some(Value::Object(map));
        }
        Ok(Self {
            position: row.get(3)?,
            step: HistoryStep {
                id: row.get(0)?,
                run_id: row_id(row.get(1)?)?,
                sequence: row.get::<_, i64>(4)?.max(0) as usize,
                attempt: row.get::<_, i64>(5)?.max(0) as usize,
                name: row.get(6)?,
                model: row_decode(row.get(7)?)?,
                status: row_enum(row.get(8)?)?,
                usage,
                detail,
                started_at_ms: row_u64(row.get(14)?)?,
                finished_at_ms: row.get::<_, Option<i64>>(15)?.map(row_u64).transpose()?,
            },
        })
    }
}
impl StepRow {
    fn values(&self, session: &str) -> Result<Vec<rusqlite::types::Value>, StateError> {
        let step = &self.step;
        let (input, output) = step
            .usage
            .as_ref()
            .map(|u| (Some(u.input_tokens as i64), Some(u.output_tokens as i64)))
            .unwrap_or((None, None));
        let model = json_of(step.model.as_ref())?;
        Ok(vec![
            step.id.clone().into(),
            step.run_id.to_string().into(),
            value(session),
            self.position.into(),
            (step.sequence as i64).into(),
            (step.attempt as i64).into(),
            step.name.clone().into(),
            model.into(),
            encode_enum(&step.status)?.into(),
            input.into(),
            output.into(),
            step.cached_input_tokens().map(|v| v as i64).into(),
            step.reasoning_tokens().map(|v| v as i64).into(),
            optional_json(step.detail.as_ref())?.into(),
            signed(step.started_at_ms)?.into(),
            optional_signed(step.finished_at_ms)?.into(),
        ])
    }
    fn write(&self, tx: &Connection, session: &str, new: bool) -> Result<(), StateError> {
        let values = self.values(session)?;
        if new {
            tx.execute(
                &format!(
                    "INSERT INTO ef_run_steps({STEP_COLUMNS}) VALUES ({})",
                    crate::schema::placeholders(16)
                ),
                params_from_iter(values),
            )
            .map_err(crate::schema::sql)?;
        } else {
            let changed = tx.execute(
                "UPDATE ef_run_steps SET name=?7,model_json=?8,status=?9,input_tokens=?10,output_tokens=?11,cached_input_tokens=?12,reasoning_tokens=?13,detail_json=?14,finished_at_ms=?16 WHERE id=?1 AND run_id=?2 AND session_id=?3 AND sequence=?5 AND attempt=?6 AND started_at_ms=?15",
                params_from_iter(values),
            ).map_err(crate::schema::sql)?;
            if changed != 1 {
                return Err(StateError::Conflict);
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tool calls
// ---------------------------------------------------------------------------
#[derive(Clone)]
pub(crate) struct ToolRow {
    pub position: i64,
    pub record: HistoryToolInvocation,
    /// The exact `Role::Tool` message the model receives for this call.
    pub model_result: Option<Message>,
}
impl FromRow for ToolRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let batch = match row.get::<_, Option<String>>(6)? {
            Some(parent) => Some(ToolBatchItem {
                invocation_id: row_id(row.get(0)?)?,
                call_id: row.get(9)?,
                parent_call_id: row.get::<_, Option<String>>(24)?.unwrap_or_default(),
                parent_invocation_id: row_id(parent)?,
                index: row
                    .get::<_, Option<i64>>(7)?
                    .map(|v| v.max(0) as usize)
                    .unwrap_or(0),
            }),
            None => None,
        };
        let record = HistoryToolInvocation {
            batch_revision: row.get(8)?,
            batch,
            id: row_id(row.get(0)?)?,
            run_id: row_id(row.get(1)?)?,
            step_id: row.get(3)?,
            message_id: row.get(4)?,
            call_id: row.get(9)?,
            tool_id: row.get(10)?,
            tool_name: row.get(11)?,
            arguments: row_decode(row.get::<_, Option<String>>(14)?)?
                .ok_or(rusqlite::Error::InvalidQuery)?,
            status: row_enum(row.get(15)?)?,
            content: row_decode(row.get::<_, Option<String>>(17)?)?
                .ok_or(rusqlite::Error::InvalidQuery)?,
            structured: row_decode(row.get(18)?)?,
            is_error: row.get::<_, Option<i64>>(16)?.map(|v| v != 0),
            result_reference: row_decode(row.get(19)?)?,
            started_at_ms: row.get::<_, Option<i64>>(21)?.map(row_u64).transpose()?,
            finished_at_ms: row.get::<_, Option<i64>>(22)?.map(row_u64).transpose()?,
        };
        let record = record;
        let position: i64 = row.get(5)?;
        let override_json: Option<String> = row.get(20)?;
        let equals_public: bool = row.get::<_, i64>(23)? != 0;
        let record = record;
        // Explicit: an override; else the public projection only when the
        // writer marked the result equal to it; else no model result exists.
        let model_result = match row_decode::<Message>(override_json)? {
            Some(result) => Some(result),
            None if equals_public => public_model_result(&record),
            None => None,
        };
        Ok(Self {
            position,
            record,
            model_result,
        })
    }
}
/// The `Role::Tool` message a finished call projects from its public columns.
/// Overrides are only stored when the model must see something else.
pub(crate) fn public_model_result(record: &HistoryToolInvocation) -> Option<Message> {
    let is_error = record.is_error?;
    // Only a resource reference round-trips as a model-facing reference.
    let result_reference = match &record.result_reference {
        None => None,
        Some(HistoryContentBlock::Resource {
            uri,
            mime_type,
            name,
            size_bytes,
        }) => Some(Box::new(ResourceReference {
            uri: uri.clone(),
            mime_type: mime_type.clone(),
            name: name.clone(),
            size_bytes: *size_bytes,
        })),
        Some(_) => return None,
    };
    let mut message = Message::tool(record.call_id.clone(), model_content(&record.content));
    message.tool_result = Some(ToolResultMetadata {
        is_error,
        structured: record.structured.clone(),
        result_reference,
    });
    Some(message)
}
impl ToolRow {
    /// Override text only when the model-facing result is not the public one;
    /// the flag records that the public projection stands in for the result.
    fn model_result_storage(&self) -> Result<(Option<String>, i64), StateError> {
        match &self.model_result {
            Some(result) if Some(result) != public_model_result(&self.record).as_ref() => {
                Ok((json_of(Some(result))?, 0))
            }
            Some(_) => Ok((None, 1)),
            None => Ok((None, 0)),
        }
    }
    fn values(&self, session: &str) -> Result<Vec<rusqlite::types::Value>, StateError> {
        let record = &self.record;
        let (override_json, equals_public) = self.model_result_storage()?;
        Ok(vec![
            record.id.to_string().into(),
            record.run_id.to_string().into(),
            value(session),
            record.step_id.clone().into(),
            record.message_id.clone().into(),
            self.position.into(),
            record
                .batch
                .as_ref()
                .map(|b| b.parent_invocation_id.to_string())
                .into(),
            record.batch.as_ref().map(|b| b.index as i64).into(),
            record.batch_revision.clone().into(),
            record.call_id.clone().into(),
            record.tool_id.clone().into(),
            record.tool_name.clone().into(),
            // Reserved for provider originals; the public contract has no raw fields.
            rusqlite::types::Value::Null,
            rusqlite::types::Value::Null,
            text(&record.arguments)?.into(),
            encode_enum(&record.status)?.into(),
            record.is_error.map(i64::from).into(),
            encode(&record.content)?.into(),
            optional_json(record.structured.as_ref())?.into(),
            json_of(record.result_reference.as_ref())?.into(),
            override_json.into(),
            optional_signed(record.started_at_ms)?.into(),
            optional_signed(record.finished_at_ms)?.into(),
            equals_public.into(),
        ])
    }
    fn write(&self, tx: &Connection, session: &str, new: bool) -> Result<(), StateError> {
        let values = self.values(session)?;
        if new {
            tx.execute(
                &format!(
                    "INSERT INTO ef_tool_calls({TOOL_COLUMNS}) VALUES ({})",
                    crate::schema::placeholders(24)
                ),
                params_from_iter(values),
            )
            .map_err(crate::schema::sql)?;
        } else {
            let changed = tx.execute(
                "UPDATE ef_tool_calls SET position=?6,batch_revision=?9,tool_id=?11,tool_name=?12,status=?16,is_error=?17,result_content_json=?18,result_structured_json=?19,result_reference_json=?20,model_result_override_json=?21,started_at_ms=?22,finished_at_ms=?23,model_result_public=?24 WHERE id=?1 AND run_id=?2 AND session_id=?3 AND step_id=?4 AND message_id=?5 AND call_id=?10 AND arguments_json=?15",
                params_from_iter(values),
            ).map_err(crate::schema::sql)?;
            if changed != 1 {
                return Err(StateError::Conflict);
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------
#[derive(Clone)]
/// Provider-private parts of a message that its public projection does not
/// carry: provider-faithful tool calls, opaque continuation data, and the
/// model-facing content/structured output only when they differ from the
/// public columns. Everything else is rebuilt from normalized columns.
#[derive(Serialize, Deserialize)]
struct PrivateContext {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_context: Option<ModelMessageContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content: Option<crate::Content>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    structured_differs: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    structured: Option<Value>,
    /// Only `Role::Tool` messages appended by non-framework writers carry these.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_result: Option<ToolResultMetadata>,
}
impl PrivateContext {
    fn of(history: &HistoryMessage, context: &Message) -> Result<Self, StateError> {
        let public_content = model_content(&history.content);
        let structured_differs = context.structured != history.structured;
        Ok(Self {
            tool_calls: context.tool_calls.clone(),
            model_context: context.model_context.clone(),
            content: (context.content != public_content).then(|| context.content.clone()),
            structured_differs,
            structured: structured_differs
                .then(|| context.structured.clone())
                .flatten(),
            tool_call_id: context.tool_call_id.clone(),
            tool_result: context.tool_result.clone(),
        })
    }
    fn apply(
        self,
        history: &HistoryMessage,
        output_group_id: Option<String>,
        instruction_origin: Option<InstructionOrigin>,
    ) -> Message {
        let mut message = Message::new(
            history.role,
            self.content
                .unwrap_or_else(|| model_content(&history.content)),
        );
        message.tool_call_id = self.tool_call_id;
        message.tool_result = self.tool_result;
        message.phase = history.phase.clone();
        message.output_group_id = output_group_id;
        message.instruction_origin = instruction_origin;
        message.annotations = history.annotations.clone();
        message.provenance = history.provenance.clone();
        message.structured = if self.structured_differs {
            self.structured
        } else {
            history.structured.clone()
        };
        message.tool_calls = self.tool_calls;
        message.model_context = self.model_context;
        message
    }
}
#[derive(Clone)]
pub(crate) struct MessageRow {
    /// Storage order of the branch, kept for diagnostics.
    #[allow(dead_code)]
    pub seq: i64,
    pub message: RunMessage,
}
impl FromRow for MessageRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let history = HistoryMessage {
            annotations: row_decode(row.get::<_, Option<String>>(15)?)?.unwrap_or_default(),
            requested_skills: row_decode(row.get::<_, Option<String>>(16)?)?.unwrap_or_default(),
            id: row.get(1)?,
            run_id: row_id(row.get(4)?)?,
            step_id: row.get(5)?,
            role: row_enum(row.get(6)?)?,
            phase: row.get(8)?,
            output_index: row.get::<_, Option<i64>>(10)?.map(|v| v.max(0) as usize),
            provenance: row_decode(row.get(17)?)?,
            content: row_decode(row.get::<_, Option<String>>(12)?)?
                .ok_or(rusqlite::Error::InvalidQuery)?,
            structured: row_decode(row.get(14)?)?,
            status: row_enum(row.get(7)?)?,
            created_at_ms: row_u64(row.get(20)?)?,
        };
        let output_group_id: Option<String> = row.get(9)?;
        let instruction_origin: Option<InstructionOrigin> = row
            .get::<_, Option<String>>(11)?
            .map(decode_enum)
            .transpose()
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        let private: PrivateContext =
            row_decode(row.get::<_, Option<String>>(18)?)?.ok_or(rusqlite::Error::InvalidQuery)?;
        Ok(Self {
            seq: row.get(0)?,
            message: RunMessage {
                context: private.apply(&history, output_group_id, instruction_origin),
                history,
                in_model_context: row.get::<_, i64>(19)? != 0,
            },
        })
    }
}
/// `MESSAGE_INSERT_COLUMNS` order. `content_json` keeps the complete ordered
/// block list so a `HistoryMessage` round-trips exactly; `reasoning_json` is
/// the derived reasoning projection for queries.
pub(crate) fn message_values(
    seq: i64,
    history: &HistoryMessage,
    context: &Message,
    session: &str,
    branch: &str,
    in_model_context: bool,
) -> Result<Vec<rusqlite::types::Value>, StateError> {
    let reasoning: Vec<&str> = history
        .content
        .iter()
        .filter_map(|block| match block {
            HistoryContentBlock::Reasoning { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    Ok(vec![
        seq.into(),
        history.id.clone().into(),
        value(session),
        value(branch),
        history.run_id.to_string().into(),
        history.step_id.clone().into(),
        encode_enum(&history.role)?.into(),
        encode_enum(&history.status)?.into(),
        history.phase.clone().into(),
        context.output_group_id.clone().into(),
        index(history.output_index)?.into(),
        context
            .instruction_origin
            .map(|o| encode_enum(&o))
            .transpose()?
            .into(),
        encode(&history.content)?.into(),
        json_of((!reasoning.is_empty()).then_some(&reasoning))?.into(),
        optional_json(history.structured.as_ref())?.into(),
        encode(&history.annotations)?.into(),
        encode(&history.requested_skills)?.into(),
        json_of(history.provenance.as_ref())?.into(),
        text(
            &serde_json::to_value(PrivateContext::of(history, context)?)
                .map_err(|_| corrupt("model context"))?,
        )?
        .into(),
        i64::from(in_model_context).into(),
        signed(history.created_at_ms)?.into(),
    ])
}
const MESSAGE_UPDATE: &str = "UPDATE ef_messages SET status=?7,phase=?8,output_group_id=?9,output_index=?10,instruction_origin=?11,content_json=?12,reasoning_json=?13,structured_json=?14,annotations_json=?15,requested_skills_json=?16,provenance_json=?17,model_context_json=?18,in_model_context=?19 WHERE id=?1 AND session_id=?2 AND branch=?3 AND run_id=?4";
/// Insert one message of a non-framework writer (external agents, imports).
pub(crate) fn insert_message(
    tx: &Connection,
    history: &HistoryMessage,
    context: &Message,
    session: &str,
    branch: &str,
) -> Result<(), StateError> {
    tx.execute(
        &format!(
            "INSERT INTO ef_messages({MESSAGE_INSERT_COLUMNS}) VALUES ({})",
            crate::schema::placeholders(21)
        ),
        params_from_iter(message_values(
            next_message_seq(tx, session)?,
            history,
            context,
            session,
            branch,
            true,
        )?),
    )
    .map_err(crate::schema::sql)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Interactions: one row for `InteractionRecord` and `HistoryInteraction`
// ---------------------------------------------------------------------------
#[derive(Clone)]
pub(crate) struct InteractionRow {
    pub id: RunId,
    pub session_id: String,
    pub run_id: RunId,
    pub invocation_id: Option<RunId>,
    pub position: i64,
    pub status: String,
    pub tool_call: Option<ToolCall>,
    /// Public projection of the prompt; the model content is derived from it.
    pub prompt: Vec<HistoryContentBlock>,
    pub response_schema: Value,
    pub presentation: Option<Value>,
    pub response: Option<Value>,
    pub response_provenance: Option<MessageProvenance>,
    pub expires_at_ms: Option<u64>,
    pub created_at_ms: u64,
    pub answered_at_ms: Option<u64>,
}
impl InteractionRow {
    pub(crate) fn from_history(interaction: &HistoryInteraction) -> Self {
        Self {
            id: interaction.id,
            session_id: String::new(),
            run_id: interaction.run_id,
            invocation_id: interaction.invocation_id,
            position: 0,
            status: if interaction.response.is_some() {
                ANSWERED
            } else {
                PENDING
            }
            .into(),
            tool_call: None,
            prompt: interaction.prompt.clone(),
            response_schema: interaction.response_schema.clone(),
            presentation: interaction.presentation.clone(),
            response: interaction.response.clone(),
            response_provenance: interaction.response_provenance.clone(),
            expires_at_ms: interaction.expires_at_ms,
            created_at_ms: 0,
            answered_at_ms: None,
        }
    }
    pub(crate) fn from_record(record: &InteractionRecord) -> Self {
        Self {
            id: record.request.id,
            session_id: record.session_id.clone(),
            run_id: record.run_id,
            invocation_id: match record.request.kind {
                InteractionKind::Approval { invocation_id } => Some(invocation_id),
                InteractionKind::Input => None,
            },
            position: 0,
            status: if record.response.is_some() {
                ANSWERED
            } else {
                PENDING
            }
            .into(),
            tool_call: record.tool_call.clone(),
            prompt: history_content(&record.request.prompt),
            response_schema: record.request.response_schema.clone(),
            presentation: record.request.presentation.clone(),
            response: record.response.as_ref().map(|r| r.value.clone()),
            response_provenance: record.response_provenance.clone(),
            expires_at_ms: record.request.expires_at_unix_ms,
            created_at_ms: record.created_at_unix_ms,
            answered_at_ms: record.answered_at_unix_ms,
        }
    }
    pub(crate) fn history(&self) -> HistoryInteraction {
        HistoryInteraction {
            id: self.id,
            run_id: self.run_id,
            invocation_id: self.invocation_id,
            prompt: self.prompt.clone(),
            response_schema: self.response_schema.clone(),
            presentation: self.presentation.clone(),
            response: self.response.clone(),
            response_provenance: self.response_provenance.clone(),
            expires_at_ms: self.expires_at_ms,
        }
    }
    pub(crate) fn record(&self) -> InteractionRecord {
        InteractionRecord {
            session_id: self.session_id.clone(),
            run_id: self.run_id,
            request: InteractionRequest {
                id: self.id,
                kind: match self.invocation_id {
                    Some(invocation_id) => InteractionKind::Approval { invocation_id },
                    None => InteractionKind::Input,
                },
                prompt: model_content(&self.prompt),
                response_schema: self.response_schema.clone(),
                presentation: self.presentation.clone(),
                expires_at_unix_ms: self.expires_at_ms,
            },
            tool_call: self.tool_call.clone(),
            response: self.response.clone().map(|value| InteractionResponse {
                interaction_id: self.id,
                value,
            }),
            response_provenance: self.response_provenance.clone(),
            created_at_unix_ms: self.created_at_ms,
            answered_at_unix_ms: self.answered_at_ms,
        }
    }
    /// The kind column mirrors the presence of an approval invocation.
    pub(crate) fn kind(&self) -> &'static str {
        if self.invocation_id.is_some() {
            "APPROVAL"
        } else {
            "INPUT"
        }
    }
}
impl FromRow for InteractionRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row_id(row.get(0)?)?,
            session_id: row.get(1)?,
            run_id: row_id(row.get(2)?)?,
            invocation_id: row.get::<_, Option<String>>(3)?.map(row_id).transpose()?,
            position: row.get(4)?,
            status: row.get(6)?,
            tool_call: row_decode(row.get(7)?)?,
            prompt: row_decode(row.get::<_, Option<String>>(8)?)?
                .ok_or(rusqlite::Error::InvalidQuery)?,
            response_schema: row_decode(row.get::<_, Option<String>>(9)?)?
                .ok_or(rusqlite::Error::InvalidQuery)?,
            presentation: row_decode(row.get(10)?)?,
            response: row_decode(row.get(11)?)?,
            response_provenance: row_decode(row.get(12)?)?,
            expires_at_ms: row.get::<_, Option<i64>>(13)?.map(row_u64).transpose()?,
            created_at_ms: row_u64(row.get(14)?)?,
            answered_at_ms: row.get::<_, Option<i64>>(15)?.map(row_u64).transpose()?,
        })
    }
}
impl InteractionRow {
    fn values(&self, session: &str) -> Result<Vec<rusqlite::types::Value>, StateError> {
        Ok(vec![
            self.id.to_string().into(),
            value(session),
            self.run_id.to_string().into(),
            self.invocation_id.map(|id| id.to_string()).into(),
            self.position.into(),
            value(self.kind()),
            self.status.clone().into(),
            json_of(self.tool_call.as_ref())?.into(),
            encode(&self.prompt)?.into(),
            text(&self.response_schema)?.into(),
            optional_json(self.presentation.as_ref())?.into(),
            optional_json(self.response.as_ref())?.into(),
            json_of(self.response_provenance.as_ref())?.into(),
            optional_signed(self.expires_at_ms)?.into(),
            signed(self.created_at_ms)?.into(),
            optional_signed(self.answered_at_ms)?.into(),
        ])
    }
    /// Insert, or update only the mutable answer columns of the same request.
    pub(crate) fn write(
        &self,
        tx: &Connection,
        session: &str,
        new: bool,
    ) -> Result<(), StateError> {
        let values = self.values(session)?;
        let changed = if new {
            tx.execute(
                &format!(
                    "INSERT INTO ef_interactions({INTERACTION_COLUMNS}) VALUES ({})",
                    crate::schema::placeholders(16)
                ),
                params_from_iter(values),
            )
            .map_err(crate::schema::sql)?
        } else {
            tx.execute(
                "UPDATE ef_interactions SET status=?7,response_json=?12,response_provenance_json=?13,answered_at_ms=?16 WHERE id=?1 AND session_id=?2 AND run_id=?3 AND invocation_id IS ?4 AND prompt_json=?9 AND response_schema_json=?10 AND presentation_json IS ?11 AND expires_at_ms IS ?14 AND created_at_ms=?15",
                params_from_iter(values),
            )
            .map_err(crate::schema::sql)?
        };
        if changed != 1 {
            return Err(StateError::Conflict);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------
/// Everything one run has committed, with the storage order of every row.
#[derive(Default, Clone)]
pub(crate) struct Loaded {
    pub steps: Vec<StepRow>,
    pub tools: Vec<ToolRow>,
    pub messages: Vec<MessageRow>,
    pub interactions: Vec<InteractionRow>,
}
impl Loaded {
    pub(crate) fn records(&self) -> RunRecords {
        RunRecords {
            steps: self.steps.iter().map(|s| s.step.clone()).collect(),
            messages: self.messages.iter().map(|m| m.message.clone()).collect(),
            tool_calls: self
                .tools
                .iter()
                .map(|t| RunToolCall {
                    record: t.record.clone(),
                    model_result: t.model_result.clone(),
                })
                .collect(),
            interactions: self.interactions.iter().map(|r| r.history()).collect(),
        }
    }
}
pub(crate) fn load(tx: &Connection, run_id: RunId) -> Result<Loaded, StateError> {
    let id = run_id.to_string();
    let steps = collect(
        tx.prepare(&format!(
            "SELECT {STEP_COLUMNS} FROM ef_run_steps WHERE run_id=?1 ORDER BY position"
        ))
        .map_err(crate::schema::sql)?
        .query_map([&id], StepRow::from_row)
        .map_err(crate::schema::sql)?,
    )?;
    let tools = collect(
        tx.prepare(&format!(
            "{TOOL_SELECT} WHERE t.run_id=?1 ORDER BY {TOOL_ORDER}"
        ))
        .map_err(crate::schema::sql)?
        .query_map([&id], ToolRow::from_row)
        .map_err(crate::schema::sql)?,
    )?;
    let messages = collect(
        tx.prepare(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM ef_messages WHERE run_id=?1 ORDER BY seq"
        ))
        .map_err(crate::schema::sql)?
        .query_map([&id], MessageRow::from_row)
        .map_err(crate::schema::sql)?,
    )?;
    let interactions = collect(
        tx.prepare(&format!(
            "SELECT {INTERACTION_COLUMNS} FROM ef_interactions WHERE run_id=?1 ORDER BY position"
        ))
        .map_err(crate::schema::sql)?
        .query_map([&id], InteractionRow::from_row)
        .map_err(crate::schema::sql)?,
    )?;
    Ok(Loaded {
        steps,
        tools,
        messages,
        interactions,
    })
}
impl MessageRow {
    pub(crate) fn id(&self) -> &str {
        self.message.id()
    }
}
/// Everything one run committed, in commit order, for resume and audit.
pub(crate) fn run_records(tx: &Connection, run_id: RunId) -> Result<RunRecords, StateError> {
    Ok(load(tx, run_id)?.records())
}
/// Public records of selected runs ordered by run ordinal, then commit order.
pub(crate) fn session_records(
    tx: &Connection,
    session: &str,
    run_ids: &[String],
) -> Result<HistoryRecords, StateError> {
    if run_ids.is_empty() {
        return Ok(HistoryRecords::default());
    }
    let ids = crate::schema::placeholders(run_ids.len());
    fn bind(session: &str, ids: &[String]) -> Vec<rusqlite::types::Value> {
        std::iter::once(rusqlite::types::Value::Text(session.to_owned()))
            .chain(
                ids.iter()
                    .map(|id| rusqlite::types::Value::Text(id.clone())),
            )
            .collect()
    }
    let steps = collect(
        tx.prepare(&format!("SELECT {} FROM ef_run_steps s JOIN ef_runs r ON r.id=s.run_id WHERE s.session_id=?1 AND s.run_id IN ({ids}) ORDER BY r.ordinal,s.position", qualify("s", STEP_COLUMNS)))
            .map_err(crate::schema::sql)?
            .query_map(params_from_iter(bind(session, run_ids)), StepRow::from_row)
            .map_err(crate::schema::sql)?,
    )?;
    let messages = collect(
        tx.prepare(&format!("SELECT {} FROM ef_messages m JOIN ef_runs r ON r.id=m.run_id WHERE m.session_id=?1 AND m.run_id IN ({ids}) ORDER BY r.ordinal,m.seq", qualify("m", MESSAGE_COLUMNS)))
            .map_err(crate::schema::sql)?
            .query_map(params_from_iter(bind(session, run_ids)), MessageRow::from_row)
            .map_err(crate::schema::sql)?,
    )?;
    let tools = collect(
        tx.prepare(&format!(
            "{TOOL_SELECT} JOIN ef_runs r ON r.id=t.run_id WHERE t.session_id=?1 AND t.run_id IN ({ids}) ORDER BY r.ordinal,{TOOL_ORDER}"
        ))
            .map_err(crate::schema::sql)?
            .query_map(params_from_iter(bind(session, run_ids)), ToolRow::from_row)
            .map_err(crate::schema::sql)?,
    )?;
    let interactions = collect(
        tx.prepare(&format!("SELECT {} FROM ef_interactions i JOIN ef_runs r ON r.id=i.run_id WHERE i.session_id=?1 AND i.run_id IN ({ids}) ORDER BY r.ordinal,i.position", qualify("i", INTERACTION_COLUMNS)))
            .map_err(crate::schema::sql)?
            .query_map(params_from_iter(bind(session, run_ids)), InteractionRow::from_row)
            .map_err(crate::schema::sql)?,
    )?;
    Ok(HistoryRecords {
        steps: steps.into_iter().map(|s| s.step).collect(),
        messages: messages.into_iter().map(|m| m.message.history).collect(),
        tool_invocations: tools.into_iter().map(|t| t.record).collect(),
        interactions: interactions.iter().map(|r| r.history()).collect(),
    })
}
/// Pending interactions of a session's active runs.
pub(crate) fn pending_interactions(
    tx: &Connection,
    session: &str,
) -> Result<Vec<HistoryInteraction>, StateError> {
    let mut query = tx
        .prepare(&format!(
            "SELECT {} FROM ef_interactions i JOIN ef_runs r ON r.id=i.run_id WHERE i.session_id=?1 AND i.status='PENDING' AND i.answered_at_ms IS NULL AND r.status IN ('RUNNING','WAITING') AND r.deleted_at_ms IS NULL ORDER BY r.ordinal,i.position",
            qualify("i", INTERACTION_COLUMNS)
        ))
        .map_err(crate::schema::sql)?;
    let rows = query
        .query_map([session], InteractionRow::from_row)
        .map_err(crate::schema::sql)?;
    Ok(collect(rows)?.iter().map(|r| r.history()).collect())
}
/// Terminal runs leave unfinished public records behind; mark them so audit
/// never shows a run as still streaming.
pub(crate) fn interrupt_unfinished(
    tx: &Connection,
    run_ids: &[String],
    now: u64,
) -> Result<(), StateError> {
    if run_ids.is_empty() {
        return Ok(());
    }
    // Explicit numbering: a bare `?` after a numbered placeholder continues
    // its sequence, so every list states its own positions.
    let list = (1..=run_ids.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(",");
    for sql in [
        format!(
            "UPDATE ef_messages SET status='Interrupted' WHERE run_id IN ({list}) AND status='Running'"
        ),
        format!(
            "UPDATE ef_run_steps SET status='Interrupted',finished_at_ms=?{} WHERE run_id IN ({list}) AND status='Running'",
            run_ids.len() + 1
        ),
        format!(
            "UPDATE ef_tool_calls SET status='Unknown' WHERE run_id IN ({list}) AND status='Running'"
        ),
    ] {
        let values: Vec<rusqlite::types::Value> = run_ids
            .iter()
            .map(|id| rusqlite::types::Value::Text(id.clone()))
            .collect();
        let values = if sql.contains("finished_at_ms") {
            values
                .into_iter()
                .chain(std::iter::once(rusqlite::types::Value::Integer(signed(
                    now,
                )?)))
                .collect()
        } else {
            values
        };
        tx.execute(&sql, params_from_iter(values))
            .map_err(crate::schema::sql)?;
    }
    Ok(())
}
/// Annotations reference messages of the same session outside deleted turns.
pub(crate) fn annotation_sources_valid(
    tx: &Connection,
    session: &str,
    ids: &HashSet<String>,
) -> Result<bool, StateError> {
    if ids.is_empty() {
        return Ok(true);
    }
    let count: i64 = tx
        .query_row(
            &format!(
                "SELECT COUNT(*) FROM ef_messages m WHERE m.id IN ({}) AND m.session_id=?1 AND NOT EXISTS(SELECT 1 FROM ef_runs r WHERE r.id=m.run_id AND r.deleted_at_ms IS NOT NULL)",
                (2..=ids.len() + 1).map(|i| format!("?{i}")).collect::<Vec<_>>().join(",")
            ),
            params_from_iter(std::iter::once(session.to_owned()).chain(ids.iter().cloned())),
            |row| row.get(0),
        )
        .map_err(crate::schema::sql)?;
    Ok(count == ids.len() as i64)
}

// ---------------------------------------------------------------------------
// Merge, validate and write
// ---------------------------------------------------------------------------
/// What a write changed, for history/context version bumps.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Touched {
    pub messages: bool,
    pub any: bool,
}
fn merge(existing: &Loaded, incoming: &RunRecords) -> RunRecords {
    let mut merged = existing.records();
    for step in &incoming.steps {
        upsert_record(&mut merged.steps, step.clone());
    }
    for call in &incoming.tool_calls {
        let mut call = call.clone();
        // Results are sticky: a stale update never drops a committed result.
        if call.model_result.is_none()
            && let Some(old) = merged.tool_call(call.record.id)
        {
            call.model_result = old.model_result.clone();
        }
        upsert_record(&mut merged.tool_calls, call);
    }
    for interaction in &incoming.interactions {
        let mut interaction = interaction.clone();
        if let Some(old) = existing
            .interactions
            .iter()
            .find(|r| r.id == interaction.id)
            && (old.response.is_some() || old.status == CLOSED)
            && interaction.response.is_none()
        {
            // Answers are owned by InteractionStore and closed runs stay
            // closed: a pending delta never rewrites them.
            interaction = old.history();
        }
        upsert_record(&mut merged.interactions, interaction);
    }
    for message in &incoming.messages {
        upsert_record(&mut merged.messages, message.clone());
    }
    merged
}
fn validate_tool_results(records: &RunRecords) -> Result<(), StateError> {
    for call in &records.tool_calls {
        if let Some(result) = &call.model_result
            && (result.role != Role::Tool
                || result.tool_call_id.as_deref() != Some(call.record.call_id.as_str()))
        {
            return Err(StateError::Invalid(
                "model result must be the tool message of its call".into(),
            ));
        }
    }
    Ok(())
}
/// A message may enter the model context only when every top-level tool call
/// of its step carries a committed model result, so projections never have
/// unpaired tool calls. Tool call records keep a display `message_id` while
/// every `context.tool_calls` list sits on the step's carrier message, so
/// pairing is by step; run-less records without a step pair by message.
pub(crate) fn pairs_with(message: &RunMessage, call: &HistoryToolInvocation) -> bool {
    match &message.history.step_id {
        Some(step) => call.step_id == *step,
        None => call.message_id == message.id(),
    }
}
fn validate_context_pairing(records: &RunRecords) -> Result<(), StateError> {
    for message in records
        .messages
        .iter()
        .filter(|m| m.in_model_context && !m.context.tool_calls.is_empty())
    {
        let calls: Vec<&RunToolCall> = records
            .tool_calls
            .iter()
            .filter(|t| t.record.batch.is_none() && pairs_with(message, &t.record))
            .collect();
        let paired = |call: &ToolCall| {
            calls.iter().any(|c| {
                c.model_result.is_some()
                    && (c.record.id == call.invocation_id || c.record.call_id == call.id)
            })
        };
        if calls.iter().any(|c| c.model_result.is_none())
            || !message.context.tool_calls.iter().all(paired)
        {
            return Err(StateError::Invalid(
                "in-context message has tool calls without committed model results".into(),
            ));
        }
    }
    Ok(())
}
/// Apply an upsert-by-identity delta in the caller's transaction.
pub(crate) fn apply(
    tx: &Connection,
    session: &str,
    run_id: RunId,
    branch: &str,
    incoming: &RunRecords,
    now: u64,
) -> Result<Touched, StateError> {
    let existing = load(tx, run_id)?;
    // Every message keeps its own `in_model_context`; nothing is forced in.
    let merged = merge(&existing, incoming);
    let history = merged.history();
    history.validate(run_id)?;
    existing.records().history().validate_successor(&history)?;
    validate_tool_results(&merged)?;
    validate_context_pairing(&merged)?;
    let annotated: HashSet<String> = merged
        .messages
        .iter()
        .filter(|message| {
            !message.history.annotations.is_empty()
                && existing
                    .messages
                    .iter()
                    .find(|m| m.id() == message.id())
                    .is_none_or(|old| {
                        old.message.history.annotations != message.history.annotations
                    })
        })
        .flat_map(|message| {
            message
                .history
                .annotations
                .iter()
                .map(|a| a.message_id.clone())
        })
        .filter(|id| merged.message(id).is_none())
        .collect();
    if !annotation_sources_valid(tx, session, &annotated)? {
        return Err(StateError::Invalid(
            "annotation source is not in this session history".into(),
        ));
    }

    let mut step_position = next_position(tx, "ef_run_steps", run_id)?;
    for step in &incoming.steps {
        let old = existing.steps.iter().find(|s| s.step.id == step.id);
        StepRow {
            position: old.map(|s| s.position).unwrap_or(step_position),
            step: step.clone(),
        }
        .write(tx, session, old.is_none())?;
        if old.is_none() {
            step_position += 1;
        }
    }

    let mut tool_position = next_position(tx, "ef_tool_calls", run_id)?;
    for call in &incoming.tool_calls {
        let old = existing
            .tools
            .iter()
            .find(|t| t.record.id == call.record.id);
        let in_message =
            merged
                .messages
                .iter()
                .filter(|message| pairs_with(message, &call.record))
                .find_map(|message| {
                    message.context.tool_calls.iter().position(|c| {
                        c.invocation_id == call.record.id || c.id == call.record.call_id
                    })
                });
        let position = old
            .map(|t| t.position)
            .or_else(|| call.record.batch.as_ref().map(|b| b.index as i64))
            .or_else(|| in_message.map(|p| p as i64))
            .unwrap_or_else(|| {
                let assigned = tool_position;
                tool_position += 1;
                assigned
            });
        ToolRow {
            position,
            record: call.record.clone(),
            model_result: merged
                .tool_call(call.record.id)
                .and_then(|t| t.model_result.clone()),
        }
        .write(tx, session, old.is_none())?;
    }

    let mut interaction_position = next_position(tx, "ef_interactions", run_id)?;
    for interaction in &incoming.interactions {
        let old = existing
            .interactions
            .iter()
            .find(|r| r.id == interaction.id);
        let merged_row = merged
            .interactions
            .iter()
            .find(|i| i.id == interaction.id)
            .cloned()
            .unwrap_or_else(|| interaction.clone());
        let status = if merged_row.response.is_some() {
            ANSWERED
        } else if old.is_some_and(|r| r.status == CLOSED) {
            CLOSED
        } else {
            PENDING
        };
        let mut row = InteractionRow::from_history(&merged_row);
        row.session_id = session.to_owned();
        row.position = old.map(|r| r.position).unwrap_or(interaction_position);
        row.status = status.into();
        row.tool_call = old.and_then(|r| r.tool_call.clone());
        // Publication time and answer time of the first commit win.
        row.created_at_ms = old.map(|r| r.created_at_ms).unwrap_or(now);
        row.answered_at_ms = merged_row
            .response
            .as_ref()
            .and_then(|_| old.and_then(|r| r.answered_at_ms).or(Some(now)));
        row.write(tx, session, old.is_none())?;
        if old.is_none() {
            interaction_position += 1;
        }
    }

    for message in &incoming.messages {
        let in_model_context = message.in_model_context;
        let values = message_values(
            // Existing rows keep their key; a new row takes the next one.
            match existing.messages.iter().find(|m| m.id() == message.id()) {
                Some(prior) => prior.seq,
                None => next_message_seq(tx, session)?,
            },
            &message.history,
            &message.context,
            session,
            branch,
            in_model_context,
        )?;
        match existing.messages.iter().find(|m| m.id() == message.id()) {
            Some(_) => {
                // `seq` (?1 here) is the allocation slot and created_at_ms (?21)
                // is immutable; neither is part of the update.
                tx.execute(
                    MESSAGE_UPDATE,
                    params_from_iter(values.into_iter().skip(1).take(19)),
                )
                .map_err(crate::schema::sql)?;
            }
            None => {
                tx.execute(
                    &format!(
                        "INSERT INTO ef_messages({MESSAGE_INSERT_COLUMNS}) VALUES ({})",
                        crate::schema::placeholders(21)
                    ),
                    params_from_iter(values),
                )
                .map_err(crate::schema::sql)?;
            }
        }
    }
    Ok(Touched {
        messages: !incoming.messages.is_empty(),
        any: !incoming.steps.is_empty()
            || !incoming.tool_calls.is_empty()
            || !incoming.interactions.is_empty()
            || !incoming.messages.is_empty(),
    })
}
