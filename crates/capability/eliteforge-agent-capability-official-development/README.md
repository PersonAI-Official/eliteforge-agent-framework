# EliteForge Agent Development Capability Pack

Pack ID: `eliteforge.agent-development`. This pack lives at `crates/capability/eliteforge-agent-capability-official-development` in the Framework repository and maintains all five development skills in one directory:

- [Framework Integration](skills/eliteforge-agent-framework-integration/SKILL.md): Rust agent, plugin, tool, and capability pack development, including the order assistant template and advanced tutorials.
- [Capability Pack Development](skills/eliteforge-agent-capability-pack-development/SKILL.md): Guides creating or extending reusable Rust capability pack crates and bundles the `assets/tron-harness-cap-template/` Tron installable capability pack project template and generator (aligned with Framework `^1.2.0`, supporting `native` / `wasm` / `declarative`, `tron/surfaces.json`, `tron/agents.json`, `tron/avatars.json`, `tron/themes.json`, `tron/navigation.json`, `http_tools`, and new MCP fields).
- [Agent UI Integration](skills/eliteforge-agent-ui-integration/SKILL.md): React/Vue npm packages, host adapters/transports, and run controls.
- [Agent UI Theme](skills/eliteforge-agent-ui-theme/SKILL.md): Public theme variables, style hooks, and React/Vue appearance.
- [Tron Capability Pack Install & Publish](skills/tron-capability-pack-publish/SKILL.md): Local installation and verification of capability pack ZIPs in Tron, plus the GitHub Release and `tron-market` PR/validation workflow.

Internal developers, external developers, and agents inside Tron use the same development skills. When creating a new Tron installable capability pack, the agent first runs `eliteforge-agent-capability-pack-development/assets/tron-harness-cap-template/scripts/tron-cap.mjs` to generate the full skeleton (supporting `--runtime native|wasm|declarative`, `--category`, `--with-agent`, `--with-avatars`, and `--with-themes`), fills in the business logic, and then validates and builds. The template reduces repetitive boilerplate authoring and does not introduce a separate development skill or capability pack.

Tron compiles the entire `skills/` directory into its backend and installs and enables this pack by default. At startup, it unpacks skill resources by content hash and registers them in the Skills Center without manual import or a Framework/UI source checkout. When disabled, the Skills Center retains the pack ownership record while all five skills stop being served; agent usage permissions follow the Skills Center's authorization rules.

```mermaid
flowchart LR
    S["Pack skills: docs, references, templates"] --> B["Compiled & embedded in Tron backend"]
    B --> C["Registered in Skills Center at startup"]
    C --> P{"Pack enabled & agent authorized"}
    P -->|Yes| R["Read skills & resources at runtime"]
    P -->|No| D["Skills unavailable"]
```

Whenever Framework or Agent UI interfaces change, update this directory in the corresponding change, bump the affected skill's `metadata.version`, and verify `agents/openai.yaml`. The Framework root `skills/` directory and the Agent UI repository keep only maintenance notes—no skill copies. The API contracts and examples for capability pack development ship with the skill and do not depend on source paths; Framework/UI source paths in the remaining references are relative to their respective repository roots, while npm and Git version baselines follow the skill body.

The Tron generator and full template are maintained directly under `skills/eliteforge-agent-capability-pack-development/assets/tron-harness-cap-template/`; there is no separate template repository. After modifying them, publish a Framework update so Tron can bump its locked dependency version and rebuild. Skill distribution must preserve the full directory rather than copying only `SKILL.md`.

Run `make development-capability-check` in the Framework root to validate the skills and compile the capability pack. Tron assembles this pack by default through its dependency; run `make be-check` in the Tron root to verify host integration. No new test code is required.

## Upstream Source Repositories (GitHub)

- Framework: https://github.com/PersonAI-Official/eliteforge-agent-framework
- Tron host: https://github.com/PersonAI-Official/Tron-Harness
- Agent UI: https://github.com/PersonAI-Official/eliteforge-agent-ui
- Official capability pack references: https://github.com/PersonAI-Official/eliteforge-capability-google, https://github.com/PersonAI-Official/eliteforge-capability-computer-use
