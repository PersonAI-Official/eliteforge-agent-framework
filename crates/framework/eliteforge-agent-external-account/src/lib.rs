//! Portable external account and OAuth2 contracts.
//!
//! Capability packages declare the external accounts they need in their
//! manifest. The Framework enforces that declaration at the Host API boundary
//! and forwards allowed requests to the host-installed [`ExternalAccountBroker`],
//! which owns connection state and credentials. OAuth2 protocol steps are a
//! separate [`OAuth2Engine`] extension point so that a broker implementation can
//! delegate them to a sidecar or an in-process engine.
mod broker;
pub use broker::*;
mod engine;
pub use engine::*;
mod discovery;
pub use discovery::*;
mod error;
pub use error::*;
mod types;
pub use types::*;

/// Stable extension contract identity for the OAuth2 protocol engine.
pub const OAUTH2_ENGINE_EXTENSION: &str = "framework.oauth2-engine";
