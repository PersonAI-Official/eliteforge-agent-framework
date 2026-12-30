# Model Integration

The starter program exports Genai types through the official pack's `model` module. If you do not use the official pack, depend on `eliteforge-agent-official-plugin-model-genai` from the same Framework checkout and switch the import prefix below to that crate.

## One Endpoint, One Model

The function below accepts host configuration without reading or printing credentials:

```rust
use eliteforge_agent_capability_official_local_first::model::{AdapterKind, AuthData, GenaiPlugin};

fn chat_plugin(model: &str, endpoint: &str, auth: AuthData) -> GenaiPlugin {
    GenaiPlugin::new(model)
        .connection("primary")
        .adapter(AdapterKind::OpenAI)
        .endpoint(endpoint)
        .auth(auth)
}
```

Pass the returned plugin to the official pack's `.model(...)` or the builder's `.plugin(...)`. `AuthData::from_env("ELITEFORGE_SKILL_AGENT_FRAMEWORK_API_KEY")` from the starter program can be passed directly as `auth`. Do not install the official pack's default model alongside it.

| Service Protocol | `AdapterKind` | Notes |
| --- | --- | --- |
| OpenAI Chat Completions compatible | `OpenAI` | The service root URL usually ends with `/v1/` |
| OpenAI Responses | `OpenAIResp` | Do not assume similar names are interchangeable with Chat Completions |
| Native Gemini protocol | `Gemini` | Include the corresponding API version prefix |
| Ollama | `Ollama` | Local unauthenticated services may use `AuthData::None` |
| Cohere | `Cohere` | Verify which operations the model actually supports |

`GenaiPlugin::new(model)` uses explicit configuration; only `default()` reads the framework's default environment configuration. The template uses explicit configuration to avoid implicit model sources. When switching protocols, update the adapter, endpoint, authentication, and model capabilities together—not just the model name.

## Registering Multiple Models on One Connection

`connection` is the host-defined connection identity, and `model` is the model ID within that connection. All three parameters in the example function are supplied by host configuration:

```rust
use eliteforge_agent_framework::ModelDescriptor;
use eliteforge_agent_capability_official_local_first::model::{AdapterKind, AuthData, GenaiPlugin};

fn multi_model_plugin(endpoint: &str, planner: &str, writer: &str, auth: AuthData) -> GenaiPlugin {
    GenaiPlugin::new(planner)
        .chat_model(ModelDescriptor::new(writer))
        .connection("primary")
        .adapter(AdapterKind::OpenAI)
        .endpoint(endpoint)
        .auth(auth)
}
```

Model IDs must not repeat; if `planner` and `writer` are the same, register it once. Pin an Agent to one of them:

```rust
use eliteforge_agent_framework::{AgentSelection, ModelRef};
let selection = AgentSelection {
    model: Some(ModelRef::new("primary", writer)),
    ..Default::default()
};
```

`writer` is a real model ID registered above. The connection ID is `primary`, while the plugin ID is `model.genai.primary`; never put the plugin ID in `ModelRef`.

For multiple endpoints, create separate plugins with distinct `.connection(...)` values. When you need a stage strategy, register it on the builder:

```rust
use eliteforge_agent_framework::*;
use std::sync::Arc;
let builder = builder.plugin(ModelStrategyPlugin(Arc::new(FixedModelStrategy(
    ModelRef::new("primary", writer),
))));
let selection = AgentSelection {
    model_strategy: Some("model.strategy".into()),
    ..Default::default()
};
```

For stage mapping, use `StageModelStrategy { stages, fallback }`, whose values are `Arc<dyn ModelSelectionStrategy>`. Stage names must match the stage identifiers the executor actually passes to the model; the strategy itself does not create a "plan/execute" workflow. When both an explicit `model` and a strategy are present, define their precedence clearly instead of adding more plugins to guess the selection outcome.

## Custom Model Adapter

When you already have a model SDK, implement Core's `ChatModel`, keeping streamed output consistent with the final result. The complete offline demo below is solely for illustrating the contract and is not a production model:

```rust
use async_trait::async_trait;
use eliteforge_agent_framework::*;

struct DemoModel;
#[async_trait]
impl ChatModel for DemoModel {
    async fn generate(
        &self, _: &str, _: ChatRequest, stream: &dyn ChatStream,
    ) -> Result<ChatResponse, ModelError> {
        let answer = "This is a fixed response from the local adapter.";
        stream.text_delta(answer).await;
        Ok(ChatResponse::text(answer))
    }
}
```

Replace the official pack's model with `.model(ChatModelPlugin::new(DemoModel))`. A production adapter converts `ChatRequest` into SDK input and forwards text deltas, tool calls, usage, and finish reasons; never drop thinking continuation data, tool-result pairing, or multimodal blocks. Return an explicit error for unsupported inputs.

## Embeddings and Other Model Operations

Chain `.embedding_model(embedding_model_id)` onto an existing Genai plugin; that ID must be an embedding model supported by the service. Chat and Embedding can share authentication, but they are separate operation bindings.

After registering and building the Agent:

```rust
use eliteforge_agent_framework::{EmbeddingRequest, ModelRef};
let mut request = EmbeddingRequest::texts(["Order refund window", "Shipping methods"]);
request.choice.model = Some(ModelRef::new("primary", embedding_model_id));
let response = agent.embed(request).await?;
// Hand the vectors in response together with their model/space metadata to the host indexing layer.
```

This invokes the embedding operation directly without asking a Chat model to emit a tool call. Retrieval must reuse the `EmbeddingSpace` used to build the index and call `agent.embed_query(&space, request)`; never let automatic routing swap vector spaces. Changes to the model, version, dimensionality, or preprocessing require a new index or an explicit migration.

| Operation | Agent Entry Point | Required Implementation |
| --- | --- | --- |
| Text / multimodal embeddings | `embed` / `embed_query` | `EmbeddingModel` |
| Document reranking | `rerank` | `RerankModel` |
| Image generation | `generate_image` | `ImageGenerationModel` |
| Video generation tasks | `generate_video` | `VideoGenerationModel` |
| Speech recognition / synthesis | Corresponding speech ops | `SpeechRecognitionModel` / `SpeechSynthesisModel` |
| Realtime sessions | Corresponding realtime ops | `RealtimeModel` |

Having a contract in Core does not mean Genai implements every operation. Register implementations through the matching provider plugin or the PersonAI pack; do not force every model operation through a Chat HTTP request.

When you only need titles or summaries without an Agent session, use the host's `ModelClient`: `chat` for a fixed model, `text_generation(request, &limits, stage)` for automatic text selection, and the matching `*_observed` calls when usage reporting is needed. None of these automatically create user sessions or persist conversations.

## Error Handling

For HTTP 404, verify the base path and protocol first; for 401/403, verify the active account and authorization. Never bypass authentication errors by unconditionally switching models. `ModelRecoveryPlugin(ModelRecoveryPolicy { candidates, allow_explicit_model_replacement: false })` configures candidate fallback for eligible model-unavailable errors; by default it does not replace an explicitly selected model, nor does it retry recklessly after output has already been emitted or when budget is exhausted.

Do not treat tokenizer estimates as billing usage. Context budgets must respect the model window, and cost accounting should prefer the actual `usage` returned by the provider.
