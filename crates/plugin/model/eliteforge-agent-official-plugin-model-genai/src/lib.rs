//! Official genai plugin facade over the reusable protocol adapter support crate.
use async_trait::async_trait;
use eliteforge_agent_core::*;
pub use eliteforge_agent_model_protocols::{
    AdapterKind, AuthData, ChatOptions, Endpoint, GenaiChatAdapter, GenaiChatOutput,
    GenaiEmbeddingAdapter, GenaiHttpClient, GenaiTokenUsage, ModelHttpClientOptions,
};
use std::sync::Arc;
mod plugin;
pub use plugin::{GenaiPlugin, OpenAiChatProtocol};
