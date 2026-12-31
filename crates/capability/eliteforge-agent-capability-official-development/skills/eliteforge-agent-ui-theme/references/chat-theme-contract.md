# Agent UI Theme Contract

Paths below are relative to the Agent UI repository root. npm consumers may use only public package exports; internal repository paths such as `src/` and `primitives.css` are not importable after installation.

## Source and Documentation Routing

| Module | Maintenance Entry Points | Documentation |
| --- | --- | --- |
| Global palette, Markdown, syntax highlighting | `packages/chat-theme/src/theme.scss` | This contract; package `exports` |
| Shared controls and approval buttons | `packages/chat-theme/src/primitives.css`, `approval-actions.css` | A2UI/Composer theme docs |
| Chat appearance and anchors | `packages/chat-{react,vue}/src/styles.css`, `packages/chat-core/src/{history-rail,annotations,mcp-cards}.css`, and components in both frameworks | `docs/integration-guide.md` |
| Standalone composer | `packages/composer-core/src/styles.css`; `Composer` in both frameworks | `docs/composer-theme.md`, `docs/composer-theme-tokens.json` |
| A2UI | `packages/a2ui-core/{components,defaults,statistics,shadcn}.css`; renderers in both frameworks | `docs/a2ui-theme.md`, `docs/a2ui-theme-tokens.json` |
| Motion | `packages/motion-core/src/{index.ts,styles.css}`; motion entries in both frameworks | `docs/motion.md`, `docs/motion-tokens.json` |
| Terminal | `packages/terminal/src/terminal/styles/`, `types/themes.ts`, `utils/themes.ts`, `index.ts` | `packages/terminal/README.md` |

## Style Loading and Scope

- The consumer entry point for Chat, Composer, A2UI, and Terminal is each renderer package's `styles.css`. Vite extracts CSS during build, so hosts must import it explicitly—do not assume installed JS automatically loads all CSS just because source files import it.
- The Chat build bundles Composer, history-rail, annotations, mcp-cards, Mermaid, shared primitives, and the A2UI styles referenced by its components; standalone Composer and A2UI do not require Tailwind or global `chat-theme`.
- Both the `chat-theme` root entry and `styles.css` export the full theme, and `theme.scss` is exported separately. Because it defines rules for `:root`, `html`, `body`, and global controls, it affects the host page; evaluate hosts with an existing design system before deciding whether to import it or supply variables directly.
- The palette defines default/`light` and `matrix-dark`. `data-theme="dark"` has Markdown rules, but no complete general dark palette; hosts must supply required dark-mode variables rather than assuming toggling the attribute alone yields a full dark theme.
- `motion-react` / `motion-vue` do not export `./styles.css`; their entries import `motion-core/styles.css` policy styles. Do not fabricate CSS subpaths for framework motion packages.

## Variable Inheritance

Base colors use `--color-*`; Chat uses `--agent-ui-chat-*`; Markdown and syntax highlighting use `--agent-ui-markdown-*` and `--agent-ui-syntax-*`. Shared controls prefer `--agent-ui-font`, `--agent-ui-control-*`, `--agent-ui-panel-*`, `--agent-ui-gap`, etc.; Composer- and A2UI-specific items use `--agent-ui-composer-*` and `--agent-ui-a2ui-*`, respectively.

The public API comprises both variable references and their fallbacks, not merely assignments on root nodes. Standalone components must inherit from ancestors; do not assign every variable on the component root just to "list them all."

## Structural Anchors

| Scope | `data-theme-part` | `data-theme-anchor` |
| --- | --- | --- |
| Chat panel | `chat` | `chat` |
| Conversation history rail | `chat-history` | None |
| User / assistant / system notice | `chat-message-user` / `chat-message-assistant` / `chat-message-system` | `chat-message` |
| Delivered files list | `chat-artifacts` | None |
| MCP Elicitation card | `mcp-elicitation-card` | None |
| MCP step-up auth card | `mcp-step-up-auth-card` | None |
| Composer root | `composer` | `composer` |
| Input field | `chat-input` | `chat-input` |
| Chat dialog | Check the actual component | `dialog` |
| A2UI Surface | `a2ui` | Do not assume a matching anchor exists |
| A2UI component | `a2ui-<lowercase-component-name>` | Check renderer implementation |

Corresponding React/Vue nodes stay aligned; see the theme docs for finer-grained A2UI anchors. `data-theme-effect-layer="chat"` is an optional background effect layer using `pointer-events: none` positioned behind content. The host owns effect lifecycle and style scoping; shared packages do not accept or execute theme scripts.

The delivered files list uses `.ef-chat__artifacts*` and `data-theme-part="chat-artifacts"`, reusing Chat text, muted text, surface, border, primary, focus, and danger variables alongside `--agent-ui-control-radius` and `--agent-ui-space-*`, with no new variables. On the Web, inline card actions and failure retries are vertically centered icon-only buttons; labels are supplied via `aria-label` and shown as tooltips only on hover or keyboard focus. Overflow menu items retain visible text, and React and Vue stay aligned. Hosts can override `artifactLabels` copy and `artifactStates` status without new theme tokens. These icon-only buttons and tooltips have been available since `1.0.0-preview.43`.

`ApprovalCard` (and A2UI approval cards reusing the same composition) starts its header directly with the title and tool name, without rendering a decorative left icon; React and Vue share this renderer, and React Native's native mapping omits the icon as well. The iconless header has been available since `1.0.0-preview.43`.

## Message Secondary Actions

Starting in `1.0.0-preview.43`, copy, edit, and delete buttons and timestamps beneath React/Vue user messages and final text replies appear on message hover on fine-pointer devices with hover support, and also when keyboard focus enters the message or its buttons. Devices without hover or with coarse pointers keep them visible. Hidden action rows preserve their layout height to avoid message jumps; only pointer hit-testing is disabled while keyboard focusability stays intact. Intermediate work-process steps do not render this action row—only final replies keep it; system notices are exempt from this hide rule.

Both frameworks implement this via the message component's `showActions` prop (React `ChatBubble`, Vue `ChatBubble`) and the action-row rules in `styles.css`, with no extra JS state, animation, or theme variables. `showActions={false}` is used for work-process items so they do not reserve the 24px action-row height and maintain 6px list spacing; other messages change only visibility while keeping existing copy, edit, delete, and timestamp behavior. This behavior has been available since `1.0.0-preview.4`.

Trailing expand chevrons on work-process summaries, groups, and tool items appear only when the corresponding row is hovered or receives keyboard focus on fine-pointer devices with hover support; devices without hover or with coarse pointers keep them visible. Hidden chevrons preserve their reserved space and do not change expansion state or hit area. This behavior has been available since `1.0.0-preview.4`.

### Steered reply closure hint (since `1.0.0-preview.54`)

React and Vue `ChatBubble` render a quiet inline `.ef-chat__steer-note` line inside an assistant card when the live message carries `interruptedBySteer: true` (set by `CUSTOM("framework.message.aborted", { reason: "steered" })`), using `role="status"` and `data-steer-interrupted="true"` on the card. They reuse `--agent-ui-chat-text-muted` and `--agent-ui-chat-border` for a muted label and 6px dot, add no variables, anchors, or motion, and leave completed reply appearance unchanged. React Native `MessageBubble` renders the same zh/en hint inside the assistant bubble with `accessibilityRole="text"` and `accessibilityLiveRegion="polite"`, reusing `mutedTextColor` and `borderColor` without new theme variables. Hosts can still restyle with the existing Chat tokens or present their own hint from `ChatMessage.interruptedBySteer`.

`1.0.0-preview.55` introduces no theme variables, anchors, or visual changes; it only aligns Vue runtime boundary tracking and the React Native `useSteerTimelineBoundary` hook.

### User message sizing and conditional collapse (since `1.0.0-preview.62`, source)

User message bubbles shrink to content and stay bounded at `max-width: min(420px, 100%)` on React/Vue (`.ef-chat__message-entry--user > .ef-chat__message` no longer overrides `max-width` with `100%`). `.ef-chat__message--collapsed` (with `max-height: 140px`, `overflow: hidden`, `cursor: pointer`, and the `36px` bottom gradient fade mask `::after`), `.ef-chat__message--expanded`, and click-to-toggle are applied only when the measured border-box height exceeds `USER_MESSAGE_COLLAPSED_MAX_HEIGHT` (`140px`, exported from `chat-core` / `chat-core/headless` alongside `USER_MESSAGE_MAX_WIDTH = 420` and `USER_MESSAGE_FADE_HEIGHT = 36`) and re-evaluated on content changes and `ResizeObserver` events. React Native `MessageBubble` caps `maxWidth` at `Math.min(420, Math.round(containerWidth * 0.85))` (falling back to `"85%"` before layout), drops `numberOfLines={4}`, and renders the interactive `Pressable` and `36px` bottom fade overlay (layered `theme.userBubbleColor` strips) only when measured height exceeds `140`. No new public theme variables or anchors are added.

## Conversation History Rail

Starting in `1.0.0-preview.12`, the React/Vue history rail shares `packages/chat-core/src/history-rail.css`, imported by `styles.css` in both frameworks and bundled into the build (not a separate npm CSS entry). It is absolutely positioned in the chat's existing left gutter without altering text or composer widths. Normal turns render as micro-dots and the active turn as a short vertical bar; transparent buttons supply a wider hit area, and hover or focus displays the single prompt plus up to two lines of plain-text reply. Previews do not render links, images, or Mermaid, and stay out of body layout flow.

| Variable | Default / Purpose |
| --- | --- |
| `--agent-ui-chat-history-inset` | `2px`, offset from chat left edge |
| `--agent-ui-chat-history-hit-width` | `16px`, width of transparent hit target |
| `--agent-ui-chat-history-step` | `12px`, turn spacing / button height |
| `--agent-ui-chat-history-dot-size` | `3px`, micro-dot diameter and bar width |
| `--agent-ui-chat-history-active-size` | `9px`, active vertical bar height |
| `--agent-ui-chat-history-color` | Muted text color mixed to 65% opacity |
| `--agent-ui-chat-history-active-color` | Chat text color; hosts may override with an accent color |
| `--agent-ui-chat-history-preview-width` | `260px`, also constrained by chat container width |
| `--agent-ui-chat-history-preview-shadow` | `0 4px 16px rgb(0 0 0 / 10%)` |
| `--agent-ui-chat-history-preview-font-size` | `13px`, prompt summary font size |
| `--agent-ui-chat-history-preview-detail-font-size` | `12px`, reply summary font size |

Variables inherit from host ancestors; previews reuse Chat surface, border, text, and muted text colors along with shared spacing, radius, and focus variables. When adjusting hit width, keep it inside the host's existing gutter rather than expanding body padding to fit the rail.

Rail height is constrained to the chat content area; long conversations scroll only inside the rail, with the active marker tracking the message body. Arrow keys and Home/End move focus, Enter/Space jump, and Escape closes the preview. Jumps scroll only the message body container without moving the page or host ancestors; `MotionProvider` `reduced`/`off` policies and system reduced-motion preferences disable smooth scrolling and dot transitions. Effective after consumers upgrade to `1.0.0-preview.12`.

## A2UI and Composer

A2UI's `components.css` bundles shadcn, defaults, statistics, and shared primitives; both frameworks use the same entry. Chart and sparkline strokes, fills, and legends must share the same series variables; threshold bars retain success, warning, and error colors. SVG data coordinates are structural, while stroke widths, point radii, and axis font sizes are themeable.

Skill chips must inherit the input's font and sizing so the overlay aligns with the caret; legacy `--agent-ui-composer-skill-font-size` and `--agent-ui-composer-skill-max-width` no longer apply. Composer shares core styles across both frameworks and keeps `composer` and `chat-input` parts/anchors. When adjusting sizing or focus styles, verify both standalone Composer and embedded Chat Composer so styles do not depend on a Chat ancestor.

## Motion

Hosts pass `MotionConfig` via `MotionProvider` and own preference persistence. Precedence order is: effect config, global config, effect-specific CSS variable, general CSS variable, fallback value. Full variable definitions live in the motion index, keeping legacy control transitions and A2UI spinner/skeleton override hooks.

An ancestor's `off` / `reduced` setting cannot be re-enabled by a descendant Provider; hidden pages cancel entrance effects and halt CSS animations inside the Provider. Animations replay only when `preset` or `replayKey` changes—ordinary content and config updates do not remount forms. Custom effects must cancel their own animations, show the final state, and clean up locally without cancelling unrelated host animations.

## Terminal

Semantic terminal variables are `--ai-terminal-primary` (text), `--ai-terminal-secondary` (background), `--ai-terminal-card-background`, and `--ai-terminal-border`. Set initial values via `terminalOptions.themeTokens` typed as `TerminalThemeTokenOverrides`; `ansi` overrides the native xterm palette.

`setThemeTokens()` merges overrides and refreshes; `resetTheme()` clears explicit semantic/ANSI overrides and restores CSS resolution; `refreshTheme()` synchronizes the container's current resolved colors into xterm. Hosts should call refresh as needed after style switches—do not inspect only DOM cards and overlook the canvas. Color arguments must be browser-parseable CSS color values.

Terminal `1.0.0-preview.3` instance control methods `clear()`, `getSelection()`, and `focus()` do not recreate the terminal or change theme or language; preserve this behavior when editing related code. Theme acceptance can verify DOM and xterm colors again after clearing and refocusing.

## Compaction disclosure (since 1.0.0-preview.5)

React and Vue share `.ef-chat__compaction-details` and `.ef-chat__compaction-blocks`
from `chat-theme/src/primitives.css`. Native `details/summary` provides keyboard
activation and expanded state. Contents are a plain list without another card.
Text inherits `--agent-ui-chat-text`, focus uses `--agent-ui-chat-focus`, both
resolved from existing public color tokens. Spacing uses `--agent-ui-space-1`,
`--agent-ui-space-2`, `--agent-ui-space-4` with 4/8/16px fallbacks. No motion added.

### Image Attachments and History Replay

Image attachments and `Media` images in structured history render as compact thumbnails by default; clicking opens the full image through `ChatPanel`'s preview overlay, dismissible with the close button or Escape. Annotated images preserve their original URL, content, and metadata—thumbnail dimensions are never sent to the model and never alter history records. Live attachments and reloaded history share the same size variables.

- `--agent-ui-chat-image-thumbnail-width`: defaults to `112px`.
- `--agent-ui-chat-image-thumbnail-height`: defaults to `80px`.
- `--agent-ui-chat-image-thumbnail-radius`: defaults to `10px`.

These variables inherit from host containers; historical image entries expose `data-theme-part="chat-image-thumbnail"`. Standard media images use the same compact presentation. This behavior has been available since `1.0.0-preview.43`.

User historical images and live attachments belong to their corresponding user message group, with thumbnails placed above the message text and aligned to the right edge; multiple images wrap automatically and still open the full-size preview on click. Assistant and system messages do not use the user message right-aligned grouping.

When the annotation popover portals to `body`, it copies theme colors from the source chat container; its save button uses `--agent-ui-chat-primary` / `--agent-ui-chat-on-primary` (falling back to the host's `--color-primary` / `--color-on-primary`), mixes the theme color on hover, and suppresses hover changes when disabled.

### Chat Extension Content Areas

Starting in `1.0.0-preview.43`, React/Vue chat extension content uses two stable layout anchors: `.ef-chat__message-addon` sits after the action row of every regular message rendered by `ChatBubble` (including `SYSTEM` notice messages, excluding work-process messages, async task notices, and interaction receipts; `data-message-id` identifies the owning message), and `.ef-chat__tool-result` sits below the tool card header row (`data-tool-result-view="host"`). Both apply only layout constraints (`min-width: 0`, `max-width: 100%`, `align-self: stretch`, etc.) and reuse existing `--agent-ui-chat-*` / `--agent-ui-*` variables without adding theme variables; host custom cards should use these variables rather than depending on internal DOM hierarchy. React integrates via `renderToolResult` / `renderMessageAddon`, and Vue integrates via `#tool-result` / `#toolResult` and `#message-addon` / `#messageAddon` (camelCase aliases take precedence); see `docs/integration-guide.md` and the Host Runtime Contracts in the integration skill.

### MCP Interaction Cards (since `1.0.0-preview.46`, refined in `1.0.0-preview.47`)

React and Vue `McpElicitationCard` and `McpStepUpAuthCard` share `packages/chat-core/src/mcp-cards.css` (imported by `styles.css` in both frameworks and bundled into the build, not a standalone npm CSS entry). `packages/chat-theme/src/primitives.css` includes `.ef-chat__mcp-card` in its scoped `:where(...)` base control and reduced-motion rules so cards inherit variables whether rendered standalone or nested inside `.ef-chat`.

- Anchors: `data-theme-part="mcp-elicitation-card"` (with `data-mode="form" | "url"`) and `data-theme-part="mcp-step-up-auth-card"`.
- Header conventions: no decorative left icon; `McpElicitationCard` shows a unified title with no `MCP` or mode badge, and URL mode omits redundant security hint text; `McpStepUpAuthCard` keeps only the `403 insufficient_scope` warning badge (with no `MCP` badge).
- Motion policy: `McpElicitationCard` and `McpStepUpAuthCard` animate entrance via `<AgentMotion preset="enter" replayKey={request.id}>` (not native CSS entrance animations) to avoid replaying on tab visibility switches while honoring `MotionProvider` and reduced-motion policies.
- Container queries and variable reuse: `.ef-chat__mcp-card` declares `container: ef-mcp-card / inline-size` to stack into a single column in narrow/sidebar chats (`<= 520px`). Internally, private scoped `--_mcp-*` aliases resolve colors through a fallback chain of `--agent-ui-chat-*` → `--agent-ui-chat-*-color` → `--color-*` (behaving consistently nested inside `.ef-chat` or standalone, without overriding public `--agent-ui-chat-*` on the component root). They reuse `--agent-ui-control-*`, `--agent-ui-panel-*`, `--agent-ui-motion-*`, `--agent-ui-font-mono`, `--agent-ui-border-width`, `--agent-ui-focus-ring-*`, `--agent-ui-disabled-opacity`, and `--agent-ui-system-font-size`, add dark-mode contrast styling for `.ef-chat__mcp-select option`, and introduce no new public theme variables.
- React Native: `McpElicitationCard` and `McpStepUpAuthCard` reuse `ChatReactNativeTheme` tokens and accept host `theme` overrides; the default theme supplies `subtleSurfaceColor`, `warningColor`, `warningBackgroundColor`, and `dangerBackgroundColor` to maintain MCP card contrast.
