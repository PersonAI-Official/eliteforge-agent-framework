use async_trait::async_trait;
use eliteforge_agent_core::{Plugin, PluginContext, PluginError, extension_point};
use std::sync::Arc;

use crate::{
    AuthorizationServerMetadata, ExternalAccountError, ExternalAccountGrant,
    OAUTH2_ENGINE_EXTENSION, OAuth2BeginRequest, OAuth2BeginResult, OAuth2ClientRegistration,
    OAuth2ClientRegistrationRequest, OAuth2ExchangeRequest, OAuth2McpDiscovery,
    OAuth2McpDiscoveryRequest, OAuth2RefreshRequest, OAuth2RevokeRequest,
    ProtectedResourceMetadata,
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

    /// RFC 9728 protected resource metadata discovery.
    ///
    /// The default reports that this engine does not implement MCP OAuth 2.1
    /// discovery; the Framework default engine overrides it. Hosts can call
    /// this directly on an `Arc<dyn OAuth2Engine>`.
    async fn discover_protected_resource(
        &self,
        _resource_url: &str,
    ) -> Result<ProtectedResourceMetadata, ExternalAccountError> {
        Err(ExternalAccountError::Invalid(
            "this OAuth2 engine does not support protected resource discovery".into(),
        ))
    }

    /// RFC 8414 / OpenID Connect Discovery 1.0 authorization server metadata.
    async fn discover_authorization_server(
        &self,
        _issuer: &str,
    ) -> Result<AuthorizationServerMetadata, ExternalAccountError> {
        Err(ExternalAccountError::Invalid(
            "this OAuth2 engine does not support authorization server discovery".into(),
        ))
    }

    /// Client selection: CIMD → Dynamic Client Registration → preconfigured id.
    async fn register_dynamic_client(
        &self,
        _request: &OAuth2ClientRegistrationRequest,
    ) -> Result<OAuth2ClientRegistration, ExternalAccountError> {
        Err(ExternalAccountError::Invalid(
            "this OAuth2 engine does not support dynamic client registration".into(),
        ))
    }

    /// Combined MCP OAuth 2.1 discovery flow: protected resource metadata →
    /// authorization server metadata → client registration.
    async fn discover_mcp_oauth(
        &self,
        request: &OAuth2McpDiscoveryRequest,
    ) -> Result<OAuth2McpDiscovery, ExternalAccountError> {
        if request.resource_url.trim().is_empty() {
            return Err(ExternalAccountError::Invalid(
                "MCP OAuth discovery requires a resource URL".into(),
            ));
        }
        let protected_resource = self
            .discover_protected_resource(&request.resource_url)
            .await?;
        let issuer = protected_resource
            .authorization_servers
            .first()
            .filter(|issuer| !issuer.trim().is_empty())
            .ok_or_else(|| {
                ExternalAccountError::Provider(
                    "protected resource metadata declares no authorization server".into(),
                )
            })?
            .clone();
        let authorization_server = self.discover_authorization_server(&issuer).await?;
        let scopes = if request.scopes.is_empty() {
            protected_resource.scopes_supported.clone()
        } else {
            request.scopes.clone()
        };
        let registration_request = OAuth2ClientRegistrationRequest {
            authorization_server,
            redirect_uris: request.redirect_uris.clone(),
            client_name: request.client_name.clone(),
            scopes,
            client_id_metadata_document: request.client_id_metadata_document.clone(),
            preconfigured_client_id: request.preconfigured_client_id.clone(),
            preconfigured_client_secret: request.preconfigured_client_secret.clone(),
            token_endpoint_auth_method: request.token_endpoint_auth_method.clone(),
        };
        let client = self.register_dynamic_client(&registration_request).await?;
        Ok(OAuth2McpDiscovery {
            protected_resource,
            authorization_server: registration_request.authorization_server,
            client,
        })
    }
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
