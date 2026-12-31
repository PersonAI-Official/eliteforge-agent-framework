# Execution, Interaction, and Recovery

This chapter assumes an already-built `agent` and `framework`, using `eliteforge_agent_framework::*`. Snippets with `?` live inside an async function returning `Result`. The SSE example uses the official pack from the starter program; the JSON examples add `serde_json = "1"`.

## 1. Standard Requests and Limits

```rust
let mut request = RunRequest::new("chat-1", "Check order A100");
request.limits.max_steps = 12;
request.limits.max_tool_calls = 20;
request.limits.max_parallel_tools = 1;
request.limits.max_context_tokens = 16_000;
request.limits.max_total_tokens = 60_000;
request.limits.max_model_output_tokens = 2_000;
request.limits.model_timeout = std::time::Duration::from_secs(60);
request.limits.tool_timeout = std::time::Duration::from_secs(30);
request.limits.run_timeout = std::time::Duration::from_secs(300);
let result = agent.run(request).await?;
println!("{:?}: {}", result.status, result.output);
```

These values are application examples; adjust them to fit the actual model window and task. Use `RunLimits::UNLIMITED_COUNT` for unlimited counts and `RunLimits::UNLIMITED_TOKENS` for unlimited tokens. Do not treat `0` from a UI as unlimited—`max_tool_calls = 0` explicitly forbids tools.

A given Agent runs at most one request per Session at a time; the server should queue concurrent requests or explicitly return busy. Distinct `session_id` values isolate conversation history, not access permissions.

## 2. Streaming AG-UI to the Frontend

```rust
use eliteforge_agent_capability_official_local_first::agui::AgUiStream;

let (handle, mut stream) = agent.start_with_output::<AgUiStream>(
    RunRequest::new("chat-1", "Check order A100"),
)?;
let send = async {
    while let Some(frame) = stream.recv_sse().await? {
        // frame is already SSE-formatted; write it to the response body in your HTTP handler.
        print!("{frame}");
    }
    Ok::<(), eliteforge_agent_capability_official_local_first::agui::ag_ui::Error>(())
};
let (result, sent) = tokio::join!(agent.wait(handle), send);
sent?;
let result = result?;
```

Return `Content-Type: text/event-stream` from the HTTP layer and flush promptly. Consume the stream and wait for the result concurrently: never `wait` to completion before reading a bounded channel, and never read only the stream while dropping `RunHandle`.

Whether disconnecting the page cancels the task is a product decision. To keep running in the background, let a background task hold the handle and `wait`, while the page only holds an observer from `handle.observe()` or a host broadcast subscription; dropping an observer does not cancel the run, whereas dropping the owning handle or `wait` future does.

`AgUiOptions` (`AgUiPlugin::new(options)`) controls the presentation stream's `capacity` (default 256), `max_event_bytes` (default 1 MiB, range 1 KiB–16 MiB), `max_open_items` (default 1024), `include_reasoning` (default `true`), and `include_error_details` (default `false`, emitting only generic copy on failure). When a single event exceeds `max_event_bytes`, media is stripped first and display text is truncated (marked `[truncated for presentation]`); only if it still does not fit is the presentation stream terminated with `AGUI_EVENT_TOO_LARGE`. Queue overflow fails with `AGUI_STREAM_OVERFLOW`. These failures only close the presentation stream and do not cancel the run; the authoritative outcome remains `agent.wait` and persisted history, and truncated presentation text must not be treated as complete business data.

## 3. Raw Event Stream

When you do not need AG-UI, use framework events directly:

```rust
use tokio::sync::broadcast::error::RecvError;

let mut handle = agent.start(RunRequest::new("chat-1", "Hello"))?;
let mut events = agent.events(&mut handle)?;
let consume = async {
    loop {
        match events.recv().await {
            Ok(envelope) => if let AgentEvent::TextDelta(text) = envelope.event {
                print!("{text}");
            },
            Err(RecvError::Lagged(count)) => {
                eprintln!("Missed {count} realtime events; reconcile display with the final result");
            }
            Err(RecvError::Closed) => break,
        }
    }
};
let (result, ()) = tokio::join!(agent.wait(handle), consume);
let result = result?;
```

The first call to `events(&mut handle)` retrieves events buffered during startup; `subscribe(&handle)` receives only new events emitted after the call. Both are live channels and do not guarantee permanent replay. Use persisted history or a host-implemented replay mechanism for reconnects.

## 4. Steering and Cancellation

```rust
let handle = agent.start(RunRequest::new("chat-1", "Analyze the project"))?;
let control = agent.control(&handle)?;
agent.steer(&control, "Prioritize checking the orders module")?;
// On explicit user cancellation: agent.cancel(&control)?;
let result = agent.wait(handle).await?;
```

The server stores `control` in an in-memory map keyed by run/execution so other requests can handle user actions. Steering entry points (`agent.steer`, `agent.steer_content`, and host-attributed `RunControl::notify`) enqueue a `LiveInput` and wake the executing loop; success acknowledges in-memory admission only, not persistence or model processing. Closed, cancelled, and non-steerable runs reject steering. A new execution or resume requires a new `control`; cancellation does not undo business side effects that have already occurred.

### Fast Steering in the ReAct Loop

Unaddressed live steering takes effect inside the active step, not only between steps. Steering admission pushes the `LiveInput` into the run queue and sets an atomic pending flag plus a `Notify`; the built-in queue always preempts immediately. Pending host-owned live input (`LiveInputSource`) waits only while a native WebSocket attempt currently owns preemption for the run (`attempt_native_owner`); that wait is event-driven through lifecycle generation changes, not polling. When no attempt owns native preemption, pending host input soft-preempts immediately.

- **During a model stream:** pending steering drops the in-flight provider future while reasoning, text, or tool-call arguments are streaming. The produced prefix is committed with `HistoryStatus::Interrupted` and `in_model_context = false`, so it remains visible in history but never enters later model context. Each still-open message emits a custom output event (`framework.message.aborted`, `{"messageId":..., "reason":...}`), followed by `MessageAborted` and `StepFinished` output events as the attempt stream closes; `"steered"` is used for steering aborts (`SteerRejected`, `SteerYielded`, steered incomplete) and `"stream_dropped"` for ordinary WebSocket stream or protocol failures. A reasoning/text-only carrier without message items is closed through `legacy_message_abort`: its old message id is retired, the old reasoning is recorded and committed as `Interrupted` outside model context, and the successor opens a fresh id, so AG-UI/front-end closes the old thinking card at that steering point. Tool-call output events without an explicit parent attach to the current legacy id, so they follow the rotated successor id after a legacy abort. No `on_failure` callback runs and the attempt is not retried. Manual context compaction calls are never steerable and do not consume pending steering.
- **Before a tool batch:** serial and parallel dispatch check pending steering before claiming another call. Calls already `Started` are awaited to completion; calls still `Planned` or `Approved` are skipped with `ToolOutput.structured = {"kind":"toolSkipped","skipped":true,"reason":"steered"}` and a text telling the model to replan from the new instruction. Skipped calls perform no side effects, and the next model step receives their results and replans.
- **At a boundary:** steering drained before a model call or at the final-reply boundary is recorded without aborting a model response. Multiple concurrent steers are validated as one batch (a bad skill or annotation is rejected before any record changes), upserted into history, committed by one checkpoint save, and only then published as one `AgentEvent::Steered` per input in acceptance order.
- **Loop progress:** a soft-preempted model call does not advance the ReAct step counter, accumulated usage, or final output. It syncs requested skills from accepted steering inputs, drains and persists any remaining pending input, then runs the model step again with the new user message. If a native attempt is softly preempted, hits an attempt-stream failure (`stream_error`), or errors after accepting inputs, the attempt commits accepted inputs and aborted legacy/partial records once, emits `Steered` events after `StepFinished`, and returns `Steered` without retrying the stale request. Failed/interrupted step hiding applies only to messages owned by that step (`step_id == Some(step.id)`); accepted USER inputs have no step id and keep `in_model_context = true`, so later model context retains them. More than 8 consecutive soft preemptions without a completed response fail the run with a steering-loop error instead of spinning indefinitely. A custom `ChatExecutor` that does not implement `invoke_steerable` keeps the default non-preemptible `invoke` behavior.

### Native Responses WebSocket Steering (Optional)

With `eliteforge-agent-official-plugin-model-http` and an opted-in Responses model, a host-provided `NativeSteerChannel` can forward pending steering upstream through the Responses WebSocket `response.steer` protocol instead of dropping the provider call. Configuration, transport, and fallback details are in [Model Integration](models.md#responses-websocket-native-steering).

Core exposes the underlying contracts for custom loops, host channels, and model adapters:

| Contract | Purpose |
| --- | --- |
| `NativeSteerLifecycle` / `NativeSteerAttemptGuard` | Run-scoped lifecycle: `ws_disabled_for_run` permanently disables native steering; `begin_attempt` returns an RAII guard when enabled; `attempt_native_owner` is true only while enabled and at least one guard is alive; `yield_attempt_to_soft_preempt` clears current-attempt ownership and wakes waiters without setting `ws_disabled_for_run`; `fallback_to_soft_preempt` permanently disables the run and wakes waiters; `generation` / `notify_state_change` / `wait_for_change_since` provide `Notify`-backed waits without polling. |
| `NativeSteerChannel` / `NativeSteerChannelService` | Host bridge: required `native_steer_lifecycle`; `wait_for_pending`, `peek_inputs`, `confirm_accepted` (only after upstream `response.steer.accepted`); `has_confirmed_inputs` reports confirmed inputs for this attempt (recording wrapper overrides it); lifecycle helpers for disabled/owner/begin/yield/fallback/generation/wait; `native_steer_active` is a compatibility alias for `attempt_native_owner`. |
| `RunContext::has_pending_steering` / `wait_for_steering`, `SteeringState::{notify, has_pending}` | Lock-free pending check and wake-up for the built-in run queue. |
| `LiveInputSource::{has_pending, wait_for_pending}` | Optional push hints for host-owned live input; the defaults preserve polling semantics. `LiveInput` is serializable. |
| `ChatExecutor::invoke_steerable` / `ModelInvokeOutcome` | Steerable model step returning `Completed(ChatResponse)`, `Steered`, or `NativeSteered(ChatResponse, Vec<LiveInput>)`; the default `invoke_steerable` delegates to `invoke` and stays non-preemptible. |
| `ChatStream::{message_abort, legacy_message_abort}` | `message_abort(index, reason)` closes a message item with the real reason; `legacy_message_abort(reason)` closes and rotates the text/reasoning-only carrier. Both default to no-ops. |

Ownership and accepted inputs are managed per attempt. The Framework takes a `NativeSteerAttemptGuard` before the model call only for a steerable, non-compaction attempt whose selected `ModelDescriptor.metadata` advertises `MODEL_METADATA_SUPPORTS_RESPONSE_STEER` (`eliteforge.model.supports_response_steer`) and whose channel is not already disabled. That guard covers only the provider attempt future and is released as soon as the provider responds or errors, before response validation, error handling, or retry backoff (the soft-`Steered` branch releases it after its commit and event emission). model-http takes an additional guard before entering its WebSocket path and holds it until that WebSocket call returns. Auto routing re-reads the selected descriptor on each attempt, so ownership can switch from a non-native to a native model. `yield_attempt_to_soft_preempt` releases current-attempt ownership without disabling WebSocket for later attempts; `ProtocolChatModel` with `streaming = false` yields automatically before the non-streaming request, and host adapters with a sink-less non-streaming path (for example the Tron adapter when `sink` is `None`) must likewise yield. `fallback_to_soft_preempt` permanently disables WebSocket for the run and blocks future attempts. Confirmations, yields, fallbacks, and guard drops advance the generation, so `wait_for_soft_steering` never polls: the built-in queue preempts immediately; host pending with an owner waits on lifecycle changes; host pending without an owner soft-preempts immediately.

Host-owned retry/backoff loops must not hold native ownership while sleeping or block pending steering during a retry delay. Such a loop should race `NativeSteerChannelService::wait_for_pending()` against its backoff sleep; when steering arrives, call `yield_attempt_to_soft_preempt()`, reset the backoff count, and return a yield-style `Indeterminate("native steer yielded to soft preemption")`. Tron's `SessionModelRetry` does this for 2–30 s delays. When steering takes over on error, skip retry failure bookkeeping and reset the count so the next attempt does not inherit stale backoff.

When native steering succeeds, `RecordingNativeSteerChannel` has recorded only inputs returned by successful `confirm_accepted` and exposes them through `has_confirmed_inputs`; there is no steering control stream event. One model attempt commits accepted inputs between the aborted old segment and its successor (old segment, user inputs, successor), returns `NativeSteered(response, inputs)`, and the engine emits `Steered` then continues with `response` as a completed step without calling the model again. A steer that is rejected, unconfirmed, or dropped is never confirmed; its input stays pending for generic soft preemption. If an attempt is softly preempted, hits an attempt-stream failure (`stream_error`), or errors after accepting inputs, it commits accepted inputs and any aborted legacy/partial records once, closes the attempt so `StepFinished` precedes the `Steered` events, and returns `Steered` without retrying the stale request. On `stream_error` with non-empty accepted inputs, after the history commit and before dropping the stream, the attempt emits `framework.message.aborted` with `reason: "steered"` for the still-open legacy carrier and any not-ended/not-aborted items; the drop then emits `MessageAborted`/`StepFinished`. `commit_steered` keeps the same ordering, and no steer abort hint is emitted when accepted inputs are empty. On a model error result from a steerable attempt, `ModelInvoker` converts to soft `Steered` when accepted inputs exist (accepted takes priority) or when a native channel exists with `!attempt_native_owner()` and pending input. Because the Framework guard is released before response validation and error handling, this covers any error returned after the provider attempt settles (WS `Model`/`ContextOverflow`, validation failure, or model timeout) that did not explicitly yield or reject; cancellation still wins, and with no accepted inputs and no pending steering, ordinary error retry/authentication recovery is unchanged. `SteerRejected` reaches that path through permanent fallback and `SteerYielded` through attempt-only yield. Host model wrappers that perform inner silent retries (output-limit or media-strip recovery) should skip them when `has_confirmed_inputs()` is true, and should clear residual model-error state when accepted or pending steering takes over. Host-owned provider continuation/checkpoint state that cannot include the Framework-inserted accepted USER messages must safely skip that turn's checkpoint even on a successful native-steered response (omit `model_context` and reset turn state, as Tron does) rather than publish a digest or `previous_response_id` that will mismatch; the next turn restores an earlier valid checkpoint or replays from scratch. Which WebSocket failures replay SSE, return `Indeterminate`, or become soft preemption is defined by the fallback matrix in [Model Integration](models.md#responses-websocket-native-steering).

Repository policy: the Framework does not add or keep test code (unit, integration, benchmark, or test-only helpers); changes are verified with `cargo check --workspace --all-targets`, `make lint`, and runtime smoke checks rather than test suites.

## 5. Human Q&A

The official pack installs the Human tool; add `tools.human` to the Agent's `tool_providers`. After the model calls `ask_user`, the run transitions to `AwaitingInput`, the interaction is persisted, and the current SSE stream ends—no model request needs to stay open while waiting.

`AwaitingInput` is also used for write-operation approvals and is a normal, resumable execution state. Persistence keeps the goal's original status; the host renders "awaiting answer" or "awaiting approval" based on the pending interaction, rather than displaying it as paused by the user. Submitting an answer only resumes the original run and never overrides a user decision to pause or cancel the goal while waiting. Abnormal stops are recorded as `execution_failed`, `execution_cancelled`, `execution_exhausted`, or `recovery_required`, respectively.

When local storage opens, it repairs legacy records where a normal wait was erroneously recorded as a pause: it matches an adjacent auto-pause and `AWAITING_INPUT` stop event within the same transaction, with no subsequent goal modifications or abnormal runs. The repair only restores the goal status and appends an audit event; it does not replay tools or start a run automatically.

The host renders and answers pending interactions with this flow:

```rust
let pending = agent.pending_interactions("chat-1").await?;
// Render each question using pending item's presentation / response_schema.
// interaction_id and answer_json come from the user's actual submission for that question.
let resume = agent.answer("chat-1", interaction_id, answer_json).await?;
let result = agent.run(resume).await?;
```

`interaction_id` is the saved interaction ID, not the question text; `answer_json` must conform to the interaction's schema. For example, an option answer for `ask_user`:

```json
{"answers":{"actual-question-id":{"option_id":"actual-option-id"}}}
```

Use `{"text":"user answer"}` for free text, and `{"skip":true}` to skip when the question allows it. Verify that the current user owns the session and interaction before calling `answer`. Never feed an answer in as a fresh `RunRequest` to bypass validation against the original question.

## 6. Write-Operation Approval

For unattended runs, insert the extension before first execution:

```rust
request.extensions.insert(eliteforge_agent_core::NonInteractive);
```

This constraint is inherited down the native execution tree; child runs cannot lift it via their own extensions. Tools requiring new approval will not execute; `AwaitInput` and `RequestInput` become tool errors handed back to the model to pick an alternative, and sudo password prompts will not invoke the host password provider. Existing explicit approvals are neither fabricated nor broadened. Normal runs omit this extension and continue to use the Q&A and approval contracts. Hosts should hide interactive tools and instruct the Agent to make reasonable autonomous assumptions, reporting blockers honestly when permissions or credentials are missing instead of asking the user for input.

External CLIs also support unattended mode. `CliExternalAgent` calls `ExternalCli::with_non_interactive(true)` after inheriting `NonInteractive`; hosts using the transport directly must set that option themselves. It injects autonomous-decision constraints, closes stdin for human input (for `dsh`, stdin carries only the task), and disables `dsh` Q&A tools. Auto-approval is enabled separately and explicitly via `with_auto_approve(true)`: Codex uses `--dangerously-bypass-approvals-and-sandbox`, `dsh` uses `--permission-mode danger-full-access --approval-policy never`, and OpenCode auto-replies to permission requests. The first two grant full filesystem access; hosts must enable them only based on user choice, never automatically just because `NonInteractive` is set. If an OpenCode permission reply fails, execution terminates with an error to avoid waiting forever on an unattended approval.

The complete policy below requires approval for internal tool ID `shop.orders.update` and allows all other tools:

```rust
use async_trait::async_trait;
use eliteforge_agent_core::*;

pub struct ApproveOrderWrite;
#[async_trait]
impl ToolPolicy for ApproveOrderWrite {
    async fn evaluate(&self, call: &ToolInvocationContext<'_>)
        -> Result<ToolPolicyDecision, AgentError>
    {
        Ok(if call.descriptor.id == "shop.orders.update" {
            ToolPolicyDecision::RequireApproval("Confirm updating this order?".into())
        } else {
            ToolPolicyDecision::Allow
        })
    }
}
```

Install with `.plugin(ToolPolicyPlugin::new("shop.approval", ApproveOrderWrite))`; the Agent may explicitly select it via `tool_policies: Some(vec!["shop.approval".into()])`. This example policy triggers only if the corresponding write tool is actually installed; the order template ships query tools only.

Submit approvals as a JSON boolean:

```rust
let resume = agent.answer("chat-1", interaction_id, serde_json::json!(true)).await?;
let result = agent.run(resume).await?;
```

Approval is bound to the original tool, arguments, and call site; the tool and policy are re-checked on resume. Use `false` to reject. Never treat a generic "OK" from the user as blanket approval for arbitrary new tool calls.

```mermaid
stateDiagram-v2
    [*] --> Running: start / run
    Running --> AwaitingInput: Question or approval; checkpoint saved
    AwaitingInput --> Running: answer returns resume request
    Running --> Completed: Normal completion
    Running --> Interrupted: Cancel, error, or process crash
    Interrupted --> Running: Explicitly resume existing run
    Completed --> [*]
```

## 7. Resuming After a Restart

Save `handle.run_id` returned by `start`. On restart, rebuild the Agent with the same database and compatible capability configuration:

```rust
let mut request = RunRequest::new("chat-1", "");
request.resume = Some(ResumeRequest { run_id, ..Default::default() });
let result = agent.run(request).await?;
```

`run_id` is the previously saved real ID. For runs waiting on a question, use `answer` from the previous section to build the resume request; passing `run_id` alone does not supply a user answer. Identical answers are idempotent; conflicting answers fail. If the old run still holds an active execution lease, resolve its lifecycle first—do not force recovery by changing the session ID.

Resumption preserves budget and execution records. A tool call may be "dispatched with unknown outcome"; inspect external state or business idempotency records instead of replaying the entire original user request. A completed run returns its saved result.

## 8. History, Deletion, and Diagnostics

```rust
let runs = framework.runs()?.list("chat-1").await?;
let history = framework.history()?;
let page = history.read_session("chat-1", HistoryQuery::default()).await?;
```

Authorize in the host before querying. The Framework has no persisted event log: `ef_messages` and `ef_tool_calls` are the single source of truth for UI display and model context, and session state itself is the record. `page.records` contains steps, messages, and tool calls, while `page.pending_interactions` / `page.active_runs` drive status display; SSE remains the only token-by-token live channel—do not simulate streaming replay from history.

Token breakdowns come from step records: `HistoryStep.usage` provides input/output tokens, and `HistoryStep.detail` (`cached_input_tokens()` / `reasoning_tokens()`) exposes provider-specific metrics. For UI usage panels, use the batched aggregate `history.usage_summaries(&session_ids)` (session totals plus latest step in a single query) rather than paginating through all messages to sum them. Context budgets and assembly snapshots are host business data; do not write them into Framework events.

When assembling session projections in bulk, use batched APIs instead of cross-database joins: `sessions().get_sessions(&ids)`, `read_contexts(&ids, key)`, `find_active_goal_sessions(&ids)`, plus `history.latest_non_summary_runs(&ids)` and `history.pending_interaction_counts(&ids)`. All return results in input order with `None` for missing items.

Delete an ordinary conversation turn:

```rust
let history = framework.history()?;
let version = history.context_revision("chat-1").await?;
let new_version = history.delete_turn("chat-1", root_run_id, &version).await?;
```

`root_run_id` is the real ID of the turn to delete. The session must be idle and the revision must match; logical deletion excludes that turn's messages from future model context (`in_model_context = 0`) and invalidates summaries, without undoing external side effects. An external Agent's native context cannot be reconstructed through this API.

Import or fork session history (without executing it) in a single transaction:

```rust
history.import_history(session_record, runs, RunRecords { messages, steps, tool_calls, interactions }).await?;
```

Wiring a custom Loop to storage: `Checkpoint` is only a lightweight cursor during execution (deleted on terminal status; 0 rows when idle). Messages, tool calls, steps, and interactions are committed in the same transaction as the checkpoint via `StateStore::create/commit` using `RunCommitDelta`; on resume, read them back with `history.run_records(run_id)`. Assistant messages carrying tool calls are persisted first with `in_model_context = false`, and flipped back to `true` only after every tool's `model_result` in that batch has been written, guaranteeing that the projected transcript always satisfies `validate_messages`.

| Symptom | Troubleshooting Order |
| --- | --- |
| Model cannot see a tool | Verify install -> `tool_providers` plugin ID -> `tools` internal ID -> authorization for current run |
| Skill unavailable | Present in source -> skill name -> both `skills.default` tool and context selected |
| Duplicate service on build | Check whether the official pack already installs the same model or singleton storage; override via pack config |
| Incompatible same-named Rust types | Run `cargo tree -d` to check for mixed Git/path/registry sources or revisions |
| Busy | Active run, unconsumed handle, or in-flight operation; complete or cancel and wait first |
| Context overflow | Check model window, output reserve, Data block budgets, and history reducer |
| Missing SSE events | Handle `Lagged`, reconcile with final result and persisted history, do not replay business tools |
| Background tasks remain after close | Check Framework `close`, plugin `on_shutdown`, and external process owner |
