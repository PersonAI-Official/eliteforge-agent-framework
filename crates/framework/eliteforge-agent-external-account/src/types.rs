use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use zeroize::{Zeroize, ZeroizeOnDrop};

fn default_true() -> bool {
    true
}

/// Secret material that crosses the RPC boundary as a plain string, never
/// appears in diagnostic output, and is zeroized from memory when dropped.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(transparent)]
pub struct SecretValue(String);

impl SecretValue {
    pub const fn new(value: String) -> Self {
        Self(value)
    }

    /// Expose the secret for an outbound request; never log the result.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn into_exposed(mut self) -> String {
        std::mem::take(&mut self.0)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl From<String> for SecretValue {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SecretValue {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

/// One scope an OAuth2 provider can grant, used for display and declaration checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExternalScopeDescriptor {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Static OAuth2 provider metadata declared by a package manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OAuth2ProviderSpec {
    /// Stable provider identity interpreted by the engine, for example `github`.
    pub id: String,
    /// Account kind granted by this provider.
    pub account_kind: String,
    pub display_name: String,
    pub authorization_url: String,
    pub token_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revocation_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub userinfo_url: Option<String>,
    /// Supplied by the host at runtime (or by MCP OAuth 2.1 discovery).
    /// Capability pack manifests must not embed client credentials.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<SecretValue>,
    /// True when the provider requires a confidential client secret from the
    /// host (for example Google Workspace AI Agent Web OAuth clients).
    #[serde(default)]
    pub client_secret_required: bool,
    #[serde(default = "default_true")]
    pub use_pkce: bool,
    #[serde(default)]
    pub default_scopes: Vec<String>,
    #[serde(default)]
    pub extra_auth_params: BTreeMap<String, String>,
    #[serde(default)]
    pub scopes: Vec<ExternalScopeDescriptor>,
}

/// The external accounts a package may use. The Host API rejects `acquire`
/// requests whose account kind or scopes are not covered by this declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExternalAccountRequirement {
    pub account_kind: String,
    /// A required account kind must declare at least one scope; optional kinds may declare none.
    #[serde(default = "default_true")]
    pub required: bool,
    #[serde(default)]
    pub scopes: Vec<String>,
}

impl ExternalAccountRequirement {
    /// Declares a required account kind with the scopes the package may request.
    pub fn new(
        account_kind: impl Into<String>,
        scopes: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            account_kind: account_kind.into(),
            required: true,
            scopes: scopes.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuth2BeginRequest {
    pub provider: OAuth2ProviderSpec,
    pub redirect_uri: String,
    /// Requested scope IDs; empty means the provider's default scopes.
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// RFC 8707 resource indicator identifying the protected resource the
    /// issued token is meant for (for example an MCP server URL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuth2BeginResult {
    pub authorize_url: String,
    pub state: String,
    pub pkce_verifier: SecretValue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuth2ExchangeRequest {
    pub provider: OAuth2ProviderSpec,
    pub code: String,
    pub pkce_verifier: SecretValue,
    pub redirect_uri: String,
    /// RFC 8707 resource indicator, sent again on token exchange when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuth2RefreshRequest {
    pub provider: OAuth2ProviderSpec,
    pub refresh_token: SecretValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
    /// RFC 8707 resource indicator; narrows the refreshed token to one resource.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuth2RevokeRequest {
    pub provider: OAuth2ProviderSpec,
    pub token: SecretValue,
}

/// Tokens and identity produced by an authorization code exchange or refresh.
/// The broker stores it; it never crosses the Host API back to a package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalAccountGrant {
    pub access_token: SecretValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<SecretValue>,
    /// Lifetime in seconds, when the provider reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<u64>,
    #[serde(default)]
    pub granted_scopes: Vec<String>,
    /// Stable subject identity at the provider.
    pub subject: String,
    pub display_label: String,
    pub account_kind: String,
}

/// Public description of a connected account. Never contains credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalAccountSummary {
    pub account_code: String,
    pub account_kind: String,
    pub display_name: String,
    pub display_label: String,
    #[serde(default)]
    pub is_default: bool,
    /// Host-defined connection state, for example `connected` or `expired`.
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalCredentialRequest {
    pub account_kind: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    /// `None` selects the default account of the kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_code: Option<String>,
    #[serde(default)]
    pub force_refresh: bool,
    /// RFC 8707 resource indicator the host may forward to a token refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
}

/// Short-lived access token handed to a package. It deliberately has no
/// refresh token field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalCredentialLease {
    pub account_code: String,
    pub token_type: String,
    pub bearer_token: SecretValue,
    /// Unix epoch milliseconds; `0` when the token does not expire.
    pub expires_at: u64,
}
