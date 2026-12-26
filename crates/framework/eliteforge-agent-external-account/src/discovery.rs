//! MCP OAuth 2.1 discovery contracts.
//!
//! These types and the [`OAuth2DiscoveryEngine`] extension point cover the
//! protocol surface a host needs to authorize against an arbitrary remote MCP
//! server: RFC 9728 protected resource metadata, RFC 8414 / OpenID Connect
//! authorization server metadata, `WWW-Authenticate` challenge parsing and
//! client registration (Client ID Metadata Document, RFC 7591 dynamic client
//! registration, or a preconfigured client).
//!
//! The actual HTTP exchange lives in the default Framework OAuth2 engine
//! (`eliteforge-agent-official-plugin-oauth2`); this crate only defines the
//! wire contracts and the convenience flow that combines the three discovery
//! steps.

use async_trait::async_trait;
use eliteforge_agent_core::extension_point;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::{ExternalAccountError, OAuth2ProviderSpec, SecretValue};

/// RFC 9728 protected resource metadata for one resource server.
///
/// Unknown members are preserved in [`Self::extra`] so a future metadata field
/// never makes a previously working provider unparseable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ProtectedResourceMetadata {
    /// Canonical resource identifier the metadata describes.
    pub resource: String,
    /// Authorization server issuers this resource trusts.
    #[serde(default)]
    pub authorization_servers: Vec<String>,
    #[serde(default)]
    pub scopes_supported: Vec<String>,
    #[serde(default)]
    pub bearer_methods_supported: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_documentation: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// RFC 8414 authorization server metadata, also covering the OpenID Connect
/// Discovery 1.0 document.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct AuthorizationServerMetadata {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revocation_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_endpoint: Option<String>,
    #[serde(default)]
    pub client_id_metadata_document_supported: bool,
    #[serde(default)]
    pub code_challenge_methods_supported: Vec<String>,
    #[serde(default)]
    pub scopes_supported: Vec<String>,
    #[serde(default)]
    pub response_types_supported: Vec<String>,
    #[serde(default)]
    pub grant_types_supported: Vec<String>,
    #[serde(default)]
    pub token_endpoint_auth_methods_supported: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub userinfo_endpoint: Option<String>,
    /// Unrecognized metadata members, kept for forward compatibility.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// A parsed `WWW-Authenticate` challenge, usually carrying `Bearer` parameters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WwwAuthenticateChallenge {
    /// Authentication scheme as written in the header, normally `Bearer`.
    pub scheme: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub realm: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_description: Option<String>,
    /// Raw, space-delimited `scope` parameter value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_metadata: Option<String>,
}

impl WwwAuthenticateChallenge {
    /// Parses the first `Bearer` challenge in a header, falling back to the
    /// first challenge of any scheme.
    pub fn parse(header: &str) -> Option<Self> {
        let all = Self::parse_all(header);
        all.iter()
            .find(|challenge| challenge.scheme.eq_ignore_ascii_case("bearer"))
            .cloned()
            .or_else(|| all.into_iter().next())
    }

    /// Parses the first `Bearer` challenge only.
    pub fn parse_bearer(header: &str) -> Option<Self> {
        Self::parse_all(header)
            .into_iter()
            .find(|challenge| challenge.scheme.eq_ignore_ascii_case("bearer"))
    }

    /// Parses every challenge in one (possibly comma-separated) header value.
    pub fn parse_all(header: &str) -> Vec<Self> {
        parse_challenges(header)
            .into_iter()
            .map(|(scheme, parameters)| {
                let mut challenge = Self {
                    scheme,
                    ..Self::default()
                };
                for (key, value) in parameters {
                    match key.as_str() {
                        "realm" => challenge.realm = Some(value),
                        "error" => challenge.error = Some(value),
                        "error_description" => challenge.error_description = Some(value),
                        "scope" => challenge.scope = Some(value),
                        "resource_metadata" => challenge.resource_metadata = Some(value),
                        _ => {}
                    }
                }
                challenge
            })
            .collect()
    }

    /// The space-delimited `scope` parameter as individual scopes.
    pub fn scopes(&self) -> Vec<String> {
        self.scope
            .as_deref()
            .map(|scope| {
                scope
                    .split_whitespace()
                    .filter(|scope| !scope.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// True for the RFC 6750 `error="insufficient_scope"` challenge that asks
    /// the host for incremental authorization.
    pub fn is_insufficient_scope(&self) -> bool {
        self.error
            .as_deref()
            .is_some_and(|error| error.eq_ignore_ascii_case("insufficient_scope"))
    }
}

/// Input for the combined protected-resource → authorization-server → client
/// registration flow used when an MCP server requires OAuth 2.1.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuth2McpDiscoveryRequest {
    /// The MCP server resource URL, also used as the RFC 8707 resource indicator.
    pub resource_url: String,
    #[serde(default)]
    pub redirect_uris: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    /// Requested scopes; empty falls back to the resource metadata's
    /// `scopes_supported`.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Client ID Metadata Document URL to use when the authorization server
    /// advertises `client_id_metadata_document_supported`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id_metadata_document: Option<String>,
    /// Last-resort public client when neither CIMD nor DCR can be used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preconfigured_client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preconfigured_client_secret: Option<SecretValue>,
    /// RFC 7591 `token_endpoint_auth_method`; defaults to `none` (public PKCE client).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_endpoint_auth_method: Option<String>,
}

/// Input for choosing or registering an OAuth2 client for one authorization server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuth2ClientRegistrationRequest {
    pub authorization_server: AuthorizationServerMetadata,
    #[serde(default)]
    pub redirect_uris: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id_metadata_document: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preconfigured_client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preconfigured_client_secret: Option<SecretValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_endpoint_auth_method: Option<String>,
}

/// Which of the three client strategies produced an [`OAuth2ClientRegistration`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OAuth2ClientRegistrationMethod {
    /// Draft `client_id_metadata_document` (the client id is a metadata URL).
    ClientIdMetadataDocument,
    /// RFC 7591 dynamic client registration.
    DynamicClientRegistration,
    /// Host-provided preconfigured client.
    Preconfigured,
}

/// A client identity usable with [`crate::OAuth2Engine::begin_authorize`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuth2ClientRegistration {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<SecretValue>,
    pub method: OAuth2ClientRegistrationMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_access_token: Option<SecretValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_client_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret_expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id_issued_at: Option<u64>,
}

/// Footer of the three-step discovery flow: everything needed to start the
/// authorization-code + PKCE redirect and to exchange the returned code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuth2McpDiscovery {
    pub protected_resource: ProtectedResourceMetadata,
    pub authorization_server: AuthorizationServerMetadata,
    pub client: OAuth2ClientRegistration,
}

impl OAuth2McpDiscovery {
    /// Builds the provider specification the OAuth2 engine consumes. The
    /// caller chooses the provider and account identities (for example
    /// `mcp:<server_code>`) and the default scopes.
    pub fn provider_spec(
        &self,
        provider_id: impl Into<String>,
        account_kind: impl Into<String>,
        display_name: impl Into<String>,
        default_scopes: Vec<String>,
    ) -> OAuth2ProviderSpec {
        OAuth2ProviderSpec {
            id: provider_id.into(),
            account_kind: account_kind.into(),
            display_name: display_name.into(),
            authorization_url: self.authorization_server.authorization_endpoint.clone(),
            token_url: self.authorization_server.token_endpoint.clone(),
            revocation_url: self.authorization_server.revocation_endpoint.clone(),
            userinfo_url: self.authorization_server.userinfo_endpoint.clone(),
            client_id: self.client.client_id.clone(),
            client_secret: self.client.client_secret.clone(),
            client_secret_required: false,
            use_pkce: true,
            default_scopes,
            extra_auth_params: BTreeMap::new(),
            scopes: Vec::new(),
        }
    }
}

/// MCP OAuth 2.1 discovery and dynamic client registration.
///
/// Implementations perform the remote HTTP exchange and apply endpoint
/// security policy (HTTPS, no cross-host redirects, no private-network or
/// metadata addresses, query-free diagnostics).
#[extension_point(select)]
#[async_trait]
pub trait OAuth2DiscoveryEngine: Send + Sync {
    /// RFC 9728: resolve the protected resource metadata for a resource URL,
    /// first through the `WWW-Authenticate` `resource_metadata` pointer and
    /// then through the well-known location.
    async fn discover_protected_resource(
        &self,
        resource_url: &str,
    ) -> Result<ProtectedResourceMetadata, ExternalAccountError>;

    /// RFC 8414 / OpenID Connect Discovery 1.0 for an authorization server issuer.
    async fn discover_authorization_server(
        &self,
        issuer: &str,
    ) -> Result<AuthorizationServerMetadata, ExternalAccountError>;

    /// Selects a client identity: CIMD when supported, otherwise DCR, otherwise
    /// the request's preconfigured client.
    async fn register_dynamic_client(
        &self,
        request: &OAuth2ClientRegistrationRequest,
    ) -> Result<OAuth2ClientRegistration, ExternalAccountError>;

    /// Combined flow: protected resource metadata → authorization server
    /// metadata → client registration.
    async fn discover_mcp_oauth(
        &self,
        request: &OAuth2McpDiscoveryRequest,
    ) -> Result<OAuth2McpDiscovery, ExternalAccountError> {
        discover_mcp_oauth_with(self, request).await
    }
}

/// Shared implementation of the combined MCP OAuth discovery flow, used by both
/// the discovery trait and [`crate::OAuth2Engine`]'s default method.
pub async fn discover_mcp_oauth_with<D>(
    discovery: &D,
    request: &OAuth2McpDiscoveryRequest,
) -> Result<OAuth2McpDiscovery, ExternalAccountError>
where
    D: OAuth2DiscoveryEngine + ?Sized,
{
    if request.resource_url.trim().is_empty() {
        return Err(ExternalAccountError::Invalid(
            "MCP OAuth discovery requires a resource URL".into(),
        ));
    }
    let protected_resource = discovery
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
    let authorization_server = discovery.discover_authorization_server(&issuer).await?;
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
    let client = discovery
        .register_dynamic_client(&registration_request)
        .await?;
    Ok(OAuth2McpDiscovery {
        protected_resource,
        authorization_server: registration_request.authorization_server,
        client,
    })
}

/// Parses `WWW-Authenticate` into `(scheme, parameters)` pairs.
///
/// This is intentionally self-contained: the header is only a small subset of
/// HTTP authentication grammar and no additional HTTP dependency belongs in
/// this contract crate. Quoted parameter values may contain commas and
/// backslash escapes; multiple challenges in one header are separated.
fn parse_challenges(header: &str) -> Vec<(String, Vec<(String, String)>)> {
    let bytes = header.as_bytes();
    let length = bytes.len();
    let mut challenges = Vec::new();
    let mut index = 0usize;
    while index < length {
        while index < length && is_whitespace(bytes[index]) {
            index += 1;
        }
        if index >= length {
            break;
        }
        if bytes[index] == b',' {
            index += 1;
            continue;
        }
        let scheme_start = index;
        while index < length && !is_whitespace(bytes[index]) && bytes[index] != b',' {
            index += 1;
        }
        let scheme = header[scheme_start..index].to_owned();
        let mut parameters: Vec<(String, String)> = Vec::new();
        loop {
            while index < length && is_whitespace(bytes[index]) {
                index += 1;
            }
            if index >= length {
                break;
            }
            if bytes[index] == b',' {
                let comma = index;
                index += 1;
                while index < length && (is_whitespace(bytes[index]) || bytes[index] == b',') {
                    index += 1;
                }
                if index >= length {
                    index = comma;
                    break;
                }
                // A comma continues the current challenge only when the next
                // token is another `key=value` parameter rather than a new
                // authentication scheme.
                let mut probe = index;
                while probe < length
                    && !is_whitespace(bytes[probe])
                    && bytes[probe] != b'='
                    && bytes[probe] != b','
                {
                    probe += 1;
                }
                let mut after_key = probe;
                while after_key < length && is_whitespace(bytes[after_key]) {
                    after_key += 1;
                }
                if probe > index && after_key < length && bytes[after_key] == b'=' {
                    // `index` already points at the next parameter name.
                    continue;
                }
                index = comma;
                break;
            }
            let key_start = index;
            while index < length
                && !is_whitespace(bytes[index])
                && bytes[index] != b'='
                && bytes[index] != b','
            {
                index += 1;
            }
            let key = header[key_start..index].to_ascii_lowercase();
            while index < length && is_whitespace(bytes[index]) {
                index += 1;
            }
            if index >= length || bytes[index] != b'=' {
                // A token68 or malformed parameter: skip to the next comma.
                while index < length && bytes[index] != b',' {
                    index += 1;
                }
                continue;
            }
            index += 1;
            while index < length && is_whitespace(bytes[index]) {
                index += 1;
            }
            let value = if index < length && bytes[index] == b'"' {
                index += 1;
                let mut value = String::new();
                let mut segment = index;
                while index < length {
                    match bytes[index] {
                        b'\\' => {
                            value.push_str(&header[segment..index]);
                            index += 1;
                            if index < length {
                                let character = header[index..].chars().next().unwrap_or('\\');
                                value.push(character);
                                index += character.len_utf8();
                            }
                            segment = index;
                        }
                        b'"' => {
                            value.push_str(&header[segment..index]);
                            index += 1;
                            // Consumed the closing quote: nothing remains to
                            // flush if this value ends at the header's end.
                            segment = index;
                            break;
                        }
                        _ => index += 1,
                    }
                }
                if index >= length {
                    value.push_str(&header[segment..index]);
                }
                value
            } else {
                let value_start = index;
                while index < length && !is_whitespace(bytes[index]) && bytes[index] != b',' {
                    index += 1;
                }
                header[value_start..index].to_owned()
            };
            if !key.is_empty() {
                parameters.push((key, value));
            }
        }
        challenges.push((scheme, parameters));
        if index < length && bytes[index] == b',' {
            index += 1;
        }
    }
    challenges
}

fn is_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}
