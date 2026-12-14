use std::sync::Arc;

use async_trait::async_trait;
use eliteforge_agent_core::{
    RunContext, SkillDiagnostic, Tool, ToolBinding, ToolDescriptor, ToolError, ToolOutput,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::SkillsRuntime;

pub(crate) fn bindings(
    runtime: Arc<SkillsRuntime>,
    skills_enabled: bool,
    diagnostics: bool,
) -> Vec<ToolBinding> {
    let mut tools = Vec::new();
    if skills_enabled {
        tools.extend([
            ToolBinding::new(
                load_descriptor(),
                SkillLoadTool {
                    runtime: runtime.clone(),
                },
            ),
            ToolBinding::new(
                read_resource_descriptor(),
                SkillReadResourceTool {
                    runtime: runtime.clone(),
                },
            ),
        ]);
    }
    if diagnostics {
        tools.push(ToolBinding::new(
            diagnostics_descriptor(),
            SkillDiagnosticsTool { runtime },
        ));
    }
    tools
        .into_iter()
        .map(|tool| {
            tool.with_domain_code("skill").with_category(
                eliteforge_agent_core::ToolCategory::keyed(
                    "execution",
                    "framework.tool_category.execution",
                ),
            )
        })
        .collect()
}

pub(crate) fn catalog_metadata() -> Vec<eliteforge_agent_core::ToolCatalogEntry> {
    [
        load_descriptor(),
        read_resource_descriptor(),
        diagnostics_descriptor(),
    ]
    .into_iter()
    .map(|descriptor| eliteforge_agent_core::ToolCatalogEntry {
        descriptor,
        domain_code: Some("skill".into()),
        category: Some(eliteforge_agent_core::ToolCategory::keyed(
            "execution",
            "framework.tool_category.execution",
        )),
    })
    .collect()
}

fn load_descriptor() -> ToolDescriptor {
    ToolDescriptor::new(
        "skills.load",
        "skill_load",
        "plugin.skills.description.skills_load",
        json!({
            "type":"object", "additionalProperties":false, "required":["name"],
            "properties":{"name":{"type":"string", "minLength":1}}
        }),
    )
    .with_display_resource(include_str!("tool-display.json"))
    .with_model_display_resource(include_str!("model-tool-display.json"))
    .with_operation_kind(eliteforge_agent_core::ToolOperationKind::Query)
}

fn read_resource_descriptor() -> ToolDescriptor {
    ToolDescriptor::new(
        "skills.read_resource",
        "skill_read_resource",
        "plugin.skills.description.skills_read_resource",
        json!({
            "type":"object", "additionalProperties":false, "required":["name", "path"],
            "properties":{
                "name":{"type":"string", "minLength":1},
                "path":{"type":"string", "minLength":1}
            }
        }),
    )
    .with_display_resource(include_str!("tool-display.json"))
    .with_model_display_resource(include_str!("model-tool-display.json"))
    .with_operation_kind(eliteforge_agent_core::ToolOperationKind::Query)
}

fn diagnostics_descriptor() -> ToolDescriptor {
    ToolDescriptor::new(
        "skills.diagnostics",
        "skill_diagnostics",
        "plugin.skills.description.skills_diagnostics",
        json!({"type":"object", "additionalProperties":false,
            "properties":{"name":{"type":"string","minLength":1}}
        }),
    )
    .with_display_resource(include_str!("tool-display.json"))
    .with_model_display_resource(include_str!("model-tool-display.json"))
    .with_operation_kind(eliteforge_agent_core::ToolOperationKind::Query)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillNameInput {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillResourceInput {
    name: String,
    path: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SkillDiagnosticsOutput {
    diagnostics: Vec<SkillDiagnostic>,
}

struct SkillLoadTool {
    runtime: Arc<SkillsRuntime>,
}

#[async_trait]
impl Tool for SkillLoadTool {
    async fn call(&self, arguments: Value, context: &RunContext) -> Result<ToolOutput, ToolError> {
        let input = parse::<SkillNameInput>(arguments)?;
        let detail = self
            .runtime
            .load(context, &input.name)
            .await
            .map_err(tool_error)?;
        json_output(detail)
    }
}

struct SkillReadResourceTool {
    runtime: Arc<SkillsRuntime>,
}

#[async_trait]
impl Tool for SkillReadResourceTool {
    async fn call(&self, arguments: Value, context: &RunContext) -> Result<ToolOutput, ToolError> {
        let input = parse::<SkillResourceInput>(arguments)?;
        let resource = self
            .runtime
            .read_resource(context, &input.name, &input.path)
            .await
            .map_err(tool_error)?;
        json_output(resource)
    }
}

struct SkillDiagnosticsTool {
    runtime: Arc<SkillsRuntime>,
}

#[async_trait]
impl Tool for SkillDiagnosticsTool {
    async fn call(&self, arguments: Value, context: &RunContext) -> Result<ToolOutput, ToolError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Filter {
            name: Option<String>,
        }
        let filter: Filter = parse(arguments)?;
        let mut diagnostics = self
            .runtime
            .diagnostics(context)
            .await
            .map_err(tool_error)?;
        if let Some(name) = filter.name {
            diagnostics.retain(|item| {
                item.location.split(['/', '\\']).any(|part| part == name)
            });
        }
        json_output(SkillDiagnosticsOutput { diagnostics })
    }
}

fn parse<T: for<'de> Deserialize<'de>>(value: Value) -> Result<T, ToolError> {
    serde_json::from_value(value)
        .map_err(|error| ToolError::Failed(format!("tool input is invalid: {error}")))
}

fn tool_error(error: eliteforge_agent_core::AgentError) -> ToolError {
    ToolError::Failed(error.to_string())
}

fn json_output(value: impl Serialize) -> Result<ToolOutput, ToolError> {
    let structured = serde_json::to_value(value)
        .map_err(|error| ToolError::Failed(format!("tool output serialization failed: {error}")))?;
    let content = serde_json::to_string(&structured)
        .map_err(|error| ToolError::Failed(format!("tool output serialization failed: {error}")))?;
    let mut output = ToolOutput::text(content);
    output.structured = Some(structured);
    Ok(output)
}
