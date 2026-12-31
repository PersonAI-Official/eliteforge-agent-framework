//! Default in-process OAuth 2.0 / 2.1 authorization-code engine with PKCE
//! S256 (RFC 7636), RFC 8707 resource indicators and MCP OAuth 2.1 discovery
//! (RFC 9728 protected resource metadata, RFC 8414 / OpenID Connect Discovery
//! authorization server metadata and RFC 7591 dynamic client registration).
//!
//! The host owns every token; this engine performs protocol steps only and
//! never stores, logs or returns secrets in diagnostics.
//!
//! Security guardrails:
//! * every remote authorization, discovery, registration, token and userinfo
//!   endpoint must be `https://` (an explicit opt-in allows loopback HTTP for
//!   local development tests);
//! * redirects may only stay on the same scheme/host/port, so credentials are
//!   never forwarded to another origin;
//! * loopback, private-network, link-local and cloud-metadata destinations are
//!   refused (including names that resolve into those ranges), limiting SSRF;
//! * diagnostics never contain URL query strings or known secret values;
//! * a refresh response without a rotated refresh token keeps the stored one,
//!   and refresh never repeats the userinfo lookup.

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use eliteforge_agent_external_account::{
    AuthorizationServerMetadata, ExternalAccountError, ExternalAccountGrant, OAuth2BeginRequest,
    OAuth2BeginResult, OAuth2ClientRegistration, OAuth2ClientRegistrationMethod,
    OAuth2ClientRegistrationRequest, OAuth2DiscoveryEngine, OAuth2Engine, OAuth2ExchangeRequest,
    OAuth2ProviderSpec, OAuth2RefreshRequest, OAuth2RevokeRequest, ProtectedResourceMetadata,
    SecretValue, WwwAuthenticateChallenge,
};
use rand::{RngCore, rngs::OsRng};
use reqwest::{
    Client, StatusCode, Url,
    header::{ACCEPT, AUTHORIZATION, WWW_AUTHENTICATE},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

/// Default timeout applied to every outbound provider request.
pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// 32 random bytes encode to 43 base64url characters, the PKCE verifier minimum.
const PKCE_VERIFIER_BYTES: usize = 32;
const STATE_BYTES: usize = 32;
/// RFC 6749 §5.2 leaves throttling codes to the provider; these are the usual
/// ones reported inside a 2xx body.
const RATE_LIMITED_ERRORS: [&str; 3] = ["rate_limit_exceeded", "rate_limited", "too_many_requests"];
/// Redirects are followed only within the same origin and never more than this.
const MAX_REDIRECTS: usize = 5;

/// Configuration of [`HttpOAuth2Engine`].
#[derive(Debug, Clone)]
pub struct OAuth2EngineConfig {
    /// Allow plain `http://` and loopback destinations for local development
    /// and tests. Production hosts must keep this `false`.
    pub allow_loopback_http: bool,
    /// Timeout applied to each outbound HTTP request.
    pub timeout: Duration,
}

impl Default for OAuth2EngineConfig {
    fn default() -> Self {
        Self {
            allow_loopback_http: false,
            timeout: DEFAULT_HTTP_TIMEOUT,
        }
    }
}

impl OAuth2EngineConfig {
    /// Explicitly opt in to loopback HTTP endpoints, intended for tests only.
    pub fn allow_loopback_http(mut self, allow: bool) -> Self {
        self.allow_loopback_http = allow;
        self
    }

    /// Replace the per-request timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        if !timeout.is_zero() {
            self.timeout = timeout;
        }
        self
    }
}

/// In-process OAuth 2.0 / 2.1 engine.
///
/// Construct with [`HttpOAuth2Engine::new`] (HTTPS only) or
/// [`HttpOAuth2Engine::with_config`]. Construction is infallible for plugin
/// assembly; the short-lived reqwest client for each validated endpoint is
/// built only when a request is actually issued.
pub struct HttpOAuth2Engine {
    config: OAuth2EngineConfig,
}

/// An endpoint that passed scheme, credential and DNS / SSRF validation.
///
/// For a domain host, the addresses resolved during validation are pinned on
/// the per-request reqwest client with `ClientBuilder::resolve_to_addrs`, so
/// the connection cannot be re-resolved to a different (for example private)
/// address between validation and connect. Literal IP hosts need no pin: the
/// URL itself already targets the validated address.
struct ValidatedEndpoint {
    url: Url,
    pinned: Option<(String, Vec<SocketAddr>)>,
}

impl HttpOAuth2Engine {
    pub fn new() -> Self {
        Self::with_config(OAuth2EngineConfig::default())
    }

    pub fn with_config(config: OAuth2EngineConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &OAuth2EngineConfig {
        &self.config
    }

    /// Builds the client for one already validated endpoint, pinning the
    /// domain resolution that passed the SSRF check.
    fn client_for(&self, endpoint: &ValidatedEndpoint) -> Result<Client, ExternalAccountError> {
        let mut builder = Client::builder()
            .timeout(self.config.timeout)
            .redirect(redirect_policy(self.config.allow_loopback_http));
        if let Some((host, addrs)) = &endpoint.pinned {
            builder = builder.resolve_to_addrs(host, addrs);
        }
        builder.build().map_err(|error| {
            ExternalAccountError::Provider(format!(
                "OAuth2 HTTP client unavailable: {}",
                sanitize(&error.without_url().to_string(), &[])
            ))
        })
    }

    /// Validates URL syntax, scheme, embedded credentials, blocked hostnames
    /// and literal IP targets without performing DNS resolution.
    fn validate_endpoint_syntax(
        &self,
        raw: &str,
        role: &str,
    ) -> Result<(Url, String, String, u16, bool), ExternalAccountError> {
        let url = Url::parse(raw).map_err(|error| {
            ExternalAccountError::Invalid(format!("{role} is not a valid URL: {error}"))
        })?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(ExternalAccountError::Invalid(format!(
                "{role} must not embed credentials"
            )));
        }
        let raw_host = url
            .host_str()
            .ok_or_else(|| ExternalAccountError::Invalid(format!("{role} has no host")))?;
        let host = raw_host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let loopback_name = is_loopback_host(&host);
        let allow_loopback = self.config.allow_loopback_http && loopback_name;
        let scheme_ok = url.scheme() == "https" || (url.scheme() == "http" && allow_loopback);
        if !scheme_ok {
            return Err(ExternalAccountError::Invalid(format!(
                "{role} must use https://"
            )));
        }
        if !allow_loopback && is_blocked_host_name(&host) {
            return Err(ExternalAccountError::Invalid(format!(
                "{role} must not target a loopback or metadata host"
            )));
        }
        let port = url
            .port_or_known_default()
            .unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
        if let Ok(ip) = host.parse::<IpAddr>()
            && is_forbidden_ip(ip, allow_loopback)
        {
            return Err(ExternalAccountError::Invalid(format!(
                "{role} must not target a private, loopback or metadata address"
            )));
        }
        let raw_host_owned = raw_host.to_owned();
        Ok((url, raw_host_owned, host, port, allow_loopback))
    }

    /// Validates a browser-facing authorization URL without resolving DNS.
    ///
    /// The host never connects to the authorization endpoint (the system
    /// browser opens it), so DNS resolution adds latency and breaks under
    /// Fake-IP TUN proxies (e.g. `198.18.0.0/15`) without protecting the host
    /// from SSRF.
    fn validate_browser_url(&self, raw: &str, role: &str) -> Result<Url, ExternalAccountError> {
        let (url, _, _, _, _) = self.validate_endpoint_syntax(raw, role)?;
        Ok(url)
    }

    /// Validates one outbound endpoint: absolute `https://` URL with no
    /// embedded credentials and no loopback / private / metadata destination.
    ///
    /// Domain names are resolved once here and the resulting socket addresses
    /// are returned for DNS pinning on the reqwest client. Loopback addresses
    /// are permitted only when the host is an explicit loopback host
    /// (`localhost`, a `.localhost` name, or a loopback literal) and the
    /// explicit [`OAuth2EngineConfig::allow_loopback_http`] opt-in is set; an
    /// arbitrary domain that merely resolves to loopback is rejected.
    /// IPv4-mapped IPv6 addresses are classified by their IPv4 target.
    async fn validate_endpoint(
        &self,
        raw: &str,
        role: &str,
    ) -> Result<ValidatedEndpoint, ExternalAccountError> {
        let (url, raw_host, host, port, allow_loopback) =
            self.validate_endpoint_syntax(raw, role)?;
        if host.parse::<IpAddr>().is_ok() {
            return Ok(ValidatedEndpoint { url, pinned: None });
        }
        // Resolve every candidate address and reject the host if any of them
        // falls in a forbidden range. `localhost` is resolved too (rather than
        // skipped) so the explicit loopback mode still pins and validates the
        // actual IPv4/IPv6 addresses it may return.
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|error| {
                ExternalAccountError::Provider(format!(
                    "failed to resolve {role} host: {}",
                    sanitize(&error.to_string(), &[])
                ))
            })?
            .collect();
        if addrs.is_empty() {
            return Err(ExternalAccountError::Provider(format!(
                "{role} host resolved to no address"
            )));
        }
        if addrs.iter().any(|address| {
            !is_fake_ip(address.ip()) && is_forbidden_ip(address.ip(), allow_loopback)
        }) {
            return Err(ExternalAccountError::Invalid(format!(
                "{role} resolves to a private, loopback or metadata address"
            )));
        }
        Ok(ValidatedEndpoint {
            url,
            pinned: Some((raw_host, addrs)),
        })
    }

    /// Posts a form and returns the decoded JSON body of a 2xx response.
    /// Some providers answer with 200 and an `error` object; such a body is
    /// reported like a non-2xx status instead of being parsed as a token.
    async fn post_form(
        &self,
        endpoint: &ValidatedEndpoint,
        form: &[(&str, String)],
        map_invalid_grant: bool,
        secrets: &[&str],
    ) -> Result<Value, ExternalAccountError> {
        let client = self.client_for(endpoint)?;
        let response = client
            .post(endpoint.url.clone())
            .header(ACCEPT, "application/json")
            .form(form)
            .send()
            .await
            .map_err(|error| transport(error, secrets))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|error| transport(error, secrets))?;
        let json = serde_json::from_str(&body).unwrap_or(Value::Null);
        let carries_error = json.get("error").is_some_and(|error| !error.is_null());
        if status.is_success() && !carries_error {
            return Ok(json);
        }
        Err(status_error(status, &json, map_invalid_grant, secrets))
    }

    /// Turns a token endpoint response into a grant, resolving the account
    /// subject and display hints when the provider exposes a userinfo endpoint.
    /// Only the authorization-code exchange calls this; a refresh must not
    /// repeat the userinfo lookup.
    async fn grant(
        &self,
        provider: &OAuth2ProviderSpec,
        token: &Value,
        secrets: &[&str],
    ) -> Result<ExternalAccountGrant, ExternalAccountError> {
        let access_token = string_field(token, "access_token").ok_or_else(|| {
            ExternalAccountError::Provider("token response has no access_token".into())
        })?;
        let (subject, email, name) = self
            .identity(provider, token, &access_token, secrets)
            .await?;
        Ok(ExternalAccountGrant {
            display_label: display_label(email.as_deref(), name.as_deref(), &subject),
            account_kind: provider.account_kind.clone(),
            subject,
            access_token: SecretValue::new(access_token),
            refresh_token: string_field(token, "refresh_token").map(SecretValue::new),
            expires_in: expires_in(token),
            granted_scopes: granted_scopes(token),
        })
    }

    /// Subject and display hints: the userinfo endpoint when the provider
    /// declares one, falling back to the `sub` claim of an OIDC `id_token`.
    /// A failed userinfo lookup does not discard an issued token; the claim
    /// comes from the provider's token endpoint over TLS and only labels the
    /// stored account, so its signature is not verified.
    async fn identity(
        &self,
        provider: &OAuth2ProviderSpec,
        token: &Value,
        access_token: &str,
        secrets: &[&str],
    ) -> Result<(String, Option<String>, Option<String>), ExternalAccountError> {
        let mut subject = None;
        let mut email = None;
        let mut name = None;
        if let Some(raw_url) = &provider.userinfo_url
            && let Ok(endpoint) = self.validate_endpoint(raw_url, "userinfo endpoint").await
            && let Ok(client) = self.client_for(&endpoint)
            && let Ok(response) = client
                .get(endpoint.url)
                .header(AUTHORIZATION, format!("Bearer {access_token}"))
                .send()
                .await
            && response.status().is_success()
            && let Ok(profile) = response.json::<Value>().await
        {
            subject = subject_hint(&profile);
            email = string_field(&profile, "email");
            name = string_field(&profile, "name").or_else(|| string_field(&profile, "login"));
        }
        let _ = secrets;
        let subject = subject.or_else(|| id_token_subject(token)).ok_or_else(|| {
            ExternalAccountError::Provider("provider returned no account subject".into())
        })?;
        Ok((subject, email, name))
    }

    // ------------------------------------------------------------------
    // MCP OAuth 2.1 discovery
    // ------------------------------------------------------------------

    async fn fetch_metadata<T: DeserializeOwned>(
        &self,
        endpoint: &ValidatedEndpoint,
        role: &str,
        accept: &str,
    ) -> Result<T, ExternalAccountError> {
        let client = self.client_for(endpoint)?;
        let response = client
            .get(endpoint.url.clone())
            .header(ACCEPT, accept)
            .send()
            .await
            .map_err(|error| transport(error, &[]))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|error| transport(error, &[]))?;
        if !status.is_success() {
            return Err(ExternalAccountError::Provider(format!(
                "{role} request returned HTTP {status}"
            )));
        }
        serde_json::from_str::<T>(&body).map_err(|error| {
            ExternalAccountError::Provider(format!("{role} response is not usable: {error}"))
        })
    }

    /// Sends an unauthenticated GET to the resource URL and returns its first
    /// `Bearer` challenge, when any. A 401/403 response is the expected case.
    async fn probe_resource_challenge(
        &self,
        resource: &ValidatedEndpoint,
    ) -> Result<Option<WwwAuthenticateChallenge>, ExternalAccountError> {
        let client = self.client_for(resource)?;
        let response = client
            .get(resource.url.clone())
            .header(ACCEPT, "application/json, text/event-stream")
            .send()
            .await
            .map_err(|error| transport(error, &[]))?;
        let mut bearer = None;
        for value in response.headers().get_all(WWW_AUTHENTICATE).iter() {
            let Ok(text) = value.to_str() else {
                continue;
            };
            for challenge in WwwAuthenticateChallenge::parse_all(text) {
                if challenge.scheme.eq_ignore_ascii_case("bearer") {
                    bearer = Some(challenge);
                    break;
                }
            }
            if bearer.is_some() {
                break;
            }
        }
        Ok(bearer)
    }

    async fn discover_protected_resource_impl(
        &self,
        resource_url: &str,
    ) -> Result<ProtectedResourceMetadata, ExternalAccountError> {
        let resource = self
            .validate_endpoint(resource_url, "MCP resource URL")
            .await?;
        let mut last_error: Option<String> = None;

        // RFC 9728 §5.1: a challenge may point directly at the metadata document.
        match self.probe_resource_challenge(&resource).await {
            Ok(Some(challenge)) => {
                if let Some(pointer) = challenge.resource_metadata.as_deref() {
                    match self
                        .validate_endpoint(pointer, "protected resource metadata URL")
                        .await
                    {
                        Ok(metadata_endpoint) => match self
                            .fetch_metadata::<ProtectedResourceMetadata>(
                                &metadata_endpoint,
                                "protected resource metadata",
                                "application/json",
                            )
                            .await
                        {
                            Ok(metadata) => {
                                match accept_protected_resource(metadata, resource_url) {
                                    Ok(accepted) => return Ok(accepted),
                                    Err(error) => last_error = Some(error.to_string()),
                                }
                            }
                            Err(error) => last_error = Some(error.to_string()),
                        },
                        Err(error) => last_error = Some(error.to_string()),
                    }
                }
            }
            Ok(None) => {}
            Err(error) => last_error = Some(error.to_string()),
        }

        // RFC 9728 §3.1: well-known location derived from the resource URL.
        for candidate in protected_resource_well_known_candidates(&resource.url) {
            let Ok(metadata_endpoint) = self
                .validate_endpoint(&candidate, "protected resource metadata URL")
                .await
            else {
                continue;
            };
            match self
                .fetch_metadata::<ProtectedResourceMetadata>(
                    &metadata_endpoint,
                    "protected resource metadata",
                    "application/json",
                )
                .await
            {
                Ok(metadata) => match accept_protected_resource(metadata, resource_url) {
                    Ok(accepted) => return Ok(accepted),
                    Err(error) => last_error = Some(error.to_string()),
                },
                Err(error) => last_error = Some(error.to_string()),
            }
        }

        Err(ExternalAccountError::Provider(match last_error {
            Some(error) => format!("protected resource metadata discovery failed: {error}"),
            None => "protected resource metadata discovery failed".into(),
        }))
    }

    async fn discover_authorization_server_impl(
        &self,
        issuer: &str,
    ) -> Result<AuthorizationServerMetadata, ExternalAccountError> {
        let issuer_url = self
            .validate_endpoint(issuer, "authorization server issuer")
            .await?;
        let mut last_error: Option<String> = None;
        for candidate in authorization_server_well_known_candidates(&issuer_url.url) {
            let Ok(metadata_endpoint) = self
                .validate_endpoint(&candidate, "authorization server metadata URL")
                .await
            else {
                continue;
            };
            let metadata = match self
                .fetch_metadata::<AuthorizationServerMetadata>(
                    &metadata_endpoint,
                    "authorization server metadata",
                    "application/json",
                )
                .await
            {
                Ok(metadata) => metadata,
                Err(error) => {
                    last_error = Some(error.to_string());
                    continue;
                }
            };
            if !same_issuer(&metadata.issuer, issuer) {
                last_error =
                    Some("authorization server metadata declares a different issuer".into());
                continue;
            }
            self.validate_browser_url(&metadata.authorization_endpoint, "authorization endpoint")?;
            self.validate_endpoint(&metadata.token_endpoint, "token endpoint")
                .await?;
            if let Some(endpoint) = metadata.revocation_endpoint.as_deref() {
                self.validate_endpoint(endpoint, "revocation endpoint")
                    .await?;
            }
            if let Some(endpoint) = metadata.registration_endpoint.as_deref() {
                self.validate_endpoint(endpoint, "registration endpoint")
                    .await?;
            }
            if let Some(endpoint) = metadata.userinfo_endpoint.as_deref() {
                self.validate_endpoint(endpoint, "userinfo endpoint")
                    .await?;
            }
            if !metadata.code_challenge_methods_supported.is_empty()
                && !metadata
                    .code_challenge_methods_supported
                    .iter()
                    .any(|method| method.eq_ignore_ascii_case("S256"))
            {
                return Err(ExternalAccountError::Provider(
                    "authorization server does not advertise S256 PKCE support".into(),
                ));
            }
            return Ok(metadata);
        }
        Err(ExternalAccountError::Provider(match last_error {
            Some(error) => format!("authorization server discovery failed: {error}"),
            None => "authorization server discovery failed".into(),
        }))
    }

    async fn register_dynamic_client_impl(
        &self,
        request: &OAuth2ClientRegistrationRequest,
    ) -> Result<OAuth2ClientRegistration, ExternalAccountError> {
        let server = &request.authorization_server;

        // 1. Client ID Metadata Document (CIMD) when the AS advertises support.
        if server.client_id_metadata_document_supported
            && let Some(document) = request
                .client_id_metadata_document
                .as_deref()
                .filter(|document| !document.trim().is_empty())
        {
            let document = self
                .validate_endpoint(document, "client ID metadata document URL")
                .await?;
            return Ok(OAuth2ClientRegistration {
                client_id: document.url.to_string(),
                client_secret: None,
                method: OAuth2ClientRegistrationMethod::ClientIdMetadataDocument,
                registration_access_token: None,
                registration_client_uri: None,
                client_secret_expires_at: None,
                client_id_issued_at: None,
            });
        }

        // 2. RFC 7591 Dynamic Client Registration.
        if let Some(endpoint) = server
            .registration_endpoint
            .as_deref()
            .filter(|endpoint| !endpoint.trim().is_empty())
        {
            match self.dynamic_client_registration(endpoint, request).await {
                Ok(registration) => return Ok(registration),
                Err(error) => {
                    // 3. Fall back to a preconfigured client only when one exists;
                    // otherwise the DCR failure is the actionable diagnostic.
                    if let Some(registration) = preconfigured_client(request) {
                        return Ok(registration);
                    }
                    return Err(error);
                }
            }
        }

        preconfigured_client(request).ok_or_else(|| {
            ExternalAccountError::Invalid(
                "authorization server does not support CIMD or dynamic client registration and no preconfigured client id was supplied"
                    .into(),
            )
        })
    }

    async fn dynamic_client_registration(
        &self,
        registration_endpoint: &str,
        request: &OAuth2ClientRegistrationRequest,
    ) -> Result<OAuth2ClientRegistration, ExternalAccountError> {
        let endpoint = self
            .validate_endpoint(registration_endpoint, "client registration endpoint")
            .await?;
        if request.redirect_uris.is_empty() {
            return Err(ExternalAccountError::Invalid(
                "dynamic client registration requires at least one redirect URI".into(),
            ));
        }
        let mut body = serde_json::Map::new();
        if let Some(name) = request.client_name.as_deref() {
            body.insert("client_name".into(), json!(name));
        }
        body.insert("redirect_uris".into(), json!(request.redirect_uris));
        body.insert(
            "grant_types".into(),
            json!(["authorization_code", "refresh_token"]),
        );
        body.insert("response_types".into(), json!(["code"]));
        body.insert(
            "token_endpoint_auth_method".into(),
            json!(
                request
                    .token_endpoint_auth_method
                    .as_deref()
                    .unwrap_or("none")
            ),
        );
        if !request.scopes.is_empty() {
            body.insert("scope".into(), json!(request.scopes.join(" ")));
        }
        let client = self.client_for(&endpoint)?;
        let response = client
            .post(endpoint.url)
            .header(ACCEPT, "application/json")
            .json(&Value::Object(body))
            .send()
            .await
            .map_err(|error| transport(error, &[]))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| transport(error, &[]))?;
        let json = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(status_error(status, &json, false, &[]));
        }
        let client_id = string_field(&json, "client_id").ok_or_else(|| {
            ExternalAccountError::Provider(
                "dynamic client registration response has no client_id".into(),
            )
        })?;
        Ok(OAuth2ClientRegistration {
            client_id,
            client_secret: string_field(&json, "client_secret").map(SecretValue::new),
            method: OAuth2ClientRegistrationMethod::DynamicClientRegistration,
            registration_access_token: string_field(&json, "registration_access_token")
                .map(SecretValue::new),
            registration_client_uri: string_field(&json, "registration_client_uri"),
            client_secret_expires_at: unsigned_field(&json, "client_secret_expires_at"),
            client_id_issued_at: unsigned_field(&json, "client_id_issued_at"),
        })
    }
}

impl Default for HttpOAuth2Engine {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl OAuth2Engine for HttpOAuth2Engine {
    async fn begin_authorize(
        &self,
        request: &OAuth2BeginRequest,
    ) -> Result<OAuth2BeginResult, ExternalAccountError> {
        let provider = &request.provider;
        let client_id = require_client_id(provider)?;
        let authorization_url =
            self.validate_browser_url(&provider.authorization_url, "authorization endpoint")?;
        // Reuse a caller-supplied state only when it is usable; an empty one
        // would defeat CSRF protection.
        let state = match request.state.as_deref().filter(|state| !state.is_empty()) {
            Some(state) => state.to_owned(),
            None => random_state()?,
        };
        let (pkce_verifier, challenge) = if provider.use_pkce {
            let (verifier, challenge) = pkce_pair()?;
            (verifier, Some(challenge))
        } else {
            (SecretValue::default(), None)
        };
        let mut url = authorization_url;
        {
            let mut params = url.query_pairs_mut();
            params.append_pair("response_type", "code");
            params.append_pair("client_id", client_id);
            params.append_pair("redirect_uri", &request.redirect_uri);
            let scopes = if request.scopes.is_empty() {
                &provider.default_scopes
            } else {
                &request.scopes
            };
            if !scopes.is_empty() {
                params.append_pair("scope", &scopes.join(" "));
            }
            params.append_pair("state", &state);
            if let Some(resource) = request
                .resource
                .as_deref()
                .filter(|resource| !resource.trim().is_empty())
            {
                params.append_pair("resource", resource);
            }
            if let Some(challenge) = challenge {
                params.append_pair("code_challenge", &challenge);
                params.append_pair("code_challenge_method", "S256");
            }
        }
        // Extra parameters refine the redirect but never replace protocol keys.
        let declared: HashSet<String> =
            url.query_pairs().map(|(key, _)| key.into_owned()).collect();
        {
            let mut params = url.query_pairs_mut();
            for (key, value) in &provider.extra_auth_params {
                if !declared.contains(key) {
                    params.append_pair(key, value);
                }
            }
        }
        Ok(OAuth2BeginResult {
            authorize_url: url.into(),
            state,
            pkce_verifier,
        })
    }

    async fn exchange_code(
        &self,
        request: &OAuth2ExchangeRequest,
    ) -> Result<ExternalAccountGrant, ExternalAccountError> {
        let provider = &request.provider;
        let client_id = require_client_id(provider)?;
        let token_url = self
            .validate_endpoint(&provider.token_url, "token endpoint")
            .await?;
        let mut form = vec![
            ("grant_type", "authorization_code".to_owned()),
            ("code", request.code.clone()),
            ("redirect_uri", request.redirect_uri.clone()),
            ("client_id", client_id.to_owned()),
        ];
        push_client_secret(&mut form, provider);
        if provider.use_pkce {
            if request.pkce_verifier.is_empty() {
                return Err(ExternalAccountError::Invalid(
                    "PKCE is enabled but the verifier is empty".into(),
                ));
            }
            form.push(("code_verifier", request.pkce_verifier.expose().to_owned()));
        }
        if let Some(resource) = request
            .resource
            .as_deref()
            .filter(|resource| !resource.trim().is_empty())
        {
            form.push(("resource", resource.to_owned()));
        }
        let client_secret = client_secret(provider);
        let secrets: Vec<&str> = [
            Some(request.code.as_str()),
            client_secret,
            Some(request.pkce_verifier.expose()).filter(|verifier| !verifier.is_empty()),
        ]
        .into_iter()
        .flatten()
        .collect();
        let token = self.post_form(&token_url, &form, false, &secrets).await?;
        self.grant(provider, &token, &secrets).await
    }

    async fn refresh_token(
        &self,
        request: &OAuth2RefreshRequest,
    ) -> Result<ExternalAccountGrant, ExternalAccountError> {
        let provider = &request.provider;
        let client_id = require_client_id(provider)?;
        let token_url = self
            .validate_endpoint(&provider.token_url, "token endpoint")
            .await?;
        let mut form = vec![
            ("grant_type", "refresh_token".to_owned()),
            ("refresh_token", request.refresh_token.expose().to_owned()),
            ("client_id", client_id.to_owned()),
        ];
        push_client_secret(&mut form, provider);
        if let Some(scopes) = request.scopes.as_ref().filter(|scopes| !scopes.is_empty()) {
            form.push(("scope", scopes.join(" ")));
        }
        if let Some(resource) = request
            .resource
            .as_deref()
            .filter(|resource| !resource.trim().is_empty())
        {
            form.push(("resource", resource.to_owned()));
        }
        let client_secret = client_secret(provider);
        let secrets: Vec<&str> = [Some(request.refresh_token.expose()), client_secret]
            .into_iter()
            .flatten()
            .collect();
        // A revoked or expired refresh token is `invalid_grant`: the stored
        // account must be authorized again rather than retried.
        let token = self.post_form(&token_url, &form, true, &secrets).await?;
        // RFC 6749 §6: the response carries tokens only. The host keeps the
        // stored subject and label, so no userinfo round trip happens here.
        let access_token = string_field(&token, "access_token").ok_or_else(|| {
            ExternalAccountError::Provider("token response has no access_token".into())
        })?;
        // The server may omit a new refresh token; the caller's token then
        // stays valid and must survive the host's credential swap.
        let refresh_token = string_field(&token, "refresh_token")
            .map(SecretValue::new)
            .unwrap_or_else(|| request.refresh_token.clone());
        // Without a `scope` the grant is unchanged, which the requested scopes
        // approximate; an empty list also leaves the host's record untouched.
        let granted_scopes = {
            let granted = granted_scopes(&token);
            if granted.is_empty() {
                request.scopes.clone().unwrap_or_default()
            } else {
                granted
            }
        };
        Ok(ExternalAccountGrant {
            display_label: String::new(),
            account_kind: provider.account_kind.clone(),
            subject: String::new(),
            access_token: SecretValue::new(access_token),
            refresh_token: Some(refresh_token),
            expires_in: expires_in(&token),
            granted_scopes,
        })
    }

    async fn revoke_token(
        &self,
        request: &OAuth2RevokeRequest,
    ) -> Result<(), ExternalAccountError> {
        let provider = &request.provider;
        let client_id = require_client_id(provider)?;
        let raw_url = provider.revocation_url.as_deref().ok_or_else(|| {
            ExternalAccountError::Invalid("provider declares no revocation_url".into())
        })?;
        let url = self
            .validate_endpoint(raw_url, "revocation endpoint")
            .await?;
        // RFC 7009: an unknown or already revoked token is reported as 400 and
        // still counts as revoked.
        let mut form = vec![("token", request.token.expose()), ("client_id", client_id)];
        if let Some(secret) = client_secret(provider) {
            form.push(("client_secret", secret));
        }
        let client = self.client_for(&url)?;
        let status = client
            .post(url.url)
            .form(&form)
            .send()
            .await
            .map_err(|error| transport(error, &[request.token.expose()]))?
            .status();
        if status.is_success() || status == StatusCode::BAD_REQUEST {
            return Ok(());
        }
        Err(status_error(
            status,
            &Value::Null,
            false,
            &[request.token.expose()],
        ))
    }

    async fn discover_protected_resource(
        &self,
        resource_url: &str,
    ) -> Result<ProtectedResourceMetadata, ExternalAccountError> {
        self.discover_protected_resource_impl(resource_url).await
    }

    async fn discover_authorization_server(
        &self,
        issuer: &str,
    ) -> Result<AuthorizationServerMetadata, ExternalAccountError> {
        self.discover_authorization_server_impl(issuer).await
    }

    async fn register_dynamic_client(
        &self,
        request: &OAuth2ClientRegistrationRequest,
    ) -> Result<OAuth2ClientRegistration, ExternalAccountError> {
        self.register_dynamic_client_impl(request).await
    }
}

#[async_trait]
impl OAuth2DiscoveryEngine for HttpOAuth2Engine {
    async fn discover_protected_resource(
        &self,
        resource_url: &str,
    ) -> Result<ProtectedResourceMetadata, ExternalAccountError> {
        self.discover_protected_resource_impl(resource_url).await
    }

    async fn discover_authorization_server(
        &self,
        issuer: &str,
    ) -> Result<AuthorizationServerMetadata, ExternalAccountError> {
        self.discover_authorization_server_impl(issuer).await
    }

    async fn register_dynamic_client(
        &self,
        request: &OAuth2ClientRegistrationRequest,
    ) -> Result<OAuth2ClientRegistration, ExternalAccountError> {
        self.register_dynamic_client_impl(request).await
    }
}

// ---------------------------------------------------------------------------
// Protocol helpers
// ---------------------------------------------------------------------------

fn preconfigured_client(
    request: &OAuth2ClientRegistrationRequest,
) -> Option<OAuth2ClientRegistration> {
    let client_id = request
        .preconfigured_client_id
        .as_deref()
        .filter(|client_id| !client_id.trim().is_empty())?
        .to_owned();
    Some(OAuth2ClientRegistration {
        client_id,
        client_secret: request.preconfigured_client_secret.clone(),
        method: OAuth2ClientRegistrationMethod::Preconfigured,
        registration_access_token: None,
        registration_client_uri: None,
        client_secret_expires_at: None,
        client_id_issued_at: None,
    })
}

fn require_client_id(provider: &OAuth2ProviderSpec) -> Result<&str, ExternalAccountError> {
    let client_id = provider.client_id.trim();
    if client_id.is_empty() {
        return Err(ExternalAccountError::Invalid(format!(
            "OAuth2 provider `{}` is missing client_id from the host",
            provider.id
        )));
    }
    Ok(client_id)
}

fn client_secret(provider: &OAuth2ProviderSpec) -> Option<&str> {
    provider
        .client_secret
        .as_ref()
        .filter(|secret| !secret.is_empty())
        .map(SecretValue::expose)
}

fn push_client_secret(form: &mut Vec<(&'static str, String)>, provider: &OAuth2ProviderSpec) {
    if let Some(secret) = client_secret(provider) {
        form.push(("client_secret", secret.to_owned()));
    }
}

fn pkce_pair() -> Result<(SecretValue, String), ExternalAccountError> {
    let mut bytes = [0u8; PKCE_VERIFIER_BYTES];
    OsRng.try_fill_bytes(&mut bytes).map_err(entropy)?;
    let verifier = URL_SAFE_NO_PAD.encode(bytes);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    Ok((SecretValue::new(verifier), challenge))
}

fn random_state() -> Result<String, ExternalAccountError> {
    let mut bytes = [0u8; STATE_BYTES];
    OsRng.try_fill_bytes(&mut bytes).map_err(entropy)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn entropy(error: rand::Error) -> ExternalAccountError {
    ExternalAccountError::Provider(format!("system entropy source unavailable: {error}"))
}

fn transport(error: reqwest::Error, secrets: &[&str]) -> ExternalAccountError {
    // Provider URLs may carry query strings; keep them out of diagnostics.
    ExternalAccountError::Provider(format!(
        "request to provider failed: {}",
        sanitize(&error.without_url().to_string(), secrets)
    ))
}

/// Maps a token endpoint failure, whether a non-2xx status or an `error`
/// object inside a 2xx body, to the host-facing error kind.
fn status_error(
    status: StatusCode,
    json: &Value,
    map_invalid_grant: bool,
    secrets: &[&str],
) -> ExternalAccountError {
    let code = string_field(json, "error").unwrap_or_default();
    if status == StatusCode::TOO_MANY_REQUESTS || RATE_LIMITED_ERRORS.contains(&code.as_str()) {
        return ExternalAccountError::RateLimited;
    }
    let description = ["error_description", "error_message", "message"]
        .into_iter()
        .find_map(|key| string_field(json, key))
        .or_else(|| string_field(json.get("error")?, "message"));
    let reason = match (code.as_str(), description) {
        ("", Some(description)) => description,
        ("", None) if status.is_success() => "error response".to_owned(),
        ("", None) => status.to_string(),
        (code, Some(description)) => format!("{code}: {description}"),
        (code, None) => code.to_owned(),
    };
    let reason = sanitize(&reason, secrets);
    // `invalid_grant` marks the stored token as unusable whatever the status.
    if map_invalid_grant && code == "invalid_grant" {
        return ExternalAccountError::ReauthorizationRequired {
            account_code: String::new(),
            reason,
        };
    }
    ExternalAccountError::Provider(format!("provider returned {reason}"))
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)?
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn scalar_field(value: &Value, key: &str) -> Option<String> {
    match value.get(key)? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn unsigned_field(value: &Value, key: &str) -> Option<u64> {
    match value.get(key)? {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// Stable identity hints in the usual userinfo shapes: OIDC `sub`, the numeric
/// `id` of GitHub-like APIs, or the email address.
fn subject_hint(profile: &Value) -> Option<String> {
    scalar_field(profile, "sub")
        .or_else(|| scalar_field(profile, "id"))
        .or_else(|| string_field(profile, "email"))
        .filter(|subject| !subject.is_empty())
}

fn id_token_subject(token: &Value) -> Option<String> {
    let id_token = string_field(token, "id_token")?;
    let payload = id_token.split('.').nth(1)?;
    let payload = payload.trim_end_matches('=');
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    scalar_field(&serde_json::from_slice::<Value>(&bytes).ok()?, "sub")
        .filter(|subject| !subject.is_empty())
}

fn expires_in(token: &Value) -> Option<u64> {
    unsigned_field(token, "expires_in")
}

/// Space separated per RFC 6749; GitHub reports a comma separated list.
fn granted_scopes(token: &Value) -> Vec<String> {
    match token.get("scope") {
        Some(Value::String(text)) => text
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|scope| !scope.is_empty())
            .map(str::to_owned)
            .collect(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str())
            .filter(|scope| !scope.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn display_label(email: Option<&str>, name: Option<&str>, subject: &str) -> String {
    email.or(name).unwrap_or(subject).to_owned()
}

// ---------------------------------------------------------------------------
// Discovery helpers
// ---------------------------------------------------------------------------

/// RFC 9728 §3.1: insert `/.well-known/oauth-protected-resource` in front of
/// the resource path (the well-known suffix is the resource path itself).
///
/// RFC 9728 also allows resource servers to publish metadata only at the root
/// well-known URI. When the resource identifier has a path, that root URI is
/// the final fallback candidate after the path-scoped URI (typically tried
/// when the path-scoped document is absent, for example HTTP 404).
fn protected_resource_well_known_candidates(resource: &Url) -> Vec<String> {
    let origin = resource.origin().ascii_serialization();
    let root = format!("{origin}/.well-known/oauth-protected-resource");
    let path = resource.path().trim_end_matches('/');
    if path.is_empty() {
        vec![root]
    } else {
        vec![format!("{root}{path}"), root]
    }
}

/// RFC 8414 well-known URL followed by the OpenID Connect Discovery document.
fn authorization_server_well_known_candidates(issuer: &Url) -> Vec<String> {
    let origin = issuer.origin().ascii_serialization();
    let path = issuer.path().trim_end_matches('/');
    let mut candidates = Vec::new();
    if path.is_empty() {
        candidates.push(format!("{origin}/.well-known/oauth-authorization-server"));
        candidates.push(format!("{origin}/.well-known/openid-configuration"));
    } else {
        candidates.push(format!(
            "{origin}/.well-known/oauth-authorization-server{path}"
        ));
        candidates.push(format!("{origin}{path}/.well-known/openid-configuration"));
    }
    candidates
}

fn accept_protected_resource(
    metadata: ProtectedResourceMetadata,
    requested: &str,
) -> Result<ProtectedResourceMetadata, ExternalAccountError> {
    if metadata.resource.trim().is_empty() {
        return Err(ExternalAccountError::Provider(
            "protected resource metadata has no resource identifier".into(),
        ));
    }
    if !same_resource(&metadata.resource, requested) {
        return Err(ExternalAccountError::Provider(
            "protected resource metadata describes a different resource".into(),
        ));
    }
    Ok(metadata)
}

fn same_resource(metadata_resource: &str, requested: &str) -> bool {
    match (Url::parse(metadata_resource), Url::parse(requested)) {
        (Ok(left), Ok(right)) => {
            left.scheme().eq_ignore_ascii_case(right.scheme())
                && left.host_str().map(str::to_ascii_lowercase)
                    == right.host_str().map(str::to_ascii_lowercase)
                && left.port_or_known_default() == right.port_or_known_default()
                && left.path().trim_end_matches('/') == right.path().trim_end_matches('/')
                && left.query() == right.query()
        }
        _ => metadata_resource.trim_end_matches('/') == requested.trim_end_matches('/'),
    }
}

fn same_issuer(metadata_issuer: &str, requested: &str) -> bool {
    metadata_issuer.trim_end_matches('/') == requested.trim_end_matches('/')
}

fn redirect_policy(allow_loopback_http: bool) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        let Some(original) = attempt.previous().first() else {
            return attempt.error("redirect without an original URL");
        };
        let target = attempt.url();
        let target_host = target
            .host_str()
            .unwrap_or_default()
            .trim_start_matches('[')
            .trim_end_matches(']');
        let same_origin = original
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case(target.host_str().unwrap_or_default()))
            && original.port_or_known_default() == target.port_or_known_default()
            && original.scheme() == target.scheme();
        let scheme_ok = target.scheme() == "https"
            || (allow_loopback_http && target.scheme() == "http" && is_loopback_host(target_host));
        if same_origin && scheme_ok && target.username().is_empty() && target.password().is_none() {
            attempt.follow()
        } else {
            attempt.error("cross-host redirect refused")
        }
    })
}

fn is_loopback_host(host: &str) -> bool {
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| match ip {
            IpAddr::V4(ip) => ip.is_loopback(),
            IpAddr::V6(ip) => {
                ip.is_loopback()
                    || ip
                        .to_ipv4_mapped()
                        .is_some_and(|mapped| mapped.is_loopback())
            }
        })
}

fn is_blocked_host_name(host: &str) -> bool {
    matches!(
        host,
        "localhost"
            | "metadata"
            | "metadata.google.internal"
            | "instance-data"
            | "instance-data.ec2.internal"
    ) || host.ends_with(".localhost")
        || host.ends_with(".internal")
}

/// True when `ip` falls in the RFC 2544 benchmarking range (`198.18.0.0/15`),
/// which Fake-IP TUN proxies (Clash, Surge, Mihomo, etc.) use for synthetic DNS
/// responses. Literal URLs in this range remain blocked, while domain DNS
/// resolutions into it are allowed so OAuth2 requests work behind TUN proxies.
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

/// True when `ip` is not a public, globally routable address. This mirrors the
/// `http_guard` SSRF policy: loopback is allowed only under the explicit
/// `allow_loopback` opt-in, and IPv4-mapped IPv6 addresses are classified by
/// their IPv4 target.
fn is_forbidden_ip(ip: IpAddr, allow_loopback: bool) -> bool {
    match ip {
        IpAddr::V4(ip) => is_forbidden_ipv4(ip, allow_loopback),
        IpAddr::V6(ip) => is_forbidden_ipv6(ip, allow_loopback),
    }
}

/// Convenience wrapper that treats loopback as blocked.
#[allow(dead_code)]
fn is_blocked_ip(ip: IpAddr) -> bool {
    is_forbidden_ip(ip, false)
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
    if ip.is_loopback() {
        return !allow_loopback;
    }
    if ip.is_unspecified() || ip.is_multicast() {
        return true;
    }
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_forbidden_ipv4(v4, allow_loopback);
    }
    // Deprecated IPv4-compatible IPv6 addresses (`::a.b.c.d`) can reach an
    // IPv4 destination on some stacks; classify them by the embedded target too.
    if let Some(v4) = ip.to_ipv4() {
        return is_forbidden_ipv4(v4, allow_loopback);
    }
    let segments = ip.segments();
    // Unique local (fc00::/7), link local (fe80::/10), documentation
    // (2001:db8::/32) and deprecated site-local (fec0::/10).
    (segments[0] & 0xfe00) == 0xfc00
        || (segments[0] & 0xffc0) == 0xfe80
        || (segments[0] == 0x2001 && segments[1] == 0xdb8)
        || (segments[0] & 0xffc0) == 0xfec0
}

/// Placeholder used while redacting so later replacements cannot rewrite the
/// redaction marker itself; it is converted to `[REDACTED]` at the very end.
const REDACTION_MARKER: char = '\u{E000}';

/// Removes URL query strings, `Bearer` token values and known secret material
/// from a diagnostic string.
fn sanitize(message: &str, secrets: &[&str]) -> String {
    let marker = REDACTION_MARKER.to_string();
    // Keep literal markers that were already present (for example a caller
    // sanitizing an already-sanitized diagnostic) so they cannot be rewritten
    // by a secret whose text happens to be a substring of `[REDACTED]`.
    let mut text = message.replace("[REDACTED]", &marker);
    let mut ordered: Vec<&str> = secrets
        .iter()
        .copied()
        .filter(|secret| !secret.is_empty())
        .collect();
    // Replace longer secrets first so a long credential is not partially
    // rewritten by one of its shorter prefixes.
    ordered.sort_by_key(|value| std::cmp::Reverse(value.chars().count()));
    for secret in ordered
        .iter()
        .copied()
        .filter(|secret| secret.chars().count() >= 4)
    {
        if text.contains(secret) {
            text = text.replace(secret, &marker);
        }
    }
    // A one-to-three-character secret is still credentials material and must
    // not leak, but blanket substring replacement of a short word would
    // rewrite ordinary prose. Replace such secrets only as whole tokens. Any
    // token in a `Bearer` header is additionally covered by `redact_bearer`
    // regardless of its length.
    for secret in ordered
        .iter()
        .copied()
        .filter(|secret| secret.chars().count() < 4)
    {
        text = redact_short_secret(&text, secret);
    }
    let text = redact_urls(&text);
    let text = redact_bearer(&text);
    text.replace(REDACTION_MARKER, "[REDACTED]")
}

fn is_ascii_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Replaces a short secret only when it is a standalone token. Boundary bytes
/// are ASCII word characters (`[A-Za-z0-9_]`); adjacent punctuation, quotes,
/// whitespace and non-ASCII text still delimit the secret.
fn redact_short_secret(text: &str, secret: &str) -> String {
    let bytes = text.as_bytes();
    let marker = REDACTION_MARKER.to_string();
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut search = 0usize;
    while let Some(offset) = text[search..].find(secret) {
        let start = search + offset;
        let end = start + secret.len();
        let before = start == 0 || !is_ascii_word_byte(bytes[start - 1]);
        let after = end == text.len() || !is_ascii_word_byte(bytes[end]);
        if before && after {
            result.push_str(&text[cursor..start]);
            result.push_str(&marker);
            cursor = end;
            search = end;
        } else {
            // Not a whole token; continue one character past this occurrence
            // so overlapping candidates are still considered and progress is
            // guaranteed.
            let step = text[start..]
                .chars()
                .next()
                .map(char::len_utf8)
                .unwrap_or(1);
            search = start + step;
        }
    }
    result.push_str(&text[cursor..]);
    result
}

fn redact_urls(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut result = String::with_capacity(text.len());
    let mut index = 0usize;
    loop {
        let rest = &lower[index..];
        let next = match (rest.find("http://"), rest.find("https://")) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (Some(left), None) => Some(left),
            (None, Some(right)) => Some(right),
            (None, None) => None,
        };
        let Some(offset) = next else {
            result.push_str(&text[index..]);
            break;
        };
        let start = index + offset;
        result.push_str(&text[index..start]);
        let mut end = start;
        while end < text.len() {
            let byte = bytes[end];
            if byte.is_ascii_whitespace()
                || matches!(byte, b'"' | b'\'' | b')' | b'>' | b']' | b'<' | b',')
            {
                break;
            }
            end += 1;
        }
        let url = &text[start..end];
        let cut = url.find(['?', '#']).unwrap_or(url.len());
        result.push_str(&url[..cut]);
        index = end;
    }
    result
}

const BEARER_SCHEME: &str = "bearer";

/// Characters that may continue an RFC 6750 `b64token` (plus non-ASCII
/// alphanumerics, so a non-ASCII credential is redacted as one token). Every
/// other character terminates the token and is preserved in the output, so
/// sentence punctuation, quotes and brackets are never dropped.
fn is_bearer_token_char(character: char) -> bool {
    character.is_alphanumeric()
        || matches!(character, '-' | '.' | '_' | '~' | '+' | '/' | '=')
        || character == REDACTION_MARKER
}

/// Matching closing delimiter for an opening quote or bracket directly after
/// the `Bearer` scheme (for example `Bearer "secret"` or `Bearer (secret)`).
fn closing_bearer_delimiter(opening: char) -> Option<char> {
    match opening {
        '"' => Some('"'),
        '\'' => Some('\''),
        '`' => Some('`'),
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        '<' => Some('>'),
        '“' => Some('”'),
        '‘' => Some('’'),
        '（' => Some('）'),
        '【' => Some('】'),
        '《' => Some('》'),
        '「' => Some('」'),
        '『' => Some('』'),
        _ => None,
    }
}

/// Finds the closing delimiter matching `opening`, accounting for nested
/// bracket pairs (so `Bearer [[REDACTED]]` is not split at the inner `]`).
/// Quote pairs (`opening == closing`) use the next unescaped-ish occurrence.
fn find_bearer_closing_delimiter(
    text: &str,
    content_start: usize,
    opening: char,
    closing: char,
) -> Option<usize> {
    if opening == closing {
        return text[content_start..]
            .find(closing)
            .map(|offset| content_start + offset);
    }
    let mut depth = 1usize;
    for (offset, character) in text[content_start..].char_indices() {
        if character == opening {
            depth += 1;
        } else if character == closing {
            depth -= 1;
            if depth == 0 {
                return Some(content_start + offset);
            }
        }
    }
    None
}

/// Advances over any whitespace after the scheme, returning the first byte of
/// the token. `char::is_whitespace` covers every ASCII whitespace byte
/// (space, tab, LF, VT, FF, CR) as well as non-ASCII whitespace.
fn skip_bearer_whitespace(text: &str, start: usize) -> usize {
    let mut index = start;
    while index < text.len() {
        let Some(character) = text[index..].chars().next() else {
            break;
        };
        if !character.is_whitespace() {
            break;
        }
        index += character.len_utf8();
    }
    index
}

/// Finds the end of one bearer token. Stops before any non-token character so
/// delimiters and punctuation stay in the surrounding message.
fn bearer_token_end(text: &str, token_start: usize) -> usize {
    for (offset, character) in text[token_start..].char_indices() {
        if !is_bearer_token_char(character) {
            return token_start + offset;
        }
    }
    text.len()
}

fn redact_bearer(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut search = 0usize;
    while let Some(offset) = lower[search..].find(BEARER_SCHEME) {
        let word_start = search + offset;
        let word_end = word_start + BEARER_SCHEME.len();
        // Do not treat `bearer` inside a larger ASCII word as a scheme marker.
        if word_start > 0 && is_ascii_word_byte(bytes[word_start - 1]) {
            search = word_end;
            continue;
        }
        let mut token_start = skip_bearer_whitespace(text, word_end);
        if token_start == word_end {
            // `bearer` not followed by whitespace is ordinary text (for
            // example `bearer_token`), not a scheme.
            search = word_end;
            continue;
        }
        // Repeated schemes such as `Bearer  Bearer\tsecret` are all kept as
        // prefix; the final token is the credential and is redacted once.
        loop {
            if lower[token_start..].starts_with(BEARER_SCHEME) {
                let nested_end = token_start + BEARER_SCHEME.len();
                let after = skip_bearer_whitespace(text, nested_end);
                if after > nested_end {
                    token_start = after;
                    continue;
                }
            }
            break;
        }
        if token_start >= text.len() {
            // Empty token after whitespace: preserve the text and finish.
            result.push_str(&text[cursor..token_start]);
            cursor = token_start;
            search = token_start;
            continue;
        }
        let first = text[token_start..].chars().next().unwrap_or('\0');
        if let Some(closing) = closing_bearer_delimiter(first) {
            let content_start = token_start + first.len_utf8();
            if let Some(content_end) =
                find_bearer_closing_delimiter(text, content_start, first, closing)
            {
                let content = &text[content_start..content_end];
                let after_close = content_end + closing.len_utf8();
                // Leave already-redacted markers (and empty quoted tokens)
                // intact so sanitizing twice is idempotent.
                let trimmed = content.trim();
                let only_redaction_marker =
                    !trimmed.is_empty() && trimmed.chars().all(|ch| ch == REDACTION_MARKER);
                if !trimmed.is_empty()
                    && !only_redaction_marker
                    && trimmed != "REDACTED"
                    && !trimmed.contains("[REDACTED]")
                {
                    result.push_str(&text[cursor..content_start]);
                    result.push_str("[REDACTED]");
                    cursor = content_end;
                    search = content_end;
                } else {
                    result.push_str(&text[cursor..after_close]);
                    cursor = after_close;
                    search = after_close;
                }
                continue;
            }
            // An opening delimiter without a matching close is not a quoted
            // token; leave the text for the ordinary token path below.
        }
        let token_end = bearer_token_end(text, token_start);
        if token_end == token_start {
            // Empty token (a delimiter or punctuation directly after the
            // whitespace): preserve the text and keep scanning after it.
            result.push_str(&text[cursor..token_start]);
            cursor = token_start;
            search = token_start;
            continue;
        }
        result.push_str(&text[cursor..token_start]);
        result.push_str("[REDACTED]");
        cursor = token_end;
        search = token_end;
    }
    result.push_str(&text[cursor..]);
    result
}
