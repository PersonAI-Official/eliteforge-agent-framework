//! Official assembly for one externally managed Agent execution engine.
use std::sync::Arc;

pub use eliteforge_agent_official_plugin_agent_external::*;

/// Stable selection IDs shared by the standalone and preset drivers.
pub const EXTERNAL_LOOP_ID: &str = "framework.loop";
pub const EXTERNAL_AGENT_ID: &str = "framework.external-agent";

pub fn external_agent_pack(
    adapter: impl eliteforge_agent_core::ExternalAgent + 'static,
) -> eliteforge_agent_core::CapabilityPackBuilder<()> {
    external_agent_pack_with_loop(adapter, EXTERNAL_LOOP_ID)
}

pub fn external_agent_pack_from_arc(
    adapter: Arc<dyn eliteforge_agent_core::ExternalAgent>,
) -> eliteforge_agent_core::CapabilityPackBuilder<()> {
    pack_with_loop(adapter, EXTERNAL_LOOP_ID)
}

/// Assemble the external driver with a host-selected loop identity.
pub fn external_agent_pack_with_loop(
    adapter: impl eliteforge_agent_core::ExternalAgent + 'static,
    loop_id: impl Into<String>,
) -> eliteforge_agent_core::CapabilityPackBuilder<()> {
    pack_with_loop(Arc::new(adapter), loop_id)
}

fn pack_with_loop(
    adapter: Arc<dyn eliteforge_agent_core::ExternalAgent>,
    loop_id: impl Into<String>,
) -> eliteforge_agent_core::CapabilityPackBuilder<()> {
    eliteforge_agent_core::CapabilityPackBuilder::new(EXTERNAL_AGENT_ID, ())
        .plugin(eliteforge_agent_core::ExternalAgentPlugin::from_arc(
            adapter,
        ))
        .plugin(eliteforge_agent_core::AgentLoopPlugin::named(
            loop_id,
            eliteforge_agent_official_plugin_agent_external::ExternalAgentLoop,
        ))
}
