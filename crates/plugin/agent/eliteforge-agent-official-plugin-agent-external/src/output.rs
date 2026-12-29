use serde_json::Value;

use crate::{ExternalAgentEvent as ModelStreamEvent, ExternalAgentUsage as ModelTokenUsage};

use crate::ExternalCliKind as SystemAgentCliKind;

#[derive(Debug, Default)]
pub(super) struct ParsedSystemAgentOutput {
    pub(super) final_output: Option<String>,
    pub(super) token_usage: Option<ModelTokenUsage>,
    pub(super) system_agent_session_id: Option<String>,
    pub(super) error: Option<String>,
}

pub(super) fn parse_complete_stdout(
    kind: SystemAgentCliKind,
    stdout: &str,
) -> ParsedSystemAgentOutput {
    let mut parsed = ParsedSystemAgentOutput::default();
    for line in stdout.lines() {
        parse_stream_line(kind, line, &mut parsed);
    }
    parsed
}

pub(super) fn parse_stream_line(
    kind: SystemAgentCliKind,
    line: &str,
    parsed: &mut ParsedSystemAgentOutput,
) -> Vec<ModelStreamEvent> {
    let previous_session = parsed.system_agent_session_id.clone();
    let mut events = match kind {
        SystemAgentCliKind::Dsh | SystemAgentCliKind::OpenCode => Vec::new(),
        SystemAgentCliKind::Codex => parse_codex_stdout_line(line, parsed),
        SystemAgentCliKind::Agy => parse_agy_stdout_line(line, parsed),
    };
    if previous_session.is_none()
        && let Some(session_id) = parsed.system_agent_session_id.as_ref()
    {
        events.insert(0, ModelStreamEvent::session_observed(session_id.clone()));
    }
    events
}

fn parse_codex_stdout_line(
    line: &str,
    parsed: &mut ParsedSystemAgentOutput,
) -> Vec<ModelStreamEvent> {
    let Some(value) = parse_json_line(line) else {
        return Vec::new();
    };
    if parsed.system_agent_session_id.is_none() {
        parsed.system_agent_session_id = codex_session_id(&value);
    }
    let event_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if event_type.starts_with("approval.")
        || value
            .get("item")
            .and_then(|item| item.get("type"))
            .and_then(Value::as_str)
            == Some("approval_request")
    {
        return vec![ModelStreamEvent::approval_observed(observation_detail(
            &value,
        ))];
    }
    if matches!(
        event_type,
        "item.started" | "item.updated" | "item.completed"
    ) && let Some(item) = value.get("item")
        && let Some(item_type) = item.get("type").and_then(Value::as_str)
        && matches!(
            item_type,
            "command_execution"
                | "mcp_tool_call"
                | "web_search"
                | "file_change"
                | "function_call"
                | "tool_call"
        )
    {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(item_type);
        return vec![ModelStreamEvent::tool_observed(
            name,
            observation_detail(&value),
        )];
    }
    if value.get("type").and_then(Value::as_str) == Some("item.completed")
        && value
            .get("item")
            .and_then(|item| item.get("type"))
            .and_then(Value::as_str)
            == Some("agent_message")
        && let Some(text) = value
            .get("item")
            .and_then(|item| item.get("text"))
            .and_then(Value::as_str)
    {
        parsed.final_output = Some(text.to_string());
    }
    if value.get("type").and_then(Value::as_str) == Some("turn.completed")
        && let Some(usage) = value.get("usage")
    {
        parsed.token_usage = Some(ModelTokenUsage {
            input_tokens: usage
                .get("input_tokens")
                .and_then(Value::as_u64)
                .and_then(to_u32)
                .unwrap_or(0),
            output_tokens: usage
                .get("output_tokens")
                .and_then(Value::as_u64)
                .and_then(to_u32)
                .unwrap_or(0),
            total_tokens: usage
                .get("input_tokens")
                .and_then(Value::as_u64)
                .and_then(to_u32)
                .unwrap_or(0)
                .saturating_add(
                    usage
                        .get("output_tokens")
                        .and_then(Value::as_u64)
                        .and_then(to_u32)
                        .unwrap_or(0),
                ),
            cached_input_tokens: None,
            reasoning_tokens: None,
        });
    }
    if value
        .get("item")
        .and_then(|item| item.get("type"))
        .and_then(Value::as_str)
        == Some("reasoning")
    {
        let reasoning_delta = first_non_empty_string(
            &value,
            &[
                &["item", "delta"],
                &["item", "text_delta"],
                &["item", "text"],
                &["item", "summary"],
            ],
        );
        if let Some(delta) = reasoning_delta {
            return vec![ModelStreamEvent::reasoning_summary_delta(delta)];
        }
    }
    if value.get("type").and_then(Value::as_str) == Some("item.updated")
        && value
            .get("item")
            .and_then(|item| item.get("type"))
            .and_then(Value::as_str)
            == Some("agent_message")
        && let Some(delta) = first_non_empty_string(
            &value,
            &[
                &["item", "delta"],
                &["item", "text_delta"],
                &["item", "text"],
            ],
        )
    {
        return vec![ModelStreamEvent::text_delta(delta)];
    }
    if matches!(
        event_type,
        "turn.started" | "turn.completed" | "turn.failed" | "error"
    ) {
        return vec![ModelStreamEvent::status(event_type)];
    }
    Vec::new()
}

fn parse_agy_stdout_line(
    line: &str,
    parsed: &mut ParsedSystemAgentOutput,
) -> Vec<ModelStreamEvent> {
    let Some(value) = parse_json_line(line) else {
        return Vec::new();
    };
    if parsed.system_agent_session_id.is_none() {
        parsed.system_agent_session_id = first_non_empty_string(
            &value,
            &[
                &["conversation_id"],
                &["step_update", "conversation_id"],
                &["result", "conversation_id"],
            ],
        );
    }
    match value.get("event").and_then(Value::as_str) {
        Some("init") => Vec::new(),
        Some("step_update") => {
            let Some(step) = value.get("step_update") else {
                return Vec::new();
            };
            let step_type = step
                .get("step_type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if step_type == "agent_response" {
                if let Some(delta) = step
                    .get("text_delta")
                    .and_then(Value::as_str)
                    .filter(|delta| !delta.is_empty())
                {
                    return vec![ModelStreamEvent::text_delta(delta.to_string())];
                }
                return Vec::new();
            }
            if step_type == "tool" {
                let tool_info = step.get("tool_info");
                let name = step
                    .get("tool_name")
                    .or_else(|| tool_info.and_then(|info| info.get("name")))
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                return vec![ModelStreamEvent::tool_observed(
                    name,
                    agy_observation_detail(step, step_type),
                )];
            }
            if step.get("subagent_info").is_some() {
                return vec![ModelStreamEvent::tool_observed(
                    "subagent",
                    agy_observation_detail(step, step_type),
                )];
            }
            Vec::new()
        }
        Some("result") => {
            let Some(result) = value.get("result") else {
                return Vec::new();
            };
            if let Some(usage) = result.get("usage") {
                let input_tokens = usage
                    .get("input_tokens")
                    .and_then(Value::as_u64)
                    .and_then(to_u32)
                    .unwrap_or(0);
                let output_tokens = usage
                    .get("output_tokens")
                    .and_then(Value::as_u64)
                    .and_then(to_u32)
                    .unwrap_or(0);
                let total_tokens = usage
                    .get("total_tokens")
                    .and_then(Value::as_u64)
                    .and_then(to_u32)
                    .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
                parsed.token_usage = Some(ModelTokenUsage {
                    input_tokens,
                    output_tokens,
                    total_tokens,
                    cached_input_tokens: usage
                        .get("cache_read_tokens")
                        .and_then(Value::as_u64)
                        .and_then(to_u32),
                    reasoning_tokens: usage
                        .get("thinking_tokens")
                        .and_then(Value::as_u64)
                        .and_then(to_u32),
                });
            }
            let status = result
                .get("status")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            if status.eq_ignore_ascii_case("SUCCESS")
                || (status.is_empty() && result.get("error").is_none())
            {
                if let Some(response) = result.get("response").and_then(Value::as_str) {
                    parsed.final_output = Some(response.to_string());
                }
            } else {
                let message = result
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("agy ended with status {status}"));
                parsed.error = Some(message);
            }
            if status.is_empty() {
                Vec::new()
            } else {
                vec![ModelStreamEvent::status(status)]
            }
        }
        _ => Vec::new(),
    }
}

fn agy_observation_detail(step: &Value, step_type: &str) -> Value {
    let mut detail = serde_json::Map::new();
    detail.insert("event".into(), Value::String("step_update".into()));
    if !step_type.is_empty() {
        detail.insert("type".into(), Value::String(step_type.to_owned()));
    }
    if let Some(state) = step.get("state").and_then(Value::as_str) {
        detail.insert("status".into(), Value::String(state.to_owned()));
    }
    if let Some(index) = step.get("step_index").and_then(Value::as_u64) {
        detail.insert("stepIndex".into(), Value::from(index));
    }
    if let Some(duration) = step.get("duration_seconds").and_then(Value::as_f64) {
        detail.insert("durationSeconds".into(), Value::from(duration));
    }
    if let Some(tool_info) = step.get("tool_info")
        && let Some(error) = tool_info.get("error")
    {
        detail.insert("error".into(), error.clone());
    }
    if let Some(subagent_info) = step.get("subagent_info") {
        detail.insert("subagentInfo".into(), subagent_info.clone());
    }
    Value::Object(detail)
}

fn observation_detail(value: &Value) -> Value {
    let item = value.get("item").or_else(|| value.get("part"));
    let mut detail = serde_json::Map::new();
    for (key, source) in [
        ("event", value.get("type")),
        ("id", item.and_then(|item| item.get("id"))),
        ("type", item.and_then(|item| item.get("type"))),
        (
            "status",
            item.and_then(|item| item.get("state"))
                .and_then(|state| state.get("status"))
                .or_else(|| item.and_then(|item| item.get("status"))),
        ),
    ] {
        if let Some(text) = source.and_then(Value::as_str) {
            detail.insert(key.into(), Value::String(text.to_owned()));
        }
    }
    if let Some(code) = item
        .and_then(|item| item.get("exit_code"))
        .and_then(Value::as_i64)
    {
        detail.insert("exitCode".into(), Value::from(code));
    }
    Value::Object(detail)
}

fn parse_json_line(line: &str) -> Option<Value> {
    let line = line.trim();
    if line.is_empty() || !line.starts_with('{') {
        return None;
    }
    serde_json::from_str::<Value>(line).ok()
}

fn codex_session_id(value: &Value) -> Option<String> {
    let event_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if event_type == "thread.started" || event_type == "session.started" {
        return first_non_empty_string(
            value,
            &[
                &["thread_id"],
                &["threadId"],
                &["session_id"],
                &["sessionId"],
                &["session", "id"],
                &["thread", "id"],
            ],
        );
    }
    first_non_empty_string(
        value,
        &[
            &["thread_id"],
            &["threadId"],
            &["session_id"],
            &["sessionId"],
        ],
    )
}

fn first_non_empty_string(value: &Value, candidates: &[&[&str]]) -> Option<String> {
    candidates.iter().find_map(|path| {
        value_at_path(value, path)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| value.to_string())
    })
}

fn value_at_path<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    Some(current)
}

fn to_u32(value: u64) -> Option<u32> {
    u32::try_from(value).ok()
}
