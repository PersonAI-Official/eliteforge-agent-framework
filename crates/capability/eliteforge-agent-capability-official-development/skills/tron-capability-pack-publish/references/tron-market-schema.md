# `tron-market` 登记规范与闸门细节

依据 `https://github.com/PersonAI-Official/tron-market` 的 `README.md`、`categories.json`、`scripts/market_lib.py`、`scripts/validate_packs.py` 与 `.github/PULL_REQUEST_TEMPLATE.md`。

## 1. `packs/<packId>.json` 字段

| 字段 | 必填 | 规则 |
| --- | --- | --- |
| `packId` | 是 | 文件名必须为 `<packId>.json`；匹配 `^[A-Za-z0-9._-]+$`，不以 `.` 开头，长度 `1..=128`；不能为 `tron.harness`；`third_party` 禁用前缀 `tron.*`、`framework.*` |
| `name` | 是 | 非空字符串 |
| `description` | 否 | 字符串（建议简洁描述能力用途） |
| `repo` | 是 | `<owner>/<repo>`，对应公开 GitHub 仓库 |
| `source` | 是 | `third_party`（社区）或 `official`（仅限 `PersonAI-Official` 组织） |
| `category` | 否 | 非空字符串或 `null`；默认分类见 `categories.json`：`automation`、`development`、`knowledge`、`productivity`、`tools` |
| `author` | 否 | 字符串，缺省取 `repo` 的 `owner` |
| `readmeUrl` | 否 | 若填写，必须以 `https://raw.githubusercontent.com/<owner>/<repo>/` 开头且可访问（`<= 1 MiB`） |
| `platform` | 是 | `"any"` 或 `<os>-<arch>`；`os` ∈ `macos`/`windows`/`linux`/`wsl`，`arch` 匹配 `^[a-z0-9_]+$`（如 `aarch64`、`x86_64`） |
| `runtime` | 是 | `declarative` / `wasm` / `native`；`declarative` 与 `wasm` 必须 `platform: "any"`，`native` 必须具体 `<os>-<arch>` |
| `platformScope` | 否 | 兼容投影（CI 自动派生）；若填写必须等于派生值（`universal` / `platform_specific`） |
| `platforms` | 否 | 兼容投影（CI 自动派生）；若填写必须与 `{ os, arch, platformKey }` 列表完全一致 |
| `assetNamePrefix` | 否 | 同一个 Release 发布多个平台 ZIP 时，按文件名前缀预过滤资产 |
| `includePrereleases` | 否 | 布尔值，默认 `false` |

## 2. `platformKey` 派生规则

`wsl` 运行 Linux 二进制，因此其 `platformKey` 使用 `linux`：

| `platform` | 派生 `platformScope` | 派生 `platforms[0]` |
| --- | --- | --- |
| `any` | `universal` | `[]`（空数组） |
| `macos-aarch64` | `platform_specific` | `{ "os": "macos", "arch": "aarch64", "platformKey": "aarch64-macos" }` |
| `windows-x86_64` | `platform_specific` | `{ "os": "windows", "arch": "x86_64", "platformKey": "x86_64-windows" }` |
| `linux-x86_64` | `platform_specific` | `{ "os": "linux", "arch": "x86_64", "platformKey": "x86_64-linux" }` |
| `wsl-x86_64` | `platform_specific` | `{ "os": "wsl", "arch": "x86_64", "platformKey": "x86_64-linux" }` |

## 3. ZIP 运行层闸门（`scripts/market_lib.py`）

CI 会真实下载 Release `.zip` 并校验：

- 文件大小 `<= 128 MiB`，合法 ZIP，根目录包含 `manifest.json`（`manifest_version: 1`，`<= 1 MiB`）。
- `manifest.id` 等于 `packId`；若 `manifest` 声明了 `platform`/`runtime`，必须与登记文件完全一致。
- 下载链接必须是 `https://github.com/<owner>/<repo>/releases/download/.../*.zip`。
- 若 Release 提供 GitHub API `digest`（`sha256:...`）或名为 `SHA256SUMS` 的资产，实际下载字节的 SHA-256 必须全部匹配。
- **二进制扫描（`platform: "any"`）**：检查所有条目的后缀（`.exe`、`.dylib`、`.so`、`.dll`）与文件头（ELF `\x7fELF`、Mach-O、PE `MZ...PE\0\0`），改扩展名也无法绕过。
- **`declarative`**：`manifest.backend` 必须不存在。
- **`wasm`**：`manifest.backend.kind == "wasm"`，`module` 为安全相对 `.wasm` 路径、存在于 ZIP 中且前 4 字节为 `0061736d`（`\x00asm`）。
- **`native`**：`manifest.backend.kind` 为 `"native"` 或省略，`backend.executables` 包含派生 `platformKey`，且指向安全相对路径并存在于 ZIP 中。

## 4. `native` 包示例

```json
{
  "packId": "alice.screen-tools.macos-aarch64",
  "name": "Screen Tools · macOS (Apple Silicon)",
  "description": "Screenshot and keyboard automation for macOS.",
  "repo": "alice/tron-pack-screen-tools",
  "source": "third_party",
  "category": "automation",
  "author": "alice",
  "readmeUrl": "https://raw.githubusercontent.com/alice/tron-pack-screen-tools/main/README.md",
  "platform": "macos-aarch64",
  "runtime": "native",
  "assetNamePrefix": "alice.screen-tools.macos-aarch64-"
}
```

## 5. CI 流程一览

| 工作流 | 作用 |
| --- | --- |
| `.github/workflows/pr-check.yml` | PR 上执行无特权离线静态 schema 校验 |
| `.github/workflows/pr-gate.yml` | 可信 `main` 校验 PR 数据、上游仓库、Release `.zip` 与二进制闸门 |
| `.github/workflows/pr-guard.yml` | 定时检查脚本篡改或被跳过的检查 |
| `.github/workflows/pr-automerge.yml` | 审核通过且检查全绿时自动合并纯新增 `packs/*.json` PR（**`native` 除外**，必须人工合并） |
| `.github/workflows/build-index.yml` | 每 12 小时（及手动触发）重新生成 `index.json` |
