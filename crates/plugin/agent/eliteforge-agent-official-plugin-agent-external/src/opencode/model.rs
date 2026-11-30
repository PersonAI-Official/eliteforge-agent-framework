//! Parses `provider/model#variant` references for OpenCode v2 APIs.
use serde::{Deserialize, Serialize};

use crate::TransportError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ModelRef {
    #[serde(rename = "providerID")]
    pub provider_id: String,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

/// Splits `provider/model#variant` where `provider` is the prefix before the first `/`
/// so provider-prefixed IDs such as `openrouter/qwen/qwen4-max#high` keep the rest intact.
pub(crate) fn parse_model_ref(
    raw: Option<&str>,
    reasoning_effort: Option<&str>,
) -> Result<Option<ModelRef>, TransportError> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let (model_part, inline_variant) = match raw.split_once('#') {
        Some((model, variant)) => (
            model.trim(),
            Some(variant.trim()).filter(|v| !v.is_empty()),
        ),
        None => (raw, None),
    };
    let Some((provider_id, model_id)) = model_part.split_once('/') else {
        return Err(TransportError::NotStarted(format!(
            "opencode model `{raw}` must use provider/model format"
        )));
    };
    let provider_id = provider_id.trim();
    let model_id = model_id.trim();
    if provider_id.is_empty() || model_id.is_empty() {
        return Err(TransportError::NotStarted(format!(
            "opencode model `{raw}` must use provider/model format"
        )));
    }
    let variant = inline_variant
        .or_else(|| {
            reasoning_effort
                .map(str::trim)
                .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("none"))
        })
        .map(str::to_owned);
    Ok(Some(ModelRef {
        provider_id: provider_id.to_owned(),
        id: model_id.to_owned(),
        variant,
    }))
}
