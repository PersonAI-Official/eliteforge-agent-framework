# Agent UI 主题契约

以下路径以 Agent UI 仓库根目录为基准。npm 消费项目只能使用包的公开导出；`src/`、`primitives.css` 等仓库内部路径不是安装后可导入的接口。

## 源码与文档路由

| 模块 | 维护入口 | 对应文档 |
| --- | --- | --- |
| 全局色板、Markdown、代码高亮 | `packages/chat-theme/src/theme.scss` | 本契约；包 `exports` |
| 共用控件与审批按钮 | `packages/chat-theme/src/primitives.css`、`approval-actions.css` | A2UI/Composer 主题文档 |
| Chat 外观与挂点 | `packages/chat-{react,vue}/src/styles.css`、`packages/chat-core/src/{history-rail,annotations,mcp-cards}.css` 及两端组件 | `docs/integration-guide.md` |
| 独立输入区 | `packages/composer-core/src/styles.css`；两端 `Composer` | `docs/composer-theme.md`、`docs/composer-theme-tokens.json` |
| A2UI | `packages/a2ui-core/{components,defaults,statistics,shadcn}.css`；两端渲染器 | `docs/a2ui-theme.md`、`docs/a2ui-theme-tokens.json` |
| 动效 | `packages/motion-core/src/{index.ts,styles.css}`；两端 motion 入口 | `docs/motion.md`、`docs/motion-tokens.json` |
| 终端 | `packages/terminal/src/terminal/styles/`、`types/themes.ts`、`utils/themes.ts`、`index.ts` | `packages/terminal/README.md` |

## 样式加载与作用域

- Chat、Composer、A2UI 和 Terminal 的消费入口均为对应渲染包的 `styles.css`。Vite 构建提取 CSS，宿主应显式导入，不能只看源码中的 CSS import 就假设安装后的 JS 会加载全部样式。
- Chat 构建合入 Composer、history-rail、annotations、mcp-cards、Mermaid、共用 primitives 以及组件引用的 A2UI 样式；独立 Composer/A2UI 不要求宿主安装 Tailwind 或全局 chat-theme。
- `chat-theme` 根入口及 `styles.css` 都导出完整主题，另导出 `theme.scss`。它包含 `:root`、`html`、`body` 和全局控件规则，会影响宿主页面；已有设计系统应先评估，再决定引入或直接提供变量。
- 色板定义了默认/`light` 与 `matrix-dark`。`data-theme="dark"` 有 Markdown 规则，但没有完整的普通深色色板；宿主必须提供所需深色变量，不能承诺仅切属性即可得到完整深色主题。
- `motion-react` / `motion-vue` 没有 `./styles.css` 导出；其入口导入 `motion-core/styles.css` 策略样式。不要捏造框架包的 CSS 子路径。

## 变量继承

基础色使用 `--color-*`；Chat 使用 `--agent-ui-chat-*`；Markdown 和高亮使用 `--agent-ui-markdown-*`、`--agent-ui-syntax-*`。共享控件优先使用 `--agent-ui-font`、`--agent-ui-control-*`、`--agent-ui-panel-*`、`--agent-ui-gap` 等；Composer/A2UI 特有项分别使用 `--agent-ui-composer-*` / `--agent-ui-a2ui-*`。

公开接口包括变量引用及其回退，不仅包括根节点赋值。独立组件应允许从祖先继承；不能为了“列全变量”而在组件根节点给每项赋值。

## 结构挂点

| 范围 | `data-theme-part` | `data-theme-anchor` |
| --- | --- | --- |
| Chat 面板 | `chat` | `chat` |
| 对话历史索引 | `chat-history` | 无 |
| 用户/助手/系统通知 | `chat-message-user` / `chat-message-assistant` / `chat-message-system` | `chat-message` |
| 交付文件列表 | `chat-artifacts` | 无 |
| MCP Elicitation 卡片 | `mcp-elicitation-card` | 无 |
| MCP 补充授权卡片 | `mcp-step-up-auth-card` | 无 |
| Composer 根 | `composer` | `composer` |
| 输入框 | `chat-input` | `chat-input` |
| Chat 弹窗 | 按实际组件核对 | `dialog` |
| A2UI Surface | `a2ui` | 不假定存在同名 anchor |
| A2UI 组件 | `a2ui-<组件名称小写>` | 按渲染实现核对 |

React/Vue 对应节点保持一致；更细的 A2UI 挂点见主题文档。`data-theme-effect-layer="chat"` 是可选背景效果区域，使用 `pointer-events: none`，内容位于其上方。宿主负责效果生命周期和样式范围；公共包不接收或执行主题脚本。

交付文件列表使用 `.ef-chat__artifacts*` 与 `data-theme-part="chat-artifacts"`，复用 Chat 正文、次要文字、表面、边框、主色、焦点和危险色变量，以及 `--agent-ui-control-radius`、`--agent-ui-space-*`，不新增变量。Web 端卡片内的动作与失败重试是垂直居中的纯图标按钮；动作文案由按钮的 `aria-label` 提供，并仅在悬停或键盘聚焦时以 tooltip 显示。溢出菜单项保留可见文字，React 与 Vue 保持一致。宿主可覆盖 `artifactLabels` 文案和 `artifactStates` 状态，不需要新的主题 token。这套纯图标按钮与 tooltip 自 `1.0.0-preview.43` 起提供。

`ApprovalCard`（以及复用同一组合实现的 A2UI 审批卡片）题头直接从标题与工具名开始，不渲染左侧装饰图标；React 与 Vue 共用该渲染实现，React Native 原生映射同样不显示该图标。无图标题头自 `1.0.0-preview.43` 起提供。

## 消息辅助操作

自 `1.0.0-preview.43` 起，React/Vue 的用户消息和正文答复下方的复制、编辑、删除按钮及时间，在支持 hover 的精确指针设备上随对应消息悬停显示；键盘焦点进入消息或按钮时也显示。无 hover 或粗指针设备保持可见。操作行隐藏时保留原有占位，避免聊天内容跳动；只禁用隐藏行的鼠标命中，不移除按钮的键盘焦点能力。工作过程内的中间步骤不渲染这条操作行，只有最终答复保留；系统通知不使用此隐藏规则。

两端由消息组件的 `showActions` 参数（React `ChatBubble`、Vue `ChatBubble`）与 `styles.css` 中的消息操作行规则实现，不增加 JS 状态、动画或主题变量。`showActions={false}` 用于工作过程条目，使其不预留 24px 操作行高度，条目之间保持 6px 列表间距；其余消息仅改变显示策略，复制、编辑、删除及时间格式保持原行为。此行为从 `1.0.0-preview.4` 开始提供。

工作过程的摘要、分组和工具条目末尾的展开箭头，在支持 hover 的精确指针设备上仅在对应行悬停或获得键盘焦点时显示；无 hover 或粗指针设备保持可见。隐藏箭头时保留占位，不改变展开状态或点击范围。此行为从 `1.0.0-preview.4` 开始提供。

## 对话历史索引

`1.0.0-preview.12` 的 React/Vue 历史索引共用 `packages/chat-core/src/history-rail.css`，两端 `styles.css` 导入并随构建合并；它不是新增的 npm 样式入口。索引绝对定位在聊天左侧原有留白中，正文和输入框宽度不变。普通轮次是微点，当前轮次为短竖线；透明按钮提供较宽点击区域，悬停或聚焦显示单条问题与最多两行纯文本回复。预览不渲染链接、图片或 Mermaid，也不进入正文布局。

| 变量 | 默认值 / 用途 |
| --- | --- |
| `--agent-ui-chat-history-inset` | `2px`，距聊天左边缘 |
| `--agent-ui-chat-history-hit-width` | `16px`，透明点击区域宽度 |
| `--agent-ui-chat-history-step` | `12px`，轮次间距 / 按钮高度 |
| `--agent-ui-chat-history-dot-size` | `3px`，微点直径和竖线宽度 |
| `--agent-ui-chat-history-active-size` | `9px`，当前竖线高度 |
| `--agent-ui-chat-history-color` | 次要文字色混合 65% 不透明度 |
| `--agent-ui-chat-history-active-color` | 聊天正文色，宿主可改为主题强调色 |
| `--agent-ui-chat-history-preview-width` | `260px`，同时受聊天容器宽度约束 |
| `--agent-ui-chat-history-preview-shadow` | `0 4px 16px rgb(0 0 0 / 10%)` |
| `--agent-ui-chat-history-preview-font-size` | `13px`，问题摘要字号 |
| `--agent-ui-chat-history-preview-detail-font-size` | `12px`，回复摘要字号 |

变量可从宿主祖先继承；预览复用 Chat 的表面、边框、正文和次要文字色，以及通用间距、圆角和焦点变量。调整点击宽度时保持它落在宿主现有留白内，不通过增大正文 padding 容纳索引。

索引高度受聊天内容区约束，长对话只在索引内部滚动，当前位置跟随正文。方向键、Home / End 移动焦点，Enter / 空格定位，Escape 关闭预览。跳转仅滚动正文容器，不带动页面或宿主祖先；MotionProvider 的 reduced/off 策略和系统减少动效偏好关闭平滑跳转及微点过渡。消费方升级到 `1.0.0-preview.12` 后生效。

## A2UI 与 Composer

A2UI 的 `components.css` 汇入 shadcn、defaults、statistics 和共享 primitives，两端使用同一入口。图表、迷你趋势图的 stroke/fill/图例必须使用同一系列变量；阈值条保留成功、警告、错误色。SVG 数据坐标是结构，线宽、点半径、轴字号是主题。

技能标签必须沿用输入框的字体与尺寸，保证覆盖层和光标对齐；旧的 `--agent-ui-composer-skill-font-size`、`--agent-ui-composer-skill-max-width` 不再生效。Composer 两端共用 core 样式，保留 `composer` 与 `chat-input` 的 part/anchor。调整尺寸或聚焦样式时，同时检查独立输入区和 Chat 内嵌输入区，不能只在 Chat 祖先存在时生效。

## 动效

宿主通过 `MotionProvider` 提供 `MotionConfig`，负责偏好持久化。参数优先级为效果配置、通用配置、效果专用 CSS 变量、通用 CSS 变量、回退值。变量完整定义见 motion 索引，保留旧控件 transition 与 A2UI spinner/skeleton 覆盖入口。

祖先 `off` / `reduced` 不得被子 Provider 重新开启；页面隐藏会取消出现效果并停止 Provider 内 CSS 动画。只在 `preset` / `replayKey` 改变时重播，普通内容和配置变化不重建表单。自定义 effects 需取消自身动画、显示最终内容并局部清理，不能清理宿主所有动画。

## 终端

终端语义变量为 `--ai-terminal-primary`（文本）、`--ai-terminal-secondary`（背景）、`--ai-terminal-card-background`、`--ai-terminal-border`。初始化通过 `terminalOptions.themeTokens` 设置，类型为 `TerminalThemeTokenOverrides`；`ansi` 可覆盖 xterm 原生调色板。

`setThemeTokens()` 合并覆盖并刷新；`resetTheme()` 清除显式语义/ANSI 覆盖、恢复 CSS 解析；`refreshTheme()` 将当前容器解析后的颜色同步到 xterm。宿主切换样式后按需要调用刷新，不能只检查 DOM 卡片而遗漏画布。参数颜色必须是浏览器可解析的 CSS 颜色值。

终端 `1.0.0-preview.3` 的实例控制方法 `clear()`、`getSelection()`、`focus()` 不重建终端，也不改变主题或语言；调整相关实现时保留这一行为。主题验收可在清屏和重新聚焦后继续检查 DOM 与 xterm 配色。

## Compaction disclosure (since 1.0.0-preview.5)

React and Vue share `.ef-chat__compaction-details` and `.ef-chat__compaction-blocks`
from `chat-theme/src/primitives.css`. Native `details/summary` provides keyboard
activation and expanded state. Contents are a plain list without another card.
Text inherits `--agent-ui-chat-text`, focus uses `--agent-ui-chat-focus`, both
resolved from existing public color tokens. Spacing uses `--agent-ui-space-1`,
`--agent-ui-space-2`, `--agent-ui-space-4` with 4/8/16px fallbacks. No motion added.

### 图片附件与历史回放

图片附件和结构化历史中的 `Media` 图片默认使用紧凑缩略图，点击后通过 ChatPanel 的图片预览层查看原图，可用关闭按钮或 Escape 退出。批注图片保留原始 URL、内容和元数据，不把缩略图尺寸传给模型，也不修改历史记录。实时附件与重新加载的历史使用相同的尺寸变量。

- `--agent-ui-chat-image-thumbnail-width`：默认 `112px`。
- `--agent-ui-chat-image-thumbnail-height`：默认 `80px`。
- `--agent-ui-chat-image-thumbnail-radius`：默认 `10px`。

这些变量可以从宿主容器继承；历史图片入口提供 `data-theme-part="chat-image-thumbnail"`。普通媒体图片采用同样的紧凑展示。此行为自 `1.0.0-preview.43` 起提供。

用户历史图片与实时附件归入对应用户消息组，缩略图位于消息正文上方并沿右边缘对齐；多张图片自动换行，点击仍打开原图预览。助手和系统消息不使用用户消息的右对齐分组。

批注弹层挂到 body 时复制来源聊天的主题颜色；保存按钮使用 `--agent-ui-chat-primary` / `--agent-ui-chat-on-primary`（回退到宿主 `--color-primary` / `--color-on-primary`），悬停混合主题色，禁用态不触发悬停变化。

### 聊天扩展内容区

自 `1.0.0-preview.43` 起，React/Vue 的聊天扩展内容使用两个稳定布局挂点：`.ef-chat__message-addon` 位于每条经 `ChatBubble` 渲染的普通消息（含 `SYSTEM` 通知消息；工作过程消息、异步任务通知与交互回执除外）操作行之后（`data-message-id` 标识所属消息），`.ef-chat__tool-result` 位于工具卡标题行下方（`data-tool-result-view="host"`）。两者只提供 `min-width: 0`、`max-width: 100%`、`align-self: stretch` 等布局约束，复用既有 `--agent-ui-chat-*` / `--agent-ui-*` 变量，不新增主题变量；宿主自定义卡片应自行使用这些变量，不依赖内部 DOM 层级。React 通过 `renderToolResult` / `renderMessageAddon`，Vue 通过 `#tool-result` / `#toolResult` 与 `#message-addon` / `#messageAddon` 接入（驼峰别名优先），详见 `docs/integration-guide.md` 与对接 skill 的宿主运行契约。

### MCP 交互卡片（since 1.0.0-preview.46，1.0.0-preview.47 完善）

React 与 Vue 的 `McpElicitationCard` 和 `McpStepUpAuthCard` 共用 `packages/chat-core/src/mcp-cards.css`（由两端 `styles.css` 导入并随构建合并，不是独立 npm 样式入口）；`packages/chat-theme/src/primitives.css` 已将 `.ef-chat__mcp-card` 纳入 scoped `:where(...)` 基础控件与减少动效规则，独立渲染或嵌套在 `.ef-chat` 中均可继承变量。

- 挂点：`data-theme-part="mcp-elicitation-card"`（含 `data-mode="form" | "url"`）与 `data-theme-part="mcp-step-up-auth-card"`。
- 题头规范：无左侧装饰图标；`McpElicitationCard` 统一显示标题，不渲染 `MCP` 或模式标签，URL 模式不渲染冗余安全提示文本；`McpStepUpAuthCard` 仅保留 `403 insufficient_scope` 警告徽章（不渲染 `MCP` 标签）。
- 动效策略：`McpElicitationCard` 与 `McpStepUpAuthCard` 使用 `<AgentMotion preset="enter" replayKey={request.id}>` 呈现入场动效（不使用原生 CSS 入场动画），避免切换标签页可见性时重播动画，并遵循 `MotionProvider` 与减少动效策略。
- 容器查询与变量复用：`.ef-chat__mcp-card` 自声明 `container: ef-mcp-card / inline-size`，在窄栏/侧边聊天（`<= 520px`）自动切换为单列堆叠；组件内通过私有作用域 `--_mcp-*` 别名按 `--agent-ui-chat-*` → `--agent-ui-chat-*-color` → `--color-*` 链式回退解析颜色（嵌套于 `.ef-chat` 内或独立渲染表现一致，不在组件根节点覆写公开 `--agent-ui-chat-*`），并复用 `--agent-ui-control-*`、`--agent-ui-panel-*`、`--agent-ui-motion-*`、`--agent-ui-font-mono`、`--agent-ui-border-width`、`--agent-ui-focus-ring-*`、`--agent-ui-disabled-opacity`、`--agent-ui-system-font-size`，同时为 `.ef-chat__mcp-select option` 提供深色模式对比度样式，不新增公开主题变量。
- React Native：`McpElicitationCard` 与 `McpStepUpAuthCard` 复用 `ChatReactNativeTheme` 令牌并支持宿主传入 `theme` 覆盖；默认主题提供 `subtleSurfaceColor`、`warningColor`、`warningBackgroundColor` 与 `dangerBackgroundColor` 以确保 MCP 卡片对比度。
