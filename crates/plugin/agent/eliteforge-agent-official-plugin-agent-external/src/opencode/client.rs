//! HTTP client for the OpenCode v2 server API (`/api/*`).
use std::time::Duration;

use reqwest::{Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::model::ModelRef;

#[derive(Debug)]
pub(crate) enum ClientError {
    Http(String),
    Status { status: StatusCode, body: String },
    Decode(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(message) => write!(f, "http error: {message}"),
            Self::Status { status, body } => {
                if body.trim().is_empty() {
                    write!(f, "unexpected status {status}")
                } else {
                    write!(f, "unexpected status {status}: {body}")
                }
            }
            Self::Decode(message) => write!(f, "decode error: {message}"),
        }
    }
}

#[derive(Clone)]
pub(crate) struct OpenCodeClient {
    http: reqwest::Client,
    base_url: String,
    username: String,
    password: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct CreateSessionRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub location: SessionLocation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct SessionLocation {
    pub directory: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SessionInfo {
    pub id: String,
    #[serde(default)]
    pub model: Option<ModelRef>,
}

impl OpenCodeClient {
    pub fn new(
        base_url: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Result<Self, ClientError> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|error| ClientError::Http(error.to_string()))?;
        Ok(Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            username: username.into(),
            password: password.into(),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.http
            .get(self.url(path))
            .basic_auth(&self.username, Some(&self.password))
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.http
            .post(self.url(path))
            .basic_auth(&self.username, Some(&self.password))
    }

    pub async fn subscribe_events(&self) -> Result<Response, ClientError> {
        let response = self
            .get("/api/event")
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .send()
            .await
            .map_err(|error| ClientError::Http(error.to_string()))?;
        ensure_success(response).await
    }

    pub async fn get_session(&self, session_id: &str) -> Result<Option<SessionInfo>, ClientError> {
        let response = self
            .get(&format!("/api/session/{session_id}"))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|error| ClientError::Http(error.to_string()))?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let response = ensure_success(response).await?;
        let value: Value = response
            .json()
            .await
            .map_err(|error| ClientError::Decode(error.to_string()))?;
        unwrap_data(value).map(Some)
    }

    pub async fn create_session(
        &self,
        request: &CreateSessionRequest,
    ) -> Result<SessionInfo, ClientError> {
        let response = self
            .post("/api/session")
            .timeout(Duration::from_secs(10))
            .json(request)
            .send()
            .await
            .map_err(|error| ClientError::Http(error.to_string()))?;
        let response = ensure_success(response).await?;
        let value: Value = response
            .json()
            .await
            .map_err(|error| ClientError::Decode(error.to_string()))?;
        unwrap_data(value)
    }

    pub async fn set_session_model(
        &self,
        session_id: &str,
        model: &ModelRef,
    ) -> Result<(), ClientError> {
        let response = self
            .post(&format!("/api/session/{session_id}/model"))
            .timeout(Duration::from_secs(10))
            .json(&serde_json::json!({ "model": model }))
            .send()
            .await
            .map_err(|error| ClientError::Http(error.to_string()))?;
        ensure_success(response).await.map(|_| ())
    }

    pub async fn send_prompt(&self, session_id: &str, text: &str) -> Result<(), ClientError> {
        let response = self
            .post(&format!("/api/session/{session_id}/prompt"))
            .timeout(Duration::from_secs(15))
            .json(&serde_json::json!({ "text": text }))
            .send()
            .await
            .map_err(|error| ClientError::Http(error.to_string()))?;
        ensure_success(response).await.map(|_| ())
    }

    pub async fn interrupt(&self, session_id: &str) -> Result<(), ClientError> {
        let response = self
            .post(&format!("/api/session/{session_id}/interrupt"))
            .timeout(Duration::from_millis(500))
            .send()
            .await
            .map_err(|error| ClientError::Http(error.to_string()))?;
        ensure_success(response).await.map(|_| ())
    }

    pub async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        decision: &str,
    ) -> Result<(), ClientError> {
        let response = self
            .post(&format!(
                "/api/session/{session_id}/permission/{request_id}/reply"
            ))
            .timeout(Duration::from_secs(10))
            .json(&serde_json::json!({ "decision": decision }))
            .send()
            .await
            .map_err(|error| ClientError::Http(error.to_string()))?;
        ensure_success(response).await.map(|_| ())
    }

    pub async fn get_last_assistant_text(
        &self,
        session_id: &str,
    ) -> Result<Option<String>, ClientError> {
        let response = self
            .get(&format!("/api/session/{session_id}/message"))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|error| ClientError::Http(error.to_string()))?;
        let response = ensure_success(response).await?;
        let value: Value = response
            .json()
            .await
            .map_err(|error| ClientError::Decode(error.to_string()))?;
        let messages: Vec<Value> = unwrap_data(value)?;
        Ok(extract_last_assistant_text(&messages))
    }

    /// Reads only the declared environment variable *names* for a provider; never reads or logs values.
    pub async fn get_provider_env_names(&self, provider_id: &str) -> Vec<String> {
        let mut names = Vec::new();
        if let Ok(response) = self
            .get(&format!("/api/provider/{provider_id}"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            && response.status().is_success()
            && let Ok(value) = response.json::<Value>().await
        {
            collect_env_names(value.get("data").unwrap_or(&value).get("env"), &mut names);
        }
        if names.is_empty()
            && let Ok(response) = self
                .get("/api/config")
                .timeout(Duration::from_secs(2))
                .send()
                .await
            && response.status().is_success()
            && let Ok(entries) = response.json::<Vec<Value>>().await
        {
            for entry in entries {
                let env_value = entry
                    .get("info")
                    .and_then(|info| info.get("provider"))
                    .and_then(|providers| providers.get(provider_id))
                    .and_then(|provider| provider.get("env"));
                collect_env_names(env_value, &mut names);
            }
        }
        names
    }
}

async fn ensure_success(response: Response) -> Result<Response, ClientError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.text().await.unwrap_or_default();
    Err(ClientError::Status { status, body })
}

fn unwrap_data<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, ClientError> {
    if let Some(data) = value.get("data") {
        if let Ok(decoded) = serde_json::from_value::<T>(data.clone()) {
            return Ok(decoded);
        }
    }
    serde_json::from_value::<T>(value).map_err(|error| ClientError::Decode(error.to_string()))
}

fn extract_last_assistant_text(messages: &[Value]) -> Option<String> {
    for message in messages.iter().rev() {
        if message.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(parts) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        let mut combined = String::new();
        for part in parts {
            if part.get("type").and_then(Value::as_str) == Some("text")
                && let Some(text) = part.get("text").and_then(Value::as_str)
            {
                combined.push_str(text);
            }
        }
        if !combined.is_empty() {
            return Some(combined);
        }
    }
    None
}

fn collect_env_names(value: Option<&Value>, out: &mut Vec<String>) {
    let Some(items) = value.and_then(Value::as_array) else {
        return;
    };
    for item in items {
        if let Some(name) = item.as_str().map(str::trim).filter(|s| !s.is_empty())
            && !out.iter().any(|existing| existing == name)
        {
            out.push(name.to_owned());
        }
    }
}
