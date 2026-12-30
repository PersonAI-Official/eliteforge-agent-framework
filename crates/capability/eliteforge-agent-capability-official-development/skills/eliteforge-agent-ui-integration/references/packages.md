# Package Selection, Installation, and Styles

## Package Selection

All package suffixes in the table share the `@personai/agent-ui-` prefix.

| Purpose | Package Suffix | Entry Points |
| --- | --- | --- |
| React / Vue chat | `chat-react` / `chat-vue`, `chat-core` | `ChatRuntimeWindow`, `ChatPanel`, `ChatWindow`, `ChatAdapter`, `McpElicitationCard`, `McpStepUpAuthCard` |
| Optional global theme | `chat-theme` | Root entry, `styles.css`, or `theme.scss` |
| Standalone composer | `composer-react` / `composer-vue` | `Composer`; core types re-exported by renderer package |
| Shared composer types and helpers | `composer-core` | Import directly when needed; renderer packages depend on it |
| Standalone A2UI | `a2ui-core` + `a2ui-react` / `a2ui-vue` | `A2UIClient`, `A2UISurface` |
| Custom motion | `motion-react` / `motion-vue` | `MotionProvider`, `AgentMotion`, `useMotion` |
| Shared motion defaults and policy CSS | `motion-core` | Depended on by framework motion packages |
| Browser terminal | `terminal` | `initTerminal`, `TerminalTransport`, `AITransport` |
| React Native chat | `chat-react-native` | `ChatPanel`, `MessageList`, `MessageBubble`, `ToolCard`, `WorkRail`, `ApprovalCard`, `Composer`, `McpElicitationCard`, `McpStepUpAuthCard` |
| React Native A2UI | `a2ui-react-native` | `A2UISurface`, `A2UIRenderer` |

Chat and A2UI framework packages also re-export `MotionProvider` and related motion APIs, so you do not need to install the framework motion package solely for the provider. When importing directly from any package, declare it in the host manifest instead of relying on accidental hoisting.

## Installing a Unified Version

Configure the scoped registry in the host project without replacing registries for other scopes:

```ini
@personai:registry=https://registry.npmjs.org/
```

Current baseline (`1.0.0-preview.55`) React chat example:

```sh
npm install --save-exact @personai/agent-ui-chat-react@1.0.0-preview.55 @personai/agent-ui-chat-core@1.0.0-preview.55
```

For Vue, replace `chat-react` with `chat-vue`. For React Native, use `chat-react-native` with `chat-core/headless` (peers are `react`/`react-native`, with no CSS entry point). If you need the full global theme, install the matching version of `chat-theme`; select other packages from the table above. All packages are ESM, and the bundler must handle CSS imports.

Current React packages require React `^19.2.5` (Chat also requires `react-dom` in the same range); Vue Chat/Composer/Motion require Vue `^3.5.18`, and A2UI Vue requires `^3.5.0`. Check target package metadata for icon, Markdown, and terminal xterm peer dependencies; do not ignore peer conflicts by default.

The terminal currently depends on xterm `5.5.0`, and its install script `scripts/patch-xterm-ime.mjs` patches the resolved xterm files for IME support. If the host package manager restricts install scripts, review the package, allow its script per host policy, and rebuild the dependency; do not silently skip it and claim terminal IME is verified.

Verify versions, dependencies, and installation source:

```sh
npm view @personai/agent-ui-chat-react@1.0.0-preview.55 version peerDependencies exports --json --registry=https://registry.npmjs.org/
npm ls --all
```

`latest` points to the most recent release or prerelease by default, and extra tags such as `next` may also exist; both are moving tags and do not guarantee version consistency. Inspect all Agent UI entries in the lockfile, including transitive dependencies, confirming versions match, no `link: true` or `file:` entries exist, and resolved URLs point to public npm tarballs; then check the `realpath` of installed packages.

When migrating from local dependencies, clean up manifests/lockfiles, bundler aliases, TS paths, prepare/build scripts, and leftover `.agent-deps` symlinks. Delete only the symlinks themselves, never the source repository they target. Workspace links inside the Agent UI monorepo itself are outside the scope of host migration.

## Style Entry Points

```ts
// Pick based on the modules actually used; do not mix frameworks.
import '@personai/agent-ui-chat-react/styles.css';
// Standalone composer: @personai/agent-ui-composer-react/styles.css
// Standalone A2UI: @personai/agent-ui-a2ui-react/styles.css
// Terminal: @personai/agent-ui-terminal/styles.css
```

Vue uses the matching `-vue/styles.css` entry points. Chat already bundles the Composer, A2UI, and other styles it uses, so do not manually chain relative repository paths.

When using the full global theme, import `@personai/agent-ui-chat-theme` first, then component CSS, and finally host overrides. It includes root palettes and global rules for `html`/`body`; hosts with an existing design system can supply variables themselves without loading the global theme. Standalone Composer and A2UI ship local fallback defaults and do not require Tailwind.

`motion-react` / `motion-vue` load `motion-core/styles.css` from their package entries and do not expose a public `styles.css` subpath. Do not import `src/`, `dist/`, or internal core CSS files omitted from `exports`.

## Minimal React Verification

```tsx
import { ChatRuntimeWindow } from '@personai/agent-ui-chat-react';
import { createMockChatAdapter } from '@personai/agent-ui-chat-core';
import '@personai/agent-ui-chat-react/styles.css';

const adapter = createMockChatAdapter();
export function ChatPage() {
  return <ChatRuntimeWindow adapter={adapter} config={{ floating: false }} />;
}
```

This uses an in-memory mock: it does not persist business data or prove backend connectivity. Replace the adapter for real integration and keep the adapter instance stable.

Source navigation: `packages/*/package.json`, each package's `src/index.ts`, package READMEs, and `docs/integration-guide.md`. When integrating from npm, read declarations from the installed version first; do not assume the host contains these source directories.
