---
name: tron-capability-pack-publish
description: Guide installing a Tron capability pack ZIP locally into Tron (UI import, HTTP API, queue state, enablement, permissions, verification) and publishing it to the official tron-market GitHub registry (GitHub Release, packs/<packId>.json, tier gate, local validation, PR workflow, and index sync). Use after building a capability pack ZIP with eliteforge-agent-capability-pack-development.
metadata:
  version: 1.0.0
---

# Tron 能力包本地安装与上线 `tron-market` 指南

本技能覆盖能力包构建完成后的两个交付环节：

1. **本地安装到 Tron**：把构建好的 `.zip` 导入本地 Tron 实例，确认队列执行、启用、权限授权、界面与工具生效。
2. **上线商店 `tron-market`**：在自己的 GitHub 仓库发布 Release `.zip`，向 `PersonAI-Official/tron-market` 提交 `packs/<packId>.json` PR，通过安全与运行层闸门后由 CI 自动同步进 `index.json`。

构建项目与打包 ZIP 请先使用 `eliteforge-agent-capability-pack-development` 技能。

## 上游源码与参考仓库（GitHub）

- **`tron-market` 商店索引仓库**：https://github.com/PersonAI-Official/tron-market
- **`Tron-Harness` 宿主仓库**：https://github.com/PersonAI-Official/Tron-Harness（本地安装路由见 `tron-backend/src/adapters/inbound/http/capabilities.rs`、`capabilities/center.rs`、`capabilities/queue.rs`、`capabilities/surfaces.rs`）
- **`eliteforge-agent-framework`**：https://github.com/PersonAI-Official/eliteforge-agent-framework（清单与安装器校验）

---

## 一、交付前预检（本地与商店共用）

1. 确认已产出版本化 `.zip`（`<= 128 MiB`），且 ZIP 根目录存在 `manifest.json`（`manifest_version: 1`）与 `checksums.json`。
2. （可选）使用 Framework 真实安装器做离线校验：在 `eliteforge-agent-capability-pack-development` 技能的 `assets/tron-harness-cap-template/` 目录执行：

   ```sh
   cargo run --locked --bin validate-pack -- /absolute/path/to/pack.zip
   ```

3. 确认运行层与包内产物一致：
   - **Tier 2a（`declarative`）**：`platform: "any"`、`runtime: "declarative"`，无 `backend`，ZIP 内无任何原生二进制（`.exe`/`.dylib`/`.so`/`.dll` 及 ELF/Mach-O/PE 文件头）。
   - **Tier 2b（`wasm`）**：`platform: "any"`、`runtime: "wasm"`、`backend.kind: "wasm"`，声明的 `.wasm` 模块在 ZIP 中存在且以 `\x00asm` 开头，ZIP 内无任何原生二进制。
   - **Tier 3（`native`）**：`platform: "<os>-<arch>"`、`runtime: "native"`、`backend.executables` 包含派生的 `platformKey`，且 ZIP 中包含对应可执行文件。
4. 确认包内没有调试凭据、私钥或未声明的本地路径；所有资源、技能、`tron/surfaces.json`、`tron/agents.json`、`tron/avatars.json`、`tron/navigation.json` 均已列入 `manifest.resources` 或 `manifest.skills`。

---

## 二、本地安装到 Tron

### 方式 A：通过桌面端界面（推荐日常调试）

1. 打开 Tron → **设置 → 能力包**，选择本地导入并上传构建好的 `.zip`。
2. 若当前有 Agent 正在运行，导入任务会进入能力操作队列（`pending`），等待所有外部/内部 Agent 空闲后自动执行；空闲时会立即执行并返回结果。
3. 安装成功后核对：
   - 包出现在能力包列表且 `enabled: true`（`effective: true`）。
   - `tron/surfaces.json` 声明的插槽、菜单（`tron/navigation.json`）、专属 Agent（`tron/agents.json`）、头像（`tron/avatars.json`）正常呈现。
   - 涉及 `host.*` 敏感权限时，界面首次调用会弹授权确认框；用户同意后授权持久化在服务端。
   - Agent 需要显式获得该包的工具/技能授权（尤其是 `isolatePackCapabilities: true` 时）。

### 方式 B：通过本地 HTTP API（适合脚本与 Agent 自动化）

假设本地 Tron 后端地址为 `<BASE_URL>`（遵循用户当前运行实例，不要硬编码端口或绕过鉴权）：

1. **导入 ZIP**（`multipart/form-data`，字段名必须为 `file`，上限 `128 MiB`）：

   ```sh
   curl -sS -X POST "<BASE_URL>/api/v1/capabilities/packs/import" \
     -F "file=@/absolute/path/to/<packId>-<version>-<target>.zip"
   ```

   响应 `data` 字段包含：`packId`、`version`、`enabled`、`itemId`、`status`（`succeeded` / `failed` / `pending`）、`error`。

2. **若 `status` 为 `pending`，轮询队列状态**：

   ```sh
   curl -sS "<BASE_URL>/api/v1/capabilities/queue"
   ```

   在 `items`（执行中/排队中）与 `log`（已完成，含 `succeeded`、`error`、`errorCode`）中按 `itemId` 查看结果。

3. **确认已安装状态与工具目录**：

   ```sh
   curl -sS "<BASE_URL>/api/v1/capabilities/packs?id=<packId>"
   curl -sS "<BASE_URL>/api/v1/capabilities/packs/<packId>/tools"
   curl -sS "<BASE_URL>/api/v1/capabilities/surfaces"
   ```

4. **启用 / 停用 / 升级 / 卸载**：
   - 启用或停用：`PUT /api/v1/capabilities/packs/<packId>/enabled`，JSON 体 `{"enabled": true|false, "force": false}`（停用被其他已启用包依赖时会返回 `409`）。
   - 升级：保持 `manifest.id` 不变，递增 SemVer `version`，重新走 `import`（仅改 ZIP 文件名不算升级）。
   - 卸载：`DELETE /api/v1/capabilities/packs/<packId>?force=false`。
   - 仅当包声明了非 `null` 的 `config_schema` 时，可通过 `GET/PUT/DELETE /api/v1/capabilities/packs/<packId>/configuration` 读写/重置配置。
   - 查看或更新界面 `host.*` 授权：`GET/PUT /api/v1/capabilities/packs/<packId>/permissions`。

5. **常见本地导入失败排查**：
   - `CAPABILITY_IMPORT_REJECTED`（409）：清单/校验和/`tron/*.json` 校验失败、导航编码非法或与内置/其他包冲突、专属 Agent 最终编码冲突、头像格式/大小越界。
   - `CAPABILITY_QUEUE_FULL`（409）：队列已满，先查看 `/api/v1/capabilities/queue`。
   - `CAPABILITY_PACKAGE_TOO_LARGE`（413）：ZIP 超过 `128 MiB`。
   - **重要**：未向用户确认前，不要擅自使用 `force=true` 强行停用或卸载被依赖的包。

### 方式 C：从 GitHub 仓库直接预览/安装（上线 `tron-market` 前验证）

Tron 能力中心也支持在发布市场前直接检查 GitHub 仓库（`POST /api/v1/capabilities/center/github/inspect`），或通过能力中心刷新索引（`POST /api/v1/capabilities/center/refresh`）拉取已合并到 `tron-market` 的版本。

---

## 三、上线到 `tron-market` 商店

完整字段、运行层闸门与 CI 机制见 [tron-market 规范](references/tron-market-schema.md)。

### 第 1 步：在你的 GitHub 仓库发布 Release

1. 仓库必须是公开可访问的 GitHub 仓库（例如 `alice/tron-pack-weather`），且至少包含一个**非 draft** 的 GitHub Release（默认只索引正式 release；预发布需显式设置 `includePrereleases: true`）。
2. 上传构建好的 `.zip` 到 Release Assets（单包 `<= 128 MiB`）。推荐同时上传 `SHA256SUMS`（`sha256sum *.zip > SHA256SUMS`），CI 会校验 GitHub API `digest` 与 `SHA256SUMS` 是否与实际下载字节一致。
3. 若仓库会在同一个 Release 下发布多个平台包（如 `macos-aarch64` / `windows-x86_64` / `linux-x86_64` / `wsl-x86_64`），建议文件名使用统一前缀（如 `<packId>-<version>.zip`）并在登记 JSON 中配置 `assetNamePrefix`。

### 第 2 步：Fork `PersonAI-Official/tron-market` 并新增 `packs/<packId>.json`

1. 只新增 `packs/<packId>.json`（文件名必须与 `packId` 完全一致）。
2. **不要手动编辑 `index.json`**，它由 CI 自动生成。
3. 第三方提交规则：
   - `"source"` 必须为 `"third_party"`（`"official"` 仅限 `PersonAI-Official` 组织仓库）。
   - `packId` 匹配 `^[A-Za-z0-9._-]+$`，不以 `.` 开头，长度 `1..=128`，**不能使用保留前缀 `tron.*` 或 `framework.*`**，且不能与 `tron.harness` 冲突。
   - `readmeUrl` 若填写，必须以 `https://raw.githubusercontent.com/<owner>/<repo>/` 开头且可正常访问。
   - 必须填写权威字段 `platform` 与 `runtime`；`platformScope` 与 `platforms` 可省略（CI 会自动派生；若填写则必须与派生值完全一致）。

`declarative` / `wasm` 示例：

```json
{
  "packId": "alice.weather",
  "name": "Weather Tools",
  "description": "Query live weather forecasts and alerts.",
  "repo": "alice/tron-pack-weather",
  "source": "third_party",
  "category": "productivity",
  "author": "alice",
  "readmeUrl": "https://raw.githubusercontent.com/alice/tron-pack-weather/main/README.md",
  "platform": "any",
  "runtime": "declarative"
}
```

### 第 3 步：本地校验

在 `tron-market` 克隆根目录运行：

```sh
python3 scripts/validate_packs.py
# 可选：联网核对上游仓库、readmeUrl、GitHub Release 与 ZIP（建议设置 GITHUB_TOKEN）
python3 scripts/validate_packs.py --verify-remote
```

若只需校验单个新增文件，可将文件名写入临时列表文件后使用 `--packs-dir packs --only-list <list.txt>`（`validate_packs.py` 单 PR 默认最多校验 10 个新条目）。

### 第 4 步：提交 PR 并等待门禁与索引同步

1. 提交只包含新增 `packs/<packId>.json` 的 PR，按 `.github/PULL_REQUEST_TEMPLATE.md` 如实勾选清单。
2. CI 自动执行：
   - `pr-check.yml`：无特权离线静态 schema 校验。
   - `pr-gate.yml`：可信 `main` 上拉取 PR 的 `packs/*.json` 数据，联网校验上游仓库、`readmeUrl`、Release `.zip`、内置 `manifest.json`、SHA-256 与运行层闸门（含 native 二进制头扫描）。
   - `pr-automerge.yml`：maintainer approve 最新提交、检查全绿且 PR 仅包含新增 `packs/*.json` 时自动 squash 合并。**`runtime: "native"` 包永远不会自动合并**，必须在 PR 中说明使用原生层的原因（键鼠/截图/本地沙箱/硬件/GPU 等），由 maintainer 人工确认合并。
3. 合并后，`build-index.yml` 每 12 小时（或手动 `workflow_dispatch`）重建 `index.json`（URL：`https://raw.githubusercontent.com/PersonAI-Official/tron-market/main/index.json`）。
4. **后续发版无需再提 PR**：在你的仓库发布新 GitHub Release（保持 `manifest.id` 不变、提升 `version`），`build-index.yml` 会在下次同步时自动收录。

---

## 四、执行边界与汇报要求

- 未经用户明确授权，不要代为推送远端仓库、创建公开 GitHub Release、向 `PersonAI-Official/tron-market` 发起 PR，或对本地 Tron 强制停用/卸载（`force=true`）。
- 汇报时明确区分：**静态校验通过**、**本地导入/启用成功**、**`validate_packs.py --verify-remote` 通过**、**PR 已合并/已进入 `index.json`**，未实际执行的步骤如实标注未验证。
