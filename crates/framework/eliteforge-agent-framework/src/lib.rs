//! Host-neutral Agent runtime and plugin orchestration.
pub use eliteforge_agent_core::*;
mod auxiliary_routing;
mod capability_execution;
pub use capability_execution::ModelClient;
mod agent;
mod assembly;
pub use agent::*;
pub mod models;
pub use models::*;
pub use eliteforge_agent_run_support::TranscriptProjection;
mod model_recovery;
mod model_runtime;
pub use model_recovery::*;
pub use model_runtime::*;


mod capability_state;

pub use eliteforge_agent_capability_runtime::*;

mod model_call_budget;

mod model_observation;
pub use model_observation::{ModelExecutionReport, ObservedModelResult};
mod model_invocation;
pub use eliteforge_agent_continuation::*;

mod framework;
pub use framework::*;

