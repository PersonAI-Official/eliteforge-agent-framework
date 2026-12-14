//! Per-account discovery with independent domain updates.
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crab_serverapi::{
    base::AuthorizedClientApi,
    gateway::{ChatModelInfo, ProtocolType, QualityType},
    multimedia::{MediaType, MultimediaModelInfo},
};
use eliteforge_agent_core::{ModelCatalogSnapshot, ModelCatalogStore};
use eliteforge_agent_framework::{ModelAccountIdentity, ModelCatalogRefresh};
use eliteforge_agent_framework::{ModelRuntime, ModelRuntimeUpdate};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Notify, RwLock, watch};
use tokio_util::sync::CancellationToken;

use crate::{
    AccountContext, PersonAiConfig, PersonAiContextProvider, PersonAiModels, PersonAiServices,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredChatModel {
    /// Full provider-qualified code; never split a model name on `/`.
    pub id: String,
    pub model_code: String,
    pub provider_code: Option<String>,
    pub model_name: Option<String>,
    pub provider_name: Option<String>,
    pub protocols: Vec<String>,
    pub quality_tiers: BTreeSet<String>,
    pub context_length: Option<i32>,
    pub image_understanding: bool,
    pub video_understanding: bool,
}

impl DiscoveredChatModel {
    fn from_sdk(model: ChatModelInfo, tier: QualityType) -> Self {
        let id = match model.provider_code.as_deref() {
            Some(provider) if !model.model_code.starts_with(&format!("{provider}/")) => {
                format!("{provider}/{}", model.model_code)
            }
            _ => model.model_code.clone(),
        };
        let mut protocols = Vec::new();
        if model.supports_protocol(ProtocolType::ChatCompletions) {
            protocols.push("chat_completions".into());
        }
        if model.supports_protocol(ProtocolType::Responses) {
            protocols.push("responses".into());
        }
        Self {
            id,
            model_code: model.model_code,
            provider_code: model.provider_code,
            model_name: model.model_name,
            provider_name: model.provider_name,
            protocols,
            quality_tiers: BTreeSet::from([tier.as_str().to_string()]),
            context_length: model.context_length,
            image_understanding: model.image_understanding.unwrap_or(false),
            video_understanding: model.video_understanding.unwrap_or(false),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredMediaModel {
    pub id: String,
    pub model_code: String,
    pub model_name: Option<String>,
    pub media_type: i32,
    #[serde(default)]
    pub dimension: Option<usize>,
    #[serde(default)]
    pub tags: Vec<String>,
}

impl From<MultimediaModelInfo> for DiscoveredMediaModel {
    fn from(value: MultimediaModelInfo) -> Self {
        Self {
            id: value.model_id,
            model_code: value.model_code,
            model_name: value.model_name,
            media_type: value.media_type,
            dimension: value.dimension,
            tags: value.tags,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersonAiDiscoverySnapshot {
    pub account_scope: String,
    pub account_revision: u64,
    pub synced_at_unix_ms: u64,
    pub chat: Vec<DiscoveredChatModel>,
    pub media: BTreeMap<i32, Vec<DiscoveredMediaModel>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncDomainStatus {
    pub last_success_unix_ms: Option<u64>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersonAiSyncStatus {
    pub account_scope: Option<String>,
    pub domains: BTreeMap<String, SyncDomainStatus>,
    pub stale: bool,
    pub cache_degraded: bool,
}

struct SyncState {
    snapshot: Option<Arc<PersonAiDiscoverySnapshot>>,
    status: PersonAiSyncStatus,
}

struct RefreshCompletion {
    account: Option<Arc<AccountContext>>,
    result: Result<PersonAiSyncStatus, String>,
}

pub struct PersonAiModelSync {
    config: PersonAiConfig,
    api: AuthorizedClientApi,
    _services: Arc<PersonAiServices>,
    context: Arc<dyn PersonAiContextProvider>,
    models: Arc<PersonAiModels>,
    runtime: Arc<ModelRuntime>,
    store: RwLock<Option<Arc<dyn ModelCatalogStore>>>,
    state: RwLock<SyncState>,
    lock: Mutex<Option<RefreshCompletion>>,
    completed_refreshes: AtomicU64,
    binding_generation: AtomicU64,
    refresh: Arc<Notify>,
    changes: watch::Sender<Option<Arc<PersonAiDiscoverySnapshot>>>,
    bindings: watch::Sender<ModelRuntimeUpdate>,
    closed: CancellationToken,
    subscribers: std::sync::Mutex<Vec<std::sync::Weak<ModelRuntime>>>,
}

#[async_trait::async_trait]
impl ModelCatalogRefresh for PersonAiModelSync {
    fn request_refresh(&self) {
        PersonAiModelSync::request_refresh(self);
    }

    fn connection_id(&self) -> &str {
        &self.config.connection_id
    }

    fn account_identity(&self) -> Option<ModelAccountIdentity> {
        self.context.current().map(|account| ModelAccountIdentity {
            scope: account.account_scope.clone(),
            revision: account.revision,
        })
    }

    async fn refresh(&self) -> Result<ModelRuntimeUpdate, eliteforge_agent_core::ModelError> {
        let account = self.context.current();
        let result = self.refresh_now().await;
        if account
            .as_ref()
            .is_none_or(|account| !self.is_current(account))
        {
            return Err(eliteforge_agent_core::ModelError::Provider(Box::new(
                eliteforge_agent_core::ProviderModelError {
                    authorization_attempt: None,
                    provider: "personai".into(),
                    category: eliteforge_agent_core::ProviderErrorCategory::AccountChanged,
                    http_status: None,
                    business_code: None,
                    error_type: None,
                    model: None,
                    message: "PersonAI account changed during catalog refresh".into(),
                },
            )));
        }
        result.map_err(eliteforge_agent_core::ModelError::Transient)?;
        Ok(self.bindings.borrow().clone())
    }
}

impl PersonAiModelSync {
    pub fn new(
        config: PersonAiConfig,
        services: Arc<PersonAiServices>,
        context: Arc<dyn PersonAiContextProvider>,
        models: Arc<PersonAiModels>,
        runtime: Arc<ModelRuntime>,
    ) -> Self {
        let (changes, _) = watch::channel(None);
        let (bindings, _) = watch::channel(ModelRuntimeUpdate::new("", 0, vec![]));
        let refresh = models.refresh.clone();
        Self {
            api: AuthorizedClientApi::new(&config.server_base_url)
                .expect("PersonAiServices already validated the same URL"),
            config,
            _services: services,
            context,
            models,
            runtime,
            store: RwLock::new(None),
            state: RwLock::new(SyncState {
                snapshot: None,
                status: PersonAiSyncStatus::default(),
            }),
            lock: Mutex::new(None),
            completed_refreshes: AtomicU64::new(0),
            binding_generation: AtomicU64::new(0),
            refresh,
            changes,
            bindings,
            closed: CancellationToken::new(),
            subscribers: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<Option<Arc<PersonAiDiscoverySnapshot>>> {
        self.changes.subscribe()
    }

    pub(crate) fn attach_runtime(&self, runtime: &Arc<ModelRuntime>) -> Result<(), String> {
        let mut subscribers = self
            .subscribers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        runtime
            .replace_connection(&self.config.connection_id, self.bindings.borrow().clone())
            .map_err(|error| error.to_string())?;
        subscribers.push(Arc::downgrade(runtime));
        Ok(())
    }

    pub(crate) fn detach_runtime(&self, runtime: &Arc<ModelRuntime>) {
        self.subscribers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|subscriber| {
                subscriber
                    .upgrade()
                    .is_some_and(|current| !Arc::ptr_eq(&current, runtime))
            });
    }

    fn publish_bindings(&self, update: ModelRuntimeUpdate) -> Result<(), String> {
        // Registration and publication share this lock: joining Agents cannot
        // miss a revision, and completed refreshes are immediately observable.
        let mut subscribers = self
            .subscribers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        subscribers.retain(|subscriber| subscriber.strong_count() > 0);
        let mut errors = Vec::new();
        for runtime in subscribers.iter().filter_map(std::sync::Weak::upgrade) {
            if let Err(error) =
                runtime.replace_connection(&self.config.connection_id, update.clone())
            {
                errors.push(error.to_string());
            }
        }
        // One Agent's invalid local configuration cannot withhold a connection
        // revision from other Agents or from subscribers that attach later.
        self.bindings.send_replace(update);
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    pub(crate) fn context_updates(&self) -> watch::Receiver<Option<Arc<AccountContext>>> {
        self.context.subscribe()
    }

    fn empty_update(&self, scope: &str, revision: u64) -> ModelRuntimeUpdate {
        let mut update = ModelRuntimeUpdate::new(scope, revision, vec![]);
        update.generation = self.binding_generation.fetch_add(1, Ordering::AcqRel) + 1;
        update
    }

    pub async fn set_store(&self, store: Option<Arc<dyn ModelCatalogStore>>) {
        *self.store.write().await = store;
    }

    pub async fn snapshot(&self) -> Option<Arc<PersonAiDiscoverySnapshot>> {
        self.state.read().await.snapshot.clone()
    }

    pub async fn status(&self) -> PersonAiSyncStatus {
        self.state.read().await.status.clone()
    }

    pub fn request_refresh(&self) {
        if !self.closed.is_cancelled() {
            self.refresh.notify_one();
        }
    }

    pub(crate) fn shutdown(&self) {
        self.closed.cancel();
    }

    pub(crate) async fn close(&self) -> Result<(), String> {
        self.shutdown();
        let _guard = self.lock.lock().await;
        self.invalidate().await
    }

    pub(crate) fn start(
        self: &Arc<Self>,
        stop: CancellationToken,
        mut context_updates: watch::Receiver<Option<Arc<AccountContext>>>,
    ) -> tokio::task::JoinHandle<()> {
        let sync = self.clone();
        tokio::spawn(async move {
            let interval = sync.config.sync_interval.max(Duration::from_secs(1));
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // The host connection has already completed the initial network refresh.
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = ticker.tick() => {},
                    _ = sync.refresh.notified() => {},
                    changed = context_updates.changed() => {
                        if changed.is_err() { break; }
                    },
                }
                if stop.is_cancelled() {
                    break;
                }
                let refresh = sync.refresh_now();
                tokio::pin!(refresh);
                loop {
                    tokio::select! {
                        biased;
                        _ = stop.cancelled() => return,
                        // Notifications arriving during this round share it;
                        // do not leave a permit that starts a duplicate round.
                        _ = sync.refresh.notified() => {},
                        _ = &mut refresh => break,
                    }
                }
            }
        })
    }

    /// Refresh domains independently. A missing or null `data` field is an error;
    /// a genuine `data: []` removes that domain's previous entries.
    pub async fn refresh_now(&self) -> Result<PersonAiSyncStatus, String> {
        let observed = self.completed_refreshes.load(Ordering::Acquire);
        let mut context_updates = self.context.subscribe();
        let mut guard = tokio::select! {
            biased;
            _ = self.closed.cancelled() => return Err("PersonAI connection is closed".into()),
            guard = self.lock.lock() => guard,
        };
        context_updates.borrow_and_update();
        let account = self.context.current();
        if self.completed_refreshes.load(Ordering::Acquire) != observed
            && let Some(completed) = &*guard
            && match (&completed.account, &account) {
                (Some(previous), Some(current)) => Arc::ptr_eq(previous, current),
                (None, None) => true,
                _ => false,
            }
        {
            return completed.result.clone();
        }
        let result = tokio::select! {
            biased;
            _ = self.closed.cancelled() => Err("PersonAI connection is closed".into()),
            changed = context_updates.changed() => {
                let _ = changed;
                self.invalidate().await?;
                Err("PersonAI account context changed during synchronization".into())
            }
            result = self.refresh_once() => result,
        };
        *guard = Some(RefreshCompletion {
            account,
            result: result.clone(),
        });
        self.completed_refreshes.fetch_add(1, Ordering::Release);
        result
    }

    async fn invalidate(&self) -> Result<(), String> {
        let account = self.context.current();
        let update = self.empty_update(
            account
                .as_ref()
                .map_or("", |account| account.account_scope.as_str()),
            account.as_ref().map_or(0, |account| account.revision),
        );
        self.runtime
            .replace_connection(&self.config.connection_id, update.clone())
            .map_err(|error| error.to_string())?;
        self.publish_bindings(update)?;
        let mut state = self.state.write().await;
        state.snapshot = None;
        state.status = PersonAiSyncStatus::default();
        self.changes.send_replace(None);
        Ok(())
    }

    async fn refresh_once(&self) -> Result<PersonAiSyncStatus, String> {
        let Some(account) = self.context.current() else {
            let update = self.empty_update("", 0);
            self.runtime
                .replace_connection(&self.config.connection_id, update.clone())
                .map_err(|error| error.to_string())?;
            let mut state = self.state.write().await;
            state.snapshot = None;
            state.status = PersonAiSyncStatus::default();
            self.changes.send_replace(None);
            self.publish_bindings(update)?;
            return Ok(state.status.clone());
        };
        let previous = self
            .state
            .read()
            .await
            .snapshot
            .clone()
            .filter(|old| old.account_scope == account.account_scope);
        let mut restored = None;
        if previous
            .as_ref()
            .is_none_or(|old| old.account_revision != account.revision)
        {
            let update = self.empty_update(&account.account_scope, account.revision);
            self.runtime
                .replace_connection(&self.config.connection_id, update.clone())
                .map_err(|error| error.to_string())?;
            self.publish_bindings(update)?;
            if let Some(previous) = &previous {
                let mut current = (**previous).clone();
                current.account_revision = account.revision;
                if self.is_current(&account) {
                    self.publish(&account, &current).await?;
                    restored = Some(current);
                }
            } else if let Some(store) = self.store.read().await.clone()
                && let Ok(Some(cached)) = store.load(&self.cache_key(&account.account_scope)).await
                && let Some(mut cached_snapshot) = Self::restore_snapshot(&cached)
            {
                cached_snapshot.account_scope = account.account_scope.clone();
                cached_snapshot.account_revision = account.revision;
                if self.is_current(&account) {
                    restored = Some(cached_snapshot);
                }
            }
        }
        let mut snapshot = restored
            .or_else(|| previous.as_deref().cloned())
            .unwrap_or_default();
        snapshot.account_scope = account.account_scope.clone();
        snapshot.account_revision = account.revision;
        let mut status = self.state.read().await.status.clone();
        if status.account_scope.as_deref() != Some(&account.account_scope) {
            status = PersonAiSyncStatus::default();
        }
        status.account_scope = Some(account.account_scope.clone());
        let now = unix_ms();
        match self.fetch_chat(&account).await {
            Ok(models) => {
                snapshot.chat = models;
                status.domains.insert(
                    "chat".into(),
                    SyncDomainStatus {
                        last_success_unix_ms: Some(now),
                        last_error: None,
                    },
                );
            }
            Err(error) => mark_error(&mut status, "chat", error),
        }
        for media_type in [
            MediaType::EMBEDDING,
            crate::models::PERSONAI_RERANK_MEDIA_TYPE,
            MediaType::IMAGE,
            MediaType::VIDEO,
            MediaType::SPEECH,
            MediaType::AIGC_TEXT_DETECTION,
            MediaType::AIGC_IMAGE_DETECTION,
        ] {
            let domain = format!("media:{media_type}");
            match self.fetch_media(&account, media_type).await {
                Ok(models) => {
                    snapshot.media.insert(media_type, models);
                    status.domains.insert(
                        domain,
                        SyncDomainStatus {
                            last_success_unix_ms: Some(now),
                            last_error: None,
                        },
                    );
                }
                Err(error) => mark_error(&mut status, &domain, error),
            }
        }
        // A token update, logout, or account switch invalidates this response.
        if !self.is_current(&account) {
            return Err("PersonAI account context changed during synchronization".into());
        }
        snapshot.synced_at_unix_ms = now;
        status.stale = status
            .domains
            .iter()
            .any(|(name, domain)| name != "cache" && domain.last_error.is_some());
        if previous.is_none() && status.stale {
            // A new account cannot become usable from a cache or a partially
            // successful initial refresh. Existing accounts retain old domains.
            self.state.write().await.status = status.clone();
            return Ok(status);
        }
        self.publish(&account, &snapshot).await?;
        if let Some(store) = self.store.read().await.clone() {
            let cached = self.persist_snapshot(&snapshot);
            if let Err(error) = store.save(&cached).await {
                status.domains.entry("cache".into()).or_default().last_error =
                    Some(error.to_string());
                status.cache_degraded = true;
            } else {
                status.cache_degraded = false;
                status.domains.remove("cache");
            }
        }
        let snapshot = Arc::new(snapshot);
        let mut state = self.state.write().await;
        state.snapshot = Some(snapshot.clone());
        state.status = status.clone();
        self.changes.send_replace(Some(snapshot));
        Ok(status)
    }

    fn is_current(&self, expected: &Arc<AccountContext>) -> bool {
        self.context.current().is_some_and(|current| {
            Arc::ptr_eq(&current, expected)
                && current.account_scope == expected.account_scope
                && current.revision == expected.revision
        })
    }

    async fn publish(
        &self,
        account: &Arc<AccountContext>,
        snapshot: &PersonAiDiscoverySnapshot,
    ) -> Result<(), String> {
        let mut update = self
            .models
            .runtime_update(account.clone(), snapshot, &self.config)
            .map_err(|error| error.to_string())?;
        update.generation = self.binding_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let replaced = self
            .runtime
            .replace_connection_if_current(
                &self.config.connection_id,
                &account.account_scope,
                account.revision,
                update.clone(),
            )
            .map_err(|error| error.to_string())?;
        if replaced {
            self.publish_bindings(update)?;
            Ok(())
        } else {
            Err("PersonAI model update superseded by another account context".into())
        }
    }

    fn persist_snapshot(&self, snapshot: &PersonAiDiscoverySnapshot) -> ModelCatalogSnapshot {
        let mut cached = self.models.catalog_snapshot(snapshot, &self.config);
        cached.account_scope = self.cache_key(&snapshot.account_scope);
        cached
    }

    fn cache_key(&self, account_scope: &str) -> String {
        // JSON tuple encoding avoids delimiter collisions between host identifiers.
        format!(
            "personai:{}",
            serde_json::json!([
                self.config.server_base_url.trim_end_matches('/'),
                self.config.connection_id,
                account_scope,
            ])
        )
    }

    fn restore_snapshot(cached: &ModelCatalogSnapshot) -> Option<PersonAiDiscoverySnapshot> {
        crate::models::restore_discovery(cached)
    }

    async fn fetch_chat(
        &self,
        account: &AccountContext,
    ) -> Result<Vec<DiscoveredChatModel>, String> {
        let mut merged = BTreeMap::<String, DiscoveredChatModel>::new();
        for tier in [QualityType::Low, QualityType::Middle, QualityType::High] {
            let request = self
                .api
                .new_authorized_request(Method::GET, "/chat/models", &account.authorization)
                .map_err(|error| error.to_string())?
                .query(&[("quality_type", tier.as_str())]);
            let models = self
                .api
                .execute_for_object::<Vec<ChatModelInfo>>(
                    request,
                    Some(&account.authorization),
                    "PersonAI Chat model sync",
                )
                .await
                .map_err(|error| error.to_string())?;
            for info in models {
                let item = DiscoveredChatModel::from_sdk(info, tier);
                merged
                    .entry(item.id.clone())
                    .and_modify(|prior| {
                        prior.quality_tiers.extend(item.quality_tiers.clone());
                    })
                    .or_insert(item);
            }
        }
        Ok(merged.into_values().collect())
    }

    async fn fetch_media(
        &self,
        account: &AccountContext,
        media_type: i32,
    ) -> Result<Vec<DiscoveredMediaModel>, String> {
        let request = self
            .api
            .new_authorized_request(Method::GET, "/multimedia/models", &account.authorization)
            .map_err(|error| error.to_string())?
            .query(&[("media_type", media_type)]);
        self.api
            .execute_for_object::<Vec<MultimediaModelInfo>>(
                request,
                Some(&account.authorization),
                "PersonAI multimedia model sync",
            )
            .await
            .map(|items| {
                items
                    .into_iter()
                    .filter(|item| item.media_type == media_type)
                    .map(Into::into)
                    .collect()
            })
            .map_err(|error| error.to_string())
    }
}

fn mark_error(status: &mut PersonAiSyncStatus, domain: &str, error: String) {
    status.domains.entry(domain.into()).or_default().last_error = Some(error);
    status.stale = true;
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

