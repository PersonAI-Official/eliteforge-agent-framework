//! Official genai plugin facade over the reusable protocol adapter support crate.
use async_trait::async_trait;
use eliteforge_agent_core::*;
use std::sync::Arc;
pub use eliteforge_agent_model_protocols::{
    AdapterKind, AuthData, ChatOptions, Endpoint, GenaiChatAdapter, GenaiEmbeddingAdapter,
    GenaiHttpClient, GenaiTokenUsage, GenaiChatOutput, ModelHttpClientOptions,
};
mod plugin;
pub use plugin::{GenaiPlugin, OpenAiChatProtocol};
