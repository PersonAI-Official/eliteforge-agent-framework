use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Source evolution between requests. Each request is still assembled afresh;
/// this declaration does not mutate conversation storage or change assembly policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContextBlockUpdateMode {
    /// Instruction content stays fixed within one run.
    Fixed,
    /// New entries extend the source; budget reduction may still shorten it.
    Append,
    /// A new snapshot supersedes this block's previous snapshot.
    Replace,
    /// The contributor has not declared how its source evolves.
    #[default]
    Unspecified,
}

/// Display metadata for a context contributor in host layout controls.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextBlockMetadata {
    pub display_name: String,
    pub description: String,
    /// Stable host localization keys for built-in Framework metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name_key: Option<crate::I18nKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_key: Option<crate::I18nKey>,
    pub update_mode: ContextBlockUpdateMode,
    /// Provider-owned reduction semantics. Hosts must not infer these from block IDs.
    pub compression: ContextCompressionMetadata,
    /// Contributor-owned translations, keyed by BCP 47 locale (for example zh-CN).
    pub locales: BTreeMap<String, ContextBlockText>,
    /// Relative default ordering for newly discovered blocks. Existing user order wins.
    pub default_order: i32,
}

/// Localized explanation of a context block's contents, independent of its budget.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextBlockText {
    pub display_name: String,
    pub description: String,
}

impl ContextBlockMetadata {
    pub fn with_compression(mut self, compression: ContextCompressionMetadata) -> Self {
        self.compression = compression;
        self
    }

    pub fn with_update_mode(mut self, update_mode: ContextBlockUpdateMode) -> Self {
        self.update_mode = update_mode;
        self
    }

    pub fn new(display_name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            display_name: display_name.into(),
            description: description.into(),
            display_name_key: None,
            description_key: None,
            ..Self::default()
        }
    }

    /// Declare display text by stable localization key. The key is also used as
    /// the fallback value until the host resolves it.
    pub fn keyed(
        display_name_key: impl Into<crate::I18nKey>,
        description_key: impl Into<crate::I18nKey>,
    ) -> Self {
        let display_name_key = display_name_key.into();
        let description_key = description_key.into();
        Self {
            display_name: display_name_key.to_string(),
            description: description_key.to_string(),
            display_name_key: Some(display_name_key),
            description_key: Some(description_key),
            ..Self::default()
        }
    }

    pub fn with_display_name_key(mut self, key: impl Into<crate::I18nKey>) -> Self {
        let key = key.into();
        self.display_name = key.to_string();
        self.display_name_key = Some(key);
        self
    }

    pub fn with_description_key(mut self, key: impl Into<crate::I18nKey>) -> Self {
        let key = key.into();
        self.description = key.to_string();
        self.description_key = Some(key);
        self
    }

    pub fn with_locale(
        mut self,
        locale: impl Into<String>,
        display_name: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        self.locales.insert(
            locale.into(),
            ContextBlockText {
                display_name: display_name.into(),
                description: description.into(),
            },
        );
        self
    }

    /// Resolve one host-selected locale: exact match, language match, then base text.
    /// Missing translated fields fall back independently to the contributor's base text.
    pub fn resolve(&self, locale: &str) -> ContextBlockText {
        resolve_text(&self.display_name, &self.description, &self.locales, locale)
    }
}

/// Extensible, localized strategy description owned by the source or reducer.
/// An empty ID means undeclared; custom IDs require no host-side enum or mapping.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextCompressionMetadata {
    pub id: String,
    pub display_name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name_key: Option<crate::I18nKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_key: Option<crate::I18nKey>,
    #[serde(default)]
    pub locales: BTreeMap<String, ContextBlockText>,
}

impl ContextCompressionMetadata {
    pub fn new(
        id: impl Into<String>,
        display_name: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            display_name: display_name.into(),
            description: description.into(),
            display_name_key: None,
            description_key: None,
            locales: BTreeMap::new(),
        }
    }

    pub fn keyed(
        id: impl Into<String>,
        display_name_key: impl Into<crate::I18nKey>,
        description_key: impl Into<crate::I18nKey>,
    ) -> Self {
        let display_name_key = display_name_key.into();
        let description_key = description_key.into();
        Self {
            id: id.into(),
            display_name: display_name_key.to_string(),
            description: description_key.to_string(),
            display_name_key: Some(display_name_key),
            description_key: Some(description_key),
            locales: BTreeMap::new(),
        }
    }

    pub fn with_locale(
        mut self,
        locale: impl Into<String>,
        display_name: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        self.locales.insert(
            locale.into(),
            ContextBlockText {
                display_name: display_name.into(),
                description: description.into(),
            },
        );
        self
    }

    pub fn resolve(&self, locale: &str) -> ContextBlockText {
        resolve_text(&self.display_name, &self.description, &self.locales, locale)
    }

    pub fn keep() -> Self {
        Self::keyed(
            "keep",
            "framework.context.compression.keep.name",
            "framework.context.compression.keep.description",
        )
    }

    pub fn bound() -> Self {
        Self::keyed(
            "bound",
            "framework.context.compression.bound.name",
            "framework.context.compression.bound.description",
        )
    }

    pub fn semantic() -> Self {
        Self::keyed(
            "semantic",
            "framework.context.compression.semantic.name",
            "framework.context.compression.semantic.description",
        )
    }

    pub fn history() -> Self {
        Self::keyed(
            "checkpoint",
            "framework.context.compression.history.name",
            "framework.context.compression.history.description",
        )
    }

    pub fn coordinated_summary() -> Self {
        Self::keyed(
            "coordinated-summary",
            "framework.context.compression.coordinated_summary.name",
            "framework.context.compression.coordinated_summary.description",
        )
    }
}

fn resolve_text(
    display_name: &str,
    description: &str,
    locales: &BTreeMap<String, ContextBlockText>,
    locale: &str,
) -> ContextBlockText {
    let locale = locale.trim();
    let language = locale.split('-').next().unwrap_or(locale);
    let text = locales
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(locale))
        .or_else(|| {
            locales
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(language))
        })
        .or_else(|| {
            locales.iter().find(|(key, _)| {
                key.split('-')
                    .next()
                    .is_some_and(|part| part.eq_ignore_ascii_case(language))
            })
        })
        .map(|(_, text)| text);
    ContextBlockText {
        display_name: text
            .map(|text| text.display_name.as_str())
            .filter(|text| !text.trim().is_empty())
            .unwrap_or(display_name)
            .to_owned(),
        description: text
            .map(|text| text.description.as_str())
            .filter(|text| !text.trim().is_empty())
            .unwrap_or(description)
            .to_owned(),
    }
}
