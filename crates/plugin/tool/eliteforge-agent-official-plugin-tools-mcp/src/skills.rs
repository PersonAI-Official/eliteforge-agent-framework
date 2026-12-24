//! SEP-2640 Skills over MCP.
//!
//! A server that advertises the `io.modelcontextprotocol/skills` extension
//! lists light skill metadata with `skills/list`. `SKILL.md` and its files are
//! served through `resources/read`; every read must match the SHA-256 digest
//! from the manifest or it is rejected. [`McpSkillProvider`] exposes those
//! skills to the run-scoped skills runtime under the `mcp.<server>.<name>`
//! namespace.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::Arc,
};

use async_trait::async_trait;
use eliteforge_agent_core::{
    AgentError, RunContext, SkillCatalog, SkillDetail, SkillFile, SkillProvider, SkillResource,
    SkillSummary,
};
use rmcp::model::{
    GetSkillRequest, GetSkillRequestParams, ListSkillsRequest, PaginatedRequestParams,
    ReadResourceRequest, ReadResourceRequestParams, ResourceContents, ServerResult, Skill,
    SkillResources, is_sha256_digest, sha256_digest,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{McpClient, McpError};

/// MCP extension identifier for SEP-2640 Skills.
pub const MCP_SKILLS_EXTENSION_ID: &str = "io.modelcontextprotocol/skills";

/// The namespace segment prefix for skills contributed by MCP servers.
pub const MCP_SKILL_NAMESPACE_PREFIX: &str = "mcp";

/// One file below a skill root, as listed by the server manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpSkillFile {
    /// Resource URI advertised by the server.
    pub uri: String,
    /// Path relative to the skill's root, usable with `skill_read_resource`.
    pub path: String,
    /// `sha256:` digest of the exact bytes served at [`Self::uri`].
    pub digest: String,
    pub size: u64,
}

/// A skill advertised by one MCP server through `skills/list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpSkill {
    /// Skill name from the `SKILL.md` frontmatter (server-local, not namespaced).
    pub name: String,
    pub description: String,
    /// URI of the skill's `SKILL.md`.
    pub uri: String,
    /// `sha256:` digest of `SKILL.md`.
    pub digest: String,
    pub size: u64,
    /// Loadable resource files below the skill root (excludes `SKILL.md`).
    #[serde(default)]
    pub files: Vec<McpSkillFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compatibility: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

/// Non-fatal problem found while reading a server's skill listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpSkillDiagnostic {
    pub uri: String,
    pub message: String,
}

/// Result of discovering all skills served by one MCP connection.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpSkillCatalog {
    /// Whether the server negotiated the SEP-2640 extension and this
    /// connection was configured to use skills.
    pub supported: bool,
    pub skills: Vec<McpSkill>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<McpSkillDiagnostic>,
}

impl McpClient {
    /// Whether this connection can serve SEP-2640 skills.
    ///
    /// Requires both the local `skills_enabled` switch and the server's
    /// advertised `io.modelcontextprotocol/skills` extension.
    pub fn supports_skills(&self) -> bool {
        self.0.config.skills_enabled
            && self.0.peer.peer_info().is_some_and(|info| {
                info.capabilities
                    .extensions
                    .as_ref()
                    .is_some_and(|extensions| extensions.contains_key(MCP_SKILLS_EXTENSION_ID))
            })
    }

    /// List every skill the server advertises (`skills/list`), following
    /// pagination with byte, count, page and cursor-cycle guards.
    pub async fn list_skills(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<McpSkillCatalog, McpError> {
        if !self.supports_skills() {
            return Ok(McpSkillCatalog::default());
        }
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        let mut seen_uris = HashSet::new();
        let mut seen_names = HashSet::new();
        let mut total_bytes = 0usize;
        let mut skills = Vec::new();
        let mut diagnostics = Vec::new();
        for _ in 0..self.0.config.max_pages {
            let params = cursor
                .take()
                .map(|cursor| PaginatedRequestParams::default().with_cursor(Some(cursor)));
            let response = self
                .request(
                    params
                        .map_or_else(ListSkillsRequest::default, ListSkillsRequest::with_param)
                        .into(),
                    cancellation.cancelled(),
                    true,
                )
                .await?;
            let ServerResult::ListSkillsResult(page) = response else {
                return Err(McpError::Protocol);
            };
            total_bytes = total_bytes.saturating_add(
                serde_json::to_vec(&page)
                    .map_err(|_| McpError::Protocol)?
                    .len(),
            );
            if total_bytes > self.0.config.max_result_bytes
                || skills.len().saturating_add(page.skills.len()) > self.0.config.max_skills
            {
                return Err(McpError::DiscoveryLimit);
            }
            for skill in page.skills {
                match convert_skill(&skill) {
                    Ok(skill) => {
                        if !seen_uris.insert(skill.uri.clone())
                            || !seen_names.insert(skill.name.clone())
                        {
                            return Err(McpError::InvalidSkill);
                        }
                        skills.push(skill);
                    }
                    Err(reason) => diagnostics.push(McpSkillDiagnostic {
                        uri: skill.uri.clone(),
                        message: reason,
                    }),
                }
            }
            match page.next_cursor {
                None => {
                    skills.sort_by(|left, right| left.name.cmp(&right.name));
                    return Ok(McpSkillCatalog {
                        supported: true,
                        skills,
                        diagnostics,
                    });
                }
                Some(next)
                    if next.len() <= self.0.config.max_result_bytes
                        && seen_cursors.insert(next.clone()) =>
                {
                    cursor = Some(next)
                }
                Some(_) => return Err(McpError::DiscoveryLimit),
            }
        }
        Err(McpError::DiscoveryLimit)
    }

    /// Discover the skills contributed by this connection.
    ///
    /// Alias for [`Self::list_skills`] for hosts that call tool and skill
    /// discovery side by side.
    pub async fn discover_skills(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<McpSkillCatalog, McpError> {
        self.list_skills(cancellation).await
    }

    /// Fetch the authoritative manifest for one skill (`skills/get`).
    pub async fn get_skill(
        &self,
        uri: &str,
        cancellation: &CancellationToken,
    ) -> Result<McpSkill, McpError> {
        if !self.supports_skills() {
            return Err(McpError::UnsupportedSkill);
        }
        let request = GetSkillRequest::new(GetSkillRequestParams::new(uri.to_owned()));
        let response = self
            .request(request.into(), cancellation.cancelled(), true)
            .await?;
        let ServerResult::GetSkillResult(result) = response else {
            return Err(McpError::Protocol);
        };
        if result.skill.uri != uri {
            return Err(McpError::Protocol);
        }
        convert_skill(&result.skill).map_err(|_| McpError::InvalidSkill)
    }

    /// Read one skill file through `resources/read` and verify its SHA-256
    /// digest before returning its text.
    ///
    /// `expected_sha256` may be either the manifest's `sha256:<hex>` form or
    /// the bare 64-character hex digest. Any mismatch is `McpError::SkillIntegrity`
    /// and the content is never returned.
    pub async fn read_skill_file(
        &self,
        uri: &str,
        expected_sha256: &str,
        cancellation: &CancellationToken,
    ) -> Result<String, McpError> {
        let expected = normalize_digest(expected_sha256).ok_or(McpError::SkillIntegrity)?;
        let request = ReadResourceRequest::new(ReadResourceRequestParams::new(uri.to_owned()));
        let response = self
            .request(request.into(), cancellation.cancelled(), true)
            .await?;
        let ServerResult::ReadResourceResult(result) = response else {
            return Err(McpError::Protocol);
        };
        if serde_json::to_vec(&result)
            .map_err(|_| McpError::Protocol)?
            .len()
            > self.0.config.max_result_bytes
        {
            return Err(McpError::ResultLimit);
        }
        let content = result
            .contents
            .iter()
            .find(|content| match content {
                ResourceContents::TextResourceContents {
                    uri: content_uri, ..
                }
                | ResourceContents::BlobResourceContents {
                    uri: content_uri, ..
                } => content_uri == uri,
                _ => false,
            })
            .ok_or(McpError::SkillResourceNotFound)?;
        let text = match content {
            ResourceContents::TextResourceContents { text, .. } => text,
            // Skill files are text; a binary payload cannot be returned as a
            // text `SkillResource` and must not bypass the digest check.
            _ => return Err(McpError::InvalidSkill),
        };
        if !sha256_digest(text.as_bytes()).eq_ignore_ascii_case(&expected) {
            return Err(McpError::SkillIntegrity);
        }
        Ok(text.clone())
    }
}

fn normalize_digest(digest: &str) -> Option<String> {
    let digest = digest.trim();
    let candidate = if digest.len() == 64 {
        format!("sha256:{digest}")
    } else {
        digest.to_string()
    };
    let candidate = candidate.to_ascii_lowercase();
    is_sha256_digest(&candidate).then_some(candidate)
}

fn optional_string(extra: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    extra
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|value| !value.trim().is_empty())
}

fn frontmatter_metadata(extra: &serde_json::Map<String, Value>) -> BTreeMap<String, String> {
    let Some(metadata) = extra.get("metadata").and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    metadata
        .iter()
        .filter_map(|(key, value)| {
            value
                .as_str()
                .map(|value| (key.clone(), value.to_owned()))
                .or_else(|| (!value.is_null()).then(|| (key.clone(), value.to_string())))
        })
        .collect()
}

/// Convert one wire `Skill` into the digest-verified client shape.
///
/// Skills whose resource list is `"dynamic"` are rejected because there is no
/// digest to verify against; they are reported as a diagnostic by the caller.
fn convert_skill(skill: &Skill) -> Result<McpSkill, String> {
    skill
        .validate()
        .map_err(|error| format!("invalid skill manifest: {error}"))?;
    let SkillResources::Files(files) = &skill.resources else {
        return Err(
            "dynamic skill resources are not supported because files cannot be digest-verified"
                .to_string(),
        );
    };
    let mut resources = Vec::new();
    let mut skill_md = None;
    let mut paths = BTreeSet::new();
    for file in files {
        let path = skill_file_path(&skill.uri, &file.uri).ok_or_else(|| {
            format!(
                "skill file `{}` is outside the skill root or has an unsupported URI",
                file.uri
            )
        })?;
        if !paths.insert(path.clone()) {
            return Err(format!("skill lists resource path `{path}` twice"));
        }
        if file.uri == skill.uri {
            skill_md = Some((file.digest.clone(), file.size));
        } else {
            resources.push(McpSkillFile {
                uri: file.uri.clone(),
                path,
                digest: file.digest.clone(),
                size: file.size,
            });
        }
    }
    let (digest, size) =
        skill_md.ok_or_else(|| "skill manifest does not list its own SKILL.md".to_string())?;
    resources.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(McpSkill {
        name: skill.name().to_owned(),
        description: skill.frontmatter.description.clone(),
        uri: skill.uri.clone(),
        digest,
        size,
        files: resources,
        license: optional_string(&skill.frontmatter.extra, "license"),
        compatibility: optional_string(&skill.frontmatter.extra, "compatibility"),
        allowed_tools: optional_string(&skill.frontmatter.extra, "allowed-tools")
            .or_else(|| optional_string(&skill.frontmatter.extra, "allowed_tools")),
        metadata: frontmatter_metadata(&skill.frontmatter.extra),
    })
}

/// Path of `file_uri` relative to the directory that holds `skill_uri`.
fn skill_file_path(skill_uri: &str, file_uri: &str) -> Option<String> {
    let root = skill_uri.strip_suffix("SKILL.md")?;
    let relative = file_uri.strip_prefix(root)?;
    if relative.is_empty() || relative.contains(['?', '#']) {
        return None;
    }
    let mut parts = Vec::new();
    for part in relative.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        parts.push(part);
    }
    Some(parts.join("/"))
}

/// [`SkillProvider`] backed by one already-connected MCP client.
///
/// The provider is meant to be placed in `RunContext.extensions` through
/// `RunSkillProviders`, so its skill catalog disappears with the run. Names
/// are namespaced as `mcp.<server_code>.<skill_name>` and can never shadow a
/// local skill.
#[derive(Clone)]
pub struct McpSkillProvider {
    server_code: String,
    client: McpClient,
    skills: Arc<Vec<McpSkill>>,
    index: Arc<BTreeMap<String, usize>>,
}

impl McpSkillProvider {
    /// Create a provider from the skills returned by [`McpClient::list_skills`].
    ///
    /// `server_code` is the host's stable, user-visible MCP server identifier
    /// and forms the namespace seen by the Agent.
    pub fn new(server_code: impl Into<String>, client: McpClient, skills: Vec<McpSkill>) -> Self {
        let server_code = server_code.into();
        let index = skills
            .iter()
            .enumerate()
            .map(|(position, skill)| (Self::namespaced_name(&server_code, &skill.name), position))
            .collect();
        Self {
            server_code,
            client,
            skills: Arc::new(skills),
            index: Arc::new(index),
        }
    }

    /// The namespaced Agent-facing name of one server-local skill.
    pub fn namespaced_name(server_code: &str, skill_name: &str) -> String {
        format!("{MCP_SKILL_NAMESPACE_PREFIX}.{server_code}.{skill_name}")
    }

    /// All namespaced skill names contributed by this provider.
    pub fn namespaced_names(&self) -> Vec<String> {
        self.index.keys().cloned().collect()
    }

    pub fn server_code(&self) -> &str {
        &self.server_code
    }

    fn lookup(&self, namespaced_name: &str) -> Option<&McpSkill> {
        self.index
            .get(namespaced_name)
            .and_then(|position| self.skills.get(*position))
    }

    fn summary(&self, namespaced_name: &str, skill: &McpSkill) -> SkillSummary {
        let mut metadata = skill.metadata.clone();
        metadata.insert("mcp.server".into(), self.server_code.clone());
        metadata.insert("mcp.skill".into(), skill.name.clone());
        metadata.insert("mcp.uri".into(), skill.uri.clone());
        metadata.insert("mcp.sha256".into(), skill.digest.clone());
        SkillSummary {
            name: namespaced_name.to_owned(),
            description: skill.description.clone(),
            source: format!("{MCP_SKILL_NAMESPACE_PREFIX}.{}", self.server_code),
            location: skill.uri.clone(),
            license: skill.license.clone(),
            compatibility: skill.compatibility.clone(),
            metadata,
            allowed_tools: skill.allowed_tools.clone(),
        }
    }
}

fn agent_error(error: McpError) -> AgentError {
    AgentError::Run(format!("MCP skill request failed: {error}"))
}

fn skill_integrity_error() -> AgentError {
    agent_error(McpError::SkillIntegrity)
}

#[async_trait]
impl SkillProvider for McpSkillProvider {
    async fn catalog(&self, _context: &RunContext) -> Result<SkillCatalog, AgentError> {
        let skills = self
            .skills
            .iter()
            .map(|skill| {
                self.summary(
                    &Self::namespaced_name(&self.server_code, &skill.name),
                    skill,
                )
            })
            .collect();
        Ok(SkillCatalog {
            skills,
            diagnostics: Vec::new(),
        })
    }

    async fn load(&self, context: &RunContext, name: &str) -> Result<SkillDetail, AgentError> {
        let expected = self
            .lookup(name)
            .ok_or_else(|| AgentError::Run(format!("MCP skill `{name}` is not available")))?;
        // Anchor to the skills/list snapshot. A later `skills/get` may report
        // a new digest; accepting it would let the server swap content after
        // approval. Read the snapshot URI and verify against its digest/size.
        let markdown = self
            .client
            .read_skill_file(&expected.uri, &expected.digest, &context.cancellation)
            .await
            .map_err(agent_error)?;
        if markdown.len() as u64 != expected.size {
            return Err(skill_integrity_error());
        }
        Ok(SkillDetail {
            skill: self.summary(name, expected),
            skill_markdown: markdown,
            // The set of loadable files is also frozen at listing time;
            // anything newly advertised later is not exposed to the Agent.
            files: expected
                .files
                .iter()
                .map(|file| SkillFile {
                    path: file.path.clone(),
                    size_bytes: file.size,
                })
                .collect(),
        })
    }

    async fn read_resource(
        &self,
        context: &RunContext,
        name: &str,
        path: &str,
    ) -> Result<SkillResource, AgentError> {
        let expected = self
            .lookup(name)
            .ok_or_else(|| AgentError::Run(format!("MCP skill `{name}` is not available")))?;
        let file = expected
            .files
            .iter()
            .find(|file| file.path == path)
            .ok_or_else(|| {
                AgentError::Run(format!("MCP skill `{name}` has no resource `{path}`"))
            })?;
        let content = self
            .client
            .read_skill_file(&file.uri, &file.digest, &context.cancellation)
            .await
            .map_err(agent_error)?;
        if content.len() as u64 != file.size {
            return Err(skill_integrity_error());
        }
        Ok(SkillResource {
            skill_name: name.to_owned(),
            path: path.to_owned(),
            content,
        })
    }

    fn release(&self, _context: &RunContext) {}
}
