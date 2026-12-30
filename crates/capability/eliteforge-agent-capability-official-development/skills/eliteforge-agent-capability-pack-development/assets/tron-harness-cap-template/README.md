# Tron Capability Pack Template Assets

This directory is the single source of truth for the Tron installable capability pack generator and full project template, distributed with the `eliteforge-agent-capability-pack-development` skill.

- `scripts/tron-cap.mjs`: Generator entrypoint (requires Node.js 22+). Supports `--runtime native|wasm|declarative`, `--category`, `--with-agent`, and `--with-avatars`.
- `template/`: Base project template shared across all runtime tiers (`skills/`, `ui/`, `mcp/`, `resources/`, `Makefile`, `AGENTS.md`, `README.md`).
- `runtime-templates/native/`: Tier 3 native sidecar Rust template (`native/`, pinned to `eliteforge-agent-framework` `tag = "1.2.0"`).
- `runtime-templates/wasm/`: Tier 2b `wasm32-wasip2` component Rust template (`wasm-src/`, pinned to `eliteforge-agent-framework` `tag = "1.2.0"`).
- `optional-templates/avatars/`: Optional `--with-avatars` default avatar asset (`avatars/default.svg`).
- `docs/pack-contract.md`: Capability pack contract.
- `src/bin/validate-pack.rs`: Helper binary that validates ZIP archives using the Framework installer.

Generate a project using the commands in the parent `SKILL.md`, then fill in your business logic. Edit this directory directly when updating the generator or template; update the parent `SKILL.md` and `metadata.version` whenever usage steps change.

After updating, run `make development-capability-check` at the Framework root, and generate `native`, `wasm`, and `declarative` projects to run static checks and builds.
