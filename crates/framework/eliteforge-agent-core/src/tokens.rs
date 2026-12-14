//! ChatModel-aware estimates used consistently for projection and final admission.
use crate::*;

/// Host/provider supplied token accounting. Implementations may use a tokenizer
/// and model-specific media costs. Include protocol framing and opaque model
/// continuation; unknown or unbounded content should return usize::MAX.
#[async_trait::async_trait]
pub trait TokenEstimator: Send + Sync {
    async fn message(&self, model: &ModelRef, message: &Message) -> Result<usize, ModelError>;
    async fn tools(
        &self,
        _model: &ModelRef,
        tools: &[ToolDescriptor],
    ) -> Result<usize, ModelError> {
        Ok(tools.iter().fold(0usize, |sum, tool| {
            // model_input_schema is executor metadata already folded into the
            // projected input_schema; counting it would charge the model twice.
            let mut projected = tool.clone();
            projected.model_input_schema = None;
            sum.saturating_add(
                serde_json::to_vec(&projected).map_or(usize::MAX, |v| v.len().saturating_add(16)),
            )
        }))
    }
    async fn options(
        &self,
        _model: &ModelRef,
        options: &GenerationOptions,
    ) -> Result<usize, ModelError> {
        Ok(options
            .output_schema
            .as_ref()
            .map_or(0, |s| serde_json::to_vec(s).map_or(usize::MAX, |v| v.len())))
    }
    async fn request(&self, model: &ModelRef, request: &ChatRequest) -> Result<usize, ModelError> {
        let mut tokens = 0usize;
        for message in &request.messages {
            tokens = tokens.saturating_add(self.message(model, message).await?);
        }
        Ok(tokens
            .saturating_add(self.tools(model, &request.tools).await?)
            .saturating_add(self.options(model, &request.options).await?))
    }
}

/// Conservative byte estimate, distinct from billed tokens.
pub struct ConservativeTokenEstimator;
#[async_trait::async_trait]
impl TokenEstimator for ConservativeTokenEstimator {
    async fn message(&self, _: &ModelRef, message: &Message) -> Result<usize, ModelError> {
        Ok(estimate_message_tokens(message))
    }
}

/// Deliberately conservative byte-based estimate; adapters can use a tokenizer
/// on each model connection. Each message also reserves protocol framing overhead.
pub fn estimate_message_tokens(message: &Message) -> usize {
    message
        .content
        .estimated_tokens()
        .saturating_add(
            annotation_model_context(&message.annotations)
                .as_ref()
                .map_or(0, |value| value.to_string().len()),
        )
        .saturating_add(message.structured.as_ref().map_or(0, |data| {
            serde_json::to_vec(data).map_or(usize::MAX, |bytes| bytes.len())
        }))
        .saturating_add(message.tool_result.as_ref().map_or(0, |data| {
            serde_json::to_vec(data).map_or(usize::MAX, |v| v.len())
        }))
        .saturating_add(message.model_context.as_ref().map_or(0, |data| {
            serde_json::to_vec(data).map_or(0, |bytes| bytes.len())
        }))
        .saturating_add(
            message
                .tool_calls
                .iter()
                .map(|call| {
                    call.id
                        .len()
                        .saturating_add(call.call_name.len())
                        .saturating_add(call.arguments.to_string().len())
                        .saturating_add(16)
                })
                .fold(0usize, usize::saturating_add),
        )
        .saturating_add(16)
}

fn estimate_weighted_text_tokens(text: &str, ascii_weight: u128) -> usize {
    let mut weight = 0u128;
    for ch in text.chars() {
        let char_weight = if ch.is_ascii() {
            ascii_weight
        } else if matches!(
            ch,
            '\u{3000}'..='\u{303F}'
                | '\u{3040}'..='\u{30FF}'
                | '\u{3400}'..='\u{4DBF}'
                | '\u{4E00}'..='\u{9FFF}'
                | '\u{AC00}'..='\u{D7AF}'
                | '\u{F900}'..='\u{FAFF}'
                | '\u{FE30}'..='\u{FE4F}'
                | '\u{FF00}'..='\u{FFEF}'
        ) {
            150
        } else if ch >= '\u{1F000}' || matches!(ch, '\u{2600}'..='\u{27BF}') {
            200
        } else {
            100
        };
        weight = weight.saturating_add(char_weight);
    }
    usize::try_from(weight.div_ceil(100)).unwrap_or(usize::MAX)
}

/// Local Unicode-aware approximation for text; never used as billed usage.
/// Uses integer-weighted character heuristics (x100):
/// ASCII = 0.35, CJK/fullwidth = 1.5, Emoji = 2.0, other Unicode = 1.0.
/// This is intentionally independent of UTF-8 byte width and needs no model call.
pub fn estimate_unicode_text_tokens(text: &str) -> usize {
    estimate_weighted_text_tokens(text, 35)
}

/// Local Unicode-aware approximation for dense JSON text; never used as billed usage.
/// Uses ASCII weight 0.40 (`chars / 2.5`) for structural keys/symbols, with
/// CJK/fullwidth = 1.5, Emoji = 2.0, and other Unicode = 1.0.
pub fn estimate_json_text_tokens(text: &str) -> usize {
    estimate_weighted_text_tokens(text, 40)
}

fn unicode_json_tokens<T: serde::Serialize>(value: &T) -> usize {
    serde_json::to_string(value).map_or(usize::MAX, |text| estimate_json_text_tokens(&text))
}

/// Text-aware admission accounting with explicit media estimates and opaque
/// resource bounds preserved. Unknown media remains unbounded.
pub struct UnicodeTokenEstimator;
#[async_trait::async_trait]
impl TokenEstimator for UnicodeTokenEstimator {
    async fn message(&self, _: &ModelRef, message: &Message) -> Result<usize, ModelError> {
        let mut tokens = 4usize;
        for block in &message.content.0 {
            tokens = tokens.saturating_add(match block {
                ContentBlock::Text { text } => estimate_unicode_text_tokens(text),
                ContentBlock::Json { value } => unicode_json_tokens(value),
                ContentBlock::Media { media } => media.estimated_tokens.unwrap_or(usize::MAX),
                // Resource handles can contain opaque serialized provider data.
                ContentBlock::Resource { resource } => {
                    serde_json::to_vec(resource).map_or(usize::MAX, |bytes| bytes.len())
                }
            });
        }
        tokens = tokens
            .saturating_add(
                annotation_model_context(&message.annotations)
                    .as_ref()
                    .map_or(0, unicode_json_tokens),
            )
            .saturating_add(message.structured.as_ref().map_or(0, unicode_json_tokens))
            .saturating_add(message.tool_result.as_ref().map_or(0, unicode_json_tokens))
            .saturating_add(
                message
                    .model_context
                    .as_ref()
                    .map_or(0, unicode_json_tokens),
            );
        for call in &message.tool_calls {
            tokens = tokens
                .saturating_add(8)
                .saturating_add(estimate_unicode_text_tokens(&call.id))
                .saturating_add(estimate_unicode_text_tokens(&call.call_name))
                .saturating_add(unicode_json_tokens(&call.arguments));
        }
        Ok(tokens)
    }
    async fn tools(&self, _: &ModelRef, tools: &[ToolDescriptor]) -> Result<usize, ModelError> {
        Ok(tools.iter().fold(0usize, |tokens, tool| {
            // model_input_schema is executor metadata already folded into the
            // projected input_schema; counting it would charge the model twice.
            let mut projected = tool.clone();
            projected.model_input_schema = None;
            tokens.saturating_add(
                serde_json::to_string(&projected).map_or(usize::MAX, |text| {
                    estimate_json_text_tokens(&text).saturating_add(16)
                }),
            )
        }))
    }
    async fn options(
        &self,
        _: &ModelRef,
        options: &GenerationOptions,
    ) -> Result<usize, ModelError> {
        Ok(options
            .output_schema
            .as_ref()
            .map_or(0, unicode_json_tokens))
    }
}
