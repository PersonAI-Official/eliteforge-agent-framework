use crate::{Event, fits};
use eliteforge_agent_core::*;
use serde_json::{Value, json};

const PRESENTATION_TRUNCATED_NOTE: &str = "[truncated for presentation]";

pub(crate) fn compact_envelope(event: &EventEnvelope, limit: usize) -> Option<EventEnvelope> {
    let mut candidate = event.clone();
    strip_envelope_media(&mut candidate);
    if fits(&candidate, limit) {
        return Some(candidate);
    }
    truncate_envelope_payload(&mut candidate, limit);
    fits(&candidate, limit).then_some(candidate)
}

pub(crate) fn compact_agui_events(events: &mut [Event], limit: usize) -> bool {
    for event in events.iter_mut() {
        if fits(event, limit) {
            continue;
        }
        compact_agui_event(event, limit);
        if !fits(event, limit) {
            return false;
        }
    }
    true
}

fn strip_envelope_media(envelope: &mut EventEnvelope) {
    let AgentEvent::Output(output) = &mut envelope.event else {
        return;
    };
    match output.as_mut() {
        OutputEvent::ToolResult { output, .. } => strip_tool_output_media(output),
        OutputEvent::ActivitySnapshot { content, .. } => strip_value_map_media(content),
        OutputEvent::ActivityDelta { patch, .. }
        | OutputEvent::StateSnapshot(patch)
        | OutputEvent::StateDelta(patch) => {
            strip_json_media(patch);
        }
        OutputEvent::MessageFinished {
            content,
            structured,
            ..
        } => {
            // Adapter::output hashes `content.text()` against streamed TextDeltas;
            // never add or alter Text blocks here.
            content
                .0
                .retain(|block| !matches!(block, ContentBlock::Media { .. }));
            if let Some(value) = structured.as_mut() {
                strip_json_media(value);
            }
        }
        OutputEvent::RunResult(result) => {
            if let Some(value) = result.structured.as_mut() {
                strip_json_media(value);
            }
        }
        OutputEvent::Custom { value, .. } => strip_json_media(value),
        _ => {}
    }
}

fn truncate_envelope_payload(envelope: &mut EventEnvelope, limit: usize) {
    let AgentEvent::Output(output) = &mut envelope.event else {
        return;
    };
    let text_budget = (limit / 4).clamp(256, 32 * 1024);
    match output.as_mut() {
        OutputEvent::ToolResult { output, .. } => {
            truncate_tool_output(output, text_budget);
        }
        OutputEvent::ActivitySnapshot { content, .. } => {
            if let Some(output_val) = content.get_mut("output") {
                if let Ok(mut parsed) = serde_json::from_value::<ToolOutput>(output_val.clone()) {
                    strip_tool_output_media(&mut parsed);
                    truncate_tool_output(&mut parsed, text_budget);
                    if let Ok(encoded) = serde_json::to_value(&parsed) {
                        *output_val = encoded;
                        return;
                    }
                }
            }
            let revision = content.get("revision").cloned();
            let tool_call_id = content.get("toolCallId").cloned();
            let tool_name = content.get("toolName").cloned();
            content.clear();
            content.insert("truncated".into(), json!(true));
            if let Some(v) = revision {
                content.insert("revision".into(), v);
            }
            if let Some(v) = tool_call_id {
                content.insert("toolCallId".into(), v);
            }
            if let Some(v) = tool_name {
                content.insert("toolName".into(), v);
            }
        }
        OutputEvent::MessageFinished {
            content,
            structured,
            ..
        } => {
            // Keep Text blocks intact so Sha256 verification against TextDelta still passes.
            content
                .0
                .retain(|block| matches!(block, ContentBlock::Text { .. }));
            *structured = None;
        }
        OutputEvent::RunResult(result) => {
            result.structured = None;
            if result.output.len() > text_budget {
                result.output = truncate_str(&result.output, text_budget);
            }
        }
        OutputEvent::Custom { name, value } => {
            *value = json!({"truncated": true, "name": name});
        }
        OutputEvent::StateSnapshot(value) => {
            *value = json!({"truncated": true});
        }
        _ => {}
    }
}

fn strip_tool_output_media(output: &mut ToolOutput) {
    output.content = output.content.without_inline_media();
    if let Some(structured) = output.structured.as_mut() {
        strip_json_media(structured);
    }
}

fn truncate_tool_output(output: &mut ToolOutput, text_budget: usize) {
    strip_tool_output_media(output);
    let summary = truncate_str(&output.content.text(), text_budget);
    output.content = if summary.is_empty() {
        Content(vec![ContentBlock::Text {
            text: PRESENTATION_TRUNCATED_NOTE.into(),
        }])
    } else {
        Content(vec![ContentBlock::Text { text: summary }])
    };
    if let Some(structured) = output.structured.as_mut() {
        compact_structured_json(structured, text_budget);
    }
}

fn compact_structured_json(value: &mut Value, text_budget: usize) {
    if let Some(obj) = value.as_object_mut()
        && obj.get("kind").and_then(Value::as_str) == Some("toolBatch")
        && let Some(results) = obj.get_mut("results").and_then(Value::as_array_mut)
    {
        let item_budget = (text_budget / results.len().max(1)).max(128);
        for item in results {
            if let Some(map) = item.as_object_mut() {
                map.insert("content".into(), json!([]));
                map.remove("structured");
                if let Some(res) = map.get_mut("result") {
                    if let Some(s) = res.as_str() {
                        if s.len() > item_budget {
                            *res = Value::String(truncate_str(s, item_budget));
                        }
                    } else if serde_json::to_string(res).is_ok_and(|s| s.len() > item_budget) {
                        *res = json!({"truncated": true});
                    }
                }
            }
        }
        return;
    }
    if serde_json::to_string(value).is_ok_and(|s| s.len() > text_budget) {
        *value = json!({"truncated": true});
    }
}

fn strip_value_map_media(map: &mut serde_json::Map<String, Value>) {
    for value in map.values_mut() {
        strip_json_media(value);
    }
}

fn strip_json_media(value: &mut Value) {
    match value {
        Value::Array(items) => {
            for item in items {
                strip_json_media(item);
            }
        }
        Value::Object(map) => {
            let is_media_block = map.get("type").and_then(Value::as_str) == Some("media")
                && map
                    .get("media")
                    .and_then(|m| m.pointer("/source/type"))
                    .and_then(Value::as_str)
                    == Some("base64");
            if is_media_block {
                let media = map.get("media").and_then(Value::as_object);
                let mime = media
                    .and_then(|m| m.get("mime_type").or_else(|| m.get("mimeType")))
                    .and_then(Value::as_str)
                    .unwrap_or("media");
                let name = media
                    .and_then(|m| m.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let label = match name {
                    Some(name) => format!("[Media attachment: {name} ({mime})]"),
                    None => format!("[Media attachment: {mime}]"),
                };
                *value = json!({"type": "text", "text": label});
                return;
            }
            let is_raw_media = map
                .get("source")
                .and_then(|s| s.get("type"))
                .and_then(Value::as_str)
                == Some("base64")
                && map
                    .get("mime_type")
                    .or_else(|| map.get("mimeType"))
                    .is_some();
            if is_raw_media {
                map.remove("source");
                map.insert("omitted".into(), json!(true));
                return;
            }
            for child in map.values_mut() {
                strip_json_media(child);
            }
        }
        _ => {}
    }
}

fn compact_agui_event(event: &mut Event, limit: usize) {
    let budget = (limit / 4).clamp(256, 32 * 1024);
    match event {
        Event::ToolCallResult(ev) => {
            if let Ok(mut parsed) = serde_json::from_str::<Value>(&ev.content) {
                strip_json_media(&mut parsed);
                if let Ok(encoded) = serde_json::to_string(&parsed) {
                    ev.content = encoded;
                }
                if fits(ev, limit) {
                    return;
                }
                if let Some(obj) = parsed.as_object_mut() {
                    if let Some(structured) = obj.get_mut("structured") {
                        compact_structured_json(structured, budget);
                    }
                    if let Some(content) = obj.get_mut("content").and_then(Value::as_array_mut) {
                        for block in content.iter_mut() {
                            if let Some(text) = block.get("text").and_then(Value::as_str)
                                && text.len() > budget
                            {
                                *block =
                                    json!({"type": "text", "text": truncate_str(text, budget)});
                            }
                        }
                    }
                    let is_error = obj.get("isError").and_then(Value::as_bool).unwrap_or(false);
                    if let Ok(encoded) = serde_json::to_string(&parsed) {
                        ev.content = encoded;
                    }
                    if fits(ev, limit) {
                        return;
                    }
                    ev.content = json!({
                        "content": [{"type": "text", "text": PRESENTATION_TRUNCATED_NOTE}],
                        "isError": is_error,
                    })
                    .to_string();
                }
            } else {
                ev.content = truncate_str(&ev.content, budget);
            }
        }
        Event::ActivitySnapshot(ev) => {
            strip_value_map_media(&mut ev.content);
            if fits(ev, limit) {
                return;
            }
            if let Some(output) = ev.content.get_mut("output").and_then(Value::as_object_mut) {
                if let Some(structured) = output.get_mut("structured") {
                    compact_structured_json(structured, budget);
                }
                output.insert(
                    "content".into(),
                    json!([{"type": "text", "text": PRESENTATION_TRUNCATED_NOTE}]),
                );
            }
            if !fits(ev, limit) {
                let revision = ev.content.get("revision").cloned();
                let tool_call_id = ev.content.get("toolCallId").cloned();
                let tool_name = ev.content.get("toolName").cloned();
                ev.content.clear();
                ev.content.insert("truncated".into(), json!(true));
                if let Some(v) = revision {
                    ev.content.insert("revision".into(), v);
                }
                if let Some(v) = tool_call_id {
                    ev.content.insert("toolCallId".into(), v);
                }
                if let Some(v) = tool_name {
                    ev.content.insert("toolName".into(), v);
                }
            }
        }
        Event::Custom(ev) => {
            strip_json_media(&mut ev.value);
            if fits(ev, limit) {
                return;
            }
            if ev.name == "framework.message"
                && let Some(obj) = ev.value.as_object_mut()
            {
                obj.remove("structured");
                if let Some(content) = obj.get_mut("content").and_then(Value::as_array_mut) {
                    content.retain(|b| b.get("type").and_then(Value::as_str) == Some("text"));
                }
            }
            if !fits(ev, limit) {
                ev.value = json!({"truncated": true, "name": ev.name});
            }
        }
        Event::RunFinished(ev) => {
            if let Some(result) = ev.result.as_mut() {
                strip_json_media(result);
            }
            if fits(ev, limit) {
                return;
            }
            if let Some(result) = ev.result.as_mut()
                && let Some(obj) = result.as_object_mut()
            {
                obj.remove("structured");
                if let Some(output) = obj.get("output").and_then(Value::as_str)
                    && output.len() > budget
                {
                    obj.insert("output".into(), json!(truncate_str(output, budget)));
                }
            }
            if !fits(ev, limit) {
                ev.result = None;
            }
        }
        Event::ReasoningMessageContent(ev) => {
            if ev.delta.len() > budget {
                ev.delta = truncate_str(&ev.delta, budget);
            }
        }
        Event::TextMessageContent(ev) => {
            if ev.delta.len() > budget {
                ev.delta = truncate_str(&ev.delta, budget);
            }
        }
        _ => {}
    }
}

fn truncate_str(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let suffix = format!("\n{PRESENTATION_TRUNCATED_NOTE}");
    let keep = max_bytes.saturating_sub(suffix.len());
    let mut end = keep.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &s[..end], suffix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgUiOptions, AgUiPlugin, AgUiStream};

    fn test_harness(
        session_id: &str,
        max_event_bytes: usize,
    ) -> (AgUiPlugin, RunContext, AgUiStream, RunId, RunId) {
        let plugin = AgUiPlugin::new(AgUiOptions {
            max_event_bytes,
            ..Default::default()
        })
        .expect("plugin");
        let mut context = ModelInvocationOptions::for_call(&RunLimits::default())
            .expect("invocation options")
            .run
            .expect("run context");
        context.session_id = session_id.into();
        let execution_id = RunId::new_v4();
        let run_id = context.run_id;
        let request = RunRequest::new(session_id, "hi");
        let mut outputs = RunOutputs::default();
        plugin
            .prepare(
                &request,
                execution_id,
                &mut context.extensions,
                &mut outputs,
            )
            .expect("prepare");
        let stream = outputs.take::<AgUiStream>().expect("stream");
        (plugin, context, stream, execution_id, run_id)
    }

    #[tokio::test]
    async fn oversized_media_tool_batch_result_compacts_instead_of_terminating_stream() {
        let (plugin, context, mut stream, execution_id, run_id) =
            test_harness("session-1", 128 * 1024);
        let emit = |seq: u64, event: AgentEvent| {
            plugin.on_published(
                &context,
                &EventEnvelope {
                    scope: EventScope::Live { execution_id },
                    schema_version: 1,
                    sequence: seq,
                    timestamp_unix_ms: 1000 + seq,
                    run_id,
                    session_id: "session-1".into(),
                    event,
                },
            );
        };
        emit(
            1,
            AgentEvent::RunStarted {
                run_id,
                session_id: "session-1".into(),
            },
        );
        let inv_id = RunId::new_v4();
        let call = ToolCall {
            invocation_id: inv_id,
            id: "call_1".into(),
            call_name: "media_read_image".into(),
            arguments: json!({"items": [{"path": "probe/big.png"}]}),
        };
        emit(
            2,
            AgentEvent::Output(Box::new(OutputEvent::ToolCalls {
                message_id: "msg_1".into(),
                calls: vec![call.clone()],
            })),
        );
        let big_b64 = "A".repeat(400 * 1024);
        let item_output = ToolOutput {
            structured: Some(json!({"path": "probe/big.png", "width": 800, "height": 600})),
            content: Content(vec![
                ContentBlock::Text {
                    text: "{\"path\":\"probe/big.png\"}".into(),
                },
                ContentBlock::Media {
                    media: MediaContent {
                        mime_type: "image/png".into(),
                        source: MediaSource::Base64(big_b64),
                        name: Some("probe/big.png".into()),
                        estimated_tokens: Some(500),
                    },
                },
            ]),
            ..Default::default()
        };
        let batch_item = ToolBatchItemResult::finished(
            ToolBatchItem {
                parent_call_id: "call_1".into(),
                parent_invocation_id: inv_id,
                call_id: RunId::new_v4().to_string(),
                invocation_id: RunId::new_v4(),
                index: 0,
            },
            &item_output,
        );
        emit(
            3,
            AgentEvent::Output(Box::new(OutputEvent::ToolResult {
                call,
                output: tool_batch_output([batch_item]),
            })),
        );
        emit(
            4,
            AgentEvent::RunFinished {
                status: RunStatus::Completed,
            },
        );

        let mut received = Vec::new();
        while let Some(ev) = stream.recv().await {
            received.push(ev);
        }
        assert!(
            !received.iter().any(|e| matches!(e, Event::RunError(_))),
            "unexpected RunError in {received:?}"
        );
        assert!(
            received
                .iter()
                .any(|e| matches!(e, Event::ToolCallResult(_))),
            "expected ToolCallResult"
        );
        assert!(
            received.iter().any(|e| matches!(e, Event::RunFinished(_))),
            "expected RunFinished"
        );
    }

    #[tokio::test]
    async fn message_finished_with_oversized_media_keeps_text_hash_valid() {
        let (plugin, context, mut stream, execution_id, run_id) =
            test_harness("session-2", 64 * 1024);
        let emit = |seq: u64, event: AgentEvent| {
            plugin.on_published(
                &context,
                &EventEnvelope {
                    scope: EventScope::Live { execution_id },
                    schema_version: 1,
                    sequence: seq,
                    timestamp_unix_ms: 2000 + seq,
                    run_id,
                    session_id: "session-2".into(),
                    event,
                },
            );
        };
        emit(
            1,
            AgentEvent::RunStarted {
                run_id,
                session_id: "session-2".into(),
            },
        );
        emit(
            2,
            AgentEvent::Output(Box::new(OutputEvent::MessageStarted {
                message_id: "m1".into(),
            })),
        );
        emit(
            3,
            AgentEvent::Output(Box::new(OutputEvent::TextDelta {
                message_id: "m1".into(),
                delta: "done".into(),
            })),
        );
        let big_b64 = "A".repeat(256 * 1024);
        emit(
            4,
            AgentEvent::Output(Box::new(OutputEvent::MessageFinished {
                message_id: "m1".into(),
                content: Content(vec![
                    ContentBlock::Text {
                        text: "done".into(),
                    },
                    ContentBlock::Media {
                        media: MediaContent {
                            mime_type: "image/png".into(),
                            source: MediaSource::Base64(big_b64),
                            name: None,
                            estimated_tokens: Some(100),
                        },
                    },
                ]),
                structured: None,
                tool_calls: vec![],
            })),
        );
        emit(
            5,
            AgentEvent::RunFinished {
                status: RunStatus::Completed,
            },
        );

        let mut received = Vec::new();
        while let Some(ev) = stream.recv().await {
            received.push(ev);
        }
        assert!(
            !received.iter().any(|e| matches!(e, Event::RunError(_))),
            "unexpected RunError in {received:?}"
        );
        assert!(received.iter().any(|e| matches!(e, Event::RunFinished(_))));
    }
}
