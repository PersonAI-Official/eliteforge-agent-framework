use crate::*;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageContext {
    pub theme: String,
    pub language: String,
    pub data: Value,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageMessage {
    pub session: String,
    pub instance: InstanceIdentity,
    pub topic: String,
    pub data: Value,
}
#[async_trait]
pub trait PageHost: Send + Sync {
    async fn call(&self, capability: &str, params: Value) -> Result<Value, RpcFault>;
}
pub struct NoPageHost;
#[async_trait]
impl PageHost for NoPageHost {
    async fn call(&self, _: &str, _: Value) -> Result<Value, RpcFault> {
        Err(RpcFault::new("page host capability not granted"))
    }
}

/// Policy deciding which topics a [`PageSession`] may publish.
#[derive(Clone, Default)]
pub enum TopicPolicy {
    /// Only topics declared on the page descriptor may be published.
    #[default]
    DeclaredOnly,
    /// Any non-empty topic may be published.
    AnyNonEmpty,
    /// A host-supplied predicate decides whether a topic may be published.
    Custom(Arc<dyn Fn(&str) -> bool + Send + Sync>),
}

impl TopicPolicy {
    /// Whether `topic` may be published for a descriptor declaring
    /// `declared_topics`. Empty topics are never publishable.
    pub fn permits(&self, declared_topics: &[String], topic: &str) -> bool {
        if topic.trim().is_empty() {
            return false;
        }
        match self {
            Self::DeclaredOnly => declared_topics.iter().any(|declared| declared == topic),
            Self::AnyNonEmpty => true,
            Self::Custom(policy) => policy(topic),
        }
    }
}

/// Options controlling how a [`PageSession`] is opened.
#[derive(Clone, Default)]
pub struct PageSessionOptions {
    /// Which topics the session may publish. Defaults to
    /// [`TopicPolicy::DeclaredOnly`].
    pub topic_policy: TopicPolicy,
}

impl PageSessionOptions {
    /// Options that only allow topics declared on the page descriptor.
    pub fn new() -> Self {
        Self::default()
    }

    /// Use a specific topic policy.
    pub fn with_topic_policy(mut self, topic_policy: TopicPolicy) -> Self {
        self.topic_policy = topic_policy;
        self
    }

    /// Default policy for a host-supplied [`PageDescriptor`]: descriptors that
    /// declare topics restrict publishing to that list, while descriptors
    /// with no declared topics allow any non-empty topic.
    pub fn for_descriptor(descriptor: &PageDescriptor) -> Self {
        let topic_policy = if descriptor.topics.is_empty() {
            TopicPolicy::AnyNonEmpty
        } else {
            TopicPolicy::DeclaredOnly
        };
        Self { topic_policy }
    }
}

/// A version-pinned iframe/WebView session. The host owns mounting and transport.
pub struct PageSession {
    id: String,
    instance: Arc<BackendInstance>,
    descriptor: PageDescriptor,
    context: PageContext,
    permissions: BTreeSet<String>,
    host: Arc<dyn PageHost>,
    topic_policy: TopicPolicy,
    closed: AtomicBool,
    cancellation: CancellationToken,
    lease: Mutex<Option<UsageLease>>,
    topics: Mutex<Option<mpsc::Sender<PageMessage>>>,
}
impl PageSession {
    /// Open a session for a page declared in `manifest.pages`.
    ///
    /// The page must be selected in this instance scope and its permissions are
    /// intersected with `grants`. Only topics declared on the page descriptor
    /// may be published.
    pub fn new(
        instance: Arc<BackendInstance>,
        page: &str,
        context: PageContext,
        grants: BTreeSet<String>,
        host: Arc<dyn PageHost>,
    ) -> RuntimeResult<(Arc<Self>, mpsc::Receiver<PageMessage>)> {
        Self::new_with_options(
            instance,
            page,
            context,
            grants,
            host,
            PageSessionOptions::default(),
        )
    }

    /// Open a session for a page declared in `manifest.pages` with explicit
    /// [`PageSessionOptions`].
    pub fn new_with_options(
        instance: Arc<BackendInstance>,
        page: &str,
        context: PageContext,
        grants: BTreeSet<String>,
        host: Arc<dyn PageHost>,
        options: PageSessionOptions,
    ) -> RuntimeResult<(Arc<Self>, mpsc::Receiver<PageMessage>)> {
        if !instance.page_is_selected(page) {
            return Err(RuntimeError::Invalid(
                "page is not selected in this scope".into(),
            ));
        }
        let descriptor = instance
            .pack()
            .manifest
            .pages
            .iter()
            .find(|p| p.id == page)
            .cloned()
            .ok_or_else(|| RuntimeError::Invalid("unknown capability page".into()))?;
        Self::establish(instance, descriptor, context, grants, host, options)
    }

    /// Open a page session for a host-supplied [`PageDescriptor`] that is not
    /// registered in `manifest.pages`, such as a Tier 3 native sidecar page
    /// declared by the host.
    ///
    /// Unlike [`PageSession::new`], the descriptor does not need to be
    /// registered in `manifest.pages` and the page is not constrained by the
    /// instance's page selection: the host decides which native surface pages
    /// exist. `descriptor.permissions` are still intersected with `grants`, and
    /// the session holds the same `page` usage lease, released by
    /// [`PageSession::close`] (or drop).
    ///
    /// Topic publishing defaults to [`PageSessionOptions::for_descriptor`]:
    /// a non-empty `descriptor.topics` restricts publishing to those topics,
    /// while an empty list allows any non-empty topic. Use
    /// [`PageSession::new_for_pack_with_options`] to choose another
    /// [`TopicPolicy`].
    pub fn new_for_pack(
        instance: Arc<BackendInstance>,
        descriptor: PageDescriptor,
        context: PageContext,
        grants: BTreeSet<String>,
        host: Arc<dyn PageHost>,
    ) -> RuntimeResult<(Arc<Self>, mpsc::Receiver<PageMessage>)> {
        let options = PageSessionOptions::for_descriptor(&descriptor);
        Self::new_for_pack_with_options(instance, descriptor, context, grants, host, options)
    }

    /// Open a page session for a host-supplied descriptor with explicit
    /// [`PageSessionOptions`].
    pub fn new_for_pack_with_options(
        instance: Arc<BackendInstance>,
        descriptor: PageDescriptor,
        context: PageContext,
        grants: BTreeSet<String>,
        host: Arc<dyn PageHost>,
        options: PageSessionOptions,
    ) -> RuntimeResult<(Arc<Self>, mpsc::Receiver<PageMessage>)> {
        validate_id(&descriptor.id)?;
        Self::establish(instance, descriptor, context, grants, host, options)
    }
    fn establish(
        instance: Arc<BackendInstance>,
        descriptor: PageDescriptor,
        context: PageContext,
        grants: BTreeSet<String>,
        host: Arc<dyn PageHost>,
        options: PageSessionOptions,
    ) -> RuntimeResult<(Arc<Self>, mpsc::Receiver<PageMessage>)> {
        let permissions = descriptor
            .permissions
            .iter()
            .filter(|permission| grants.contains(*permission))
            .cloned()
            .collect();
        let lease = instance.occupy("page", &descriptor.id)?;
        let (topics, receiver) = mpsc::channel(64);
        Ok((
            Arc::new(Self {
                id: uuid::Uuid::new_v4().to_string(),
                instance,
                descriptor,
                context,
                permissions,
                host,
                topic_policy: options.topic_policy,
                closed: AtomicBool::new(false),
                cancellation: CancellationToken::new(),
                lease: Mutex::new(Some(lease)),
                topics: Mutex::new(Some(topics)),
            }),
            receiver,
        ))
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn descriptor(&self) -> &PageDescriptor {
        &self.descriptor
    }
    pub fn read_resource(&self, relative: &str) -> RuntimeResult<Vec<u8>> {
        self.validate(&self.id, &self.instance.identity)?;
        let _lease = self.instance.occupy("page_resource", relative)?;
        self.validate(&self.id, &self.instance.identity)?;
        self.instance.read_resource(relative)
    }
    pub fn initialization(&self) -> Value {
        json!({"protocol":CAPABILITY_PROTOCOL_VERSION,"session":self.id,"instance":self.instance.identity,"page":self.descriptor.id,"context":self.context,"permissions":self.permissions,"topics":self.descriptor.topics})
    }
    fn validate(&self, session: &str, instance: &InstanceIdentity) -> RuntimeResult<()> {
        if self.instance.is_retired()
            || self.closed.load(Ordering::Acquire)
            || session != self.id
            || instance != &self.instance.identity
        {
            return Err(RuntimeError::Invalid(
                "closed or mismatched page session".into(),
            ));
        }
        Ok(())
    }
    pub async fn publish(&self, message: PageMessage) -> RuntimeResult<()> {
        self.validate(&message.session, &message.instance)?;
        if message.topic.trim().is_empty() {
            return Err(RuntimeError::Invalid("page topic must not be empty".into()));
        }
        if !self
            .topic_policy
            .permits(&self.descriptor.topics, &message.topic)
        {
            let reason = match &self.topic_policy {
                TopicPolicy::DeclaredOnly => "page topic was not declared",
                _ => "page topic is not permitted by the page topic policy",
            };
            return Err(RuntimeError::Invalid(reason.into()));
        }
        let topics = self
            .topics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| RuntimeError::Invalid("page closed".into()))?;
        tokio::select! { biased; _ = self.cancellation.cancelled() => Err(RuntimeError::Invalid("page closed".into())), result = topics.send(message) => result.map_err(|_| RuntimeError::Invalid("page subscriber closed".into())) }
    }
    pub async fn call(
        &self,
        session: &str,
        instance: &InstanceIdentity,
        method: &str,
        params: Value,
    ) -> RuntimeResult<Value> {
        self.validate(session, instance)?;
        let _lease = self.instance.occupy("page_operation", method)?;
        // `peer()` may spawn the sidecar and wait for its handshake. Race that
        // startup against `close()` so a closing page does not wait for the
        // full startup timeout. The startup is detached rather than dropped so
        // a half-started backend is still recorded on the instance instead of
        // leaking its process.
        let mut startup = {
            let instance = self.instance.clone();
            tokio::spawn(async move { instance.peer().await })
        };
        let peer = tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => return Err(RuntimeError::Invalid("page closed".into())),
            result = &mut startup => match result {
                Ok(result) => result?,
                Err(error) => {
                    return Err(RuntimeError::Rpc(format!(
                        "page backend startup task failed: {error}"
                    )));
                }
            },
        };
        let mut scope = peer.scope();
        let scope_id = scope.id().to_owned();
        let request = peer.request_in_scope(
            Some(&scope_id),
            "page.call",
            json!({"session":self.id,"page":self.descriptor.id,"method":method,"params":params}),
            Duration::from_secs(60),
        );
        tokio::pin!(request);
        loop {
            tokio::select! {
                biased;
                _ = self.cancellation.cancelled() => return Err(RuntimeError::Invalid("page closed".into())),
                incoming = scope.incoming.recv() => {
                    let Some(incoming) = incoming else { return Err(RuntimeError::Rpc("page callback scope closed".into())); };
                    let method = incoming.request.method.strip_prefix("host.page.");
                    let callback = async { match method {
                        Some("publish")=>self.publish(PageMessage{session:self.id.clone(),instance:self.instance.identity.clone(),topic:incoming.request.params["topic"].as_str().unwrap_or_default().into(),data:incoming.request.params["data"].clone()}).await.map(|_|Value::Null).map_err(|e|RpcFault::new(e.to_string())),
                        Some(capability) if self.permissions.contains(capability) => self.host.call(capability, incoming.request.params.clone()).await,
                        _ => Err(RpcFault::new("page capability not granted")),
                    } };
                    let result = tokio::select! { biased; _ = self.cancellation.cancelled() => return Err(RuntimeError::Invalid("page closed".into())), _ = incoming.cancelled() => Err(RpcFault::new("page callback cancelled")), result = callback => result, result = &mut request => return result };
                    incoming.respond(result).await?;
                },
                result = &mut request => return result,
            }
        }
    }
    pub fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.cancellation.cancel();
            self.topics.lock().unwrap_or_else(|e| e.into_inner()).take();
            self.lease.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
    }
}
impl Drop for PageSession {
    fn drop(&mut self) {
        self.close();
    }
}
