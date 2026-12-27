//! Data-driven grammar for `manifest.permissions` entries.
//!
//! Permission entries are plain strings shared by several layers: the WASM
//! sandbox declares its host imports (HTTP, storage, logging, ...), the host
//! RPC surface declares the permissions it enforces, and every host may add
//! its own open `host.<segment>` extension permissions. Each owner contributes
//! [`PermissionNamespaceRule`] data; the generic validator below is the only
//! place that interprets them, so adding a permission family is a data change
//! rather than another branch in validation.

/// Maximum accepted length, in bytes, of one permission entry.
pub const MAX_PERMISSION_ENTRY_LEN: usize = 128;

/// Prefix of the open-ended host extension permission namespace:
/// `host.<segment>(.<segment>)*`.
pub const HOST_PERMISSION_PREFIX: &str = "host.";

/// Standard capability-surface permission allowing a pack's UI to list and
/// invoke its own tools through a host capability API.
pub const TOOLS_CALL_PERMISSION: &str = "tools.call";
/// Standard capability-surface permission allowing a pack's UI to call its
/// native backend through a host capability API.
pub const BACKEND_CALL_PERMISSION: &str = "backend.call";
/// Standard capability-surface permission allowing a pack's UI to read the
/// host agent and skill catalogs.
pub const AGENT_READ_PERMISSION: &str = "agent.read";

/// Standard capability-surface permissions owned by the framework rather than
/// the WASM sandbox. The concrete route-to-permission policy stays host
/// specific; the framework only owns these entries' grammar.
pub const STANDARD_SURFACE_PERMISSION_ENTRIES: &[&str] = &[
    TOOLS_CALL_PERMISSION,
    BACKEND_CALL_PERMISSION,
    AGENT_READ_PERMISSION,
];

/// How one permission namespace is recognized and validated.
#[derive(Debug, Clone, Copy)]
pub enum PermissionNamespaceRule {
    /// A closed namespace: the only accepted entries are these exact lowercase
    /// spellings. Several rules may contribute exact entries to the same
    /// namespace (for example the WASM rules and the host RPC rules both cover
    /// `tools`); their entry lists are unioned by the validator.
    Exact {
        namespace: &'static str,
        entries: &'static [&'static str],
    },
    /// Entries beginning with `prefix` are validated by `validate`, which
    /// receives the part after the prefix (for example `http.host:` receives
    /// the bare host).
    Prefix {
        prefix: &'static str,
        validate: fn(&str) -> Result<(), String>,
    },
    /// Entries beginning with `prefix` followed by at least `min_segments`
    /// dot-separated lowercase segments (`[a-z0-9_-]+`).
    SegmentedLowercase {
        prefix: &'static str,
        min_segments: usize,
    },
}

impl PermissionNamespaceRule {
    /// Namespace this rule belongs to: the text before the first `.` or `:` of
    /// its exact entry namespace or prefix.
    pub fn namespace(&self) -> &'static str {
        match self {
            Self::Exact { namespace, .. } => namespace,
            Self::Prefix { prefix, .. } | Self::SegmentedLowercase { prefix, .. } => {
                namespace_of(prefix)
            }
        }
    }
}

/// Rules owned by the capability runtime itself: the standard
/// capability-surface permissions and the open `host.*` extension namespace.
const STANDARD_PERMISSION_RULES: &[PermissionNamespaceRule] = &[
    PermissionNamespaceRule::Exact {
        namespace: "tools",
        entries: &[TOOLS_CALL_PERMISSION],
    },
    PermissionNamespaceRule::Exact {
        namespace: "backend",
        entries: &[BACKEND_CALL_PERMISSION],
    },
    PermissionNamespaceRule::Exact {
        namespace: "agent",
        entries: &[AGENT_READ_PERMISSION],
    },
    PermissionNamespaceRule::SegmentedLowercase {
        prefix: HOST_PERMISSION_PREFIX,
        min_segments: 1,
    },
];

/// Namespace part of a permission entry: the text before the first `.` or `:`.
fn namespace_of(entry: &str) -> &str {
    entry.split(['.', ':']).next().unwrap_or(entry)
}

/// Shape checks shared by every permission namespace.
fn validate_permission_shape(entry: &str) -> Result<(), String> {
    if entry.is_empty() {
        return Err("permission entry must not be empty".into());
    }
    if entry.len() > MAX_PERMISSION_ENTRY_LEN {
        return Err(format!(
            "permission entry must not exceed {MAX_PERMISSION_ENTRY_LEN} bytes"
        ));
    }
    if entry
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err("permission entry must not contain whitespace or control characters".into());
    }
    if entry.contains('*') {
        return Err("permission entry must not contain wildcards".into());
    }
    Ok(())
}

/// Validate the text after a [`PermissionNamespaceRule::SegmentedLowercase`]
/// prefix: at least `min_segments` non-empty dot-separated segments, each made
/// of lowercase ASCII letters, digits, `_` or `-`.
pub fn validate_segmented_lowercase(
    prefix: &str,
    remainder: &str,
    min_segments: usize,
) -> Result<(), String> {
    let segments: Vec<&str> = remainder.split('.').collect();
    let valid = !remainder.is_empty()
        && segments.len() >= min_segments
        && segments.iter().all(|segment| {
            !segment.is_empty()
                && segment.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'_' | b'-')
                })
        });
    if !valid {
        return Err(format!(
            "`{prefix}*` permission must use dot-separated lowercase ASCII segments (letters, digits, '_' or '-'; at least {min_segments} segment(s))"
        ));
    }
    Ok(())
}

/// Validate one permission entry against an explicit rule set.
///
/// The generic shape checks run first. The entry's namespace is then matched
/// case-insensitively against the rules that claim it: a name may only be used
/// when one of them accepts it. Entries in namespaces no rule claims remain
/// accepted for host-extension compatibility.
pub fn validate_permission_entry_with_rules(
    entry: &str,
    rules: &[PermissionNamespaceRule],
) -> Result<(), String> {
    validate_permission_shape(entry)?;
    let namespace = namespace_of(entry);
    let mut claimed = false;
    for rule in rules {
        if !rule.namespace().eq_ignore_ascii_case(namespace) {
            continue;
        }
        claimed = true;
        match rule {
            PermissionNamespaceRule::Exact { entries, .. } => {
                if entries.contains(&entry) {
                    return Ok(());
                }
            }
            PermissionNamespaceRule::Prefix { prefix, validate } => {
                if let Some(remainder) = entry.strip_prefix(prefix) {
                    return validate(remainder);
                }
            }
            PermissionNamespaceRule::SegmentedLowercase {
                prefix,
                min_segments,
            } => {
                if let Some(remainder) = entry.strip_prefix(prefix) {
                    return validate_segmented_lowercase(prefix, remainder, *min_segments);
                }
            }
        }
    }
    if claimed {
        Err(format!(
            "unknown or malformed `{namespace}` permission entry; use a documented lowercase permission"
        ))
    } else {
        Ok(())
    }
}

/// Complete built-in rule set: the WASM sandbox rules, the host RPC
/// permissions and the standard capability-surface rules. Each namespace is
/// declared by the module that enforces it.
pub fn permission_rules() -> Vec<PermissionNamespaceRule> {
    let mut rules = Vec::with_capacity(
        crate::wasm::WASM_PERMISSION_RULES.len()
            + crate::host::RPC_PERMISSION_RULES.len()
            + STANDARD_PERMISSION_RULES.len(),
    );
    rules.extend_from_slice(crate::wasm::WASM_PERMISSION_RULES);
    rules.extend_from_slice(crate::host::RPC_PERMISSION_RULES);
    rules.extend_from_slice(STANDARD_PERMISSION_RULES);
    rules
}

/// Validate one `manifest.permissions` entry against every built-in rule.
///
/// This is shared by manifest validation, the WASM runtime and host policy
/// checks so all of them accept and reject the same allowlist syntax.
///
/// Entries must be non-empty, at most [`MAX_PERMISSION_ENTRY_LEN`] bytes long
/// and free of whitespace, control characters and wildcards. Entries in a
/// claimed namespace must match a documented rule (exact lowercase spelling,
/// `http.host:<bare-host>`, `variable.use:<key>`, or the open
/// `host.<segment>(.<segment>)*` namespace); entries in unknown namespaces are
/// accepted for compatibility.
pub fn validate_permission_entry(entry: &str) -> Result<(), String> {
    validate_permission_entry_with_rules(entry, &permission_rules())
}
