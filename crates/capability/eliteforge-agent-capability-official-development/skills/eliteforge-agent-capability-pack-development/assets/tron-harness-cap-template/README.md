# Tron 能力包模板资源

本目录是 Tron 可安装能力包生成器与完整模板的唯一维护源，随 `eliteforge-agent-capability-pack-development` 技能分发。

- `scripts/tron-cap.mjs`：生成入口，需要 Node.js 22+，支持 `--runtime native|wasm|declarative`、`--category`、`--with-agent`、`--with-avatars`。
- `template/`：所有运行层共用的基础项目模板（`skills/`、`ui/`、`mcp/`、`resources/`、`Makefile`、`AGENTS.md`、`README.md`）。
- `runtime-templates/native/`：Tier 3 原生侧车 Rust 模板（`native/`，固定 `eliteforge-agent-framework` `tag = "1.2.0"`）。
- `runtime-templates/wasm/`：Tier 2b `wasm32-wasip2` 组件 Rust 模板（`wasm-src/`，固定 `eliteforge-agent-framework` `tag = "1.2.0"`）。
- `optional-templates/avatars/`：可选 `--with-avatars` 默认头像资源（`avatars/default.svg`）。
- `docs/pack-contract.md`：能力包约定。
- `src/bin/validate-pack.rs`：使用 Framework 安装器校验 ZIP 的辅助工具。

按上级 `SKILL.md` 的命令生成项目，再填写业务内容。修改生成器或模板时直接编辑本目录；使用步骤变化时同步更新上级 `SKILL.md` 与 `metadata.version`。

更新后在 Framework 根目录执行 `make development-capability-check`，并实际生成 `native`、`wasm`、`declarative` 项目做静态校验与构建。
