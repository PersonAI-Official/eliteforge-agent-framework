//! Dynamic bearer authentication for Streamable HTTP MCP connections.
//!
//! The transport resolves a token immediately before each HTTP request instead
//! of freezing a short-lived access token into the connection configuration.
//! Refresh-on-401 is driven by [`super::McpClient`], which decides whether the
//! operation is safe to retry; this module never retries a request by itself.

use std::{collections::HashMap, sync::Arc};

use async_trait::async_trait;
use futures::stream::BoxStream;
use http::{HeaderName, HeaderValue};
use rmcp::{
    model::ClientJsonRpcMessage,
    transport::streamable_http_client::{
        StreamableHttpClient, StreamableHttpError, StreamableHttpPostResponse,
        StreamableHttpResponseLimits,
    },
};
use sse_stream::{Error as SseError, Sse};

/// Host-owned source of MCP bearer credentials.
///
/// Implementations are expected to cache the current access token and to make
/// `force_refresh` single-flight. Returning `None` means "no usable token":
/// the request still goes out unauthenticated so the MCP server can issue its
/// `401 WWW-Authenticate` challenge, which the host turns into an authorization
/// prompt. Tokens are never logged or retained by the MCP transport itself.
#[async_trait]
pub trait McpHttpAuthProvider: Send + Sync {
    /// Return the current bearer token (without the `Bearer ` prefix).
    async fn bearer_token(&self) -> Option<String>;

    /// Refresh the cached token after the server rejected the previous one.
    ///
    /// Called at most once per idempotent operation. It is never called for
    /// `tools/call`, because replaying a side-effecting call is forbidden.
    async fn force_refresh(&self) -> Option<String>;
}

/// A transparent `StreamableHttpClient` wrapper that injects a fresh bearer
/// token into every request made by the rmcp transport.
#[derive(Clone)]
pub(crate) struct DynamicAuthHttpClient {
    http: reqwest::Client,
    auth: Option<Arc<dyn McpHttpAuthProvider>>,
}

impl DynamicAuthHttpClient {
    pub(crate) fn new(http: reqwest::Client, auth: Option<Arc<dyn McpHttpAuthProvider>>) -> Self {
        Self { http, auth }
    }

    /// Prefer a dynamically fetched token. `incoming` is the transport's static
    /// config header and is only used when no provider was configured.
    async fn token(&self, incoming: Option<String>) -> Option<String> {
        match &self.auth {
            Some(auth) => auth.bearer_token().await,
            None => incoming,
        }
    }
}

impl StreamableHttpClient for DynamicAuthHttpClient {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let auth_header = self.token(auth_header).await;
        self.http
            .post_message(uri, message, session_id, auth_header, custom_headers)
            .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let auth_header = self.token(auth_header).await;
        self.http
            .post_message_with_max_sse_event_size(
                uri,
                message,
                session_id,
                auth_header,
                custom_headers,
                max_sse_event_size,
            )
            .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        limits: StreamableHttpResponseLimits,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let auth_header = self.token(auth_header).await;
        self.http
            .post_message_with_response_limits(
                uri,
                message,
                session_id,
                auth_header,
                custom_headers,
                limits,
            )
            .await
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        let auth_header = self.token(auth_header).await;
        self.http
            .delete_session(uri, session_id, auth_header, custom_headers)
            .await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, StreamableHttpError<Self::Error>> {
        let auth_header = self.token(auth_header).await;
        self.http
            .get_stream(uri, session_id, last_event_id, auth_header, custom_headers)
            .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, StreamableHttpError<Self::Error>> {
        let auth_header = self.token(auth_header).await;
        self.http
            .get_stream_with_max_sse_event_size(
                uri,
                session_id,
                last_event_id,
                auth_header,
                custom_headers,
                max_sse_event_size,
            )
            .await
    }
}
