//! Plugin-owned, human-facing and model-facing tool resources. Resolution never
//! mutates schema types, constraints or property names.
use crate::ToolDescriptor;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDisplayMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// JSON pointers to schema nodes, e.g. /properties/path. Only description
    /// text is replaced; types, constraints and property names stay unchanged.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub parameters: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedToolDisplay {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

impl ToolDisplayMetadata {
    fn replace_text(&mut self, from: &str, to: &str) {
        if let Some(name) = &mut self.name {
            *name = name.replace(from, to);
        }
        if let Some(description) = &mut self.description {
            *description = description.replace(from, to);
        }
        for description in self.parameters.values_mut() {
            *description = description.replace(from, to);
        }
    }

    pub fn resolve(&self, name: &str, description: &str, schema: &Value) -> ResolvedToolDisplay {
        let mut input_schema = schema.clone();
        for (pointer, param_description) in &self.parameters {
            let item_pointer = format!("/properties/items/items{pointer}");
            let node = if input_schema.pointer(pointer).is_some() {
                input_schema.pointer_mut(pointer)
            } else {
                input_schema.pointer_mut(&item_pointer)
            };
            if let Some(node) = node.and_then(Value::as_object_mut) {
                node.insert("description".into(), param_description.clone().into());
            }
        }
        ResolvedToolDisplay {
            name: self.name.clone().unwrap_or_else(|| name.into()),
            description: self
                .description
                .clone()
                .unwrap_or_else(|| description.into()),
            input_schema,
        }
    }
}

fn load_display_resource(tool_id: &str, resource: &'static str) -> Option<ToolDisplayMetadata> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Resource {
        tools: BTreeMap<String, ToolDisplayMetadata>,
        #[serde(default)]
        parameters: BTreeMap<String, String>,
        #[serde(default)]
        tool_parameters: BTreeMap<String, BTreeMap<String, String>>,
    }
    type Resources = std::collections::HashMap<&'static str, std::sync::Arc<Resource>>;
    static RESOURCES: std::sync::OnceLock<std::sync::RwLock<Resources>> =
        std::sync::OnceLock::new();
    let cache = RESOURCES.get_or_init(Default::default);
    let cached = cache
        .read()
        .expect("tool display resources")
        .get(resource)
        .cloned();
    let resource = if let Some(cached) = cached {
        cached
    } else {
        cache
            .write()
            .expect("tool display resources")
            .entry(resource)
            .or_insert_with(|| {
                std::sync::Arc::new(
                    serde_json::from_str::<Resource>(resource)
                        .expect("invalid bundled tool display resource"),
                )
            })
            .clone()
    };
    let mut metadata = resource.tools.get(tool_id)?.clone();
    for (pointer, description) in &resource.parameters {
        metadata
            .parameters
            .entry(pointer.clone())
            .or_insert_with(|| description.clone());
    }
    if let Some(parameters) = resource.tool_parameters.get(tool_id) {
        for (pointer, description) in parameters {
            metadata
                .parameters
                .insert(pointer.clone(), description.clone());
        }
    }
    Some(metadata)
}

impl ToolDescriptor {
    /// Replace references in model/UI text as well as the fallback.
    /// Hosts use this when a stable tool call name is assigned an alias.
    pub fn replace_display_text(&mut self, from: &str, to: &str) {
        self.description = self.description.replace(from, to);
        if let Some(display) = &mut self.display {
            display.replace_text(from, to);
        }
        if let Some(display) = &mut self.model_display {
            display.replace_text(from, to);
        }
    }

    pub fn with_display(mut self, display: ToolDisplayMetadata) -> Self {
        self.display = Some(display);
        self
    }

    /// Attach a bundled UI display resource keyed by stable tool ID.
    pub fn with_display_resource(mut self, resource: &'static str) -> Self {
        if let Some(display) = load_display_resource(&self.id, resource) {
            self.display = Some(display);
        }
        self
    }

    /// Keep model instructions separate from human-facing UI text.
    pub fn with_model_display(mut self, display: ToolDisplayMetadata) -> Self {
        self.model_display = Some(display);
        self
    }

    /// Add a per-run value for a `%{name}` placeholder in model display text.
    pub fn with_model_display_arg(mut self, name: impl Into<String>, value: impl ToString) -> Self {
        self.model_display_args
            .insert(name.into(), value.to_string());
        self
    }

    /// Attach a bundled model instruction resource keyed by stable tool ID.
    pub fn with_model_display_resource(mut self, resource: &'static str) -> Self {
        self.model_display = load_display_resource(&self.id, resource);
        self
    }

    /// Resolve model descriptions and substitute per-call arguments.
    pub fn resolve_model_display(&self) -> Self {
        let Some(display) = &self.model_display else {
            return self.clone();
        };
        let mut resolved = self.clone();
        let schema = self
            .model_input_schema
            .as_ref()
            .unwrap_or(&self.input_schema);
        let mut text = display.resolve(&self.call_name, &self.description, schema);
        resolved.description = substitute_model_args(&text.description, &self.model_display_args);
        substitute_schema_descriptions(&mut text.input_schema, &self.model_display_args);
        if self.model_input_schema.is_some() {
            resolved.model_input_schema = Some(text.input_schema);
        } else {
            resolved.input_schema = text.input_schema;
        }
        resolved.model_display = None;
        resolved.model_display_args.clear();
        resolved
    }

    pub fn resolve_display(&self) -> ResolvedToolDisplay {
        match &self.display {
            Some(display) => {
                display.resolve(&self.call_name, &self.description, &self.input_schema)
            }
            None => ResolvedToolDisplay {
                name: self.call_name.clone(),
                description: self.description.clone(),
                input_schema: self.input_schema.clone(),
            },
        }
    }
}

fn substitute_model_args(text: &str, args: &std::collections::BTreeMap<String, String>) -> String {
    args.iter().fold(text.to_owned(), |text, (name, value)| {
        let placeholder = format!("%{{{name}}}");
        let quoted_value = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into());
        text.replace(&placeholder, &quoted_value)
    })
}

fn substitute_schema_descriptions(
    schema: &mut Value,
    args: &std::collections::BTreeMap<String, String>,
) {
    match schema {
        Value::Object(object) => {
            if let Some(Value::String(description)) = object.get_mut("description") {
                *description = substitute_model_args(description, args);
            }
            for value in object.values_mut() {
                substitute_schema_descriptions(value, args);
            }
        }
        Value::Array(items) => {
            for value in items {
                substitute_schema_descriptions(value, args);
            }
        }
        _ => {}
    }
}
