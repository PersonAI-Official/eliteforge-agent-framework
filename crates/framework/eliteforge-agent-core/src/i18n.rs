use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt};

/// Stable, host-resolved localization identifier.
/// Framework crates carry keys and arguments but do not select a locale or
/// depend on a specific translation library.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct I18nKey(String);

impl I18nKey {
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for I18nKey {
    fn from(key: &str) -> Self {
        Self::new(key)
    }
}

impl From<String> for I18nKey {
    fn from(key: String) -> Self {
        Self::new(key)
    }
}

impl fmt::Display for I18nKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A translatable message reference. Hosts resolve `key` with their own locale
/// catalog and substitute the named string arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct I18nMessage {
    pub key: I18nKey,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub args: BTreeMap<String, String>,
}

impl I18nMessage {
    pub fn new(key: impl Into<I18nKey>) -> Self {
        Self {
            key: key.into(),
            args: BTreeMap::new(),
        }
    }

    pub fn with_arg(mut self, name: impl Into<String>, value: impl ToString) -> Self {
        self.args.insert(name.into(), value.to_string());
        self
    }
}

impl fmt::Display for I18nMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let args = self.args.iter().collect::<Vec<_>>();
        let wire = serde_json::json!({
            "key": self.key.as_str(),
            "args": args,
        });
        write!(f, "__i18n__{wire}")
    }
}
