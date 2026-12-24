//! Default in-process OAuth 2.0 / 2.1 engine.
//!
//! The plugin registers the Framework's default `framework.oauth2-engine`
//! implementation under the stable id `framework.oauth2.default`. It owns the
//! authorization-code + PKCE exchange, token refresh and revocation, and the
//! MCP OAuth 2.1 discovery / dynamic client registration flow
//! (RFC 9728, RFC 8414 / OIDC Discovery, CIMD and RFC 7591).
//!
//! The engine never stores tokens; the host's external account broker does.
//! Every error diagnostic produced here is stripped of URL query strings and
//! secret material.

mod engine;
pub use engine::*;

use async_trait::async_trait;
use eliteforge_agent_core::{Plugin, PluginContext, PluginError};
use eliteforge_agent_external_account::{OAuth2DiscoveryEngine, OAuth2Engine, OAuth2EngineService};
use std::sync::Arc;

/// Stable plugin / implementation identity of the Framework default engine.
///
/// Hosts use this id to rank the built-in engine below a capability-pack
/// provided engine and below an explicitly selected implementation.
pub const OAUTH2_DEFAULT_PLUGIN_ID: &str = "framework.oauth2.default";

/// Plugin wrapper that installs [`HttpOAuth2Engine`] as the default
/// `framework.oauth2-engine` implementation.
pub struct OAuth2DefaultPlugin {
    engine: Arc<HttpOAuth2Engine>,
}

impl OAuth2DefaultPlugin {
    /// Builds the default HTTPS-only engine.
    pub fn new() -> Self {
        Self::with_config(OAuth2EngineConfig::default())
    }

    /// Builds the engine with an explicit configuration (for example
    /// loopback HTTP for local development tests).
    pub fn with_config(config: OAuth2EngineConfig) -> Self {
        Self {
            engine: Arc::new(HttpOAuth2Engine::with_config(config)),
        }
    }

    /// The engine as the `framework.oauth2-engine` extension object.
    pub fn engine(&self) -> Arc<dyn OAuth2Engine> {
        self.engine.clone()
    }

    /// The same engine as the `OAuth2DiscoveryEngine` extension object.
    pub fn discovery_engine(&self) -> Arc<dyn OAuth2DiscoveryEngine> {
        self.engine.clone()
    }
}

impl Default for OAuth2DefaultPlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Plugin for OAuth2DefaultPlugin {
    fn id(&self) -> &str {
        OAUTH2_DEFAULT_PLUGIN_ID
    }

    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        let engine: Arc<dyn OAuth2Engine> = self.engine.clone();
        let discovery: Arc<dyn OAuth2DiscoveryEngine> = self.engine.clone();
        context.contribute(OAuth2EngineService(engine.clone()))?;
        context.contribute_extension(engine)?;
        context.contribute_extension(discovery)
    }
}
