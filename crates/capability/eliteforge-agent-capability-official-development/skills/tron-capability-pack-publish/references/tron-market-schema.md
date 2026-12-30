# `tron-market` Registry Schema and Gate Details

Based on `README.md`, `categories.json`, `scripts/market_lib.py`, `scripts/validate_packs.py`, and `.github/PULL_REQUEST_TEMPLATE.md` in `https://github.com/PersonAI-Official/tron-market`.

## 1. `packs/<packId>.json` Fields

| Field | Required | Rules |
| --- | --- | --- |
| `packId` | Yes | Filename must be `<packId>.json`; matches `^[A-Za-z0-9._-]+$`, must not start with `.`, length `1..=128`; cannot be `tron.harness`; `third_party` forbids prefixes `tron.*` and `framework.*` |
| `name` | Yes | Non-empty string |
| `description` | No | String (concise summary of the pack's purpose is recommended) |
| `repo` | Yes | `<owner>/<repo>` pointing to a public GitHub repository |
| `source` | Yes | `third_party` (community) or `official` (`PersonAI-Official` organization only) |
| `category` | No | Non-empty string or `null`; default categories in `categories.json`: `automation`, `development`, `knowledge`, `productivity`, `tools` |
| `author` | No | String; defaults to the `repo` owner |
| `readmeUrl` | No | If provided, must start with `https://raw.githubusercontent.com/<owner>/<repo>/` and be reachable (`<= 1 MiB`) |
| `platform` | Yes | `"any"` or `<os>-<arch>`; `os` ∈ `macos`/`windows`/`linux`/`wsl`, `arch` matches `^[a-z0-9_]+$` (for example `aarch64`, `x86_64`) |
| `runtime` | Yes | `declarative` / `wasm` / `native`; `declarative` and `wasm` require `platform: "any"`, while `native` requires a concrete `<os>-<arch>` |
| `platformScope` | No | Compatibility projection (auto-derived by CI); if provided, must equal the derived value (`universal` / `platform_specific`) |
| `platforms` | No | Compatibility projection (auto-derived by CI); if provided, must match the derived `{ os, arch, platformKey }` list exactly |
| `assetNamePrefix` | No | Filename prefix used to filter assets when a single Release publishes multiple platform ZIPs |
| `includePrereleases` | No | Boolean, defaults to `false` |

## 2. `platformKey` Derivation Rules

Because `wsl` executes Linux binaries, its `platformKey` uses `linux`:

| `platform` | Derived `platformScope` | Derived `platforms[0]` |
| --- | --- | --- |
| `any` | `universal` | `[]` (empty array) |
| `macos-aarch64` | `platform_specific` | `{ "os": "macos", "arch": "aarch64", "platformKey": "aarch64-macos" }` |
| `windows-x86_64` | `platform_specific` | `{ "os": "windows", "arch": "x86_64", "platformKey": "x86_64-windows" }` |
| `linux-x86_64` | `platform_specific` | `{ "os": "linux", "arch": "x86_64", "platformKey": "x86_64-linux" }` |
| `wsl-x86_64` | `platform_specific` | `{ "os": "wsl", "arch": "x86_64", "platformKey": "x86_64-linux" }` |

## 3. ZIP Runtime-Tier Gates (`scripts/market_lib.py`)

CI downloads the actual Release `.zip` and verifies:

- File size `<= 128 MiB`, valid ZIP, and `manifest.json` (`manifest_version: 1`, `<= 1 MiB`) at the root.
- `manifest.id` equals `packId`; if `manifest` declares `platform`/`runtime`, they must match the registry entry exactly.
- Download URL must match `https://github.com/<owner>/<repo>/releases/download/.../*.zip`.
- If the Release provides a GitHub API `digest` (`sha256:...`) or a `SHA256SUMS` asset, the SHA-256 of the downloaded bytes must match all provided digests.
- **Binary scan (`platform: "any"`)**: Checks every entry's extension (`.exe`, `.dylib`, `.so`, `.dll`) and magic header (ELF `\x7fELF`, Mach-O, PE `MZ...PE\0\0`), so renaming a file cannot bypass the gate.
- **`declarative`**: `manifest.backend` must be absent.
- **`wasm`**: `manifest.backend.kind == "wasm"`, `module` is a safe relative `.wasm` path present in the ZIP, and its first 4 bytes are `0061736d` (`\x00asm`).
- **`native`**: `manifest.backend.kind` is `"native"` or omitted, and `backend.executables` includes the derived `platformKey` pointing to a safe relative path present in the ZIP.

## 4. `native` Pack Example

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

## 5. CI Workflow Overview

| Workflow | Purpose |
| --- | --- |
| `.github/workflows/pr-check.yml` | Runs unprivileged offline static schema checks on PRs |
| `.github/workflows/pr-gate.yml` | Runs on trusted `main` to verify PR data, upstream repo, Release `.zip`, and binary gates |
| `.github/workflows/pr-guard.yml` | Periodically checks for tampered scripts or skipped checks |
| `.github/workflows/pr-automerge.yml` | Auto-merges approved, green PRs that only add `packs/*.json` (**excluding `native`**, which requires manual merge) |
| `.github/workflows/build-index.yml` | Rebuilds `index.json` every 12 hours (and on manual trigger) |
