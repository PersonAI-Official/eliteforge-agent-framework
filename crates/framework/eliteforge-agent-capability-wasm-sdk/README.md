# `eliteforge-agent-capability-wasm-sdk`

Rust SDK for **sandboxed WASM** capability packages: one `wasm32-wasip2` (WASI Preview 2)
component that runs under the host's wasmtime sandbox and ships once for every
platform (`manifest.platform = "any"`, `manifest.runtime = "wasm"`).

The WIT contract is [`../eliteforge-agent-capability-runtime/wit/tron-capability.wit`](../eliteforge-agent-capability-runtime/wit/tron-capability.wit)
(`package tron:capability@1.0.0;`). The host side of the sandbox lives in
`eliteforge-agent-capability-runtime` behind the optional `wasm-runtime` Cargo
feature; this crate is the guest side.

## Quick start

```rust
use eliteforge_agent_capability_wasm_sdk::*;

#[derive(Default)]
struct Capability;

impl CapabilityPackage for Capability {
    fn list_tools(&self) -> Result<Vec<ToolDefinition>, String> {
        Ok(vec![ToolDefinition {
            name: "echo".into(),
            description: "Echo a message".into(),
            input_schema: r#"{"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false}"#.into(),
            operation_kind: OperationKind::Query,
        }])
    }

    fn call_tool(&self, name: &str, arguments_json: &str) -> Result<ToolResult, ToolError> {
        let args: serde_json::Value = serde_json::from_str(arguments_json)
            .map_err(|e| ToolError::failed(e.to_string()))?;
        match name {
            "echo" => Ok(ToolResult::text(args["text"].as_str().unwrap_or_default())),
            _ => Err(ToolError::failed("unknown tool")),
        }
    }
}

export_capability!(Capability);
```

`export_capability!` implements the generated
`tron:capability/tool-provider` guest and emits the component ABI. The type must
implement `Default + CapabilityPackage`.

Build once:

```sh
cargo build --target wasm32-wasip2 --release
cp target/wasm32-wasip2/release/<crate>.wasm wasm/<pack>.wasm
```

## Scaffold CLI

```sh
cargo run -p eliteforge-agent-capability-wasm-sdk --bin eliteforge-capability-wasm-scaffold -- \
  --id tron.example.notes --name "Example Notes" --dir ./tron.example.notes
```

The scaffold writes `Cargo.toml`, `src/lib.rs`, `manifest.json`, an example
`skills/hello/SKILL.md`, `README.md` and `wasm/`. Pass `--force` to overwrite
generated files, `--sdk-path` to point the generated `Cargo.toml` at another
SDK checkout and `--api-host` to change the example `http.host:` permission.

## Manifest shape

```json
{
  "manifest_version": 1,
  "id": "tron.example.notes",
  "name": "Example Notes",
  "platform": "any",
  "runtime": "wasm",
  "version": "0.1.0",
  "framework": "^1.1.0",
  "backend": {
    "kind": "wasm",
    "module": "wasm/tron-example-notes.wasm",
    "wit_version": "1.0.0",
    "limits": { "memory_mib": 64, "fuel": 10000000, "timeout_ms": 30000 }
  },
  "permissions": ["http.request", "http.host:api.example.com", "storage.read", "storage.write", "log.write"],
  "skills": ["skills"],
  "resources": ["README.md"]
}
```

`limits.memory_mib` defaults to 64 and is capped at 256; `fuel` and `timeout_ms`
default to `10_000_000` and `30_000`. `wit_version` defaults to `1.0.0`.

## Host imports (the only way out of the sandbox)

| WIT interface | SDK helper | Manifest permission | Notes |
| --- | --- | --- | --- |
| `tron:capability/http` | `host::http::request`, `host::http_get`, `host::http_post_json` | `http.request` + `http.host:<bare-host>` (+ `variable.use:<key>` for variable credentials) | Host validates the final URL host is allowlisted, disables redirects, blocks private/loopback/link-local/metadata IPs, enforces a 4 MiB body cap and injects credentials on the final hop. |
| `tron:capability/external-account` | `host::external_account::list_accounts` | `external_account.list` | Redacted `AccountSummary` records only; account kind must be declared in `manifest.external_accounts`. |
| `tron:capability/storage` | `host::storage_get/set`, `host::storage::delete/list_keys` | `storage.read`, `storage.write` | Package- and run-scope-isolated KV under the host data dir; 128-char keys, 64 KiB/value, 1024 keys. |
| `tron:capability/log` | `host::log_info`, `host::log_error`, `host::log::write` | `log.write` | Structured host logging; bearer tokens and known secrets are redacted before reaching the sink. |

`http` credentials are declared per request with
`CredentialBinding::ExternalAccount(ExternalAccountCredential { account_kind, scopes })`
or `CredentialBinding::Variable(VariableCredential { variable, header, prefix })`.
The host resolves them from the run's `ExternalAccountBroker` or an
`HttpVariableProvider`; the guest never receives a token or refresh credential.
A `Variable` credential is resolved and injected only when the exact name is
allowlisted by a `variable.use:<key>` entry in `manifest.permissions`; any other
name is refused before the provider or HTTP request is touched. For host-injected
credential headers, end-to-end headers such as `Authorization` or `Cookie` are
allowed, while hop-by-hop/framing headers (`Host`, `Content-Length`, `Connection`,
`Keep-Alive`, `TE`, `Trailer`, `Transfer-Encoding`, `Upgrade`, `Proxy-*`) are
rejected. Guest-specified `http-request.headers` keep the stricter list that also
forbids `Authorization`/`Cookie`.
`wasi:http` is intentionally **not** linked and WASI TCP/UDP/DNS are disabled.

### Hard sandbox

* no filesystem preopens, no environment variables, no arguments;
* no inherited network or raw sockets;
* linear memory capped by `StoreLimits` (`memory_mib`);
* per-invocation CPU budget via wasmtime fuel;
* wall-clock timeout via epoch interruption plus a host timeout backstop;
* guest errors map to `Failed` / `Indeterminate` (no blind retries of
  side-effecting `Command` tools); timeouts and traps are reported as
  indeterminate after a call has started.

## SDK surface

* `WIT_VERSION`, `WIT_PACKAGE`
* `CapabilityPackage`, `ToolDefinition`, `ToolResult`, `ToolError`, `OperationKind`
* `export_capability!`
* `bindings` (WASM target only; generated guest bindings for advanced use)
* `host` (WASM target only; typed host import wrappers)
* `scaffold` module, `ScaffoldOptions`, `scaffold_capability_pack` and the
  `eliteforge-capability-wasm-scaffold` binary

Build for the host (`cargo check -p eliteforge-agent-capability-wasm-sdk`) only
compiles the plain model/scaffold; the guest bindings are emitted when the
target is `wasm32-wasip2`.
