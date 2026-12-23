use async_trait::async_trait;
use eliteforge_agent_core::{Plugin, PluginContext, PluginError, extension_point};
use std::sync::Arc;

use crate::{
    ExternalAccountError, ExternalAccountGrant, OAUTH2_ENGINE_EXTENSION, OAuth2BeginRequest,
    OAuth2BeginResult, OAuth2ExchangeRequest, OAuth2RefreshRequest, OAuth2RevokeRequest,
};

/// Performs the OAuth2 protocol steps for one provider specification.
///
/// Implementations own HTTP exchange, PKCE verification and provider-specific
/// error mapping. Tokens they return are stored by the host's
/// [`crate::ExternalAccountBroker`]; packages never receive a refresh token.
#[extension_point(select, adapter = crate::OAuth2EnginePlugin)]
#[async_trait]
pub trait OAuth2Engine: Send + Sync {
    /// Builds the authorization URL, state and PKCE verifier for a redirect.
    async fn begin_authorize(
        &self,
        request: &OAuth2BeginRequest,
    ) -> Result<OAuth2BeginResult, ExternalAccountError>;
    /// Exchanges an authorization code for tokens and account identity.
    async fn exchange_code(
        &self,
        request: &OAuth2ExchangeRequest,
    ) -> Result<ExternalAccountGrant, ExternalAccountError>;
    /// Refreshes a stored token; `scopes` narrows the requested grant.
    async fn refresh_token(
        &self,
        request: &OAuth2RefreshRequest,
    ) -> Result<ExternalAccountGrant, ExternalAccountError>;
    /// Revokes the access or refresh token at the provider.
    async fn revoke_token(&self, request: &OAuth2RevokeRequest)
    -> Result<(), ExternalAccountError>;
}

/// Engine candidate contributed by a plugin. Several engines may be installed;
/// each registration adds one service contribution and one `dyn OAuth2Engine`
/// extension, and the broker decides which engine handles a provider.
pub struct OAuth2EngineService(pub Arc<dyn OAuth2Engine>);

pub struct OAuth2EnginePlugin {
    id: String,
    implementation: Arc<dyn OAuth2Engine>,
}

impl OAuth2EnginePlugin {
    pub fn new(implementation: impl OAuth2Engine + 'static) -> Self {
        Self::from_arc(Arc::new(implementation))
    }

    pub fn from_arc(implementation: Arc<dyn OAuth2Engine>) -> Self {
        Self {
            id: OAUTH2_ENGINE_EXTENSION.into(),
            implementation,
        }
    }

    pub fn named(id: impl Into<String>, implementation: impl OAuth2Engine + 'static) -> Self {
        Self {
            id: id.into(),
            implementation: Arc::new(implementation),
        }
    }

    pub fn named_arc(id: impl Into<String>, implementation: Arc<dyn OAuth2Engine>) -> Self {
        Self {
            id: id.into(),
            implementation,
        }
    }
}

#[async_trait]
impl Plugin for OAuth2EnginePlugin {
    fn id(&self) -> &str {
        &self.id
    }

    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        context.contribute(OAuth2EngineService(self.implementation.clone()))?;
        context.contribute_extension(self.implementation.clone())
    }
}
