# storage-local

`eliteforge-agent-official-plugin-storage-local` is the Framework's local-first
storage implementation. It uses one SQLite runtime for sessions, goals, runs,
active checkpoints, conversation messages, tool calls, interactions, context
keys, summaries, model catalog snapshots, and artifact metadata. Artifact bytes
live in a host-provided filesystem directory.

```rust
use eliteforge_agent_official_plugin_storage_local::LocalStoragePlugin;

// The host must create this directory and protect it before installation.
let storage = LocalStoragePlugin::new("agent.db", "agent-artifacts");
```

On Unix, the artifact directory must be private to its owner (mode 0700).
On Windows, the host is responsible for equivalent ACL protection. The plugin
never creates that directory. Artifact IDs are identifiers, not access tokens;
do not share a store across tenants that must be isolated.

## Schema rules

The schema follows the Framework storage rules, so a PostgreSQL capability
pack can reproduce it without business changes:

- logical foreign keys only: no `FOREIGN KEY`/`REFERENCES`, no triggers; every
  cascade is an explicit, transactional delete inside this adapter;
- no SQLite JSON functions, no `sqlite_master` lookups, no database clocks;
  timestamps are integer milliseconds supplied by Rust and every field that SQL
  filters, sorts or joins on is a scalar column;
- dynamic `IN (...)` lists are expanded in Rust as `?1, ?2, ...`;
- `ef_schema_meta(scope, version, updated_at_ms)` fences every schema scope
  (`framework.core`, `long_term_memory`, `telemetry`). Development databases
  must be recreated; historical schemas and API compatibility are not supported.

Core tables: `ef_sessions`, `ef_session_kv`, `ef_branches`, `ef_runs`,
`ef_run_checkpoints`, `ef_run_steps`, `ef_messages`, `ef_tool_calls`,
`ef_interactions`, `ef_context_summaries`, `ef_artifacts`,
`ef_session_artifacts`, `ef_goals`, `ef_goal_criteria`, `ef_goal_judgments`.
Long-term memory and the model catalog keep their plugin-owned tables.

## Runs, checkpoints and messages

`ef_runs` is the single identity of a run: the lifecycle store, the execution
store and history readers share one row (status, scope, branch, lease, result,
error). Its `status` column uses `RUNNING`, `WAITING`, `COMPLETED`, `CANCELLED`,
`FAILED`, `EXHAUSTED` and `RECOVERY_REQUIRED`, mapped to and from
`ExecutionStatus` and `ManagedRunStatus`; record statuses keep their serde
names. A partial unique index enforces one active run per session scope;
`ef_run_checkpoints` holds only the loop cursor of active runs and is deleted
in the transaction that moves a run to a terminal status, so an idle
installation keeps zero checkpoint rows.

`StateStore::create`/`commit` are the only framework write path for
`ef_messages`. Each `RunCommitDelta` is validated against the merged records of
the run (existing rows ∪ delta) with the public `HistoryRecords` rules before
any row changes: message identities are unique, tool calls reference a message
of the same run and step, finished records stay immutable, annotations
reference messages of the same session outside deleted turns, and a message
whose `context.tool_calls` is non-empty may enter the model context only once
every top-level tool call of its step carries a committed model result.

`ef_messages.model_context_json` is the provider-private `Message` (tool calls,
signatures, tool-result metadata); the public columns hold the `HistoryMessage`
projection. `content_json` keeps the complete ordered block list so reasoning
and text segments round-trip exactly.

## Conversations

`SqliteConversationStore` projects `ef_messages` + `ef_tool_calls`:
`snapshot()` decodes every in-context message of the branch in `seq` order and
after a carrier message emits one `Role::Tool` message per top-level tool call
of its step, then validates the projected transcript. Non-framework writers
(external agents, imports) append through `ConversationSession`, which inserts
rows under an exclusive, renewable `ef_branches` lease; `StateStore::commit`
never takes or checks that lease, so a branch owner cannot deadlock with its own
checkpoint commit.

## History

Public history reads only the requested `session_id`. `read_session` pages
turns by `ef_runs.ordinal`, excluding deleted turns, and assembles steps,
messages, tool calls, interactions, pending interactions of active runs and the
active runs themselves. `delete_turn` fences active writers, CAS-checks
`ef_sessions.history_version`, marks the turn's runs deleted, flips their
messages out of the model context, deletes the session's summaries and bumps
`history_version` and `context_revision` in one transaction; audit rows stay.
`import_history` bulk-writes terminal runs and records (messages enter the
model context) and creates the session when missing. Batch queries
(`get_sessions`, `read_contexts`, `find_active_goal_sessions`,
`latest_non_summary_runs`, `pending_interaction_counts`) let hosts assemble
projections without cross-store joins.

## Session deletion

Session deletion is available through the installed `SessionStoreService` and
typed Agent operations:

```rust,ignore
use eliteforge_agent_official_plugin_storage_local::{DeleteSession, DeleteSessions};

let deleted: bool = agent.execute(DeleteSession("chat-1".into())).await?;
let report = agent
    .execute(DeleteSessions(vec!["chat-2".into(), "chat-3".into()]))
    .await?;
// report.deleted counts removed sessions.
// report.failures contains each failed session_id and its StateError.
```

`SqliteStateStore` also implements the public `SessionStore` contract for
direct calls to `delete_session` / `delete_sessions`.

Deletion removes the session, its owned child sessions (recursively), goals
and judgements, runs, checkpoints, steps, messages, tool calls, interactions,
context keys, branches, summaries and artifact references. Exact IDs are used
throughout. Blank IDs fail; missing IDs return false. Live run, checkpoint and
branch leases return `StateError::Busy`. A deleted identity may be reused; there
is no tombstone table. Expired executions are marked `RECOVERY_REQUIRED` on
startup, their unfinished public records are interrupted, and the affected goal
is paused; external side effects are never replayed automatically.

Each deletion and its database cleanup are atomic. Batch deletion continues
past individual failures. When called inside an outer transaction, all batch
successes join that transaction and a database error makes it rollback-only.

Owned artifacts lose metadata when their final session reference disappears:
`ef_artifacts.pending_delete` is the durable cleanup queue. File removal runs
after the outermost commit and is best effort; a durable cleanup queue retries
failures on startup or subsequent deletion. Shared long-term memories, catalog
snapshots and independently owned artifacts retain their own lifecycle. Hosts
authorize deletion and stop their background work.

File payloads are fsynced and published atomically before the SQLite metadata
row is committed. A metadata failure rolls the file back. Deletes remove
metadata first, then unlink the file. An interrupted operation may leave a
file with no metadata; reopening the store sweeps unreferenced files older
than 24 hours, and `LocalArtifactStore::collect_orphans` can be called
explicitly.

Model catalog snapshots hold provider metadata only. Runtime adapters and
authorization data are reconstructed by the integration on restore; tokens,
passwords, and sessions do not belong in the snapshot.

This implementation targets a single machine with an embedded database and
filesystem. It does not provide distributed consistency or multi-node HA.

## Sharing the application's database

```rust,ignore
use eliteforge_agent_official_plugin_storage_local::{SqliteDatabase, LocalStoragePlugin};

let database = SqliteDatabase::open("application.db").await?;
let framework = Framework::builder()
    .plugin(LocalStoragePlugin::new("application.db", "artifacts")
        .with_database(database.clone()))
    .build().await?;
```

Inject the same `SqliteDatabase` handle into host repositories. Opening another
connection to the same file does not join the transaction. `Framework::transaction`
and `SqliteDatabase::transaction` use REQUIRED semantics: a nested call joins the
current Tokio task's transaction on the same connection, and only the outermost
call commits or rolls back. An inner error makes the transaction rollback-only,
even if the caller catches it. Cancellation rolls back before admitting unrelated
work. Newly spawned tasks do not inherit transaction context. Avoid waiting for
spawned database work while holding the transaction; run dependent writes in the
same task. Do not wrap an entire Agent execution or a remote call in a database
transaction.

The plugin closes a runtime it opens itself. With `with_database`, the application
owns runtime shutdown and can continue using its business tables after Framework
shutdown. Individual stores never close the injected connection.

## Sharing storage across replaceable Frameworks

`with_database` shares a connection, not the lifecycle of the individual stores.
Those stores still close with their installing plugin. A host that replaces its
Framework while keeping application services alive should own one
`LocalStorageRuntime` instead:

```rust,ignore
use eliteforge_agent_official_plugin_storage_local::{LocalStorageConfig, LocalStorageRuntime};

let mut config = LocalStorageConfig::new("application.db", "artifacts");
config.database = Some(database.clone());
let storage = LocalStorageRuntime::open(config).await?;
let first = Framework::builder().plugin(storage.plugin()).build().await?;
let replacement = Framework::builder().plugin(storage.plugin()).build().await?;
first.close().await; // Releases this borrow; all storage objects remain usable.
// Application repositories and replacement share the same service instances.
replacement.close().await;
storage.close().await; // Closes the stores once, after all borrowers release.
database.close().await?; // The injected connection is still owned by the host.
```

`plugin()` registers the complete original service and extension set under
`storage.local`, without creating stores or registering their shutdown callbacks
again. Failed or cancelled Framework installation releases only its borrow.
Application services may also retrieve typed services through `storage.services()`.
Do not reuse a borrowed service after its owning storage runtime has closed.

Close borrowing Frameworks before closing the owner. `close()` rejects new
borrowers, waits for existing containers to release their leases, and runs the
original plugin cleanup exactly once. Concurrent or cancelled close callers
observe the same independently owned shutdown task. Replacing a Framework never
creates another database, copies history, or reruns storage recovery.

## Telemetry storage

`TelemetryStoragePlugin::new(path, retention)` installs the Core
`TelemetryStoreService` independently of session storage. It owns the SQLite
runtime it opens and closes it during plugin shutdown. Direct users can instead
call `SqliteTelemetryStore::with_database(database, retention)` to share a runtime
whose lifecycle remains owned by the caller.

The store owns `ef_telemetry_traces`, `ef_telemetry_spans` and
`ef_telemetry_metric_points` plus their attribute index tables
(`ef_telemetry_trace_attrs`, `ef_telemetry_span_attrs`,
`ef_telemetry_metric_attrs`), which Rust maintains inside the transaction of
every record write. Traces contain generic attributes; tenant, workspace,
session and application status interpretation belong to the host. Record
queries (`query_trace_records`, `query_root_spans`, `distinct_span_attributes`,
`ancestor_spans`) filter on indexed scalar columns, walk `parent_span_id`
through a plain recursive CTE and page by rollup counters or duration.
`TelemetryRetention` requires trace and metric ages and an optional completed
trace count. A completed trace exceeding either age or count is removed with all
its rows in one transaction. Active traces are excluded. Metrics expire by age
only. Writes and startup apply retention; the Collector schedules idle cleanup.
On reopen, unfinished traces are marked abandoned and become eligible for retention.

New databases enable SQLite incremental auto-vacuum before creating tables.
Each retention pass reclaims at most 1,024 free pages; `clear` reclaims all free
pages and attempts a truncating WAL checkpoint. These operations preserve live
rowids in shared host tables. Active readers may delay WAL truncation.
Existing databases keep their auto-vacuum mode: enabling incremental reclamation
for an older file requires an explicitly scheduled SQLite format conversion.

Span retries upsert by trace/span identity; the complete span record is kept in
`data_json` and the scalar columns and attribute index are rewritten with it.
Metric retries deduplicate by point identity. Root spans update trace metadata;
later child spans do not replace its status or attributes.
