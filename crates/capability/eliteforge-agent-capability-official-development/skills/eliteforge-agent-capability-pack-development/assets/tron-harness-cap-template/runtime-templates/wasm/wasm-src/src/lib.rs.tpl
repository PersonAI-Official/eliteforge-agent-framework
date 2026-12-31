//! __PACK_ID__ — sandboxed `wasm32-wasip2` capability package backend.
//!
//! Build via `make build` (runs `cargo build --locked --target wasm32-wasip2 --release`
//! and copies the resulting component to `wasm/__PACK_SLUG__.wasm`).

#[cfg(target_arch = "wasm32")]
mod guest {
    use crate::PackCapability;
    use eliteforge_agent_capability_wasm_sdk::bindings;
    use eliteforge_agent_capability_wasm_sdk::bindings::exports::tron::capability::tool_provider::Guest;
    use eliteforge_agent_capability_wasm_sdk::bindings::tron::capability::types::{
        OperationKind, ToolDefinition, ToolError, ToolResult,
    };
    use serde_json::{Value, json};

    const TOOL_NAME: &str = "__TOOL_NAME__";

    fn failed(message: impl Into<String>) -> ToolError {
        ToolError {
            message: message.into(),
            indeterminate: false,
        }
    }

    impl Guest for PackCapability {
        fn list_tools() -> Result<Vec<ToolDefinition>, String> {
            Ok(vec![ToolDefinition {
                name: TOOL_NAME.into(),
                description: "Echo the supplied message without side effects.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "message": { "type": "string" } },
                    "required": ["message"],
                    "additionalProperties": false
                })
                .to_string(),
                operation_kind: OperationKind::Query,
            }])
        }

        fn call_tool(name: String, arguments_json: String) -> Result<ToolResult, ToolError> {
            if name != TOOL_NAME {
                return Err(failed(format!("unknown tool `{name}`")));
            }
            let args: Value = serde_json::from_str(&arguments_json)
                .map_err(|error| failed(format!("invalid arguments: {error}")))?;
            let message = args
                .get("message")
                .and_then(Value::as_str)
                .ok_or_else(|| failed("`message` must be a string"))?;
            Ok(ToolResult {
                output: message.to_owned(),
                structured: Some(json!({ "message": message }).to_string()),
            })
        }
    }

    bindings::export!(PackCapability with_types_in bindings);
}

#[derive(Default)]
pub struct PackCapability;
