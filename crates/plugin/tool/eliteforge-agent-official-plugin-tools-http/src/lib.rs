//! Tier 1 declarative HTTP tools.
//!
//! A capability manifest may declare provider-authored REST tool templates in
//! `http_tools`. [`HttpDeclarationFactoryPlugin`] turns each declaration into
//! an in-process [`ToolBinding`] through [`HttpToolsPlugin`]; no native binary
//! or WASM module is required for a pure `manifest.json + skills/` pack.
//!
//! Security invariants enforced here:
//! * the model never chooses the host: the final URL host must be listed in the
//!   provider-authored `allowedHosts` and the `urlTemplate` uses `https`;
//! * redirects are never followed, so an injected `Authorization` header cannot
//!   leak to another host;
//! * private, loopback, link-local and cloud-metadata addresses are blocked
//!   (hosts may explicitly opt in to loopback for local fixtures);
//! * credentials (external account lease or host-managed encrypted variable)
//!   are resolved by the host only for the final hop and never enter model
//!   input, output or diagnostics;
//! * response bodies are read with a hard byte limit and non-2xx diagnostics
//!   are bounded and redacted.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use eliteforge_agent_capability_runtime::{
    DeclarativeHttpCredentialBinding, DeclarativeHttpMethod, DeclarativeHttpOperationKind,
    DeclarativeHttpParameterMapping, DeclarativeHttpToolDeclaration, ExternalAccountRequirement,
    GuardedHttpCredential, HTTP_DECLARATION_FACTORY_PLUGIN_ID, HttpCredentialSpec,
    HttpDeclarationContext, HttpDeclarationFactoryService, HttpDeclarationPluginFactory,
    HttpGuardPolicy, HttpVariableProvider,
};
use eliteforge_agent_core::{
    AgentError, Plugin, PluginContext, PluginError, RunContext, Tool, ToolBinding,
    ToolCatalogEntry, ToolCategory, ToolDescriptor, ToolError, ToolLease, ToolOperationKind,
    ToolOutput, ToolProvider, ToolProviderPlugin, ToolSource,
};
use reqwest::{
    Method, Url,
    header::{CONTENT_TYPE, HeaderName, HeaderValue},
};
use serde_json::{Map, Value, json};

/// Category attached to every declarative HTTP tool binding.
pub fn http_tool_category() -> ToolCategory {
    ToolCategory::named("http_tools", "Declarative HTTP tools")
}

/// Host-side policy for the HTTP declaration factory.
///
/// `allow_loopback` defaults to `false` and only exists for local development
/// and protocol fixtures; it never relaxes `allowedHosts`.
#[derive(Clone, Default)]
pub struct HttpDeclarationFactoryPlugin {
    allow_loopback: bool,
    variable_provider: Option<Arc<dyn HttpVariableProvider>>,
}

impl HttpDeclarationFactoryPlugin {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_allow_loopback(mut self, allow: bool) -> Self {
        self.allow_loopback = allow;
        self
    }

    pub fn with_variable_provider(mut self, provider: Arc<dyn HttpVariableProvider>) -> Self {
        self.variable_provider = Some(provider);
        self
    }
}

#[async_trait]
impl Plugin for HttpDeclarationFactoryPlugin {
    fn id(&self) -> &str {
        HTTP_DECLARATION_FACTORY_PLUGIN_ID
    }

    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        context.provide(HttpDeclarationFactoryService(Arc::new(
            HttpDeclarationFactory {
                allow_loopback: self.allow_loopback,
                variable_provider: self.variable_provider.clone(),
            },
        )))
    }
}

struct HttpDeclarationFactory {
    allow_loopback: bool,
    variable_provider: Option<Arc<dyn HttpVariableProvider>>,
}

impl HttpDeclarationPluginFactory for HttpDeclarationFactory {
    fn create(
        &self,
        id: &str,
        declaration: &DeclarativeHttpToolDeclaration,
        context: &HttpDeclarationContext,
    ) -> Result<Arc<dyn Plugin>, PluginError> {
        Ok(Arc::new(HttpToolsPlugin::build(
            id,
            declaration,
            context,
            self.allow_loopback,
            self.variable_provider.clone(),
        )?))
    }
}

/// One materialized declarative HTTP tool, installable as a plugin.
#[derive(Clone)]
pub struct HttpToolsPlugin {
    inner: Arc<HttpToolState>,
}

struct HttpToolState {
    declaration: DeclarativeHttpToolDeclaration,
    descriptor: ToolDescriptor,
    policy: HttpGuardPolicy,
    input_validator: jsonschema::Validator,
    credential: Option<HttpCredentialSpec>,
    variable_provider: Option<Arc<dyn HttpVariableProvider>>,
    pack_id: String,
}

/// Options used when materializing a declaration outside the manifest factory.
///
/// `from_declaration` is a trusted host Rust API and does not read a manifest,
/// so the caller must carry the same authority a manifest would grant:
/// `permissions` (for example `variable.use:<key>`) and `external_accounts`.
/// Omitting that authority is rejected exactly like an invalid manifest.
#[derive(Clone, Default)]
pub struct HttpToolOptions {
    pub pack_id: String,
    pub namespace: String,
    pub allow_loopback: bool,
    pub variable_provider: Option<Arc<dyn HttpVariableProvider>>,
    /// Host-granted permissions using manifest syntax. A variable credential
    /// requires the exact `variable.use:<key>` entry.
    pub permissions: Vec<String>,
    /// Host-declared external accounts (account kind + scopes) covering any
    /// `credential.kind == external_account` binding.
    pub external_accounts: Vec<ExternalAccountRequirement>,
}

impl HttpToolsPlugin {
    /// Materialize one declaration from trusted host Rust code.
    ///
    /// This entry point does not read a manifest, so the caller must supply the
    /// same authority a manifest would carry through [`HttpToolOptions`]'s
    /// `permissions` and `external_accounts`. Missing authority is rejected
    /// with the same errors as the manifest path (notably a variable credential
    /// needs `variable.use:<key>`). Prefer [`HttpDeclarationFactoryPlugin`] for
    /// declarations that come from manifests.
    pub fn from_declaration(
        declaration: DeclarativeHttpToolDeclaration,
        options: HttpToolOptions,
    ) -> Result<Self, PluginError> {
        for permission in &options.permissions {
            eliteforge_agent_capability_runtime::validate_permission_entry(permission).map_err(
                |message| {
                    PluginError::message(format!(
                        "invalid permission `{}`: {message}",
                        permission.trim()
                    ))
                },
            )?;
        }
        let context = HttpDeclarationContext {
            pack_id: options.pack_id,
            namespace: options.namespace,
            permissions: options.permissions,
            external_accounts: options.external_accounts,
        };
        Self::build(
            &declaration.id.clone(),
            &declaration,
            &context,
            options.allow_loopback,
            options.variable_provider,
        )
    }

    fn build(
        _requested_id: &str,
        declaration: &DeclarativeHttpToolDeclaration,
        context: &HttpDeclarationContext,
        allow_loopback: bool,
        variable_provider: Option<Arc<dyn HttpVariableProvider>>,
    ) -> Result<Self, PluginError> {
        let declaration = declaration.clone();
        validate_declaration_shape(&declaration, allow_loopback).map_err(PluginError::message)?;
        let input_schema = if declaration.input_schema.is_null() {
            json!({"type": "object"})
        } else {
            declaration.input_schema.clone()
        };
        let input_validator = eliteforge_agent_core::compile_schema(&input_schema)
            .map_err(|error| PluginError::message(error.to_string()))?;
        let call_name = derive_call_name(&declaration);
        let operation_kind = match declaration.operation_kind {
            DeclarativeHttpOperationKind::Query => ToolOperationKind::Query,
            DeclarativeHttpOperationKind::Command => ToolOperationKind::Command,
        };
        let descriptor = ToolDescriptor::new(
            declaration.id.clone(),
            call_name,
            declaration.description.clone(),
            input_schema,
        )
        .with_operation_kind(operation_kind);
        let policy = HttpGuardPolicy::new(
            declaration.allowed_hosts.iter().map(String::as_str),
            declaration.response_limit_bytes,
        )
        .with_allow_loopback(allow_loopback)
        .with_timeout(Duration::from_secs(30));
        // Validate the provider-authored template before serving any request.
        let template_probe =
            substitute_placeholders(&declaration.url_template, |name| Ok(name.to_owned()))
                .map_err(PluginError::message)?;
        let probe = Url::parse(&template_probe)
            .map_err(|error| PluginError::message(format!("invalid urlTemplate: {error}")))?;
        eliteforge_agent_capability_runtime::validate_guarded_url(&policy, &probe)
            .map_err(PluginError::message)?;
        let credential = match &declaration.credential {
            None => None,
            Some(DeclarativeHttpCredentialBinding::ExternalAccount {
                account_kind,
                scopes,
                required,
            }) => {
                let requirement = context
                    .external_accounts
                    .iter()
                    .find(|requirement| requirement.account_kind == *account_kind)
                    .ok_or_else(|| {
                        PluginError::message(format!(
                            "HTTP tool {} uses external account kind `{account_kind}` that the manifest does not declare in external_accounts",
                            declaration.id
                        ))
                    })?;
                if scopes
                    .iter()
                    .any(|scope| !requirement.scopes.contains(scope))
                {
                    return Err(PluginError::message(format!(
                        "HTTP tool {} requests scopes not declared by external account kind `{account_kind}`",
                        declaration.id
                    )));
                }
                Some(HttpCredentialSpec::ExternalAccount {
                    account_kind: account_kind.clone(),
                    scopes: scopes.clone(),
                    required: *required,
                })
            }
            Some(DeclarativeHttpCredentialBinding::Variable {
                variable,
                header,
                prefix,
            }) => {
                let variable_key = variable.trim();
                if !eliteforge_agent_capability_runtime::variable_use_permitted(
                    context.permissions.iter().map(String::as_str),
                    variable_key,
                ) {
                    return Err(PluginError::message(format!(
                        "HTTP tool {} variable credential `{variable_key}` requires permission `variable.use:{variable_key}`",
                        declaration.id
                    )));
                }
                Some(HttpCredentialSpec::Variable {
                    variable: variable.clone(),
                    header: header.clone(),
                    prefix: prefix.clone(),
                })
            }
        };
        Ok(Self {
            inner: Arc::new(HttpToolState {
                descriptor,
                policy,
                input_validator,
                credential,
                variable_provider,
                pack_id: context.pack_id.clone(),
                declaration,
            }),
        })
    }

    /// The declaration this plugin materializes.
    pub fn declaration(&self) -> &DeclarativeHttpToolDeclaration {
        &self.inner.declaration
    }

    /// The model-visible descriptor for this tool.
    pub fn descriptor(&self) -> &ToolDescriptor {
        &self.inner.descriptor
    }
}

#[async_trait]
impl Plugin for HttpToolsPlugin {
    fn id(&self) -> &str {
        &self.inner.declaration.id
    }

    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        ToolProviderPlugin::new(self.id(), self.clone())
            .install(context)
            .await
    }
}

#[async_trait]
impl ToolProvider for HttpToolsPlugin {
    fn descriptors(&self) -> Option<Vec<ToolDescriptor>> {
        Some(vec![self.inner.descriptor.clone()])
    }

    fn catalog_metadata(&self) -> Option<Vec<ToolCatalogEntry>> {
        Some(vec![ToolCatalogEntry {
            descriptor: self.inner.descriptor.clone(),
            domain_code: Some(self.domain_code()),
            category: Some(http_tool_category()),
        }])
    }

    async fn lease(&self, _: &RunContext) -> Result<ToolLease, AgentError> {
        let mut binding = ToolBinding::new(
            self.inner.descriptor.clone(),
            HttpToolCall {
                state: self.inner.clone(),
            },
        )
        .with_domain_code(self.domain_code())
        .with_category(http_tool_category())
        .with_source(ToolSource {
            provider_id: Some(self.inner.declaration.id.clone()),
            plugin_id: Some(self.inner.declaration.id.clone()),
            pack_id: (!self.inner.pack_id.is_empty()).then(|| self.inner.pack_id.clone()),
            ..Default::default()
        });
        if self.inner.declaration.operation_kind == DeclarativeHttpOperationKind::Query {
            binding = binding.parallel_safe();
        }
        Ok(ToolLease::new(vec![binding]))
    }
}

impl HttpToolsPlugin {
    fn domain_code(&self) -> String {
        if self.inner.pack_id.is_empty() {
            "http_tools".to_owned()
        } else {
            self.inner.pack_id.clone()
        }
    }
}

#[derive(Clone)]
struct HttpToolCall {
    state: Arc<HttpToolState>,
}

#[async_trait]
impl Tool for HttpToolCall {
    async fn call(&self, arguments: Value, context: &RunContext) -> Result<ToolOutput, ToolError> {
        let state = &self.state;
        let command = state.declaration.operation_kind == DeclarativeHttpOperationKind::Command;
        if !arguments.is_object() {
            return Err(failed("HTTP tool arguments must be a JSON object"));
        }
        if !state.input_validator.is_valid(&arguments) {
            return Err(failed(
                "tool arguments do not match the declared inputSchema",
            ));
        }
        let url = build_request_url(&state.declaration, &arguments)?;
        let mut headers = build_headers(&state.declaration)?;
        let body = build_body(&state.declaration, &arguments)?;
        if body.is_some() && !headers.iter().any(|(name, _)| name == CONTENT_TYPE) {
            let mut value = HeaderValue::from_static("application/json");
            value.set_sensitive(false);
            headers.push((CONTENT_TYPE, value));
        }
        // Validate before touching credentials so a policy failure cannot be
        // mistaken for an indeterminate remote effect.
        eliteforge_agent_capability_runtime::validate_guarded_url(&state.policy, &url)
            .map_err(failed)?;
        for (name, _) in &headers {
            if eliteforge_agent_capability_runtime::is_forbidden_request_header(name) {
                return Err(failed(format!(
                    "request header `{}` is not permitted; use a credential binding",
                    name.as_str()
                )));
            }
        }
        let credential: Option<GuardedHttpCredential> = match &state.credential {
            None => None,
            Some(spec) => spec
                .resolve(context, state.variable_provider.as_ref())
                .await
                .map_err(failed)?,
        };
        let secrets: Vec<String> = credential
            .as_ref()
            .map(|credential| vec![credential.value.expose().to_owned()])
            .unwrap_or_default();
        let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let method = http_method(state.declaration.method);
        let result = eliteforge_agent_capability_runtime::send_guarded_http(
            &state.policy,
            context,
            method,
            url,
            headers,
            body,
            credential,
        )
        .await;
        let response = match result {
            Ok(response) => response,
            Err(error) => {
                let message = eliteforge_agent_capability_runtime::redact_sensitive_text(
                    &error,
                    &secret_refs,
                );
                return if command {
                    Err(ToolError::Indeterminate(format!(
                        "HTTP command outcome is unknown: {message}"
                    )))
                } else {
                    Err(ToolError::Failed(message))
                };
            }
        };
        let text = String::from_utf8(response.body).map_err(|_| {
            failed("response body is not UTF-8 text and cannot be returned to the model")
        })?;
        if !(200..300).contains(&response.status) {
            let safe =
                eliteforge_agent_capability_runtime::redact_sensitive_text(&text, &secret_refs);
            let snippet = truncate_chars(&safe, 2048);
            return Err(failed(format!(
                "HTTP request failed with status {}{}",
                response.status,
                if snippet.is_empty() {
                    String::new()
                } else {
                    format!(": {snippet}")
                }
            )));
        }
        let content_type = response.content_type.clone().unwrap_or_default();
        let lower = content_type.to_ascii_lowercase();
        let trimmed = text.trim_start();
        let parsed =
            if lower.contains("json") || trimmed.starts_with('{') || trimmed.starts_with('[') {
                serde_json::from_str::<Value>(&text).ok()
            } else {
                None
            };
        let headers: BTreeMap<&str, &str> = response
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        let structured = json!({
            "status": response.status,
            "contentType": response.content_type,
            "headers": headers,
            "body": parsed.clone().unwrap_or_else(|| Value::String(text.clone())),
        });
        let mut output = ToolOutput::text(text);
        output.structured = Some(structured);
        Ok(output)
    }
}

fn http_method(method: DeclarativeHttpMethod) -> Method {
    match method {
        DeclarativeHttpMethod::Get => Method::GET,
        DeclarativeHttpMethod::Post => Method::POST,
        DeclarativeHttpMethod::Put => Method::PUT,
        DeclarativeHttpMethod::Patch => Method::PATCH,
        DeclarativeHttpMethod::Delete => Method::DELETE,
    }
}

fn validate_declaration_shape(
    declaration: &DeclarativeHttpToolDeclaration,
    allow_loopback: bool,
) -> Result<(), String> {
    if declaration.id.trim().is_empty() || declaration.id.len() > 128 {
        return Err("HTTP tool id is invalid".into());
    }
    if declaration.allowed_hosts.is_empty() {
        return Err(format!(
            "HTTP tool {} must declare allowedHosts",
            declaration.id
        ));
    }
    let template_probe =
        substitute_placeholders(&declaration.url_template, |name| Ok(name.to_owned())).map_err(
            |error| {
                format!(
                    "HTTP tool {} has an invalid urlTemplate: {error}",
                    declaration.id
                )
            },
        )?;
    let url = Url::parse(&template_probe).map_err(|error| {
        format!(
            "HTTP tool {} has an invalid urlTemplate: {error}",
            declaration.id
        )
    })?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!(
            "HTTP tool {} urlTemplate must not embed credentials",
            declaration.id
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| format!("HTTP tool {} urlTemplate has no host", declaration.id))?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let loopback = host == "localhost"
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if url.scheme() != "https" && !(allow_loopback && loopback && url.scheme() == "http") {
        return Err(format!(
            "HTTP tool {} urlTemplate must use https",
            declaration.id
        ));
    }
    let allowed: std::collections::BTreeSet<String> = declaration
        .allowed_hosts
        .iter()
        .map(|host| host.trim().trim_end_matches('.').to_ascii_lowercase())
        .collect();
    if !allowed.contains(&host) {
        return Err(format!(
            "HTTP tool {} urlTemplate host {host} is not listed in allowedHosts",
            declaration.id
        ));
    }
    if declaration.response_limit_bytes == 0
        || declaration.response_limit_bytes
            > eliteforge_agent_capability_runtime::MAX_GUARDED_HTTP_RESPONSE_BYTES
    {
        return Err(format!(
            "HTTP tool {} responseLimitBytes is out of range",
            declaration.id
        ));
    }
    if matches!(
        declaration.method,
        DeclarativeHttpMethod::Get | DeclarativeHttpMethod::Delete
    ) && !declaration.body_mapping.is_empty()
    {
        return Err(format!(
            "HTTP tool {} must not declare bodyMapping for GET/DELETE",
            declaration.id
        ));
    }
    for (name, value) in &declaration.headers {
        let header = HeaderName::from_bytes(name.trim().as_bytes())
            .map_err(|_| format!("HTTP tool {} has an invalid header name", declaration.id))?;
        if eliteforge_agent_capability_runtime::is_forbidden_request_header(&header) {
            return Err(format!(
                "HTTP tool {} may not set header `{}` directly; use a credential binding",
                declaration.id, name
            ));
        }
        HeaderValue::from_str(value).map_err(|_| {
            format!(
                "HTTP tool {} has an invalid value for header `{name}`",
                declaration.id
            )
        })?;
    }
    Ok(())
}

/// Build the final URL: substitute `{name}` placeholders in the template with
/// input fields, then append `queryMapping` entries.
fn build_request_url(
    declaration: &DeclarativeHttpToolDeclaration,
    arguments: &Value,
) -> Result<Url, ToolError> {
    let substituted = substitute_placeholders(&declaration.url_template, |name| {
        let value = lookup_input(arguments, name)
            .ok_or_else(|| format!("missing required URL template input `{name}`"))?;
        let text = scalar_to_string(value).ok_or_else(|| {
            format!("URL template input `{name}` must be a string, number or boolean")
        })?;
        if text == "." || text == ".." {
            return Err(format!(
                "URL template input `{name}` is not a safe path segment"
            ));
        }
        Ok(encode_path_segment(&text))
    })
    .map_err(failed)?;
    let mut url =
        Url::parse(&substituted).map_err(|error| failed(format!("invalid tool URL: {error}")))?;
    for (key, mapping) in &declaration.query_mapping {
        let value = mapping_value(mapping, arguments, "queryMapping", key)?;
        match value {
            None => {}
            Some(Value::Array(items)) => {
                for item in items {
                    let text = scalar_to_string(&item).ok_or_else(|| {
                        failed(format!(
                            "queryMapping `{key}` array entries must be scalar values"
                        ))
                    })?;
                    url.query_pairs_mut().append_pair(key, &text);
                }
            }
            Some(value) => {
                let text = scalar_to_string(&value).ok_or_else(|| {
                    failed(format!("queryMapping `{key}` must be a scalar value"))
                })?;
                url.query_pairs_mut().append_pair(key, &text);
            }
        }
    }
    Ok(url)
}

fn build_headers(
    declaration: &DeclarativeHttpToolDeclaration,
) -> Result<Vec<(HeaderName, HeaderValue)>, ToolError> {
    let mut headers = Vec::new();
    for (name, value) in &declaration.headers {
        let header = HeaderName::from_bytes(name.trim().as_bytes())
            .map_err(|_| failed(format!("invalid header name `{name}`")))?;
        let value =
            HeaderValue::from_str(value).map_err(|_| failed(format!("invalid header `{name}`")))?;
        headers.push((header, value));
    }
    Ok(headers)
}

fn build_body(
    declaration: &DeclarativeHttpToolDeclaration,
    arguments: &Value,
) -> Result<Option<Vec<u8>>, ToolError> {
    if declaration.body_mapping.is_empty() {
        return Ok(None);
    }
    let mut map = Map::new();
    for (key, mapping) in &declaration.body_mapping {
        if let Some(value) = mapping_value(mapping, arguments, "bodyMapping", key)? {
            map.insert(key.clone(), value);
        }
    }
    let body = serde_json::to_vec(&Value::Object(map))
        .map_err(|error| failed(format!("could not serialize request body: {error}")))?;
    Ok(Some(body))
}

fn mapping_value(
    mapping: &DeclarativeHttpParameterMapping,
    arguments: &Value,
    section: &str,
    key: &str,
) -> Result<Option<Value>, ToolError> {
    if let Some(pointer) = mapping.input.as_deref() {
        match lookup_input(arguments, pointer) {
            Some(value) if !value.is_null() => Ok(Some(value.clone())),
            _ if mapping.required => Err(failed(format!(
                "{section} `{key}` requires input `{pointer}`"
            ))),
            _ => Ok(None),
        }
    } else if let Some(constant) = mapping.constant.as_deref() {
        // Constants are literal strings except for JSON scalars/containers in
        // a request body, where a JSON value is more useful than a quoted one.
        let value = if section == "bodyMapping" {
            serde_json::from_str::<Value>(constant)
                .ok()
                .filter(|value| !value.is_null())
                .unwrap_or_else(|| Value::String(constant.to_owned()))
        } else {
            Value::String(constant.to_owned())
        };
        Ok(Some(value))
    } else {
        Err(failed(format!(
            "{section} `{key}` has neither input nor constant"
        )))
    }
}

/// Resolve a JSON Pointer (`/query`) or a top-level field name (`query`).
fn lookup_input<'a>(input: &'a Value, pointer: &str) -> Option<&'a Value> {
    let pointer = pointer.trim();
    if pointer.is_empty() {
        return None;
    }
    if pointer.starts_with('/') {
        input.pointer(pointer)
    } else {
        input.get(pointer)
    }
}

fn scalar_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn encode_path_segment(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            output.push(byte as char);
        } else {
            output.push_str(&format!("%{byte:02X}"));
        }
    }
    output
}

/// Replace every `{name}` placeholder using `replacement`. A stray `}` or an
/// empty placeholder is rejected.
fn substitute_placeholders(
    template: &str,
    mut replacement: impl FnMut(&str) -> Result<String, String>,
) -> Result<String, String> {
    let mut output = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        output.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let close = after
            .find('}')
            .ok_or_else(|| "urlTemplate has an unclosed placeholder".to_string())?;
        let name = &after[..close];
        if name.is_empty()
            || name.len() > 128
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        {
            return Err("urlTemplate has an invalid placeholder name".into());
        }
        output.push_str(&replacement(name)?);
        rest = &after[close + 1..];
    }
    if rest.contains('}') {
        return Err("urlTemplate has a stray closing brace".into());
    }
    output.push_str(rest);
    Ok(output)
}

/// Stable model-facing call name: explicit `callName` when present, otherwise
/// derived from the declaration id. Invalid or over-long characters are
/// replaced/hashed, matching the MCP adapter's naming discipline.
fn derive_call_name(declaration: &DeclarativeHttpToolDeclaration) -> String {
    let raw = declaration
        .call_name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(declaration.id.as_str());
    let safe: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if !safe.is_empty() && safe.len() <= 64 {
        return safe;
    }
    use sha2::Digest;
    let digest = sha2::Sha256::digest(raw.as_bytes());
    let short: String = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("http_tool_{short}")
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn failed(message: impl Into<String>) -> ToolError {
    ToolError::Failed(message.into())
}
