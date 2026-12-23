use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser::SerializeMap};

/// Failure of an OAuth2 protocol step or an external account lookup. The
/// serialized form is a flat camelCase-tagged object so it survives the
/// RPC boundary: `{"kind":"notConnected","accountKind":"github"}`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExternalAccountError {
    #[error("OAuth2 engine is not installed")]
    EngineNotInstalled,
    #[error("no {account_kind} account is connected")]
    NotConnected { account_kind: String },
    #[error("the {account_kind} account lacks scopes: {}", missing_scopes.join(", "))]
    InsufficientScopes {
        account_kind: String,
        missing_scopes: Vec<String>,
    },
    #[error("account {account_code} must be reauthorized: {reason}")]
    ReauthorizationRequired {
        account_code: String,
        reason: String,
    },
    #[error("access to the external account is forbidden")]
    Forbidden,
    #[error("external provider error: {0}")]
    Provider(String),
    #[error("external provider rate limit exceeded")]
    RateLimited,
    #[error("invalid external account request: {0}")]
    Invalid(String),
}

const KINDS: [&str; 8] = [
    "engineNotInstalled",
    "notConnected",
    "insufficientScopes",
    "reauthorizationRequired",
    "forbidden",
    "provider",
    "rateLimited",
    "invalid",
];

impl ExternalAccountError {
    /// Stable camelCase tag used by the serialized form.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::EngineNotInstalled => "engineNotInstalled",
            Self::NotConnected { .. } => "notConnected",
            Self::InsufficientScopes { .. } => "insufficientScopes",
            Self::ReauthorizationRequired { .. } => "reauthorizationRequired",
            Self::Forbidden => "forbidden",
            Self::Provider(_) => "provider",
            Self::RateLimited => "rateLimited",
            Self::Invalid(_) => "invalid",
        }
    }
}

impl Serialize for ExternalAccountError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("kind", self.kind())?;
        match self {
            Self::NotConnected { account_kind } => {
                map.serialize_entry("accountKind", account_kind)?;
            }
            Self::InsufficientScopes {
                account_kind,
                missing_scopes,
            } => {
                map.serialize_entry("accountKind", account_kind)?;
                map.serialize_entry("missingScopes", missing_scopes)?;
            }
            Self::ReauthorizationRequired {
                account_code,
                reason,
            } => {
                map.serialize_entry("accountCode", account_code)?;
                map.serialize_entry("reason", reason)?;
            }
            Self::Provider(message) | Self::Invalid(message) => {
                map.serialize_entry("message", message)?;
            }
            Self::EngineNotInstalled | Self::Forbidden | Self::RateLimited => {}
        }
        map.end()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireError {
    kind: String,
    #[serde(default)]
    account_kind: Option<String>,
    #[serde(default)]
    missing_scopes: Option<Vec<String>>,
    #[serde(default)]
    account_code: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

impl<'de> Deserialize<'de> for ExternalAccountError {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = WireError::deserialize(deserializer)?;
        Ok(match wire.kind.as_str() {
            "engineNotInstalled" => Self::EngineNotInstalled,
            "forbidden" => Self::Forbidden,
            "rateLimited" => Self::RateLimited,
            "notConnected" => Self::NotConnected {
                account_kind: wire.account_kind.unwrap_or_default(),
            },
            "insufficientScopes" => Self::InsufficientScopes {
                account_kind: wire.account_kind.unwrap_or_default(),
                missing_scopes: wire.missing_scopes.unwrap_or_default(),
            },
            "reauthorizationRequired" => Self::ReauthorizationRequired {
                account_code: wire.account_code.unwrap_or_default(),
                reason: wire.reason.unwrap_or_default(),
            },
            "provider" => Self::Provider(wire.message.unwrap_or_default()),
            "invalid" => Self::Invalid(wire.message.unwrap_or_default()),
            other => return Err(de::Error::unknown_variant(other, &KINDS)),
        })
    }
}
