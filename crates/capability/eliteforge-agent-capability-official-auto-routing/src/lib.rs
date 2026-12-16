//! Capability-pack wrapper composing provider-neutral automatic routing plugins.
use eliteforge_agent_core::*;
pub use eliteforge_agent_official_plugin_auto_routing::*;
use std::sync::Arc;

/// Explicit installation: installs the standard automatic routing plugin(s)
/// into the Framework container.
pub struct AutoRoutingCapabilityPack(pub AutoRouters);
impl CapabilityPack for AutoRoutingCapabilityPack {
    fn id(&self) -> &str {
        "auto-routing"
    }
    fn configuration(&self) -> &CapabilityConfig {
        &()
    }
    fn plugins(&self) -> Vec<Arc<dyn Plugin>> {
        vec![Arc::new(AutoRoutingPlugin::new(self.0.clone()))]
    }
}
