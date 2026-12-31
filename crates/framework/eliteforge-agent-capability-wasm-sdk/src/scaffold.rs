//! Single-command scaffold for a Tier 2b (`platform: "any"`, `runtime: "wasm"`)
//! capability package.
//!
//! `scaffold_capability_pack` writes a ready-to-build `wasm32-wasip2` guest
//! crate, a `manifest.json`, an example skill and a README. CI then only runs
//! `cargo build --target wasm32-wasip2 --release`, copies the single `.wasm`
//! into `wasm/` and zips the pack once for every platform.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde_json::json;

/// Options for [`scaffold_capability_pack`].
#[derive(Debug, Clone)]
pub struct ScaffoldOptions {
    /// Capability pack id, for example `tron.example.notes`.
    pub id: String,
    /// Human-readable display name.
    pub name: String,
    /// Target directory. It must be empty (or absent) unless `force` is set.
    pub directory: PathBuf,
    /// Path to the `eliteforge-agent-capability-wasm-sdk` crate for the
    /// generated `Cargo.toml` dependency (defaults to the current workspace
    /// checkout when the CLI is built from source).
    pub sdk_path: String,
    /// Example API host placed in `manifest.permissions` so an author only has
    /// to replace it with the real endpoint.
    pub api_host: String,
    /// Overwrite existing generated files.
    pub force: bool,
}

impl ScaffoldOptions {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        directory: impl Into<PathBuf>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            directory: directory.into(),
            sdk_path: env!("CARGO_MANIFEST_DIR").to_owned(),
            api_host: "api.example.com".into(),
            force: false,
        }
    }
    pub fn with_sdk_path(mut self, path: impl Into<String>) -> Self {
        self.sdk_path = path.into();
        self
    }
    pub fn with_api_host(mut self, host: impl Into<String>) -> Self {
        self.api_host = host.into();
        self
    }
    pub fn force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }
}

/// Write a complete Tier 2b capability package scaffold.
///
/// Returns the generated file paths. Existing non-generated files are never
/// removed; with `force == false` an existing `manifest.json` aborts the
/// scaffold before writing anything.
pub fn scaffold_capability_pack(options: &ScaffoldOptions) -> std::io::Result<Vec<PathBuf>> {
    validate_options(options)?;
    let root = &options.directory;
    let manifest_path = root.join("manifest.json");
    if manifest_path.exists() && !options.force {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "{} already exists; pass --force to overwrite generated files",
                manifest_path.display()
            ),
        ));
    }
    let slug = cargo_name(&options.id);
    let wasm_rel = format!("wasm/{slug}.wasm");
    let file_stem = slug.replace('-', "_");
    let manifest = json!({
        "manifest_version": 1,
        "id": options.id,
        "name": options.name,
        "category": "productivity",
        "description": {
            "en": format!("{} — sandboxed WASM capability package.", options.name),
            "zh-CN": format!("{} — 沙箱化的 WASM 能力包。", options.name)
        },
        "platform": "any",
        "runtime": "wasm",
        "version": "0.1.0",
        "framework": "^1.1.0",
        "dependencies": [],
        "backend": {
            "kind": "wasm",
            "module": wasm_rel,
            "wit_version": crate::WIT_VERSION,
            "limits": {
                "memory_mib": 64,
                "fuel": 10_000_000,
                "timeout_ms": 30_000
            }
        },
        "permissions": [
            "http.request",
            format!("http.host:{}", options.api_host.trim().to_ascii_lowercase()),
            "external_account.list",
            "storage.read",
            "storage.write",
            "log.write"
        ],
        "skills": ["skills"],
        "resources": ["README.md"]
    });
    let manifest_pretty = serde_json::to_string_pretty(&manifest)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;

    let cargo_toml = format!(
        r#"[package]
name = "{slug}"
version = "0.1.0"
edition = "2024"
publish = false

[lib]
crate-type = ["cdylib", "rlib"]
test = false

[dependencies]
eliteforge-agent-capability-wasm-sdk = {{ path = {sdk_path} }}
serde_json = "1"

[profile.release]
opt-level = "s"
lto = true
codegen-units = 1
panic = "abort"
strip = true
"#,
        sdk_path = toml_string(&options.sdk_path)
    );

    let lib_rs = format!(
        r##"//! {name} — sandboxed WASI Preview 2 capability package.
//!
//! Build with: `cargo build --target wasm32-wasip2 --release`
//! Then copy `target/wasm32-wasip2/release/{file_stem}.wasm` to `{wasm_rel}`.

use eliteforge_agent_capability_wasm_sdk::*;

#[derive(Default)]
struct Capability;

impl CapabilityPackage for Capability {{
    fn list_tools(&self) -> Result<Vec<ToolDefinition>, String> {{
        Ok(vec![ToolDefinition {{
            name: "hello".into(),
            description: "Return a greeting from the sandboxed capability package.".into(),
            input_schema: r#"{{"type":"object","properties":{{"name":{{"type":"string","maxLength":200}}}},"required":["name"],"additionalProperties":false}}"#.into(),
            operation_kind: OperationKind::Query,
        }}])
    }}

    fn call_tool(&self, name: &str, arguments_json: &str) -> Result<ToolResult, ToolError> {{
        match name {{
            "hello" => {{
                let arguments: serde_json::Value = serde_json::from_str(arguments_json)
                    .map_err(|error| ToolError::failed(format!("invalid arguments: {{error}}")))?;
                let who = arguments["name"].as_str().unwrap_or("world");
                Ok(ToolResult::json(serde_json::json!({{
                    "greeting": format!("Hello, {{who}}!"),
                    "package": "{id}"
                }})))
            }}
            other => Err(ToolError::failed(format!("unknown tool `{{other}}`"))),
        }}
    }}
}}

export_capability!(Capability);
"##,
        name = options.name,
        file_stem = file_stem,
        wasm_rel = wasm_rel,
        id = options.id
    );

    let skill = format!(
        r#"---
name: {id}-hello
description: Use the sandboxed hello tool from {name}.
---

# {name}

Call the `hello` tool when the user asks for a greeting produced by this
capability package. The tool runs inside the host WASI Preview 2 sandbox.
"#,
        id = options.id,
        name = options.name
    );

    let readme = format!(
        r#"# {name}

Sandboxed WASM capability package: `platform: "any"`, `runtime: "wasm"`, one
WASI Preview 2 component shared by every platform.

## Build once, ship everywhere

```sh
cargo build --target wasm32-wasip2 --release
mkdir -p wasm
cp target/wasm32-wasip2/release/{file_stem}.wasm {wasm_rel}
```

Zip the package root (`manifest.json`, `wasm/`, `skills/`, `README.md`) as
`{id}.any-0.1.0.zip`. The manifest declares `http_tools`-free guest tools and
the host materializes the component's `tool-provider` exports automatically.

## Host imports

The guest can only reach these host interfaces (configured in `manifest.json`):

* `tron:capability/http` — guarded outbound HTTP, host-injected credentials
  (manifest `permissions` must contain `http.request` and `http.host:<host>`);
* `tron:capability/external-account` — redacted account summaries only
  (`external_account.list`);
* `tron:capability/storage` — package-isolated KV (`storage.read` /
  `storage.write`);
* `tron:capability/log` — structured, secret-redacted host logging
  (`log.write`).

Raw access/refresh tokens never enter the sandbox. Redirects are disabled,
private/loopback/metadata targets are blocked and every invocation is bounded
by the manifest's `limits` (memory, fuel and wall-clock timeout).
"#,
        name = options.name,
        file_stem = file_stem,
        wasm_rel = wasm_rel,
        id = options.id
    );

    let files: Vec<(PathBuf, String)> = vec![
        (root.join("Cargo.toml"), cargo_toml),
        (root.join("src/lib.rs"), lib_rs),
        (root.join("manifest.json"), manifest_pretty),
        (root.join("skills/hello/SKILL.md"), skill),
        (root.join("README.md"), readme),
        (root.join(".gitignore"), "target/\n".into()),
    ];
    for (path, contents) in &files {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        if path.exists() && !options.force {
            continue;
        }
        fs::write(path, contents)?;
    }
    fs::create_dir_all(root.join("wasm"))?;
    Ok(files.into_iter().map(|(path, _)| path).collect())
}

fn validate_options(options: &ScaffoldOptions) -> std::io::Result<()> {
    let id = options.id.trim();
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "capability id may only contain ASCII letters, digits, '.', '_' and '-'",
        ));
    }
    if options.name.trim().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "capability name must not be empty",
        ));
    }
    let host = options.api_host.trim();
    if host.is_empty()
        || host.contains('/')
        || host.contains(':')
        || host.contains('*')
        || host.contains(' ')
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "api host must be a bare host name such as api.example.com",
        ));
    }
    Ok(())
}

fn cargo_name(id: &str) -> String {
    let mut name: String = id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    if name.is_empty() || !name.starts_with(|ch: char| ch.is_ascii_alphabetic()) {
        name = format!("capability-{name}");
    }
    name.trim_matches('-').to_owned()
}

fn toml_string(value: &str) -> String {
    let mut output = String::from("\"");
    for ch in value.chars() {
        match ch {
            '\\' => output.push_str("\\\\"),
            '"' => output.push_str("\\\""),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            other => output.push(other),
        }
    }
    output.push('"');
    output
}

/// True when `path` looks like a generated Tier 2b package root.
pub fn is_generated_pack(path: &Path) -> bool {
    path.join("manifest.json").is_file() && path.join("Cargo.toml").is_file()
}
