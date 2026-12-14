//! Shared execution lease lifecycle support for the Framework and plugins.

use eliteforge_agent_core::{
    ConversationError, ConversationKey, ConversationSession, ConversationSnapshot, Message,
};
use eliteforge_agent_core::{ExecutionLease, RunContext, StateError, StateStore};
use std::{sync::Arc, time::Duration};

/// Read-only view over an immutable transcript snapshot.
pub struct TranscriptProjection {
    key: ConversationKey,
    generation: Option<String>,
    original: Vec<Message>,
}

impl TranscriptProjection {
    pub fn new(messages: Vec<Message>) -> Self {
        Self {
            key: ConversationKey::new("projection"),
            generation: None,
            original: messages,
        }
    }

    pub fn from_snapshot(snapshot: ConversationSnapshot) -> Self {
        Self {
            key: snapshot.key,
            generation: Some(snapshot.generation),
            original: snapshot.messages,
        }
    }

    pub fn with_key(mut self, key: ConversationKey) -> Self {
        self.key = key;
        self
    }
}

#[async_trait::async_trait]
impl ConversationSession for TranscriptProjection {
    async fn snapshot(&mut self) -> Result<ConversationSnapshot, ConversationError> {
        Ok(ConversationSnapshot::new(
            self.key.clone(),
            self.generation
                .clone()
                .unwrap_or_else(|| self.key.branch.clone()),
            self.original.clone(),
        ))
    }

    async fn append(&mut self, _: &[Message]) -> Result<(), ConversationError> {
        Err(ConversationError::Other(
            "transcript projection is read-only".into(),
        ))
    }
}

/// Renews a fenced execution lease while a run is active and releases it with
/// a bounded cleanup attempt when the owner finishes or is dropped.
pub struct ExecutionLeaseGuard {
    store: Arc<dyn StateStore>,
    lease: ExecutionLease,
    heartbeat: tokio::task::JoinHandle<()>,
    cleanup_timeout: Duration,
    closed: bool,
}

impl ExecutionLeaseGuard {
    pub fn new(
        store: Arc<dyn StateStore>,
        lease: ExecutionLease,
        ttl: Duration,
        cleanup_timeout: Duration,
        context: RunContext,
    ) -> Self {
        let database = store.clone();
        let token = lease.clone();
        let heartbeat = tokio::spawn(async move {
            loop {
                tokio::time::sleep(ttl / 3).await;
                if database.renew(&token, ttl).await.is_err() {
                    context.cancellation.cancel();
                    break;
                }
            }
        });
        Self {
            store,
            lease,
            heartbeat,
            cleanup_timeout,
            closed: false,
        }
    }

    pub async fn close(mut self) -> Result<(), StateError> {
        self.heartbeat.abort();
        let result = release_lease(self.store.as_ref(), &self.lease, self.cleanup_timeout).await;
        self.closed = true;
        result
    }
}

impl Drop for ExecutionLeaseGuard {
    fn drop(&mut self) {
        self.heartbeat.abort();
        if self.closed {
            return;
        }
        let store = self.store.clone();
        let lease = self.lease.clone();
        let timeout = self.cleanup_timeout;
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = release_lease(store.as_ref(), &lease, timeout).await;
            });
        }
    }
}

async fn release_lease(
    store: &dyn StateStore,
    lease: &ExecutionLease,
    timeout: Duration,
) -> Result<(), StateError> {
    let result = tokio::time::timeout(timeout, async {
        match store.release(lease).await {
            Err(StateError::Backend(_)) => {
                tokio::time::sleep(Duration::from_millis(10).min(timeout / 4)).await;
                store.release(lease).await
            }
            result => result,
        }
    })
    .await
    .map_err(|_| StateError::Backend("execution lease release timed out".into()))?;
    match result {
        Ok(()) | Err(StateError::LeaseLost) => Ok(()),
        Err(error) => Err(error),
    }
}
