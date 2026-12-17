//! OpenCode v2 server-protocol transport (`opencode serve`).
mod client;
mod events;
mod model;
mod server;
mod sse;
mod turn;

use std::{path::Path, time::Duration};

use crate::{ExternalAgentResult, ExternalAgentSink, ExternalCliRequest, TransportError};

/// Configuration options for invoking OpenCode via `opencode serve`.
#[derive(Debug, Clone)]
pub struct OpenCodeOptions {
    pub agent: Option<String>,
    pub auto_approve: bool,
    pub startup_timeout: Duration,
    pub idle_timeout: Duration,
    pub extra_env: Vec<(String, String)>,
}

impl Default for OpenCodeOptions {
    fn default() -> Self {
        Self {
            agent: None,
            auto_approve: true,
            startup_timeout: Duration::from_secs(20),
            idle_timeout: Duration::from_secs(600),
            extra_env: Vec::new(),
        }
    }
}

pub(crate) async fn invoke(
    command: &str,
    directory: Option<&str>,
    options: &OpenCodeOptions,
    reasoning_effort: Option<&str>,
    non_interactive: bool,
    request: ExternalCliRequest,
    sink: ExternalAgentSink,
) -> Result<ExternalAgentResult, TransportError> {
    if request.prompt.trim().is_empty() {
        return Err(TransportError::PromptRequired);
    }
    let directory = directory
        .map(str::trim)
        .filter(|dir| !dir.is_empty())
        .ok_or_else(|| {
            TransportError::NotStarted("configured working directory is required".into())
        })?;
    let dir_path = Path::new(directory);
    if !dir_path.is_absolute() || !dir_path.is_dir() {
        return Err(TransportError::NotStarted(format!(
            "configured working directory `{directory}` is unavailable"
        )));
    }
    let model = model::parse_model_ref(request.model.as_deref(), reasoning_effort)?;
    turn::run_turn(
        command,
        directory,
        options,
        model,
        non_interactive,
        request,
        sink,
    )
    .await
}
