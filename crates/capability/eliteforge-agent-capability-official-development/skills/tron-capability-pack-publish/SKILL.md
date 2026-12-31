---
name: tron-capability-pack-publish
description: Guide installing a Tron capability pack ZIP locally into Tron (UI import, HTTP API, queue state, enablement, permissions, verification) and publishing it to the official tron-market GitHub registry (GitHub Release, packs/<packId>.json, tier gate, local validation, PR workflow, and index sync). Use after building a capability pack ZIP with eliteforge-agent-capability-pack-development.
metadata:
  version: 1.2.0
---

# Install a Tron Capability Pack Locally and Publish to `tron-market`

This skill covers the two delivery stages after a capability pack has been built:

1. **Local install into Tron**: Import the built `.zip` into a local Tron instance and verify queue execution, enablement, permission grants, UI surfaces, and tools.
2. **Publish to `tron-market`**: Publish a Release `.zip` in your GitHub repository, open a PR adding `packs/<packId>.json` to `PersonAI-Official/tron-market`, and let CI sync `index.json` once the security and runtime-tier gates pass.

Use the `eliteforge-agent-capability-pack-development` skill first to scaffold the project and build the ZIP.

## Upstream Source and Reference Repositories (GitHub)

- **`tron-market` registry repository**: https://github.com/PersonAI-Official/tron-market
- **`Tron-Harness` host repository**: https://github.com/PersonAI-Official/Tron-Harness (local install routes live in `tron-backend/src/adapters/inbound/http/capabilities.rs`, `capabilities/center.rs`, `capabilities/queue.rs`, and `capabilities/surfaces.rs`)
- **`eliteforge-agent-framework`**: https://github.com/PersonAI-Official/eliteforge-agent-framework (manifest and installer validation)

---

## 1. Pre-Delivery Checks (Shared by Local and Market)

1. Confirm you have a versioned `.zip` (`<= 128 MiB`) with `manifest.json` (`manifest_version: 1`) and `checksums.json` at the archive root.
2. (Optional) Validate offline with the real Framework installer from `assets/tron-harness-cap-template/` inside the `eliteforge-agent-capability-pack-development` skill:

   ```sh
   cargo run --locked --bin validate-pack -- /absolute/path/to/pack.zip
   ```

3. Verify the runtime tier matches the archive contents:
   - **Tier 2a (`declarative`)**: `platform: "any"`, `runtime: "declarative"`, no `backend`, and no native binaries anywhere in the ZIP (`.exe`/`.dylib`/`.so`/`.dll` or ELF/Mach-O/PE magic headers).
   - **Tier 2b (`wasm`)**: `platform: "any"`, `runtime: "wasm"`, `backend.kind: "wasm"`, the declared `.wasm` module exists in the ZIP and starts with `\x00asm`, and no native binaries are present.
   - **Tier 3 (`native`)**: `platform: "<os>-<arch>"`, `runtime: "native"`, `backend.executables` contains the derived `platformKey`, and the ZIP includes the corresponding executable.
4. Confirm the archive contains no debug credentials, private keys, or undeclared local paths, and that all resources, skills, `tron/surfaces.json`, `tron/agents.json`, `tron/avatars.json`, `tron/themes.json` (plus unpacked `skin.json` and local theme assets, never a nested theme `.zip`), and `tron/navigation.json` are listed in `manifest.resources` or `manifest.skills`.

---

## 2. Local Installation into Tron

### Option A: Desktop UI (Recommended for Routine Debugging)

1. Open Tron → **Settings → Capability Packs**, select local import, and upload the built `.zip`.
2. If an agent is currently running, the import enters the capability operation queue (`pending`) and runs automatically once all external/internal agents are idle; when idle, it executes immediately and returns the result.
3. After installation succeeds, verify:
   - The pack appears in the capability pack list with `enabled: true` (`effective: true`).
   - Slots declared in `tron/surfaces.json`, navigation items (`tron/navigation.json`), dedicated agents (`tron/agents.json`), avatars (`tron/avatars.json`), and appearance themes (`tron/themes.json` under **Settings → Appearance**) render properly.
   - For sensitive `host.*` permissions, the UI prompts for confirmation on first call; once approved, the grant is persisted on the server.
   - Agents must explicitly hold tool/skill grants for the pack (especially when `isolatePackCapabilities: true`).

### Option B: Local HTTP API (For Scripts and Agent Automation)

Assume the local Tron backend URL is `<BASE_URL>` (follow the user's running instance; do not hardcode ports or bypass authentication):

1. **Import the ZIP** (`multipart/form-data`, field name must be `file`, limit `128 MiB`):

   ```sh
   curl -sS -X POST "<BASE_URL>/api/v1/capabilities/packs/import" \
     -F "file=@/absolute/path/to/<packId>-<version>-<target>.zip"
   ```

   The response `data` object includes `packId`, `version`, `enabled`, `itemId`, `status` (`succeeded` / `failed` / `pending`), and `error`.

2. **If `status` is `pending`, poll queue status**:

   ```sh
   curl -sS "<BASE_URL>/api/v1/capabilities/queue"
   ```

   Look up `itemId` in `items` (running/queued) and `log` (completed, containing `succeeded`, `error`, and `errorCode`).

3. **Confirm installed state and tool catalog**:

   ```sh
   curl -sS "<BASE_URL>/api/v1/capabilities/packs?id=<packId>"
   curl -sS "<BASE_URL>/api/v1/capabilities/packs/<packId>/tools"
   curl -sS "<BASE_URL>/api/v1/capabilities/surfaces"
   ```

4. **Enable / Disable / Upgrade / Uninstall**:
   - Enable or disable: `PUT /api/v1/capabilities/packs/<packId>/enabled` with JSON body `{"enabled": true|false, "force": false}` (returns `409` when disabling a pack required by another enabled pack).
   - Upgrade: keep `manifest.id` unchanged, bump the SemVer `version`, and re-run `import` (renaming the ZIP file alone is not an upgrade).
   - Uninstall: `DELETE /api/v1/capabilities/packs/<packId>?force=false`.
   - Only when the pack declares a non-`null` `config_schema` can configuration be read, written, or reset via `GET/PUT/DELETE /api/v1/capabilities/packs/<packId>/configuration`.
   - Inspect or update UI `host.*` permission grants via `GET/PUT /api/v1/capabilities/packs/<packId>/permissions`.

5. **Common Local Import Failures**:
   - `CAPABILITY_IMPORT_REJECTED` (409): manifest, checksum, or `tron/*.json` validation failed; invalid navigation code or collision with built-in/other packs; dedicated agent final code collision; or invalid avatar format/size.
   - `CAPABILITY_QUEUE_FULL` (409): the queue is full—check `/api/v1/capabilities/queue` first.
   - `CAPABILITY_PACKAGE_TOO_LARGE` (413): the ZIP exceeds `128 MiB`.
   - **Important**: Never pass `force=true` to force-disable or uninstall a pack that other packs depend on without asking the user first.

### Option C: Preview or Install Directly from GitHub (Pre-`tron-market` Verification)

The Tron Capabilities Center can also inspect a GitHub repository directly before market publication (`POST /api/v1/capabilities/center/github/inspect`), or refresh the index (`POST /api/v1/capabilities/center/refresh`) to pull versions already merged into `tron-market`.

---

## 3. Publish to `tron-market`

See the [tron-market schema reference](references/tron-market-schema.md) for full field definitions, runtime-tier gates, and CI mechanics.

### Step 1: Publish a Release in Your GitHub Repository

1. The repository must be publicly accessible on GitHub (for example `alice/tron-pack-weather`) and have at least one **non-draft** GitHub Release (only full releases are indexed by default; prereleases require `includePrereleases: true`).
2. Upload the built `.zip` to Release Assets (`<= 128 MiB` per pack). Uploading `SHA256SUMS` (`sha256sum *.zip > SHA256SUMS`) alongside it is recommended; CI verifies both the GitHub API `digest` and `SHA256SUMS` against the downloaded bytes.
3. If the same Release ships multiple platform archives (such as `macos-aarch64`, `windows-x86_64`, `linux-x86_64`, `wsl-x86_64`), use a consistent filename prefix (for example `<packId>-<version>.zip`) and configure `assetNamePrefix` in the registry JSON.

### Step 2: Fork `PersonAI-Official/tron-market` and Add `packs/<packId>.json`

1. Only add `packs/<packId>.json` (the filename must match `packId` exactly).
2. **Do not edit `index.json` manually**; CI generates it automatically.
3. Third-party submission rules:
   - `"source"` must be `"third_party"` (`"official"` is restricted to `PersonAI-Official` organization repositories).
   - `packId` matches `^[A-Za-z0-9._-]+$`, does not start with `.`, has length `1..=128`, **must not use the reserved prefixes `tron.*` or `framework.*`**, and must not collide with `tron.harness`.
   - If provided, `readmeUrl` must start with `https://raw.githubusercontent.com/<owner>/<repo>/` and be reachable.
   - The authoritative fields `platform` and `runtime` are required; `platformScope` and `platforms` may be omitted (CI derives them automatically; if supplied, they must match the derived values exactly).

Example for `declarative` / `wasm`:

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

### Step 3: Validate Locally

From the root of your `tron-market` clone, run:

```sh
python3 scripts/validate_packs.py
# Optional: verify upstream repo, readmeUrl, GitHub Release, and ZIP online (setting GITHUB_TOKEN is recommended)
python3 scripts/validate_packs.py --verify-remote
```

To validate only a single new file, write the filename to a temporary list file and pass `--packs-dir packs --only-list <list.txt>` (`validate_packs.py` validates up to 10 new entries per PR by default).

### Step 4: Open a PR and Wait for Gates and Index Sync

1. Open a PR that only adds `packs/<packId>.json` and complete the checklist in `.github/PULL_REQUEST_TEMPLATE.md` accurately.
2. CI runs automatically:
   - `pr-check.yml`: unprivileged offline static schema validation.
   - `pr-gate.yml`: runs from trusted `main` to pull the PR's `packs/*.json` data and verify the upstream repository, `readmeUrl`, Release `.zip`, embedded `manifest.json`, SHA-256 checksums, and runtime-tier gate (including native binary header scanning).
   - `pr-automerge.yml`: automatically squash-merges once a maintainer approves the latest commit, all checks pass, and the PR only adds `packs/*.json`. **`runtime: "native"` packs never auto-merge**—explain why the native tier is required (keyboard/mouse, screenshots, local sandbox, hardware, GPU, etc.) in the PR so a maintainer can review and merge manually.
3. After merge, `build-index.yml` rebuilds `index.json` every 12 hours (or on manual `workflow_dispatch`) at `https://raw.githubusercontent.com/PersonAI-Official/tron-market/main/index.json`.
4. **No PR is needed for future releases**: publish a new GitHub Release in your repository (keeping `manifest.id` unchanged and bumping `version`), and `build-index.yml` picks it up on the next sync.

---

## 4. Boundaries and Reporting

- Do not push to remote repositories, create public GitHub Releases, open PRs against `PersonAI-Official/tron-market`, or force-disable/uninstall packs locally (`force=true`) without explicit user authorization.
- In your report, clearly distinguish between **static validation passed**, **local import/enablement succeeded**, **`validate_packs.py --verify-remote` passed**, and **PR merged / indexed in `index.json`**. Explicitly mark any step that was not actually executed as unverified.
