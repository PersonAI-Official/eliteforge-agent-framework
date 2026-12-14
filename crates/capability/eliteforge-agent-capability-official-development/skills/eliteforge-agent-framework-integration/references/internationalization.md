# Framework 国际化

Framework 不依赖特定 i18n 库，也不自行决定用户语言。宿主选择 BCP 47 locale，并在每轮请求中传递：

```rust,ignore
let request = RunRequest::new("session-1", input).with_locale("zh-CN");
```

Framework 和插件向外提供稳定语义。有限类型使用枚举；开放标识使用稳定字符串。工具名、插件 ID、协议字段、存储值、错误码和模型名不翻译，也不用于存储展示文案。

## 翻译范围

- **宿主界面文案：** 自动路由名、上下文来源名、压缩策略通过 key 交给宿主解析。
- **框架生成的错误：** 用 `AgentError::I18n(I18nMessage::new("plugin.id.error.key").with_arg("name", value))` 表示；宿主按 locale 翻译。`Display` 会产生带 `__i18n__` 前缀的 key/参数传输编码，供旧字符串边界解码，不是最终文案。
- **工具与工具分类文案：** 内置工具名称、工具描述、参数说明与 `ToolCategory::named(...)` 分类名统一使用英文，不参与多语言切换；`tool-display.json`（UI 展示）与 `model-tool-display.json`（模型提示词）均采用扁平结构，不携带 `defaultLocale` 或 locale 键。
- **插件默认模型指令：** `agent.goal-judge`、`memory.context-summary`、`skills.guidance` 和 `a2ui.guidance` 统一使用英文，不随 `RunContext.locale` 切换。宿主可通过 `ManagedDeveloperPrompts` 覆盖正文，须提供本轮所需的全部 key。
- **宿主系统指令：** 由宿主在装配上下文时选择完整、自然语言的指令正文。错误 key 不会自动变成模型可读的指令。

工具资源使用 Framework 的扁平 `tool-display.json` / `model-tool-display.json` 格式：`tools` 按稳定工具 ID 对应英文 `name`/`description`，`parameters` 和 `toolParameters` 按 JSON Pointer 对应 schema 字段说明。界面 `display` 与模型侧 `model_display` 各自独立加载；模型请求只使用 `model_display`。

## 不翻译的内容

用户输入、模型生成内容、协议与持久化标识、枚举序列化值、供应商原始错误、代码注释、文档和测试数据不是 Framework 生成的界面文案。供应商错误可保留为原始参数，并为 Framework 自己撰写的包装说明使用 key。日志保留稳定事件码和结构化字段，不根据用户语言改写；要呈现给用户时由界面层翻译。

`AgentError::Run`、`ToolError::Failed` 等低层自由文本属于诊断/模型反馈，不能直接当作用户界面文案；界面应按稳定错误类别显示本地化通用提示。具体产品提示由 Framework 或插件使用 `AgentError::I18n` 返回。

插件 key 使用插件自己的命名空间，例如 `plugin.example.error.item_not_found`。同一 key 在各 locale 中保持语义一致，参数名保持稳定；不要把翻译文案放入业务 ID。
