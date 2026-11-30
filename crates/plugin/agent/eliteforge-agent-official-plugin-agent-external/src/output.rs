use serde_json::Value;

use crate::{ExternalAgentEvent as ModelStreamEvent, ExternalAgentUsage as ModelTokenUsage};

use crate::ExternalCliKind as SystemAgentCliKind;

#[derive(Debug, Default)]
pub(super) struct ParsedSystemAgentOutput {
    pub(super) final_output: Option<String>,
    pub(super) token_usage: Option<ModelTokenUsage>,
    pub(super) system_agent_session_id: Option<String>,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExternalAgentEventKind as ModelStreamEventKind;

    #[test]
    fn codex_line_records_usage_and_final_output() {
        let parsed = parse_complete_stdout(
            SystemAgentCliKind::Codex,
            r#"{"type":"thread.started","thread_id":"thr-1"}
{"type":"item.completed","item":{"type":"agent_message","text":"OK"}}
{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":3}}"#,
        );
        assert_eq!(parsed.system_agent_session_id.as_deref(), Some("thr-1"));
        assert_eq!(parsed.final_output.as_deref(), Some("OK"));
        let usage = parsed.token_usage.expect("usage should be parsed");
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 3);
        assert_eq!(usage.total_tokens, 13);
    }

    #[test]
    fn tool_and_approval_are_observations_not_reasoning() {
        let mut parsed = ParsedSystemAgentOutput::default();
        let tool = parse_stream_line(
            SystemAgentCliKind::Codex,
            r#"{"type":"item.started","item":{"id":"tool-1","type":"command_execution","command":"secret"}}"#,
            &mut parsed,
        );
        assert_eq!(tool[0].kind, ModelStreamEventKind::ToolObserved);
        assert_eq!(tool[0].detail.as_ref().unwrap()["id"], "tool-1");
        assert!(tool[0].detail.as_ref().unwrap().get("command").is_none());
    }
}
