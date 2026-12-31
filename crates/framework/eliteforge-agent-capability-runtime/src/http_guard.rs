//! Shared outbound HTTP safety guard for Tier 1 declarative HTTP tools and the
//! Tier 2b WASM host HTTP import.
//!
//! Both callers accept provider-authored endpoint templates and host-injected
//! credentials. This module is the single choke point that enforces the target
//! host allowlist, disables redirects (so an injected `Authorization` header can
//! never leave the approved host), refuses private/loopback/metadata addresses
//! unless explicitly opted in by the host for local development, bounds the
//! response body and keeps secrets out of diagnostics.

use async_trait::async_trait;
use eliteforge_agent_core::RunContext;
use reqwest::{
    Client, Method, Url,
    header::{HeaderName, HeaderValue},
    redirect::Policy,
};
use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use crate::{ExternalAccountBroker, ExternalCredentialRequest, SecretValue};

/// Upper bound accepted for a declarative or WASM host HTTP response body.
pub const MAX_GUARDED_HTTP_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Default wall-clock timeout for one outbound request.
pub const DEFAULT_GUARDED_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound accepted for one outbound request timeout.
pub const MAX_GUARDED_HTTP_TIMEOUT: Duration = Duration::from_secs(120);

/// Host-managed encrypted variable resolver.
///
/// Hosts install an implementation either on the HTTP declaration factory or in
/// `RunContext.extensions` (`Arc<dyn HttpVariableProvider>`). The secret is read
/// from the host store immediately before the request leaves the process and is
/// never exposed to the model or a WASM guest.
#[async_trait]
pub trait HttpVariableProvider: Send + Sync {
    async fn resolve_variable(
        &self,
        variable: &str,
        run: &RunContext,
    ) -> Result<SecretValue, String>;
}

/// Resolve the variable provider from the run extension first, then from the
/// host-installed default.
pub fn resolve_variable_provider(
    run: &RunContext,
    fallback: Option<&Arc<dyn HttpVariableProvider>>,
) -> Option<Arc<dyn HttpVariableProvider>> {
    run.extensions
        .get::<Arc<dyn HttpVariableProvider>>()
        .map(|provider| (*provider).clone())
        .or_else(|| fallback.cloned())
}

/// Allowlist and resource policy for a single outbound request.
#[derive(Debug, Clone)]
pub struct HttpGuardPolicy {
    allowed_hosts: BTreeSet<String>,
    allow_loopback: bool,
    max_response_bytes: usize,
    timeout: Duration,
}

impl HttpGuardPolicy {
    /// `allowed_hosts` must contain bare host names; the caller validates that
    /// the URL template host is one of them before any request is issued.
    pub fn new(
        allowed_hosts: impl IntoIterator<Item = impl AsRef<str>>,
        max_response_bytes: usize,
    ) -> Self {
        Self {
            allowed_hosts: allowed_hosts
                .into_iter()
                .map(|host| normalize_guard_host(host.as_ref()))
                .filter(|host| !host.is_empty())
                .collect(),
            allow_loopback: false,
            max_response_bytes: max_response_bytes.clamp(1, MAX_GUARDED_HTTP_RESPONSE_BYTES),
            timeout: DEFAULT_GUARDED_HTTP_TIMEOUT,
        }
    }

    /// Explicit host opt-in for local development and protocol fixtures. It does
    /// not relax the host allowlist; only loopback addresses become reachable.
    pub fn with_allow_loopback(mut self, allow: bool) -> Self {
        self.allow_loopback = allow;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.clamp(Duration::from_millis(1), MAX_GUARDED_HTTP_TIMEOUT);
        self
    }

    pub fn allowed_hosts(&self) -> &BTreeSet<String> {
        &self.allowed_hosts
    }

    pub fn max_response_bytes(&self) -> usize {
        self.max_response_bytes
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn allows_loopback(&self) -> bool {
        self.allow_loopback
    }
}

/// A response returned after every guard has passed.
#[derive(Debug, Clone)]
pub struct GuardedHttpResponse {
    pub status: u16,
    pub content_type: Option<String>,
    /// A small allowlist of non-sensitive response headers.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Host-injected credential binding resolved into a final header value.
#[derive(Clone)]
pub struct GuardedHttpCredential {
    pub header: HeaderName,
    pub value: SecretValue,
}

impl std::fmt::Debug for GuardedHttpCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuardedHttpCredential")
            .field("header", &self.header.as_str())
            .field("value", &"[REDACTED]")
            .finish()
    }
}

impl GuardedHttpCredential {
    /// Bearer (or custom-prefix) credential injected into a header.
    pub fn header(name: &str, value: SecretValue) -> Result<Self, String> {
        let header = HeaderName::from_bytes(name.trim().as_bytes())
            .map_err(|_| "invalid credential header name".to_string())?;
        if is_forbidden_credential_header(&header) {
            return Err(format!(
                "credential header `{}` is not permitted",
                header.as_str()
            ));
        }
        Ok(Self { header, value })
    }
}

/// Host-injected credential description before resolution.
#[derive(Debug, Clone)]
pub enum HttpCredentialSpec {
    ExternalAccount {
        account_kind: String,
        scopes: Vec<String>,
        required: bool,
    },
    Variable {
        variable: String,
        header: String,
        prefix: String,
    },
}

impl HttpCredentialSpec {
    /// Acquire the credential for one outbound request. External account tokens
    /// are minted by the host broker; variable values by the host variable
    /// provider. Errors never include secret material.
    pub async fn resolve(
        &self,
        run: &RunContext,
        variable_provider: Option<&Arc<dyn HttpVariableProvider>>,
    ) -> Result<Option<GuardedHttpCredential>, String> {
        match self {
            Self::ExternalAccount {
                account_kind,
                scopes,
                required,
            } => {
                let Some(broker) = run
                    .extensions
                    .get::<Arc<dyn ExternalAccountBroker>>()
                    .map(|broker| (*broker).clone())
                else {
                    if *required {
                        return Err("external account service is not installed for this run".into());
                    }
                    return Ok(None);
                };
                match broker
                    .acquire_credential(
                        run,
                        &ExternalCredentialRequest {
                            account_kind: account_kind.clone(),
                            scopes: scopes.clone(),
                            account_code: None,
                            force_refresh: false,
                            resource: None,
                        },
                    )
                    .await
                {
                    Ok(lease) => {
                        let token_type = lease.token_type.trim();
                        let prefix = if token_type.is_empty() {
                            "Bearer"
                        } else {
                            token_type
                        };
                        let raw = format!("{} {}", prefix, lease.bearer_token.expose());
                        if raw.contains('\r') || raw.contains('\n') {
                            return Err("external account returned an invalid token".into());
                        }
                        HeaderValue::from_str(&raw).map_err(|_| {
                            "external account returned an invalid token".to_string()
                        })?;
                        Ok(Some(GuardedHttpCredential {
                            header: HeaderName::from_static("authorization"),
                            value: SecretValue::new(raw),
                        }))
                    }
                    Err(error) => {
                        if *required {
                            Err(format!("external account credential unavailable: {error}"))
                        } else {
                            Ok(None)
                        }
                    }
                }
            }
            Self::Variable {
                variable,
                header,
                prefix,
            } => {
                let Some(provider) = resolve_variable_provider(run, variable_provider) else {
                    return Err(format!(
                        "credential variable `{variable}` cannot be resolved: no host variable provider is installed"
                    ));
                };
                let secret = provider
                    .resolve_variable(variable, run)
                    .await
                    .map_err(|error| {
                        redact_sensitive_text(
                            &format!("credential variable `{variable}` unavailable: {error}"),
                            &[],
                        )
                    })?;
                let value = format!("{}{}", prefix, secret.expose());
                if value.contains('\r') || value.contains('\n') {
                    return Err("credential value contains invalid characters".into());
                }
                let header_name = HeaderName::from_bytes(header.trim().as_bytes())
                    .map_err(|_| "invalid credential header name".to_string())?;
                if is_forbidden_credential_header(&header_name) {
                    return Err(format!(
                        "credential header `{}` is not permitted",
                        header_name.as_str()
                    ));
                }
                HeaderValue::from_str(&value).map_err(|_| {
                    "credential value cannot be represented as a header".to_string()
                })?;
                Ok(Some(GuardedHttpCredential {
                    header: header_name,
                    value: SecretValue::new(value),
                }))
            }
        }
    }
}

/// Headers a host-injected credential must never occupy.
///
/// Credential bindings are authored by the provider or explicitly allowlisted
/// by the host, so end-to-end authentication headers such as `Authorization`
/// and `Cookie` are allowed here. Only transport/framing controls (hop-by-hop
/// headers plus `Host` and `Content-Length`) are refused. Model input, static
/// manifest `headers` and WASM guest-specified headers still go through the
/// stricter [`is_forbidden_request_header`].
pub fn is_forbidden_credential_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "host"
            | "content-length"
            | "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

/// Request headers this guard never lets the model or guest set directly.
pub fn is_forbidden_request_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "host"
            | "content-length"
            | "connection"
            | "transfer-encoding"
            | "upgrade"
            | "proxy-connection"
            | "keep-alive"
            | "te"
            | "trailer"
    )
}

/// Response headers that are safe to surface to a model or WASM guest.
fn is_safe_response_header(name: &str) -> bool {
    matches!(
        name,
        "content-type"
            | "content-length"
            | "content-language"
            | "etag"
            | "last-modified"
            | "retry-after"
            | "x-request-id"
            | "cache-control"
    )
}

/// Validate the final URL against scheme, credentials-in-URL and host allowlist
/// rules. Every redirect hop would also pass through here (redirects disabled).
pub fn validate_guarded_url(policy: &HttpGuardPolicy, url: &Url) -> Result<(), String> {
    let host = normalize_guard_host(
        url.host_str()
            .ok_or_else(|| "URL has no host".to_string())?,
    );
    if url.username() != "" || url.password().is_some() {
        return Err("URL must not embed credentials".into());
    }
    if url.fragment().is_some() {
        return Err("URL must not contain a fragment".into());
    }
    let https = url.scheme() == "https";
    let loopback_http = policy.allow_loopback && url.scheme() == "http" && is_loopback_host(&host);
    if !https && !loopback_http {
        return Err("URL must use https".into());
    }
    let host_ok = policy.allowed_hosts.contains(&host);
    if !host_ok {
        return Err(format!(
            "URL host `{host}` is not permitted by allowedHosts"
        ));
    }
    if let Some(port) = url.port()
        && port != 443
        && !(policy.allow_loopback && is_loopback_host(&host))
    {
        return Err("URL target port is not permitted".into());
    }
    if !url.path().starts_with('/') {
        return Err("URL path is invalid".into());
    }
    Ok(())
}

/// Canonical host form shared by policy allowlists and URL checks. IPv6 URL
/// hosts are bracketed; policies store the bare address (for example
/// `[::1]` and `[::1].` both normalize to `::1`).
fn normalize_guard_host(host: &str) -> String {
    let host = host.trim().trim_end_matches('.');
    let host = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host);
    host.to_ascii_lowercase()
}

fn is_loopback_host(host: &str) -> bool {
    host == "localhost"
        || host
            .strip_prefix('[')
            .and_then(|inner| inner.strip_suffix(']'))
            .unwrap_or(host)
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Per-call outcome of the DNS check.
#[derive(Debug)]
enum ResolvedTarget {
    Literal(IpAddr),
    Domain(Vec<SocketAddr>),
}

async fn resolve_target(policy: &HttpGuardPolicy, url: &Url) -> Result<ResolvedTarget, String> {
    let host = url
        .host_str()
        .ok_or_else(|| "URL has no host".to_string())?
        .trim_end_matches('.');
    let port = url.port_or_known_default().unwrap_or(443);
    if let Ok(ip) = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        check_ip(policy, ip)?;
        return Ok(ResolvedTarget::Literal(ip));
    }
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| format!("could not resolve permitted host `{host}`"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("could not resolve permitted host `{host}`"));
    }
    for addr in &addrs {
        if !is_fake_ip(addr.ip()) {
            check_ip(policy, addr.ip())?;
        }
    }
    Ok(ResolvedTarget::Domain(addrs))
}

fn check_ip(policy: &HttpGuardPolicy, ip: IpAddr) -> Result<(), String> {
    if is_forbidden_ip(ip, policy.allow_loopback) {
        return Err(format!(
            "target address `{ip}` is blocked by the SSRF policy"
        ));
    }
    Ok(())
}

/// True when `ip` falls in the RFC 2544 benchmarking range (`198.18.0.0/15`),
/// which Fake-IP TUN proxies (Clash, Surge, Mihomo, etc.) use for synthetic DNS
/// responses. Literal URLs in this range remain blocked, while domain DNS
/// resolutions into it are allowed so guarded HTTP works behind TUN proxies.
fn is_fake_ip(ip: IpAddr) -> bool {
    let v4 = match ip {
        IpAddr::V4(v4) => v4,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
            Some(v4) => v4,
            None => return false,
        },
    };
    let octets = v4.octets();
    octets[0] == 198 && (octets[1] & 0xfe) == 18
}

/// True when `ip` is not a public, globally routable address. Loopback is
/// allowed only when the host explicitly opted in.
pub fn is_forbidden_ip(ip: IpAddr, allow_loopback: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_ipv4(v4, allow_loopback),
        IpAddr::V6(v6) => is_forbidden_ipv6(v6, allow_loopback),
    }
}

fn is_forbidden_ipv4(ip: Ipv4Addr, allow_loopback: bool) -> bool {
    let octets = ip.octets();
    if ip.is_loopback() {
        return !allow_loopback;
    }
    if ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
    {
        return true;
    }
    // CGNAT (100.64.0.0/10), IETF protocol assignments (192.0.0.0/24),
    // benchmarking (198.18.0.0/15), reserved (240.0.0.0/4) and "this network".
    octets[0] == 0
        || (octets[0] == 100 && (octets[1] & 0xc0) == 64)
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        || (octets[0] == 198 && (octets[1] & 0xfe) == 18)
        || octets[0] >= 240
}

fn is_forbidden_ipv6(ip: Ipv6Addr, allow_loopback: bool) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_forbidden_ipv4(v4, allow_loopback);
    }
    if ip.is_loopback() {
        return !allow_loopback;
    }
    if ip.is_unspecified() || ip.is_multicast() {
        return true;
    }
    let segments = ip.segments();
    // Unique local (fc00::/7), link local (fe80::/10), documentation (2001:db8::/32).
    (segments[0] & 0xfe00) == 0xfc00
        || (segments[0] & 0xffc0) == 0xfe80
        || (segments[0] == 0x2001 && segments[1] == 0xdb8)
        // Site local deprecated (fec0::/10).
        || (segments[0] & 0xffc0) == 0xfec0
}

/// Execute one guarded outbound HTTP request.
///
/// Redirects are never followed. The request is cancelled when the run is
/// cancelled and bounded by the policy timeout and response size limit.
pub async fn send_guarded_http(
    policy: &HttpGuardPolicy,
    run: &RunContext,
    method: Method,
    url: Url,
    headers: Vec<(HeaderName, HeaderValue)>,
    body: Option<Vec<u8>>,
    credential: Option<GuardedHttpCredential>,
) -> Result<GuardedHttpResponse, String> {
    validate_guarded_url(policy, &url)?;
    for (name, _) in &headers {
        if is_forbidden_request_header(name) {
            return Err(format!(
                "request header `{}` is not permitted; use a credential binding",
                name.as_str()
            ));
        }
    }
    let target = resolve_target(policy, &url).await?;
    let host = url
        .host_str()
        .ok_or_else(|| "URL has no host".to_string())?
        .trim_end_matches('.')
        .to_owned();
    let mut builder = Client::builder()
        .redirect(Policy::none())
        .connect_timeout(policy.timeout.min(Duration::from_secs(10)))
        .timeout(policy.timeout)
        .user_agent("EliteForge-Agent-Framework")
        .https_only(false);
    match target {
        ResolvedTarget::Domain(addrs) => {
            builder = builder.resolve_to_addrs(&host, &addrs);
        }
        ResolvedTarget::Literal(ip) => {
            // A literal IP target is already validated; no DNS pinning needed.
            let _ = ip;
        }
    }
    let client = builder
        .build()
        .map_err(|_| "could not build outbound HTTP client".to_string())?;
    let mut request = client.request(method, url);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    if let Some(credential) = credential {
        let mut value = HeaderValue::from_str(credential.value.expose())
            .map_err(|_| "credential cannot be represented as a header".to_string())?;
        value.set_sensitive(true);
        request = request.header(credential.header, value);
    }
    if let Some(body) = body {
        request = request.body(body);
    }
    let response = tokio::select! {
        biased;
        _ = run.cancellation.cancelled() => return Err("outbound HTTP request was cancelled".into()),
        result = request.send() => result.map_err(|_| "outbound HTTP request failed".to_string())?,
    };
    let status = response.status();
    if status.is_redirection() {
        return Err(format!(
            "HTTP redirects are not followed (received status {})",
            status.as_u16()
        ));
    }
    let header_map = response.headers().clone();
    let content_type = header_map
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let mut readable = Vec::new();
    for (name, value) in &header_map {
        let lower = name.as_str().to_ascii_lowercase();
        if is_safe_response_header(&lower)
            && let Ok(text) = value.to_str()
        {
            readable.push((lower, text.to_owned()));
        }
    }
    let body = read_limited_body(response, policy.max_response_bytes).await?;
    Ok(GuardedHttpResponse {
        status: status.as_u16(),
        content_type,
        headers: readable,
        body,
    })
}

async fn read_limited_body(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(format!("response exceeds the {limit} byte limit"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "failed to read outbound HTTP response".to_string())?
    {
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err(format!("response exceeds the {limit} byte limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Remove literal secrets and bearer-style credentials from a diagnostic
/// message before it reaches a model, log or guest.
pub fn redact_sensitive_text(message: &str, secrets: &[&str]) -> String {
    let mut output = message.to_owned();
    for secret in secrets {
        if secret.is_empty() {
            continue;
        }
        output = output.replace(secret, "[REDACTED]");
    }
    redact_bearer_tokens(&output)
}

/// Replace `Bearer <token>` and common query credential parameters with a
/// stable redaction marker while leaving ordinary prose intact.
pub fn redact_bearer_tokens(message: &str) -> String {
    let mut result = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(index) = find_bearer(rest) {
        result.push_str(&rest[..index]);
        result.push_str("Bearer [REDACTED]");
        let after = &rest[index + "Bearer".len()..];
        let trimmed = after.trim_start();
        let token_start = after.len() - trimmed.len();
        let token_len = trimmed
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ')' | ']'))
            .unwrap_or(trimmed.len());
        rest = &after[token_start + token_len..];
    }
    result.push_str(rest);
    result
}

fn find_bearer(text: &str) -> Option<usize> {
    let lower = text.to_ascii_lowercase();
    let mut from = 0usize;
    while let Some(found) = lower[from..].find("bearer ") {
        let index = from + found;
        let boundary = index == 0
            || !text[..index]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric());
        if boundary {
            return Some(index);
        }
        from = index + 1;
    }
    None
}

/// Strip query strings from a URL mentioned in an error, keeping only the
/// scheme/host/path so accidental token-bearing links never reach diagnostics.
pub fn redact_url_for_diagnostics(url: &Url) -> String {
    let mut safe = url.clone();
    safe.set_query(None);
    safe.set_fragment(None);
    let mut text = safe.to_string();
    if url.query().is_some() {
        text.push_str("?[REDACTED]");
    }
    text
}
