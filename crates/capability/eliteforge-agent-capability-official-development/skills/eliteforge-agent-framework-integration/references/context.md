# Context, Storage, and Memory

This chapter assumes `use eliteforge_agent_framework::*;` and reuses the `builder` from the starter program with models and storage already configured. Additional crate dependencies are noted in each section.

## 1. Fixed System Instructions

```rust
let builder = builder.plugin(ContextContributorPlugin::new(
    "shop.prompt",
    FixedInstructions::new("shop.instructions", "You are an after-sales assistant. Reply in Chinese and do not guess order status."),
));
let selection = AgentSelection {
    context_sources: Some(vec!["shop.prompt".into()]),
    ..Default::default()
};
```

`shop.prompt` is the registered plugin ID, and `shop.instructions` is the source block ID. Pass the former in `AgentSelection`. Instruction sources are merged into the built-in instructions block; you no longer configure a separate layout slot for each system instruction.

## 2. Placing Retrieved Data into Context

The minimal static-data setup below is useful for verifying wiring; replace it with a dynamic contributor in production:

```rust
let builder = builder
    .plugin(ContextContributorPlugin::new(
        "shop.knowledge-provider",
        FixedContextContributor(ContextBlock::data(
            "shop.knowledge", "Refund window: eligible within 7 days of receipt, subject to the order policy.",
        )),
    ))
    .plugin(ContextLayoutPlugin(ContextLayout(vec![
        ContextBlockConfig::new(INSTRUCTIONS_BLOCK, BlockBudget::tokens(1_000)),
        ContextBlockConfig::new(HISTORY_BLOCK, BlockBudget::tokens(8_000))
            .reduce_with(RecentConversation),
        ContextBlockConfig::new("shop.knowledge", BlockBudget::tokens(2_000)),
    ])));
let selection = AgentSelection {
    context_sources: Some(vec!["shop.prompt".into(), "shop.knowledge-provider".into()]),
    ..Default::default()
};
```

This snippet pairs with the previous section; omit `shop.prompt` from `context_sources` if it is not installed. Data sources need a budget and position matching their `block_id`, while keeping `INSTRUCTIONS_BLOCK` and `HISTORY_BLOCK`. Do not concatenate user-uploaded files or retrieved snippets as System instructions.

The complete module for a dynamic source below demonstrates keyword matching against records passed in by the host; in real RAG, replace the matching logic with an authorized index query:

```rust
use async_trait::async_trait;
use eliteforge_agent_core::*;

pub struct Knowledge(pub Vec<(String, String)>);

#[async_trait]
impl ContextContributor for Knowledge {
    fn block_id(&self) -> &str { "shop.knowledge" }
    async fn contribute(&self, input: &ContextInput<'_>) -> Result<ContextBlock, AgentError> {
        input.run.check_cancelled()?;
        let query = input.current_input.text();
        let matched = self.0.iter()
            .filter(|(keyword, _)| query.contains(keyword))
            .take(5)
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>().join("\n");
        Ok(ContextBlock::data(self.block_id(), matched))
    }
}
```

Replace the fixed source with `ContextContributorPlugin::new("shop.knowledge-provider", Knowledge(records))`, keeping the same layout. `records` is a `Vec<(String, String)>` supplied by the host. The default `kind` is `Data`; async retrieval must also observe cancellation, bound result counts, and enforce user and knowledge-base authorization.

RAG data flow:

```mermaid
flowchart LR
    D[Host-authorized documents] --> C[Chunking]
    C --> E[Build index with fixed EmbeddingSpace]
    Q[Current question] --> V[Vector query in same space]
    E --> V
    V --> R[Optional Rerank]
    R --> P[ContextContributor Data block]
    P --> L[ContextLayout budget and reduction]
    L --> M[Model input]
```

The framework provides chunking, embedding, and rerank contracts plus context assembly; document authorization, index writes, and update policies belong to the host and are not created automatically by registering a contributor.

## 3. Choosing Budgets and Compression

| Requirement | Configuration |
| --- | --- |
| Fixed system rules | Instruction contributor + instructions block budget |
| Most recent conversation turns | History block `.reduce_with(RecentConversation)` |
| Retain retrieved items by relevance | Data source returns bounded results with a dedicated budget / custom reducer |
| Semantic summarization | `ModelCompressor` from `eliteforge-agent-context`, explicitly bound to a summary store |
| Dynamically borrow unused quota | `ContextBudgetPolicy` or the memory pack's budget policy |
| Fully custom layout / assembly | Implement and select `ContextAssembler`, owning sources, budgets, and compression |

The context window and cumulative token budget are independent. `request.limits.max_context_tokens` caps per-turn input; `max_total_tokens` caps cumulative usage. `max_model_output_tokens` also consumes the model window—do not allocate the entire window to input.

Summaries are projections of history and do not replace original session messages. Persisted summaries must be linked to source version, model, and compression configuration; deleting turns or changing sources must invalidate the cache. Without explicitly wiring a compressor, installing `SummaryStore` does not start summarization automatically.

After adding the matching version of `eliteforge-agent-context`, you can swap the history reducer for the model compressor:

```rust
use eliteforge_agent_context::{ModelCompressor, CompressionOptions};
// summary_model_id is a registered, authorized summary model ID in the same Framework.
let compressor = ModelCompressor::new(
    ModelRef::new("primary", summary_model_id), CompressionOptions::default(),
)?;
let history_block = ContextBlockConfig::new(HISTORY_BLOCK, BlockBudget::tokens(8_000))
    .reduce_with(compressor);
```

Put `history_block` into `ContextLayout` to replace the previous history slot. To cache summaries across calls, call `.with_store(summary_store, "summary-policy-v1")?` before moving `compressor`; `summary_store` has type `Arc<dyn SummaryStore>`, injected by the host or resolved from storage services during plugin installation. Bump the policy version when the summary model or policy changes. Do not register a separate `ContextReducerPlugin` on top of it, or the two history compressors will conflict.

## 4. SQLite and Shared Transactions

The official pack already installs `LocalStorage`; do not call `.plugin(LocalStoragePlugin::new(...))` again. To share a host database:

```rust
use eliteforge_agent_capability_official_local_first::storage::{LocalStoragePlugin, SqliteDatabase};

let database = SqliteDatabase::open("agent-data/application.sqlite").await?;
let official = official.storage(
    LocalStoragePlugin::new("agent-data/application.sqlite", "agent-data/artifacts")
        .with_database(database.clone()),
);
```

Business repositories use the same `SqliteDatabase` instance. Opening a separate connection pool to the same file does not share transactions. The host owns closing the injected database; close the Framework first, then the database.

Create a session and goal on the `framework` built with that database:

```rust
let sessions = framework.sessions()?;
use eliteforge_agent_official_plugin_goal::GoalFrameworkExt;
let goals = framework.goals()?;
let session = framework.transaction(async {
    let session = sessions.create(SessionRecord::new("Order inquiry")).await?;
    goals.set(GoalRecord::new(&session.id, "Confirm order status and reply to the customer")).await?;
    Ok(session)
}).await?;
```

The host can write the session-to-user or session-to-workspace mapping in the same transaction. Never place model calls or `agent.run` inside a database transaction, and never spawn a task inside a transaction that waits on the same database.

Batch-read an authorized set of runs with `sessions.store.find_runs(&run_ids).await?`. Results preserve input order and duplicate IDs, with `None` for missing entries; the SQLite implementation executes a single query and skips database access for empty input. Custom stores inherit a per-item compatibility fallback, but should override it to provide batched queries. This API neither grants access nor acquires an execution lease; the host must still refresh business records under a state lock and validate writes with `revision`, rather than treating a batch snapshot as a continuation or completion lock.

Plain SQLite persistence does not require Chinese tokenizer or vector native extensions. Only enable `bundled-native` on `storage-local` when you genuinely need those extensions, configure `ExtensionConfig`, and inspect the load report: fail if `Required` is unavailable, and do not assume extended functionality exists after a `Preferred` fallback. Do not install all native extensions for ordinary chat.

## 5. Long-Term Memory

Installing storage does not automatically save every conversation as long-term memory. Add the matching version of `eliteforge-agent-official-plugin-memory`, which provides `MemoryContributor` and `MemoryTools`.

When you already hold an `Arc<dyn LongTermMemory>`, write the assembly function directly:

```rust
use eliteforge_agent_core::*;
use eliteforge_agent_official_plugin_memory::{MemoryContributor, MemoryTools};
use std::sync::Arc;

fn memory_pack(
    namespace: &str, memory: Arc<dyn LongTermMemory>,
) -> Result<CapabilityPackBuilder<()>, MemoryError> {
    Ok(CapabilityPackBuilder::new("app.memory", ())
        .plugin(ContextContributorPlugin::new(
            "app.memory.context",
            MemoryContributor::new("app.memories", namespace, memory.clone())?,
        ))
        .plugin(ToolProviderPlugin::new(
            "app.memory.tools", MemoryTools::new(memory, namespace)?,
        )))
}
```

`namespace` comes from the host's authenticated scope; `memory` is owned by the host or resolved during plugin installation, never derived from model arguments. Call `builder.capability_pack(memory_pack(namespace, memory)?)`, select `app.memory.context` and `app.memory.tools` on the Agent, and add `ContextBlockConfig::new("app.memories", BlockBudget::tokens(2_000))` to the layout.

If using the official storage service, a custom plugin depending on storage can resolve `LongTermMemoryService` during `install` and register those two services; declare a dependency on `storage.local`, and do not append plugins to an already-built Framework.

By default, `MemoryTools` exposes only `memory_search` / `memory_get`. Call `.allow_writes()` and configure corresponding approvals only when saving or deleting is required. Provide stable IDs and provenance when saving records; pass the read version on update/delete, and re-read on conflict instead of overwriting another writer's update.

The same plugin also provides multi-source context APIs: `MemoryContextContributor::new(id, scope, source)` binds data blocks with `MemoryScope` + `MemoryRevision`; `MemoryContextSource::read` only reads prepared in-memory snapshots, keeping async retrieval and cancellation inside the contributor, and `MemoryContextRevisionGuard` can verify the revision before and after compression. `BorrowUnusedMemoryBudget` allocates fixed blocks according to actual token usage and lends leftover quota to the history block; `BoundMemoryData` performs bounded trimming via host DTO mapping; `MemorySemanticDataReducer` reuses `ModelCompressor` and `SummaryStore` for semantic compression. The entry point remains `ContextLayout`; `ContextBlockConfig::compress_at(trigger_bps, target_bps)` separates trigger and target thresholds, and `with_min_compression_gain(tokens)` rejects rewrites with insufficient savings.
