//! Strongly-typed decoder for OpenCode v2 SSE events (`/api/event`).
use serde::Deserialize;
use serde_json::Value;

use crate::ExternalAgentUsage;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct StructuredError {
    #[serde(rename = "type")]
    pub error_type: String,
    pub message: String,
    #[serde(default)]
    pub status: Option<u16>,
    #[serde(rename = "retryAfterMs", default)]
    pub retry_after_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct OcTokenCache {
    #[serde(default)]
    pub read: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct OcTokenUsage {
    pub input: u64,
    pub output: u64,
    #[serde(default)]
    pub reasoning: u64,
    #[serde(default)]
    pub cache: OcTokenCache,
}

impl OcTokenUsage {
    pub fn to_external_usage(&self) -> ExternalAgentUsage {
        let input_tokens = u32::try_from(self.input).unwrap_or(u32::MAX);
        let output_tokens = u32::try_from(self.output).unwrap_or(u32::MAX);
        let reasoning_tokens = (self.reasoning > 0)
            .then(|| u32::try_from(self.reasoning).unwrap_or(u32::MAX));
        let cached_input_tokens = (self.cache.read > 0)
            .then(|| u32::try_from(self.cache.read).unwrap_or(u32::MAX));
        ExternalAgentUsage {
            input_tokens,
            output_tokens,
            total_tokens: input_tokens.saturating_add(output_tokens),
            cached_input_tokens,
            reasoning_tokens,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum OcEvent {
    ServerConnected,
    LocationShutdown,
    SessionCreated {
        session_id: String,
    },
    SessionExecutionStarted {
        session_id: String,
    },
    SessionExecutionSucceeded {
        session_id: String,
    },
    SessionExecutionFailed {
        session_id: String,
        error: StructuredError,
    },
    SessionExecutionInterrupted {
        session_id: String,
        reason: Option<String>,
    },
    SessionStepStarted {
        session_id: String,
    },
    SessionStepFirstToken {
        session_id: String,
    },
    SessionStepEnded {
        session_id: String,
        tokens: Option<OcTokenUsage>,
    },
    SessionStepFailed {
        session_id: String,
        error: StructuredError,
    },
    SessionTextDelta {
        session_id: String,
        delta: String,
    },
    SessionReasoningDelta {
        session_id: String,
        delta: String,
    },
    SessionToolCalled {
        session_id: String,
        call_id: String,
        tool_name: String,
    },
    SessionToolProgress {
        session_id: String,
        call_id: String,
    },
    SessionToolSuccess {
        session_id: String,
        call_id: String,
        tool_name: Option<String>,
    },
    SessionToolFailed {
        session_id: String,
        call_id: String,
        tool_name: Option<String>,
    },
    SessionRetryScheduled {
        session_id: String,
        attempt: Option<u64>,
        at: Option<u64>,
        error: StructuredError,
    },
    SessionUsageUpdated {
        session_id: String,
        tokens: OcTokenUsage,
    },
    PermissionAsked {
        session_id: String,
        request_id: String,
        action: String,
        resources: Vec<String>,
    },
    SessionIdle {
        session_id: String,
    },
    Unknown,
}

impl OcEvent {
    pub fn parse(raw: &str) -> Self {
        let Ok(envelope) = serde_json::from_str::<RawEnvelope>(raw) else {
            return Self::Unknown;
        };
        let Some(event_type) = envelope.event_type.as_deref() else {
            return Self::Unknown;
        };
        let data = envelope.data;
        match event_type {
            "server.connected" => Self::ServerConnected,
            "location.shutdown" => Self::LocationShutdown,
            "session.created" => session_id_of(&data)
                .map(|session_id| Self::SessionCreated { session_id })
                .unwrap_or(Self::Unknown),
            "session.execution.started" => session_id_of(&data)
                .map(|session_id| Self::SessionExecutionStarted { session_id })
                .unwrap_or(Self::Unknown),
            "session.execution.succeeded" => session_id_of(&data)
                .map(|session_id| Self::SessionExecutionSucceeded { session_id })
                .unwrap_or(Self::Unknown),
            "session.execution.failed" => {
                #[derive(Deserialize)]
                struct Payload {
                    #[serde(rename = "sessionID")]
                    session_id: String,
                    error: StructuredError,
                }
                serde_json::from_value::<Payload>(data)
                    .map(|p| Self::SessionExecutionFailed {
                        session_id: p.session_id,
                        error: p.error,
                    })
                    .unwrap_or(Self::Unknown)
            }
            "session.execution.interrupted" => {
                #[derive(Deserialize)]
                struct Payload {
                    #[serde(rename = "sessionID")]
                    session_id: String,
                    #[serde(default)]
                    reason: Option<String>,
                }
                serde_json::from_value::<Payload>(data)
                    .map(|p| Self::SessionExecutionInterrupted {
                        session_id: p.session_id,
                        reason: p.reason,
                    })
                    .unwrap_or(Self::Unknown)
            }
            "session.step.started" => session_id_of(&data)
                .map(|session_id| Self::SessionStepStarted { session_id })
                .unwrap_or(Self::Unknown),
            "session.step.first-token" => session_id_of(&data)
                .map(|session_id| Self::SessionStepFirstToken { session_id })
                .unwrap_or(Self::Unknown),
            "session.step.ended" => {
                #[derive(Deserialize)]
                struct Payload {
                    #[serde(rename = "sessionID")]
                    session_id: String,
                    #[serde(default)]
                    tokens: Option<OcTokenUsage>,
                }
                serde_json::from_value::<Payload>(data)
                    .map(|p| Self::SessionStepEnded {
                        session_id: p.session_id,
                        tokens: p.tokens,
                    })
                    .unwrap_or(Self::Unknown)
            }
            "session.step.failed" => {
                #[derive(Deserialize)]
                struct Payload {
                    #[serde(rename = "sessionID")]
                    session_id: String,
                    error: StructuredError,
                }
                serde_json::from_value::<Payload>(data)
                    .map(|p| Self::SessionStepFailed {
                        session_id: p.session_id,
                        error: p.error,
                    })
                    .unwrap_or(Self::Unknown)
            }
            "session.text.delta" => {
                #[derive(Deserialize)]
                struct Payload {
                    #[serde(rename = "sessionID")]
                    session_id: String,
                    delta: String,
                }
                serde_json::from_value::<Payload>(data)
                    .map(|p| Self::SessionTextDelta {
                        session_id: p.session_id,
                        delta: p.delta,
                    })
                    .unwrap_or(Self::Unknown)
            }
            "session.reasoning.delta" => {
                #[derive(Deserialize)]
                struct Payload {
                    #[serde(rename = "sessionID")]
                    session_id: String,
                    delta: String,
                }
                serde_json::from_value::<Payload>(data)
                    .map(|p| Self::SessionReasoningDelta {
                        session_id: p.session_id,
                        delta: p.delta,
                    })
                    .unwrap_or(Self::Unknown)
            }
            "session.tool.called" => {
                let Some(session_id) = session_id_of(&data) else {
                    return Self::Unknown;
                };
                let Some(call_id) = string_field(&data, "id") else {
                    return Self::Unknown;
                };
                let tool_name = tool_name_of(&data).unwrap_or_else(|| call_id.clone());
                Self::SessionToolCalled {
                    session_id,
                    call_id,
                    tool_name,
                }
            }
            "session.tool.progress" => {
                let Some(session_id) = session_id_of(&data) else {
                    return Self::Unknown;
                };
                let Some(call_id) = string_field(&data, "id") else {
                    return Self::Unknown;
                };
                Self::SessionToolProgress {
                    session_id,
                    call_id,
                }
            }
            "session.tool.success" => {
                let Some(session_id) = session_id_of(&data) else {
                    return Self::Unknown;
                };
                let Some(call_id) = string_field(&data, "id") else {
                    return Self::Unknown;
                };
                Self::SessionToolSuccess {
                    session_id,
                    call_id,
                    tool_name: tool_name_of(&data),
                }
            }
            "session.tool.failed" => {
                let Some(session_id) = session_id_of(&data) else {
                    return Self::Unknown;
                };
                let Some(call_id) = string_field(&data, "id") else {
                    return Self::Unknown;
                };
                Self::SessionToolFailed {
                    session_id,
                    call_id,
                    tool_name: tool_name_of(&data),
                }
            }
            "session.retry.scheduled" => {
                #[derive(Deserialize)]
                struct Payload {
                    #[serde(rename = "sessionID")]
                    session_id: String,
                    #[serde(default)]
                    attempt: Option<u64>,
                    #[serde(default)]
                    at: Option<u64>,
                    error: StructuredError,
                }
                serde_json::from_value::<Payload>(data)
                    .map(|p| Self::SessionRetryScheduled {
                        session_id: p.session_id,
                        attempt: p.attempt,
                        at: p.at,
                        error: p.error,
                    })
                    .unwrap_or(Self::Unknown)
            }
            "session.usage.updated" => {
                #[derive(Deserialize)]
                struct Payload {
                    #[serde(rename = "sessionID")]
                    session_id: String,
                    tokens: OcTokenUsage,
                }
                serde_json::from_value::<Payload>(data)
                    .map(|p| Self::SessionUsageUpdated {
                        session_id: p.session_id,
                        tokens: p.tokens,
                    })
                    .unwrap_or(Self::Unknown)
            }
            "permission.asked" => {
                #[derive(Deserialize)]
                struct Payload {
                    #[serde(rename = "sessionID")]
                    session_id: String,
                    id: String,
                    #[serde(default)]
                    action: String,
                    #[serde(default)]
                    resources: Vec<String>,
                }
                serde_json::from_value::<Payload>(data)
                    .map(|p| Self::PermissionAsked {
                        session_id: p.session_id,
                        request_id: p.id,
                        action: p.action,
                        resources: p.resources,
                    })
                    .unwrap_or(Self::Unknown)
            }
            "session.idle" => session_id_of(&data)
                .map(|session_id| Self::SessionIdle { session_id })
                .unwrap_or(Self::Unknown),
            _ => Self::Unknown,
        }
    }

    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::ServerConnected | Self::LocationShutdown | Self::Unknown => None,
            Self::SessionCreated { session_id }
            | Self::SessionExecutionStarted { session_id }
            | Self::SessionExecutionSucceeded { session_id }
            | Self::SessionExecutionFailed { session_id, .. }
            | Self::SessionExecutionInterrupted { session_id, .. }
            | Self::SessionStepStarted { session_id }
            | Self::SessionStepFirstToken { session_id }
            | Self::SessionStepEnded { session_id, .. }
            | Self::SessionStepFailed { session_id, .. }
            | Self::SessionTextDelta { session_id, .. }
            | Self::SessionReasoningDelta { session_id, .. }
            | Self::SessionToolCalled { session_id, .. }
            | Self::SessionToolProgress { session_id, .. }
            | Self::SessionToolSuccess { session_id, .. }
            | Self::SessionToolFailed { session_id, .. }
            | Self::SessionRetryScheduled { session_id, .. }
            | Self::SessionUsageUpdated { session_id, .. }
            | Self::PermissionAsked { session_id, .. }
            | Self::SessionIdle { session_id } => Some(session_id.as_str()),
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::ServerConnected => "server.connected",
            Self::LocationShutdown => "location.shutdown",
            Self::SessionCreated { .. } => "session.created",
            Self::SessionExecutionStarted { .. } => "session.execution.started",
            Self::SessionExecutionSucceeded { .. } => "session.execution.succeeded",
            Self::SessionExecutionFailed { .. } => "session.execution.failed",
            Self::SessionExecutionInterrupted { .. } => "session.execution.interrupted",
            Self::SessionStepStarted { .. } => "session.step.started",
            Self::SessionStepFirstToken { .. } => "session.step.first-token",
            Self::SessionStepEnded { .. } => "session.step.ended",
            Self::SessionStepFailed { .. } => "session.step.failed",
            Self::SessionTextDelta { .. } => "session.text.delta",
            Self::SessionReasoningDelta { .. } => "session.reasoning.delta",
            Self::SessionToolCalled { .. } => "session.tool.called",
            Self::SessionToolProgress { .. } => "session.tool.progress",
            Self::SessionToolSuccess { .. } => "session.tool.success",
            Self::SessionToolFailed { .. } => "session.tool.failed",
            Self::SessionRetryScheduled { .. } => "session.retry.scheduled",
            Self::SessionUsageUpdated { .. } => "session.usage.updated",
            Self::PermissionAsked { .. } => "permission.asked",
            Self::SessionIdle { .. } => "session.idle",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Deserialize)]
struct RawEnvelope {
    #[serde(rename = "type", default)]
    event_type: Option<String>,
    #[serde(default)]
    data: Value,
}

fn session_id_of(data: &Value) -> Option<String> {
    string_field(data, "sessionID")
        .or_else(|| string_field(data, "sessionId"))
        .or_else(|| string_field(data, "session_id"))
}

fn string_field(data: &Value, key: &str) -> Option<String> {
    data.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn tool_name_of(data: &Value) -> Option<String> {
    string_field(data, "tool")
        .or_else(|| string_field(data, "name"))
        .or_else(|| {
            data.get("native").and_then(|native| {
                string_field(native, "tool")
                    .or_else(|| string_field(native, "name"))
                    .or_else(|| string_field(native, "toolName"))
            })
        })
}
