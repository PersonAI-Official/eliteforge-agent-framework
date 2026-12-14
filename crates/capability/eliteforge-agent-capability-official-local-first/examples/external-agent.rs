//! Offline Local First execution with a host-provided external adapter.
use async_trait::async_trait;
use eliteforge_agent_capability_official_local_first::{
    LocalFirstCapabilityPack, external::EXTERNAL_AGENT_ID,
};
use eliteforge_agent_framework::*;

struct Echo;

#[async_trait]
impl ExternalAgent for Echo {
    async fn run(
        &self,
        request: ExternalAgentRequest,
        _: &dyn ExternalAgentEventSink,
    ) -> Result<ExternalAgentResult, AgentError> {
        Ok(ExternalAgentResult {
            content: request.input,
            structured: None,
            session: request.session,
            usage: Usage::default(),
        })
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let artifacts = tempfile::tempdir()?;
    let pack = LocalFirstCapabilityPack::new(root.path().join("state.sqlite"), artifacts.path())
        .external_agent(Echo);
    let framework = FrameworkBuilder::new()
        .capability_pack(pack)
        .build()
        .await?;
    // Leave agent_loop unset. The preset installs exactly one loop.
    let agent = framework
        .agent(AgentSelection {
            external_agent: Some(EXTERNAL_AGENT_ID.into()),
            ..Default::default()
        })
        .build()
        .await?;
    let result = agent
        .run(RunRequest::new("demo", "External execution"))
        .await;
    let shutdown = framework.close().await;
    println!("{}", result?.output);
    if !shutdown.is_success() {
        return Err(format!("shutdown failed: {shutdown:?}").into());
    }
    Ok(())
}
