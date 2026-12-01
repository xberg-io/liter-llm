//! Background configuration watcher.
//!
//! Spawns a Tokio task that drives a [`ConfigProvider`]'s watch stream and
//! atomically stores every validated new config into an `ArcSwap<ProxyConfig>`.
//!
//! OTel counters emitted:
//! - `gen_ai.config.reload`       — successful hot-reloads
//! - `gen_ai.config.reload_error` — failed reloads (parse / validation)
//! - `gen_ai.config.revision`     — current revision as an observable gauge

use std::sync::Arc;

use arc_swap::ArcSwap;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{
    GuardrailEntry, ProxyConfig,
    provider::{ConfigError, ConfigEvent, ConfigProvider},
};
use crate::auth::KeyStore;
use crate::service_pool::ServicePool;

/// Start the hot-reload background task.
///
/// - `provider` is polled via `watch()`. Events are processed as they arrive.
/// - `swap` is atomically updated on every valid reload.
/// - `key_store` is reloaded (see [`KeyStore::reload`]) on every valid
///   reload so that revoked master/virtual keys stop authenticating
///   immediately instead of staying valid for the life of the process.
/// - `service_pool` has its per-key rpm/tpm/budget limits refreshed (see
///   [`ServicePool::update_key_limits`]) on every valid reload, so limit
///   changes take effect without a process restart (issue #69 only covered
///   `KeyStore`; this closes the same gap for `ServicePool`'s limit layers).
///   `[budget]` limits are not part of this path: they are fixed at startup,
///   so a `[budget]` change requires a restart.
/// - `cancel` allows the caller to shut down the watcher gracefully.
///
/// The task logs every reload and error. It never panics — errors are logged
/// and the existing configuration is retained.
pub async fn spawn_watcher(
    provider: Arc<dyn ConfigProvider>,
    swap: Arc<ArcSwap<ProxyConfig>>,
    key_store: Arc<KeyStore>,
    service_pool: Arc<ServicePool>,
    cancel: CancellationToken,
) {
    drop(spawn_watcher_with_handle(provider, swap, key_store, service_pool, cancel).await);
}

/// Like [`spawn_watcher`], but returns the spawned task's handle.
///
/// [`crate::ProxyServer::into_router`] uses this so the embedder can stop the
/// watcher through [`crate::BackgroundTasks`]; dropping the handle still
/// detaches the task, as [`spawn_watcher`] does.
pub async fn spawn_watcher_with_handle(
    provider: Arc<dyn ConfigProvider>,
    swap: Arc<ArcSwap<ProxyConfig>>,
    key_store: Arc<KeyStore>,
    service_pool: Arc<ServicePool>,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        run_watcher(provider, swap, key_store, service_pool, cancel).await;
    })
}

async fn run_watcher(
    provider: Arc<dyn ConfigProvider>,
    swap: Arc<ArcSwap<ProxyConfig>>,
    key_store: Arc<KeyStore>,
    service_pool: Arc<ServicePool>,
    cancel: CancellationToken,
) {
    let mut rx = match open_watch_stream(provider.as_ref()).await {
        Ok(rx) => rx,
        Err(err) => {
            tracing::error!("config watcher: failed to open watch stream: {err}");
            return;
        }
    };

    loop {
        tokio::select! {
            () = cancel.cancelled() => {
                tracing::info!("config watcher: shutdown requested");
                return;
            }
            event = rx.recv() => {
                match event {
                    Some(ev) => handle_event(ev, &swap, &key_store, &service_pool),
                    None => {
                        tracing::warn!("config watcher: watch channel closed; watcher stopping");
                        return;
                    }
                }
            }
        }
    }
}

/// Warn loudly when a hot-reload changes `[[guardrails]]`.
///
/// The guardrail registry is built once by `ServicePool::from_config` and held
/// by `Arc` inside every model's `GuardrailLayer` and inside `AppState`, so a
/// reload cannot swap it — the same is true of `[[models]]`, `[routing]` and
/// `[budget]`, which this watcher also does not rebuild. Guardrails get an explicit
/// warning anyway because they are a security control: publishing the new
/// config silently would leave `config.load().guardrails` describing a set the
/// proxy is not running, which is the "configured but not enforced" state the
/// whole surface exists to rule out. Restart to apply. ~keep
fn warn_on_guardrail_change(running: &[GuardrailEntry], incoming: &[GuardrailEntry]) {
    if running == incoming {
        return;
    }
    tracing::warn!(
        running_count = running.len(),
        incoming_count = incoming.len(),
        "config watcher: [[guardrails]] changed, but the guardrail set is fixed at startup — the RUNNING guardrails \
         are unchanged and the rest of the reload has been applied. Restart the proxy to enforce the new set."
    );
}

fn handle_event(
    event: ConfigEvent,
    swap: &Arc<ArcSwap<ProxyConfig>>,
    key_store: &KeyStore,
    service_pool: &ServicePool,
) {
    match event {
        ConfigEvent::Put { revision, config } => {
            tracing::info!(revision, "config watcher: hot-reload successful");
            increment_counter("gen_ai.config.reload");
            record_revision("gen_ai.config.revision", revision);
            warn_on_guardrail_change(&swap.load().guardrails, &config.guardrails);
            // ~keep Reload the key store and per-key limits before publishing the new
            // ~keep config so no request can observe the new config with stale auth/limit state.
            key_store.reload(config.general.master_key.clone(), &config.keys);
            service_pool.update_key_limits(&config.keys);
            swap.store(Arc::new(config));
        }
        ConfigEvent::Resync { revision, config } => {
            tracing::info!(revision, "config watcher: resync — full reload applied");
            increment_counter("gen_ai.config.reload");
            record_revision("gen_ai.config.revision", revision);
            warn_on_guardrail_change(&swap.load().guardrails, &config.guardrails);
            key_store.reload(config.general.master_key.clone(), &config.keys);
            service_pool.update_key_limits(&config.keys);
            swap.store(Arc::new(config));
        }
        ConfigEvent::Delete { revision, path } => {
            // ~keep Deleted config keys retain the last-known-good configuration.
            tracing::error!(
                revision,
                path = %path,
                "config watcher: config key deleted in backend — retaining last-known-good config"
            );
            increment_counter("gen_ai.config.reload_error");
        }
    }
}

/// Attempt to open a watch stream, retrying with exponential back-off.
async fn open_watch_stream(provider: &dyn ConfigProvider) -> Result<mpsc::Receiver<ConfigEvent>, ConfigError> {
    let mut delay = std::time::Duration::from_millis(200);
    const MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(30);
    const MAX_ATTEMPTS: u32 = 5;

    for attempt in 1..=MAX_ATTEMPTS {
        match provider.watch().await {
            Ok(rx) => return Ok(rx),
            Err(err) => {
                tracing::warn!(attempt, "config watcher: watch() failed: {err}; retrying in {delay:?}");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(MAX_DELAY);
            }
        }
    }

    // ~keep The final watch attempt propagates its error instead of sleeping again.
    provider.watch().await
}

fn increment_counter(name: &'static str) {
    tracing::debug!(metric = name, value = 1_u64, "metric counter increment");
}

fn record_revision(name: &'static str, revision: u64) {
    tracing::debug!(metric = name, value = revision, "metric gauge record");
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;

    use arc_swap::ArcSwap;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use secrecy::SecretString;

    use super::*;
    use crate::auth::KeyStore;
    use crate::config::ProxyConfig;
    use crate::config::VirtualKeyConfig;
    use crate::config::provider::{ConfigError, ConfigEvent, ConfigProvider};

    /// A `ConfigProvider` that returns a fixed config from `load` and can be
    /// driven externally via a pre-seeded event sender.
    struct ManualProvider {
        config: ProxyConfig,
        /// Receiver side returned by `watch`.
        rx: tokio::sync::Mutex<Option<mpsc::Receiver<ConfigEvent>>>,
    }

    impl ManualProvider {
        fn new(config: ProxyConfig) -> (Self, mpsc::Sender<ConfigEvent>) {
            let (tx, rx) = mpsc::channel::<ConfigEvent>(16);
            let provider = Self {
                config,
                rx: tokio::sync::Mutex::new(Some(rx)),
            };
            (provider, tx)
        }
    }

    impl ConfigProvider for ManualProvider {
        fn load<'a>(&'a self) -> Pin<Box<dyn Future<Output = Result<ProxyConfig, ConfigError>> + Send + 'a>> {
            let cfg = self.config.clone();
            Box::pin(async move { Ok(cfg) })
        }

        fn watch<'a>(
            &'a self,
        ) -> Pin<Box<dyn Future<Output = Result<mpsc::Receiver<ConfigEvent>, ConfigError>> + Send + 'a>> {
            Box::pin(async move {
                let mut guard = self.rx.lock().await;
                Ok(guard.take().expect("watch called twice"))
            })
        }
    }

    fn base_config(port: u16) -> ProxyConfig {
        let mut c = ProxyConfig::default();
        c.server.port = port;
        c
    }

    /// An empty `ServicePool` for tests that don't exercise limit reload —
    /// `spawn_watcher` requires one but most tests here only care about the
    /// `ArcSwap<ProxyConfig>`/`KeyStore` reload paths.
    fn empty_service_pool() -> Arc<ServicePool> {
        Arc::new(ServicePool::from_config(&ProxyConfig::default(), None).expect("empty config should build"))
    }

    #[tokio::test]
    async fn arc_swap_reconfig_does_not_block_inflight_requests() {
        let initial = Arc::new(base_config(1000));
        let swap = Arc::new(ArcSwap::from(Arc::clone(&initial)));

        let snap_before_reload = swap.load_full();
        assert_eq!(snap_before_reload.server.port, 1000);

        let updated = Arc::new(base_config(2000));
        swap.store(Arc::clone(&updated));

        assert_eq!(
            snap_before_reload.server.port, 1000,
            "in-flight request should see the old config"
        );

        assert_eq!(swap.load().server.port, 2000, "new requests should see updated config");
    }

    #[tokio::test]
    async fn arc_swap_reconfig_invalid_config_keeps_existing() {
        let initial = base_config(3000);
        let swap = Arc::new(ArcSwap::from(Arc::new(initial.clone())));

        let cancel = CancellationToken::new();
        let (provider, tx) = ManualProvider::new(initial);
        let provider_arc: Arc<dyn ConfigProvider> = Arc::new(provider);
        let key_store = Arc::new(KeyStore::from_config(None, &[]));

        spawn_watcher(
            Arc::clone(&provider_arc),
            Arc::clone(&swap),
            key_store,
            empty_service_pool(),
            cancel.clone(),
        )
        .await;

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        tx.send(ConfigEvent::Delete {
            revision: 1,
            path: "/config/proxy".into(),
        })
        .await
        .expect("send");

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        assert_eq!(
            swap.load().server.port,
            3000,
            "invalid/delete event must not overwrite existing config"
        );

        cancel.cancel();
    }

    #[tokio::test]
    async fn watcher_applies_put_event() {
        let initial = base_config(4000);
        let swap = Arc::new(ArcSwap::from(Arc::new(initial.clone())));
        let cancel = CancellationToken::new();
        let (provider, tx) = ManualProvider::new(initial);
        let provider_arc: Arc<dyn ConfigProvider> = Arc::new(provider);
        let key_store = Arc::new(KeyStore::from_config(None, &[]));

        spawn_watcher(
            Arc::clone(&provider_arc),
            Arc::clone(&swap),
            key_store,
            empty_service_pool(),
            cancel.clone(),
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let new_config = base_config(5000);
        tx.send(ConfigEvent::Put {
            revision: 10,
            config: new_config,
        })
        .await
        .expect("send");

        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
        while swap.load().server.port != 5000 {
            if std::time::Instant::now() > deadline {
                panic!("watcher did not apply Put event within 200ms");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        assert_eq!(swap.load().server.port, 5000);
        cancel.cancel();
    }

    #[tokio::test]
    async fn watcher_applies_resync_event() {
        let initial = base_config(6000);
        let swap = Arc::new(ArcSwap::from(Arc::new(initial.clone())));
        let cancel = CancellationToken::new();
        let (provider, tx) = ManualProvider::new(initial);
        let provider_arc: Arc<dyn ConfigProvider> = Arc::new(provider);
        let key_store = Arc::new(KeyStore::from_config(None, &[]));

        spawn_watcher(
            Arc::clone(&provider_arc),
            Arc::clone(&swap),
            key_store,
            empty_service_pool(),
            cancel.clone(),
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let resynced = base_config(7000);
        tx.send(ConfigEvent::Resync {
            revision: 42,
            config: resynced,
        })
        .await
        .expect("send");

        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
        while swap.load().server.port != 7000 {
            if std::time::Instant::now() > deadline {
                panic!("watcher did not apply Resync event within 200ms");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        assert_eq!(swap.load().server.port, 7000);
        cancel.cancel();
    }

    /// Regression test for issue #69: hot-reload never revoked virtual keys.
    /// A key present at startup but removed from the reloaded config must
    /// stop resolving through the same `KeyStore` the watcher was given.
    #[tokio::test]
    async fn watcher_put_event_revokes_removed_virtual_key() {
        let mut initial = base_config(8000);
        initial.keys = vec![VirtualKeyConfig {
            key: "vk-revoke-me".to_string(),
            description: None,
            models: vec![],
            rpm: None,
            tpm: None,
            budget_limit: None,
            tenant_id: None,
            provider_credentials: vec![],
        }];
        let swap = Arc::new(ArcSwap::from(Arc::new(initial.clone())));
        let cancel = CancellationToken::new();
        let (provider, tx) = ManualProvider::new(initial.clone());
        let provider_arc: Arc<dyn ConfigProvider> = Arc::new(provider);
        let key_store = Arc::new(KeyStore::from_config(None, &initial.keys));
        assert!(
            key_store.get("vk-revoke-me").is_some(),
            "key must resolve before any reload"
        );

        spawn_watcher(
            Arc::clone(&provider_arc),
            Arc::clone(&swap),
            Arc::clone(&key_store),
            empty_service_pool(),
            cancel.clone(),
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let mut reloaded = base_config(8001);
        reloaded.keys = vec![];
        tx.send(ConfigEvent::Put {
            revision: 1,
            config: reloaded,
        })
        .await
        .expect("send");

        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
        while key_store.get("vk-revoke-me").is_some() {
            if std::time::Instant::now() > deadline {
                panic!("watcher did not revoke the removed key within 200ms");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        assert!(
            key_store.get("vk-revoke-me").is_none(),
            "key removed from the reloaded config must stop resolving"
        );
        cancel.cancel();
    }

    /// Regression test for issue #69: hot-reload never revoked the master
    /// key either. A rotated master key must take effect on the same
    /// `KeyStore` the watcher was given.
    #[tokio::test]
    async fn watcher_put_event_rotates_master_key() {
        let mut initial = base_config(8100);
        initial.general.master_key = Some(SecretString::from("sk-old-master".to_string()));
        let swap = Arc::new(ArcSwap::from(Arc::new(initial.clone())));
        let cancel = CancellationToken::new();
        let (provider, tx) = ManualProvider::new(initial.clone());
        let provider_arc: Arc<dyn ConfigProvider> = Arc::new(provider);
        let key_store = Arc::new(KeyStore::from_config(initial.general.master_key.clone(), &[]));
        assert!(key_store.is_master_key("sk-old-master"));

        spawn_watcher(
            Arc::clone(&provider_arc),
            Arc::clone(&swap),
            Arc::clone(&key_store),
            empty_service_pool(),
            cancel.clone(),
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let mut reloaded = base_config(8101);
        reloaded.general.master_key = Some(SecretString::from("sk-new-master".to_string()));
        tx.send(ConfigEvent::Put {
            revision: 1,
            config: reloaded,
        })
        .await
        .expect("send");

        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
        while key_store.is_master_key("sk-old-master") {
            if std::time::Instant::now() > deadline {
                panic!("watcher did not rotate the master key within 200ms");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        assert!(
            !key_store.is_master_key("sk-old-master"),
            "old master key must be revoked"
        );
        assert!(
            key_store.is_master_key("sk-new-master"),
            "new master key must be accepted"
        );
        cancel.cancel();
    }
}
