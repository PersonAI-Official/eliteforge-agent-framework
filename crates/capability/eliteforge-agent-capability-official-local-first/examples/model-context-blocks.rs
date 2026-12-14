//! Explicit block quotas and prompt order. Running this example calls the configured API.
use eliteforge_agent_capability_official_local_first::model::{
    AdapterKind, AuthData, GenaiChatAdapter,
};
use eliteforge_agent_framework::*;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::sync::Arc;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut artifacts = std::fs::DirBuilder::new();
    artifacts.recursive(true);
    #[cfg(unix)]
    artifacts.mode(0o700);
    artifacts.create("agent-artifacts")?;
    let provider = Arc::new(GenaiChatAdapter::new(
        "default",
        AdapterKind::OpenAI,
        std::env::var("MODEL_ENDPOINT")?,
        AuthData::from_env("MODEL_API_KEY"),
    )?);
    let layout = ContextLayout(vec![
        ContextBlockConfig::new(INSTRUCTIONS_BLOCK, BlockBudget::tokens(1000)),
        ContextBlockConfig::new("task", BlockBudget::tokens(2000)),
        ContextBlockConfig::new(HISTORY_BLOCK, BlockBudget::tokens(9000))
            .reduce_with(RecentConversation),
    ]);
    let framework = FrameworkBuilder::new()
        .plugin(eliteforge_agent_official_plugin_react::ReactPlugin)
        .plugin(
            eliteforge_agent_capability_official_local_first::storage::LocalStoragePlugin::new(
                "agent.sqlite",
                "agent-artifacts",
            ),
        )
        .plugin(
            eliteforge_agent_capability_official_local_first::model::GenaiPlugin::from_adapter(
                provider,
                vec![ModelDescriptor::new(std::env::var("MODEL")?)],
            ),
        )
        .plugin(ContextContributorPlugin::new(
            "prompt",
            FixedInstructions::new("fixed.instructions", "用简短的中文回答。"),
        ))
        .plugin(ContextContributorPlugin::new(
            "task-data",
            FixedContextContributor(ContextBlock::data(
                "task",
                "当前任务：设计一个 Rust 视频剪辑 Agent。",
            )),
        ))
        .plugin(ContextLayoutPlugin(layout))
        .build()
        .await?;
    let agent = framework
        .agent(AgentSelection {
            context_sources: Some(vec!["prompt".into(), "task-data".into()]),
            ..AgentSelection::default()
        })
        .build()
        .await?;
    let mut request = RunRequest::new("blocks-1", "先列出三个实现步骤");
    request.limits.max_context_tokens = 12_000;
    let result = agent.run(request).await;
    let shutdown = framework.close().await;
    println!("{}", result?.output);
    if !shutdown.is_success() {
        return Err(format!("shutdown failed: {shutdown:?}").into());
    }
    Ok(())
}
