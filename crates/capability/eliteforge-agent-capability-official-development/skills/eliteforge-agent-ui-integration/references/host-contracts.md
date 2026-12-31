# Host Runtime Contracts

## Responsibilities and Data Flow

```mermaid
flowchart LR
  UI[Chat / Composer / A2UI] <-->|Public types, callbacks| Adapter[Host adapter & state]
  Adapter <-->|Auth, entity mapping, stream events| API[Host business & Agent services]
  Terminal[Terminal] <-->|TerminalTransport / AITransport| Transport[Host or default transport]
  Transport <-->|PTY / AI protocol| Server[Host server]
```

## ChatAdapter

Import types from `@personai/agent-ui-chat-core`. Required members are `capabilities`, `createSession`, `deleteSession`, `loadMessages`, `loadAguiEvents`, and `streamMessage`; check the target version's type declarations for exact parameters and return types—in particular, `deleteSession` returns `ChatSession`, not `void`.

| Optional Capability | Implementation and Constraints |
| --- | --- |
| Structured history | `loadHistory` returns authoritative `SessionHistory`; normal reads no longer reconstruct history by replaying protocol events |
| Run resume | `supportsActiveRun` + `getActiveRun`; preserve run identity and observation state |
| Protocol replay | `supportsProtocolReplay` + `loadProtocolEvents`; distinct from standard history loading |
| True stop | `supportsStop` + `stopRun`; calls the backend to stop the run |
| Mid-run steering | `supportsSteer` + `steerMessage`; preserves run context |
| User questions | `supportsUserInputRequests` + `loadUserInputRequests` / `answerUserInputRequestStream` |
| Attachments | `uploadAttachment` / `downloadAttachment`; requests, auth, and storage are owned by the host |
| Delivered files (artifacts) | `supportsArtifacts` + `artifactAction` / `artifactContentUrl`; host resolves actions and URLs |
| A2UI | `loadA2uiState` / `sendA2uiActionStream`; host restores state and routes actions |
| Delete history turn | `deleteTurn(sessionId, {rootRunId, expectedVersion}, signal)`; backend enforces version checks and deletion semantics |
| External session changes | `subscribeSessionChanges(sessionId, onChange)` (since `1.0.0-preview.61`); triggers non-destructive history/active-run reconciliation without remounting |

Enable flags/methods only when the backend genuinely provides the capability; do not fake support with no-op success returns. `supportsAbort` means an observation request can be aborted and cannot substitute for `supportsStop`. The `AbortSignal` passed to `streamMessage` disconnects browser observation only; host-owned runs are cancelled solely through the stop endpoint.

### Streams, History, and Errors

- Preserve stable `messageId` across `TEXT_MESSAGE_START`, `TEXT_MESSAGE_CONTENT`, and `TEXT_MESSAGE_END`, and forward them immediately to `handlers.onAguiEvent`; history must use the same ID rather than splitting messages into cards after the turn finishes.
- Legacy adapters may call `onDelta`. When delivering the same content through both callbacks, invoke AG-UI first and raw text second to avoid duplicating mirrored deltas.
- Preserve event IDs, `executionId`, `sourceSequence`, tool call IDs, and run identity; do not sort solely by timestamp and discard source ordering. Resumed runs may carry a different `executionId`.
- `TEXT_MESSAGE_END` closes only one message and does not equate to turn completion. Preserve text received so far on failure, cancellation, or waiting for input, and never fabricate a success result.
- Map host errors to `ChatAdapterError`, preserving `code`, `status`, and `details`. Set `rejectedBeforeAdmission` to `true` only when the backend guarantees the input was neither persisted nor executed, to prevent duplicate queue sends.
- When failed runs need an observability link, attach `diagnostic: { traceId, href }` to the terminating `RUN_ERROR` event. `traceId` accepts only `[A-Za-z0-9][A-Za-z0-9._:-]{0,127}`; `href` accepts only same-origin paths starting with a single `/`—absolute URLs, `//host`, and `javascript:` are discarded. The optional `parseChatRunDiagnostic` normalizes diagnostics in the adapter layer. `HistoryRun.error` is a string and does not contain trace metadata.
- Stopped runs are not failures: history renders `HistoryRun.error` and failure notifications only when `HistoryRun.status === "Failed"`; `Interrupted` (user stop) displays a stopped state even if an error is attached. `RUN_ERROR` codes `AGENT_CANCELLED`, `AGENT_RUN_STOPPED`, and `CANCELLED` are likewise cancellation events. `historyRunFailure(run)` returns failure text (or an empty string for non-`Failed` runs), and `isChatCancellationError(raw, code)` recognizes both cancellation codes and legacy host cancellation text. This fix has been available since `1.0.0-preview.43`.
- Map question and option IDs bidirectionally for user-input and resume requests, including nested `resume[].payload.answers` fields; metadata does not replace backend authorization checks.

Source navigation: `packages/chat-core/src/{types,history,a2ui,artifacts}.ts`, `ChatRuntimeWindow` in both frameworks, `docs/integration-guide.md`, and `docs/chat-a2ui.md`.

### Message Annotations (`annotations`)

- User messages store annotations in `ChatMessage.annotations` (`ChatAnnotation`: `id`, `messageId`, `selectedText`, `comment`); hosts persist them with the message and validate `messageId` against the current session and user authorization before submission.
- Web `ChatRuntimeWindow` / `ChatPanel` allow creating and editing pending annotations from selected text: `pendingAnnotations` and `onPendingAnnotationsChange` can be controlled; `annotationLabels` (passed via `config.annotationLabels` on `ChatRuntimeWindow`) and `formatAnnotationCount(count)` override copy. Answer text may cite annotations via `#chat-annotation-<id>`.
- React Native does not provide text-selection highlighting or comment editing and only displays existing annotations: `ChatPanel` / `MessageList` bind `annotations` to the owning user turn via `chatAnnotationsByMessage`, and use `chatAnnotationAnswerMessageIds` to list unreferenced annotation chips only at the end of that turn's final answer; user messages display the annotation count. `annotationLabels` / `formatAnnotationCount` are component props; standalone `MessageBubble` accepts the current turn's `annotations`, `annotationLabels`, `formatAnnotationCount`, and `showAnnotationCitations`.
- `chat-core/headless` exports platform-agnostic `chatAnnotationsByMessage`, `chatAnnotationAnswerMessageIds`, `chatAnnotationTooltip`, and `chatAnnotationForHref`. RN annotation display has been available since `1.0.0-preview.43`.

## Standalone Composer

Use `Composer` exported from `composer-react` / `composer-vue`. `draft` is host-controlled; React uses `onDraftChange`, and Vue uses `draft-change`. Submit callbacks distinguish `send`, `queue`, and `steer`; configure modes available while running via `runningSubmitModes`, and do not treat a visible steer button as proof of backend capability. The optional `queuedSteerDisabled` prop (default `false`; available on React, Vue, and React Native `Composer`, and forwarded by RN `ChatPanel`) independently controls the queued-message steer button's disabled/accessibility state and icon opacity; it does not change when the button appears and is not combined with the Composer's own `steerDisabled`.

The host implements callbacks for upload, send, stop, queue storage, and ordering. IME composition confirmation must not send, and Shift+Enter inserts a newline. `/` queries commands/skills, while `$` queries skills only. Selected tags display `$name` in the draft; `displayName` and description never replace the skill identifier. Paste reads images and other files from the clipboard and calls `onPasteAttachment` once per file in clipboard order; when the same clipboard also contains plain text, text insertion is preserved. Check each package's Props and event declarations for exact React/Vue parameter details.

Source navigation: `packages/composer-core/src/types.ts`, `Composer` in both frameworks, `docs/composer.md`, and package READMEs.

## Standalone A2UI and Chat Integration

```ts
import { A2UIClient, CATALOG_ID } from '@personai/agent-ui-a2ui-core';
const client = new A2UIClient();
client.apply({ version: 'v0.9.1', createSurface: {
  surfaceId: 'profile', catalogId: CATALOG_ID, sendDataModel: true,
}});
```

Here `v0.9.1` is the protocol version required by the schema and must not be changed to `1.0.0-preview.3`. Rendering full content requires subsequent component and data messages. Rely on the Catalog/schema exported by the matching `core` version; do not claim support for the entire official Basic Catalog.

- After parsing a JSONL/SSE byte stream, pass one complete message at a time to `apply` and catch validation errors; never feed raw network chunks directly.
- Complete messages take the form `{"version":"v0.9.1","updateComponents":{"surfaceId":"profile","components":[...]}}`; do not flatten operation fields. `TextField.placeholder` supports string/path binding without affecting labels or submitted values; available since `1.0.0-preview.4`, requiring matching Catalog versions on backend and frontend.
- React/Vue use `A2UISurface`, passing `client` and `surfaceId`, and handling `onAction(message, metadata)` (Vue attribute `on-action`). The host routes business, Agent, and approval calls; components do not make service requests on their own.
- `sendDataModel` payloads appear at `metadata.a2uiClientDataModel.surfaces`. Always invoke the unsubscribe function returned by subscriptions, and use `exportSnapshot` / `importSnapshot` for snapshot restoration.
- Custom components must register both a Catalog schema and a renderer; adding a render function alone does not bypass validation. `QuestionCard` / `ApprovalCard` collect user choices, while approval authorization remains on the backend.
- Chat integration goes through the adapter's A2UI state and action methods; avoid building a second chat rendering pipeline.
- Messages with `channel: "a2ui"` produced by `ChatA2uiSession.messages()` only display Surfaces and usually have no `history`. Run status is determined by authoritative history and live execution events for the same `runId`; missing history on these display messages must not reopen a completed run, and the mere presence of a Surface must not mark a run complete. This fix has been available since `1.0.0-preview.43`.

Source navigation: `packages/a2ui-core/src/index.ts` and schemas, A2UI exports in both frameworks, `docs/a2ui-client.md`, and `docs/chat-a2ui.md`.

## Delivered Files (Artifacts)

Completed assistant messages can carry a flat list of files via `ChatMessage.artifacts`. The host handles merging, deduplication, and computing per-client `actions`; the UI never receives file paths or `source` objects:

```ts
interface ChatArtifacts {
  version: "v1";
  items: ChatArtifactItem[];
}
```

- `actions` is authoritative and accepts only `preview`, `open`, `reveal`, and `save`; `actions[0]` is the primary button, `actions[1]` renders as an inline secondary button, and `actions[2..]` go into the overflow menu. Omitting `actions` or passing an empty array renders read-only items with no buttons.
- `parseArtifacts` returns `null` or drops entries for unknown `version`, non-array `items`, and entries missing `id` or `display`, and never throws; empty `items` render nothing. Protocol version `v1` is unrelated to the npm package version.
- Lists exceeding `ARTIFACT_COLLAPSED_COUNT` (4) items collapse. `states` marks entries `pending` or `failed` by item ID; on failure, the UI retries the last action (defaulting to the primary button).
- React/Vue adapters implement `artifactAction(session, { runId, itemId, action }, signal)` for `open` / `reveal` / `save`, and `artifactContentUrl(session, { runId, itemId, disposition })` returning `inline` / `attachment` URLs; declare `supportsArtifacts` only when the backend supports it. Runtime preview opens the `inline` URL in a new tab and can be replaced with `onArtifactPreview`.
- React/Vue component props match: `artifacts`, `onAction`, `onPreview`, `labels`, `locale`, and `states`. RN uses `ArtifactList` with an inline action button row; without a host `onPreview`, no preview is shown and no URL is opened automatically.

Web inline actions and failure-retry icon-only buttons (with hover/focus tooltips and `aria-label`), as well as removing the decorative left icon from `ApprovalCard`, have been available since `1.0.0-preview.43`.

Source navigation: `packages/chat-core/src/{artifacts,types}.ts`, `packages/chat-react/src/ChatArtifacts.tsx`, `packages/chat-vue/src/components/ChatArtifacts.vue`, `packages/chat-react-native/src/ArtifactList.tsx`, `docs/integration-guide.md`, and `docs/react-native.md`.

## Motion and Theme

Pass host-persisted preferences into `MotionProvider`; basic example: `config={{ mode: 'system', duration: 180, distance: 8 }}`. Both Chat and A2UI re-export the Provider; use `AgentMotion` for standalone effects.

`off` / `reduced` render static content, and disabling on an ancestor cannot be re-enabled by a descendant Provider. Only explicit `replayKey` / `preset` changes replay animations; never use `key` to remount input forms. Custom effects must respect `enabled` and perform local cleanup. See `docs/motion.md` for additional options and theme variables. Use the theme skill when editing shared themes; consumers should override only public variables and anchors.

## Terminal

Initialize after the DOM mounts, ensuring the container has non-zero dimensions:

```ts
import { initTerminal, createTerminalTransport } from '@personai/agent-ui-terminal';
import '@personai/agent-ui-terminal/styles.css';

const terminal = initTerminal({
  el: terminalElement,
  transport: {
    terminal: createTerminalTransport({ url: terminalEndpoint }),
  },
  locale: 'zh-CN',
  onError: reportError,
});
// Run in the host unmount/close callback:
// terminal.dispose();
```

The element, URL, and error handler in the example are supplied by the host. The default PTY transport is Socket.IO (not an arbitrary WebSocket protocol), and the default AI transport is SSE. Implement `TerminalTransport` / `AITransport` when protocols differ; AI is optional and omitting it does not affect the standard terminal.

Set initial theme tokens via `terminalOptions.themeTokens`, and update at runtime using `setThemeTokens` / `resetTheme` / `refreshTheme`. Update language via `locale` / `messages` and methods on the returned instance. On close, call `dispose()` to release xterm and transports; host transport implementations must also handle request cancellation and cleanup, while the server handles PTY reclamation.

Source navigation: `packages/terminal/src/index.ts`, `src/transport/{types,protocol}.ts`, `src/terminal/types/themes.ts`, and the terminal README.


Starting in `1.0.0-preview.3`, the instance returned by `initTerminal()` also provides `clear(): void`, `getSelection(): string`, and `focus(): void`; the older `1.0.0-preview.2` lacks these three methods. After upgrading, call them directly on the returned instance rather than importing the unexported internal `Terminal` class or faking the interface with type casts.

`clear()` delegates to xterm to clear the buffer while preserving the current prompt line—it sends no command to the shell, does not stop the PTY, and does not delete host history. `getSelection()` returns an empty string when nothing is selected; `focus()` focuses the existing input. All three preserve theme and language; do not call them after disposal. Use these methods for host clear/copy/focus buttons and verify that focus, text selection, and the terminal connection remain healthy.

### Terminal Runtime Tool Details (`1.0.0-preview.31`)

Thinking blocks, tool groups, and individual tools in the terminal activity area use native `<details>`. They can be expanded and collapsed while running; incoming streaming events update only titles and content without collapsing details the user opened, and expansion state is not reset when a run finishes. Expanding reveals tool arguments and returned results, with later results appending into the same entry. After upgrading to this version, hosts no longer need CSS or event interception to restrict clicks during execution.

Verify against a real backend that: tools can be expanded while still running; tools remain expandable after finishing before the turn ends; open items stay open when new events arrive; "Terminate Session" still stops the active run; and theme switching, terminal input, and `dispose()` have no regressions after completion. Source navigation: `packages/terminal/src/terminal/ui/agentActivity.ts`, `packages/terminal/src/terminal/styles/model-session.scss`, and the terminal README.

### Compaction block details (since 1.0.0-preview.5)

`ChatCompactionBlock` contains `id`, `beforeTokens`, `afterTokens` and `kind`
(`compressed` or `summary`). A reduction must lower its token count; generated
summaries are reported separately. Do not infer reductions from budgets or list
unchanged blocks as compressed.

Live hosts send `CUSTOM agent.memory.compaction.details` with `{ blocks }` after
assembly, associated with the same run as the compaction lifecycle. Completion
may also carry `{ blocks }`. Detail events do not finish a run or create a notice
without a compaction lifecycle. For durable history, provide
`HistoryStep.compaction = { blocks }` on the corresponding compaction step.
Match the run and step interval; never attach the session's latest snapshot to
older steps. Omitted details mean unavailable; `[]` means no confirmed changes.

React and Vue use a keyboard-accessible native disclosure for finished notices.
Use `labels.notices.compactionBlock(block)` to translate block names/results;
`compactionNoChanges` and `compactionDetailsUnavailable` translate empty states.

```text
assembler facts → live detail + lifecycle → disclosure
saved step + matching report → history step.compaction → same disclosure
```

## Image History Display

`ChatPanel` displays live image attachments and historical `Media` images as thumbnails that open a full-size preview on click; hosts do not need to rewrite messages or drop annotation metadata. Thumbnail size affects only display and never changes the image sent to the model. Consumers should install an npm version that includes this fix; source edits alone do not imply a published release. See the theme skill's Chat theme contract for size variables.

User historical images and live attachments are grouped into the corresponding user message group, with thumbnails positioned above the message text and aligned to the right edge; multiple images wrap automatically and still open the full-size preview on click. Assistant and system messages do not use the user message right-aligned grouping.

When the annotation popover portals to `body`, it copies theme colors from the source chat container; its save button uses `--agent-ui-chat-primary` / `--agent-ui-chat-on-primary` (falling back to the host's `--color-primary` / `--color-on-primary`), mixes the theme color on hover, and suppresses hover changes when disabled.

## Work Status and Frontend Timer (`1.0.0-preview.7`)

React/Vue work rails maintain a `WorkElapsedClock` keyed by stable turn ID. On initial mount it seeds its baseline from history, then accumulates via `performance.now()` and refreshes every second while running. Incoming events do not reset the baseline or cause time jumps; it pauses when awaiting input, completed, failed, or stopped, and resumes once the answer is confirmed. Timers are released on unmount and restored from history on remount. `WorkElapsedClock(initialElapsedMs)`, `setRunning(running, now?)`, and `elapsed(now?)` are also exported from `chat-core`.

`answeredAt` on `Answered` / `Skipped` requests and interaction-answer messages clear earlier pause markers, but never clear newer questions asked afterward. Hosts must preserve question identity, run aliases, and timestamps; if submission fails without backend confirmation, keep showing the original pending question. A single interrupted termination does not imply that a subsequent answer resume has completed.

```mermaid
stateDiagram-v2
    Running --> AwaitingAnswer: New question pauses local clock
    AwaitingAnswer --> Running: Answer confirmed, resumes local clock
    Running --> Finished: Completed, failed, or stopped
```

## Conversation History Rail (`1.0.0-preview.12`)

React `ChatRuntimeWindow` / `ChatPanel` / `ChatWindow` and Vue `ChatRuntimeWindow` / `ChatPanel` / `ChatWindow` show the left-edge history rail by default; hosts can disable it with React `showHistoryRail={false}` or Vue `:show-history-rail="false"` (Vue `ChatWindow` forwards `showHistoryRail` and work-rail/history-loading props to its inner `ChatPanel` since `1.0.0-preview.38`). It affects display only and does not alter backend history reads or the `loadHistory` contract.

The index is absolutely positioned within the chat's existing left gutter without taking width from message text or the composer. Normal turns render as micro-dots and the active turn as a short vertical bar. Hover or keyboard focus shows the prompt and up to two lines of plain-text reply summary. Click, Enter, or Space scrolls only the message body; arrow keys and Home/End select turns, and Escape dismisses the preview. Long histories scroll within the rail itself, and jumps honor `MotionProvider` and system reduced-motion preferences.

Customize theming via `data-theme-part="chat-history"` and `--agent-ui-chat-history-*`; see the theme skill's Chat theme contract for variables and defaults. During integration, verify the 16px hit target fits inside the host's existing gutter—do not add body padding just to accommodate the index.

Source navigation: `packages/chat-core/src/history-rail.css`, `src/chatHistory.ts` in both frameworks, `packages/chat-react/src/ChatHistoryRail.tsx`, `packages/chat-vue/src/components/ChatHistoryRail.vue`, and both Chat READMEs.

## Tool Group Total Count

Starting in `1.0.0-preview.43`, React/Vue tool group headers display only the total count of started tool calls using `workRailLabels.tool.group(count)` (for example, `"13 tool calls"`). Failed calls count toward the total, and a batch call counts as one. Groups no longer break counts down by command, search, read/write, or other action categories; the legacy `groupSummary` callback remains in the types for compatibility but is no longer invoked. Expanded tool details retain their existing display.

## Work Rail Todo Steps (Todo List)

Starting in `1.0.0-preview.43`, `@personai/agent-ui-chat-core` (including `@personai/agent-ui-chat-core/headless`) exports `workTodos` (`extractWorkTodosFromTimelineItems` / `extractWorkTodosFromAguiCards` / `extractWorkTodosFromHistoryMessages` / `WorkTodoSummary`), extracting the latest todo snapshot from todo-update tool calls in the current turn (such as `todo_update`, `assistant_todo_update`, `todo_write`, `update_plan`, `update_steps`, and calls wrapped in `tool_execute`, ignoring failed calls):
- While running: other AG-UI cards keep their existing behavior, while the todo list card stays anchored stably at the bottom of the work rail, showing a spinning icon and pulse animation for `in_progress` steps.
- After completion: a todo progress summary button (ring progress + `completed/total`) appears next to the elapsed-time summary on each collapsed turn header; clicking toggles the step details card.
- Optional copy fields: `workRailLabels.todoTitle` (accessible label) and `workRailLabels.todoSteps(completed, total)` (progress text, defaulting by locale to `X/Y 步` or `X/Y steps`). Supported in React, Vue (since `1.0.0-preview.36`), and React Native (since `1.0.0-preview.38`).

## Async Task Notices and Cross-Platform Parity (React / Vue / React Native)

- **Async task notice collapsing (since `1.0.0-preview.37`)**: `@personai/agent-ui-chat-core` (including `chat-core/headless`) uniformly parses `command_completion` (including byte count, truncation, and captured file reference), `ChildRunCompletion` (including `AwaitingInput`), and `ThreadAwaitingAnswer` via `parseAsyncTaskNotice`. Hosts emitting related steered messages or historical `SYSTEM` notices should preserve `provenance.source` (such as `"command_completion"` / `"ChildRunCompletion"` / `"ThreadAwaitingAnswer"`). When live `CUSTOM framework.steered` events arrive, the frontend projects them as system notices via `projectSteeredAsyncNoticeMessage` / `mergeSteeredAsyncNoticeMessage` and collapses them into work-rail cards (`AsyncTaskNoticeCard` / `AsyncTaskNoticeNativeCard`), deduplicating against `historyWorkNoticeIds` in standalone messages.
- **Vue / React Native behavior parity with React (since `1.0.0-preview.38`)**:
  - React is the behavioral baseline across all three platforms. Vue now includes `ChatBubble` `processMessage` (hiding the identity header on assistant process messages inside the work rail), `ToolCard` `labels.tool.completed/running` and removal of `.ef-chat__tool-status`, `ReasoningCard` / `StructuredMessageDetails` forwarding of `workRailLabels` and skipping empty nodes, `AguiRunWorkRail` `presentationClosedWithoutOutcome` deactivating live state, `AguiRunNotices` status icons and budget hints, `ChatRuntimeWindow` filtering by current session and forwarding `locale` when projecting steered notices, and `ChatWindow` forwarding the full set of `ChatPanel` props. Since `1.0.0-preview.63`, React, Vue, and React Native keep user-role bubble styling for `processMessage` entries and show the identity header (bot icon and actor name, unless `hideMessageIdentity` / `showIdentity` suppresses it) on non-human agent-sent user messages inside the work rail (such as recovery prompts), while keeping assistant process messages plain and headerless.
  - React Native `chat-core/headless` and `chat-react-native` now include `SYSTEM` notice role distinction, `AsyncTaskNoticeNativeCard`, the React-aligned `HistoryWorkRail` / `AguiRunWorkRail` / `ToolGroupCard` / `ReasoningCard` / `WorkTodoCard` / `StructuredMessageDetails` / `WaitingRail` / `MessageList` transcript pipeline, and `ChatPanel` Composer prop forwarding.

## Mid-run Steer Closure (since `1.0.0-preview.54`; Vue/React Native boundary parity since `1.0.0-preview.55`)

Since `1.0.0-preview.54`, a model attempt soft-interrupted by steering is closed softly with an `interruptedBySteer` hint. Since `1.0.0-preview.55`, Vue `ChatRuntimeWindow` matches React's optimistic USER message and steer-boundary timeline behavior, and React Native exposes the headless `useSteerTimelineBoundary` hook plus shared `chat-core` helpers so hosts can reproduce the same semantics on RN. The framework emits this order before the replacement attempt starts:

```text
TEXT_MESSAGE_START → TEXT_MESSAGE_CONTENT* →
CUSTOM("framework.message.aborted", { messageId, reason: "steered" }) →
TEXT_MESSAGE_END (and REASONING_*_END when open) → STEP_FINISHED →
CUSTOM("framework.steered", { text }) →
STEP_STARTED → TEXT_MESSAGE_START (new messageId) → … → RUN_FINISHED
```

- **Shared steer-boundary helpers:** `@personai/agent-ui-chat-core` (root and `/headless`) exports `SteerBoundaryTracker`, `steerBoundaryTargets`, `isSteerBoundaryEvent`, `matchesSteerBoundaryEvent`, `acknowledgeSteerBoundary`, `confirmSteerBoundaryEvents`, `rollbackSteerBoundary`, and `appendSteerBoundaryEvent`; these were previously private to `chat-react` and are now shared by React, Vue, and RN hosts. `createSteerWorkSegmentEvents` was already available from core and `/headless`. Verify the exact exports of the installed version before importing.
- `AssistantMessageStream` (exported from `@personai/agent-ui-chat-core/headless` as well as the root entry since `1.0.0-preview.54`) treats `framework.message.aborted` as a soft close: it marks the matching assistant `ChatMessage` with `interruptedBySteer: true` when `reason === "steered"`, records `ended`, and keeps the streamed prefix. A following `TEXT_MESSAGE_END`, duplicate abort frame, late content, or stale `TEXT_MESSAGE_START` for that id is ignored, including when the abort frame arrives before the message start.
- `ChatMessage.interruptedBySteer` is optional and live-only; history and persisted records may omit it. `settle()`, React's history refreshes, and Vue's live/history message mapping preserve the mark when the message id matches. Hosts should not fabricate the mark from generic `Interrupted` history status, because stop/cancel also uses that status. React/Vue `ChatRuntimeWindow` and React Native `MessageBubble` show a muted `已根据插话转向` / `Redirected by your steering message` hint on marked assistant cards without changing completed replies. Web renders a `role="status"` `.ef-chat__steer-note` line; React Native uses `accessibilityRole="text"` with `accessibilityLiveRegion="polite"` and the existing `mutedTextColor` / `borderColor` tokens.
- **React and Vue `ChatRuntimeWindow` (timeline parity since `1.0.0-preview.55`):** clicking steer immediately inserts an optimistic `USER` message. The client steer segment boundary starts at the click time, follows the interrupted attempt's closing frames (`TEXT_MESSAGE_END`, `STEP_FINISHED`, `framework.steered`), and freezes at the next attempt's first frame, so the partial steered reply remains the old segment's settled answer even when timestamps are close or clocks differ. On ACK, the tracker is updated first with `previousToMessageId` retaining the optimistic id, then the live boundary events are rewritten to the persisted message id. For Vue (matching React), the ACK message replacement runs even when the observer is detached as long as `sessionId` matches, and it is not resent as a duplicate. Failure or abort removes the optimistic message and rolls back the boundary; session switch/reset clears the tracker. The `interruptedBySteer` hint and historical retention remain unchanged. When `aguiEnabled` is off, only the optimistic message is added and no boundary is generated.
- **React Native `useSteerTimelineBoundary` (since `1.0.0-preview.55`):** `chat-react-native` still does not own transport/state and does not provide `ChatRuntimeWindow`. It exports the headless `useSteerTimelineBoundary` hook (`beginSteerBoundary`, `advanceSteerBoundaryEvents`, `confirmSteerBoundary`, `rollbackSteerBoundaryEvents`, `clearSteerBoundary`) and its input/controller types. The host uses it to reproduce the same semantics on RN: insert the optimistic USER message, merge boundary events into `liveAguiEvents`, advance them with live events, replace on ACK with the dual-id rewrite, roll back on failure, and clear on session reset. `MessageBubble` keeps the `interruptedBySteer` hint, and `MessageList`/`ChatPanel` continue consuming work-rail boundary events. Since `1.0.0-preview.56`, `rollbackSteerBoundaryEvents` also clears the begin scene when a rollback leaves `next.boundary === null`, so a late ACK cannot recreate a fully rolled-back boundary; normal rollback still removes the boundary events. RN `Composer` also accepts the optional `queuedSteerDisabled` prop (default `false`), independently disabling the queued-message steer button's disabled/accessibility state and icon opacity without changing button visibility or the Composer's `steerDisabled`; `ChatPanel` forwards it, matching `composer-react`/`composer-vue`. Since `1.0.0-preview.58`, `chat-react-native`'s `MessageBubble` strips the bubble background, border radius, and padding when `processMessage` is `true` (for non-system notices) to match Web `.ef-chat__message--process`, and `chat-core`'s `buildTranscriptWorkTimeline` collapses consecutive plain-text assistant process messages with identical trimmed text within a turn (keeping the first occurrence in causal order, even across tool/reasoning cards such as `ask_user`). Since `1.0.0-preview.60`, user message bubbles size to content across all three renderers: React/Vue `.ef-chat__message--user` use `width: fit-content; max-width: min(420px, 100%)`, and React Native `MessageBubble` removes the fixed `width: "85%"` in favor of `maxWidth: "85%"`. Since `1.0.0-preview.62`, `chat-core` (including `/headless`) exports `USER_MESSAGE_MAX_WIDTH = 420`, `USER_MESSAGE_COLLAPSED_MAX_HEIGHT = 140`, and `USER_MESSAGE_FADE_HEIGHT = 36`; React and Vue remove the overriding `max-width: 100%` on `.ef-chat__message-entry--user > .ef-chat__message` so `min(420px, 100%)` takes effect; React Native caps `maxWidth` at `Math.min(USER_MESSAGE_MAX_WIDTH, Math.round(containerWidth * 0.85))` (falling back to `"85%"` before layout); and all three renderers apply collapse, bottom fade masking (36px), and click/tap-to-expand only when the measured natural height exceeds `USER_MESSAGE_COLLAPSED_MAX_HEIGHT` (RN removes `numberOfLines={4}` and measures height directly).
- `framework.steered` remains the async system-notice event described above.

## Chat Extension Hooks and Draft Insertion (since `1.0.0-preview.43`)

The following APIs are available starting with the `1.0.0-preview.43` npm release; earlier npm versions do not include them. Verify the exact version installed by the host and rely on that version's type declarations.

```ts
// @personai/agent-ui-chat-core
interface ChatToolResultRenderContext {
  toolName: string;        // Runtime tool call name
  toolId?: string;         // Canonical tool descriptor id; live events may omit it, so match both toolName and toolId
  toolCallId?: string;     // Tool call id preserved in events or history
  args?: unknown;
  result: string;          // Raw tool result; empty string when the call carries no payload
  isError?: boolean;       // Whether the completed call ended in failure
  status?: string;         // Known execution status, e.g. "Completed" / "Failed" / "Interrupted" / "Running"
  message?: ChatMessage;   // Owning message when known; live AG-UI work rails may omit it
}
interface ChatMessageAddonContext {
  message: ChatMessage;
  isStreaming?: boolean;
  processMessage?: boolean;
}
```

- **Tool results (`chat.tool-card`)**: React `ChatPanel` / `ChatRuntimeWindow` provide `renderToolResult(context, defaultView)`; Vue provides `#tool-result="slotProps"` (also accepting the camelCase alias `#toolResult`, which takes precedence when both are present; `slotProps` contains the fields above plus `defaultView`). Called when a tool completes with a result; `defaultView` is the built-in `<ToolResultView value={result} locale={locale} />` (a ReactNode element in React, a VNode in Vue; both `chat-react` and `chat-vue` export `ToolResultView`). Returning a non-empty node displays it automatically below the tool card header row without manual expansion. Return `null` (React) or render empty content (Vue) for unmatched tools to keep the expandable action details backed by `defaultView`. This callback is not a component—do not call React hooks inside it; return a component element instead if hooks are needed.
- **Message addon area**: React `renderMessageAddon(context)`; Vue `#message-addon="slotProps"` (alias `#messageAddon`, which takes precedence when both are present). Renders after the action row on every regular message rendered through `ChatBubble` (including `provenance.sender.kind === "SYSTEM"` system notice messages); work-process messages, `AsyncTaskNoticeCard` async task notices, and user interaction receipts do not render this area. The wrapper uses `.ef-chat__message-addon` with `data-message-id`. Existing `renderMessageActions(message)` / `#messageActions` apply to user, assistant, and `SYSTEM` notice messages; Vue also accepts the lowercase alias `#message-actions` (`#messageActions` takes precedence when both are present).
- **Draft insertion**: React `ChatRuntimeSubmitter` (`submitterRef`) and Vue `ChatRuntimeWindow` template ref (`ChatRuntimeSubmitter` type via `defineExpose`) add `insertDraft(text: string, mode?: "append" | "replace"): void`. `replace` writes the full text; `append` keeps the existing draft and joins with `\n` when the existing draft is non-empty and neither side has a whitespace boundary; it does not send the message. Vue has no `submitterRef` prop—bind `ref<ChatRuntimeSubmitter | null>(null)` to the component `ref`; Vue's `ChatRuntimeSubmitter` exposes only `insertDraft` (no `submit`) and is exported from `@personai/agent-ui-chat-vue`.
- **Style anchors**: `.ef-chat__message-addon` and `.ef-chat__tool-result` (`data-tool-result-view="host"`) handle layout only and reuse existing `--agent-ui-chat-*` / `--agent-ui-*` variables without adding theme tokens; see the theme skill for specific variables.

```tsx
import type { ChatRuntimeSubmitter } from "@personai/agent-ui-chat-react";

const submitterRef = useRef<ChatRuntimeSubmitter>(null);
<ChatRuntimeWindow
  {...props}
  submitterRef={submitterRef}
  renderToolResult={(context, defaultView) =>
    context.toolName === "pomodoro_start"
      ? <PomodoroCard context={context} fallback={defaultView} />
      : null
  }
  renderMessageAddon={({ message }) => <MessageDrawer message={message} />}
/>
submitterRef.current?.insertDraft("请总结当前番茄钟状态", "append");
```

```vue
<ChatRuntimeWindow ref="chatRef" :adapter="adapter" :config="{ floating: false }">
  <template #tool-result="{ toolName, args, result, defaultView }">
    <PomodoroCard v-if="toolName === 'pomodoro_start'" :args="args" :result="result" :fallback="defaultView" />
  </template>
  <template #message-addon="{ message }">
    <MessageDrawer v-if="message.role === 'ASSISTANT'" :message="message" />
  </template>
</ChatRuntimeWindow>
```

`PomodoroCard` and `MessageDrawer` are example host custom components. Hosts may route callbacks through their own slot registry (for example, selecting cards via `context.toolName` / `context.toolId` and distinguishing failure states via `context.isError` / `context.status`); any slot registry is a host implementation detail, not a public Agent UI API. The React example returns `null` for unmatched tools; the Vue example uses `v-if` so unmatched slots render empty content, preserving the built-in expandable tool details.

Source navigation: `packages/chat-core/src/types.ts`, `packages/chat-react/src/{ChatPanel,ChatRuntimeWindow,ToolResultView}.tsx`, `packages/chat-vue/src/components/{ChatPanel,ChatRuntimeWindow,ChatBubble,ToolCard}.vue`, `packages/chat-vue/src/chatExtensionSlots.ts`, and `docs/integration-guide.md`.

## MCP Interaction Cards (since `1.0.0-preview.46`, refined in `1.0.0-preview.48`)

`@personai/agent-ui-chat-core` (including `/headless`), `chat-react`, `chat-vue`, and `chat-react-native` all provide purely presentational `McpElicitationCard` and `McpStepUpAuthCard` components. Agent UI does not handle the MCP protocol, backend hub, pending recovery, AG-UI event parsing, API submission, toasts, i18n, or opening external browsers.

- **`chat-core` / `chat-core/headless` helpers**:
  - Elicitation forms and URLs: `readMcpElicitationSchema`, `createMcpElicitationInitialValue`, `validateMcpElicitationValue` (including `email` / `uri` / `date` / `date-time` format validation and `enum` validation), `buildMcpElicitationContent`, `safeMcpElicitationUrl`, `safeMcpElicitationOrigin`, and `resolveMcpElicitationLabels`.
  - Step-up authorization: `safeMcpAuthUrl`, `isOpenableMcpAuthUrl`, and `resolveMcpStepUpAuthLabels`.
- **`McpElicitationCard`** (exported from React, Vue, and RN; Vue also exports `McpElicitationCardProps`):
  - `request: McpElicitationRequest`
  - `onSubmit: (action: "accept" | "decline" | "cancel", content?: Record<string, unknown>) => void | Promise<void>` (when rejected, preserves input and displays an inline error; terminal errors should be toasted and the card removed by the host rather than thrown)
  - `onOpenUrl?: (url: string) => void | boolean | Promise<void | boolean>` (returning `false` displays the `labels.popupBlocked` inline notice)
  - `disabled?: boolean`, `labels?: Partial<McpElicitationLabels>` (default English title is `"Approve MCP operation"` with no redundant mode or source tags; header metadata renders the tool name via `labels.tool(toolName)`)
  - Platform appearance props: Web (React/Vue) supports `className?: string`; React Native supports `theme?: Partial<ChatReactNativeTheme>`, `style?: StyleProp<ViewStyle>`, and `testID?: string`.
- **`McpStepUpAuthCard`** (exported from React, Vue, and RN; Vue also exports `McpStepUpAuthCardProps`):
  - `request: McpStepUpAuthRequest`, `authorizeUrl?: string | null`, `busy?: boolean`, `disabled?: boolean`, `error?: string | null`
  - `onAuthorize: () => void | Promise<void>`, `onOpenUrl?: (url: string) => void | boolean | Promise<void | boolean>`, `onDismiss: () => void`
  - `labels?: Partial<McpStepUpAuthLabels>` (default English title is `"Additional MCP authorization"`, keeping only the `403 insufficient_scope` badge; header metadata renders the tool name via `labels.tool(toolName)`; supports `labels.authorizeFailed` and `labels.popupBlocked` as inline fallback errors when authorization fails or a popup is blocked)
  - Platform appearance props: Web (React/Vue) supports `className?: string`; React Native supports `theme?: Partial<ChatReactNativeTheme>`, `style?: StyleProp<ViewStyle>`, and `testID?: string`.
- Vue receives async outcomes and error semantics through callback props (`:on-submit` / `:on-open-url` / `:on-authorize` / `:on-dismiss`), matching React and React Native.

Source navigation: `packages/chat-core/src/{mcpElicitation,mcpStepUpAuth}.ts`, `packages/chat-core/src/mcp-cards.css`, `packages/chat-react/src/{McpElicitationCard,McpStepUpAuthCard}.tsx`, `packages/chat-vue/src/components/{McpElicitationCard,McpStepUpAuthCard}.vue`, and `packages/chat-react-native/src/{McpElicitationCard,McpStepUpAuthCard}.tsx`.

## External Session Change Reconciliation (since `1.0.0-preview.61`)

When a session is woken up or modified outside the currently open client (background heartbeat recovery, mobile remote actions, goal resume, or another browser tab), hosts can notify the chat runtime without remounting or polling while idle:

- **`ChatAdapter.subscribeSessionChanges?: (sessionId, onChange) => () => void`**: emit `ChatSessionChangeEvent` (`{ sessionId, kind?: "metadata_changed" | "run_started" | "run_finished" | "history_changed" | "resync", runId?: string | null }`). The returned cleanup function runs on session switch or unmount.
- **Shared `chat-core` / `chat-core/headless` helpers**:
  - `shouldReconcileSessionChange(sessionId, event, { sending, completedRunKeys })`: ignores mismatched session IDs, `metadata_changed`, local `sending`, and trailing `run_finished` echoes whose `<sessionId>:<runId>` is already in `completedRunKeys`.
  - `isIdleHistoryUnchanged(previous, next, nextActiveRun)`: skips overwriting `messages` / `historyCursor` when durable history version, pending interactions, and active runs are unchanged so expanded `loadOlderHistory` pages stay intact across window focus or tab-visibility catch-up.
  - `createSessionChangeReconciler({ reconcile, debounceMs = 80 })`: single-flight debounced scheduler with at most one trailing rerun after an in-flight read completes.
- **React & Vue `ChatRuntimeWindow`**: share a non-destructive `reconcileSessionState` path between the 1s active-run poll and `subscribeSessionChanges`; when reconciliation sees a `remoteActiveRun`, polling resumes automatically until completion.
- **React Native (`@personai/agent-ui-chat-react-native`)**: exports the matching headless `useSessionChangeSync({ sessionId, subscribeSessionChanges?, onReconcile, sending?, completedRunKeys?, debounceMs? })` hook returning `{ notifySessionChange, reconcileNow }`.

Source navigation: `packages/chat-core/src/{types,sessionChanges}.ts`, `packages/chat-react/src/ChatRuntimeWindow.tsx`, `packages/chat-vue/src/components/ChatRuntimeWindow.vue`, and `packages/chat-react-native/src/useSessionChangeSync.ts`.
