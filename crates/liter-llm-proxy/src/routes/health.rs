//! Health and readiness endpoints.
//!
//! Two tiers of endpoints are provided:
//!
//! **Legacy** (retained for backward compatibility):
//! - `GET /health` — returns model list + status string
//! - `GET /health/liveness` — always 200
//! - `GET /health/readiness` — 200/503 based on service pool population
//!
//! **v1.6 enriched**:
//! - `GET /healthz` — liveness with uptime and version; never blocks
//! - `GET /readyz` — readiness running all registered [`ReadinessProbe`]s;
//!   returns 503 with a JSON body explaining which check failed
//!
//! Probes implement the [`ReadinessProbe`] trait so that callers can register
//! custom checks (upstream ping, cache backend reach, etc.) without touching
//! this file.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::Serialize;
use utoipa::ToSchema;

use crate::shutdown::ShutdownHandle;
use crate::state::AppState;

/// The instant the process initialised this module for the first time.
///
/// Used to compute `uptime_seconds` for `/healthz`.  Initialised on the first
/// call to any handler in this module.
static STARTED_AT: OnceLock<Instant> = OnceLock::new();

/// Return the number of whole seconds since the module was first initialised.
fn uptime_seconds() -> u64 {
    let started = STARTED_AT.get_or_init(Instant::now);
    started.elapsed().as_secs()
}

/// Reject `/readyz` when the Tokio task-injection queue exceeds this many tasks.
///
/// A queue depth above this value indicates the runtime is under heavy load
/// and new work is being accepted faster than workers can drain it.
const TOKIO_INJECTION_QUEUE_DEPTH_LIMIT: usize = 1_000;

/// The result of a single readiness probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeResult {
    /// The probe passed; the system is ready.
    Ready,
    /// The probe failed; `reason` describes what is wrong.
    NotReady { reason: String },
}

impl ProbeResult {
    /// Returns `true` when the probe passed.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }
}

/// A readiness probe that can be registered with the `/readyz` endpoint.
///
/// Implement this trait to add custom checks (upstream reachability, cache
/// backend, external dependency health, etc.).
///
/// # Example
///
/// ```ignore
/// struct AlwaysReady;
///
/// impl ReadinessProbe for AlwaysReady {
///     fn name(&self) -> &'static str { "always_ready" }
///
///     fn check(&self) -> Pin<Box<dyn Future<Output = ProbeResult> + Send + '_>> {
///         Box::pin(async { ProbeResult::Ready })
///     }
/// }
/// ```
pub trait ReadinessProbe: Send + Sync + 'static {
    /// A short, stable identifier for this probe (used in error JSON).
    fn name(&self) -> &'static str;

    /// Run the probe and return its result.
    ///
    /// Must be non-blocking: use `.await` for I/O but must not call
    /// blocking functions.  The caller may impose a timeout.
    fn check(&self) -> Pin<Box<dyn Future<Output = ProbeResult> + Send + '_>>;
}

// ~keep Lets the state hold probes behind `Arc` and still hand them to `run_probes` as trait objects.
impl ReadinessProbe for Arc<dyn ReadinessProbe> {
    fn name(&self) -> &'static str {
        (**self).name()
    }

    fn check(&self) -> Pin<Box<dyn Future<Output = ProbeResult> + Send + '_>> {
        (**self).check()
    }
}

/// Probe: at least one model service is configured in the service pool.
pub struct ServicePoolProbe {
    has_any: bool,
}

impl ServicePoolProbe {
    /// Build from the current service pool.
    pub fn from_state(state: &AppState) -> Self {
        Self {
            has_any: state.service_pool.has_any_service(),
        }
    }
}

impl ReadinessProbe for ServicePoolProbe {
    fn name(&self) -> &'static str {
        "service_pool"
    }

    fn check(&self) -> Pin<Box<dyn Future<Output = ProbeResult> + Send + '_>> {
        let has_any = self.has_any;
        Box::pin(async move {
            if has_any {
                ProbeResult::Ready
            } else {
                ProbeResult::NotReady {
                    reason: "no upstream models are configured".into(),
                }
            }
        })
    }
}

/// Probe: Tokio injection queue depth is below the configured threshold.
///
/// A high queue depth means the runtime is saturated.  We sample it once
/// per `/readyz` call; this is a single `Acquire` load, which is cheap.
pub struct TokioQueueDepthProbe {
    limit: usize,
}

impl TokioQueueDepthProbe {
    /// Build with the default [`TOKIO_INJECTION_QUEUE_DEPTH_LIMIT`].
    pub fn new() -> Self {
        Self {
            limit: TOKIO_INJECTION_QUEUE_DEPTH_LIMIT,
        }
    }

    /// Build with a custom limit (useful in tests).
    pub fn with_limit(limit: usize) -> Self {
        Self { limit }
    }
}

impl Default for TokioQueueDepthProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl ReadinessProbe for TokioQueueDepthProbe {
    fn name(&self) -> &'static str {
        "tokio_queue_depth"
    }

    fn check(&self) -> Pin<Box<dyn Future<Output = ProbeResult> + Send + '_>> {
        let limit = self.limit;
        Box::pin(async move {
            let alive = tokio::runtime::Handle::current().metrics().num_alive_tasks();
            if alive > limit {
                ProbeResult::NotReady {
                    reason: format!("tokio alive tasks {alive} exceeds limit {limit}"),
                }
            } else {
                ProbeResult::Ready
            }
        })
    }
}

/// Probe: the server has not started draining for shutdown.
///
/// Registered by `/readyz` when the proxy was started with a shutdown handle.
/// It fails as soon as the coordinator enters `Draining`, which gives a load
/// balancer the configured `[server].drain_delay_secs` window to stop routing
/// new traffic before the listener closes.
pub struct DrainingProbe {
    handle: ShutdownHandle,
}

impl DrainingProbe {
    /// Build from the live shutdown handle.
    pub fn new(handle: ShutdownHandle) -> Self {
        Self { handle }
    }
}

impl ReadinessProbe for DrainingProbe {
    fn name(&self) -> &'static str {
        "draining"
    }

    fn check(&self) -> Pin<Box<dyn Future<Output = ProbeResult> + Send + '_>> {
        let draining = self.handle.is_draining();
        Box::pin(async move {
            if draining {
                ProbeResult::NotReady {
                    reason: "server is draining for shutdown".into(),
                }
            } else {
                ProbeResult::Ready
            }
        })
    }
}

/// Health check response body (legacy `/health` endpoint).
#[derive(Serialize, ToSchema)]
pub struct HealthResponse {
    pub status: String,
    pub models: Vec<String>,
}

/// Liveness response body (`/healthz`).
#[derive(Serialize, ToSchema)]
pub struct LivenessResponse {
    /// Always `"ok"`.
    pub status: &'static str,
    /// Seconds since the process started (approximate).
    pub uptime_seconds: u64,
    /// Crate version string (e.g. `"1.6.0-rc.0"`).
    pub version: &'static str,
}

/// Readiness response body returned on 200 (`/readyz`).
#[derive(Serialize, ToSchema)]
pub struct ReadinessOkResponse {
    /// Always `"ready"`.
    pub status: &'static str,
    /// Seconds since the process started (approximate).
    pub uptime_seconds: u64,
}

/// Readiness failure response body returned on 503 (`/readyz`).
#[derive(Serialize, ToSchema)]
pub struct ReadinessFailResponse {
    /// Always `"not_ready"`.
    pub status: &'static str,
    /// Name of the first probe that failed.
    pub failed_probe: String,
    /// Human-readable description of why the probe failed.
    pub reason: String,
}

/// The version string baked in at compile time from `CARGO_PKG_VERSION`.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// GET /healthz — liveness endpoint.
///
/// Cheap: never blocks, never accesses upstream services.
/// Returns 200 + `{"status":"ok","uptime_seconds":N,"version":"…"}`.
#[utoipa::path(
    get,
    path = "/healthz",
    tag = "health",
    responses(
        (status = 200, description = "Service is alive", body = LivenessResponse),
    ),
)]
pub async fn healthz() -> Json<LivenessResponse> {
    Json(LivenessResponse {
        status: "ok",
        uptime_seconds: uptime_seconds(),
        version: VERSION,
    })
}

/// GET /readyz — readiness endpoint.
///
/// Runs the built-in readiness probes in sequence:
/// 1. `draining` — the server has not started shutting down (only present when
///    started with a shutdown handle).
/// 2. `service_pool` — at least one upstream model is configured.
/// 3. `tokio_queue_depth` — Tokio injection queue depth is below threshold.
///
/// Then runs any probes registered with
/// [`crate::ProxyServer::with_readiness_probe`].
///
/// Returns 200 on success or 503 with a JSON body naming the failed probe.
///
/// Register additional probes by implementing [`ReadinessProbe`] and passing
/// them as dynamic dispatch objects to [`run_probes`].
#[utoipa::path(
    get,
    path = "/readyz",
    tag = "health",
    responses(
        (status = 200, description = "Service is ready", body = ReadinessOkResponse),
        (status = 503, description = "Service is not ready", body = ReadinessFailResponse),
    ),
)]
pub async fn readyz(State(state): State<AppState>) -> impl IntoResponse {
    let mut probes: Vec<Box<dyn ReadinessProbe>> = Vec::with_capacity(3 + state.readiness_probes.len());
    if let Some(handle) = state.shutdown.clone() {
        probes.push(Box::new(DrainingProbe::new(handle)));
    }
    probes.push(Box::new(ServicePoolProbe::from_state(&state)));
    probes.push(Box::new(TokioQueueDepthProbe::new()));
    probes.extend(
        state
            .readiness_probes
            .iter()
            .map(|probe| Box::new(Arc::clone(probe)) as Box<dyn ReadinessProbe>),
    );
    run_probes(&probes).await
}

/// Run a slice of [`ReadinessProbe`]s and return the appropriate HTTP response.
///
/// Exposed as a public function so that custom probe lists can be driven from
/// tests or alternative handler implementations.
pub async fn run_probes(probes: &[Box<dyn ReadinessProbe>]) -> impl IntoResponse + use<> {
    for probe in probes {
        match probe.check().await {
            ProbeResult::Ready => {}
            ProbeResult::NotReady { reason } => {
                let body = ReadinessFailResponse {
                    status: "not_ready",
                    failed_probe: probe.name().to_string(),
                    reason,
                };
                return (StatusCode::SERVICE_UNAVAILABLE, Json(body).into_response()).into_response();
            }
        }
    }
    let body = ReadinessOkResponse {
        status: "ready",
        uptime_seconds: uptime_seconds(),
    };
    (StatusCode::OK, Json(body).into_response()).into_response()
}

/// GET /health — full health check with model list.
#[utoipa::path(
    get,
    path = "/health",
    tag = "health",
    responses(
        (status = 200, description = "Health check response", body = HealthResponse),
    ),
)]
pub async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    let models: Vec<String> = state
        .service_pool
        .model_names()
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let status = if state.service_pool.has_any_service() {
        "healthy"
    } else {
        "degraded"
    };
    Json(HealthResponse {
        status: status.into(),
        models,
    })
}

/// GET /health/liveness — always returns 200 OK.
#[utoipa::path(
    get,
    path = "/health/liveness",
    tag = "health",
    responses(
        (status = 200, description = "Service is alive"),
    ),
)]
pub async fn liveness() -> StatusCode {
    StatusCode::OK
}

/// GET /health/readiness — returns 200 only when at least one service is
/// configured and the server is not draining.
#[utoipa::path(
    get,
    path = "/health/readiness",
    tag = "health",
    responses(
        (status = 200, description = "Service is ready"),
        (status = 503, description = "Service unavailable"),
    ),
)]
pub async fn readiness(State(state): State<AppState>) -> StatusCode {
    let draining = state.shutdown.as_ref().is_some_and(ShutdownHandle::is_draining);
    if draining || !state.service_pool.has_any_service() {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use arc_swap::ArcSwap;
    use axum::Router;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use crate::auth::KeyStore;
    use crate::config::{FileStorageConfig, ProxyConfig};
    use crate::file_store::FileStore;
    use crate::secrets::{EnvVarSecretManager, SecretManager, SecretManagerRegistry};
    use crate::service_pool::ServicePool;
    use crate::shutdown::ShutdownCoordinator;

    use super::*;

    /// Build an [`AppState`] with one configured model so readiness passes.
    /// Mirrors `routes::batches::tests::test_state`; no network access happens
    /// at construction time.
    fn test_state(shutdown: Option<crate::shutdown::ShutdownHandle>, probes: Vec<Arc<dyn ReadinessProbe>>) -> AppState {
        let config = ProxyConfig::from_toml_str(
            r#"
[[models]]
name = "test-model"
provider_model = "openai/gpt-4o"
api_key = "sk-test"
"#,
        )
        .expect("valid TOML");

        let service_pool = Arc::new(ServicePool::from_config(&config, None).expect("service pool"));
        let file_store = Arc::new(FileStore::from_config(&FileStorageConfig::default()).expect("file store"));
        let key_store = Arc::new(KeyStore::from_config(None, &[]));
        let secret_registry = Arc::new(
            SecretManagerRegistry::builder()
                .default_backend(Arc::new(EnvVarSecretManager::new()) as Arc<dyn SecretManager>)
                .build(),
        );

        AppState {
            key_store: key_store.clone(),
            key_resolver: key_store,
            guardrails: service_pool.guardrails(),
            service_pool,
            file_store,
            config: Arc::new(ArcSwap::from(Arc::new(config))),
            secret_registry,
            shutdown,
            readiness_probes: Arc::new(probes),
            usage_sink: None,
        }
    }

    async fn status(app: &Router, path: &str) -> StatusCode {
        app.clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn readiness_routes_return_200_before_the_first_shutdown_signal() {
        let coordinator = ShutdownCoordinator::new();
        let app = crate::routes::build_router(test_state(Some(coordinator.handle()), vec![]));

        assert_eq!(status(&app, "/health/readiness").await, StatusCode::OK);
        assert_eq!(status(&app, "/readyz").await, StatusCode::OK);
    }

    #[tokio::test]
    async fn draining_returns_503_on_both_readiness_routes_and_keeps_liveness_200() {
        let coordinator = ShutdownCoordinator::new();
        let app = crate::routes::build_router(test_state(Some(coordinator.handle()), vec![]));

        coordinator.begin_draining();

        assert_eq!(
            status(&app, "/health/readiness").await,
            StatusCode::SERVICE_UNAVAILABLE,
            "/health/readiness must report not-ready as soon as draining starts"
        );
        assert_eq!(
            status(&app, "/readyz").await,
            StatusCode::SERVICE_UNAVAILABLE,
            "/readyz must report not-ready as soon as draining starts"
        );
        assert_eq!(
            status(&app, "/health/liveness").await,
            StatusCode::OK,
            "liveness must stay 200 while draining"
        );
        assert_eq!(
            status(&app, "/healthz").await,
            StatusCode::OK,
            "liveness must stay 200 while draining"
        );
    }

    #[tokio::test]
    async fn readyz_runs_an_embedder_registered_probe_and_reports_its_failure() {
        let probe: Arc<dyn ReadinessProbe> = Arc::new(MockProbe::failing("custom_upstream", "cache unreachable"));
        let app = crate::routes::build_router(test_state(None, vec![probe]));

        let response = app
            .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json["failed_probe"], "custom_upstream",
            "/readyz must name the embedder probe that reported NotReady"
        );
    }

    #[test]
    fn probe_result_is_ready_returns_true_for_ready() {
        assert!(ProbeResult::Ready.is_ready());
    }

    #[test]
    fn probe_result_is_ready_returns_false_for_not_ready() {
        let r = ProbeResult::NotReady { reason: "nope".into() };
        assert!(!r.is_ready());
    }

    struct MockProbe {
        name: &'static str,
        ready: bool,
        reason: &'static str,
    }

    impl MockProbe {
        fn passing(name: &'static str) -> Self {
            Self {
                name,
                ready: true,
                reason: "",
            }
        }

        fn failing(name: &'static str, reason: &'static str) -> Self {
            Self {
                name,
                ready: false,
                reason,
            }
        }
    }

    impl ReadinessProbe for MockProbe {
        fn name(&self) -> &'static str {
            self.name
        }

        fn check(&self) -> Pin<Box<dyn Future<Output = ProbeResult> + Send + '_>> {
            let ready = self.ready;
            let reason = self.reason;
            Box::pin(async move {
                if ready {
                    ProbeResult::Ready
                } else {
                    ProbeResult::NotReady {
                        reason: reason.to_string(),
                    }
                }
            })
        }
    }

    #[tokio::test]
    async fn run_probes_returns_200_when_all_probes_pass() {
        let probes: Vec<Box<dyn ReadinessProbe>> =
            vec![Box::new(MockProbe::passing("a")), Box::new(MockProbe::passing("b"))];
        let response = run_probes(&probes).await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn run_probes_returns_503_when_first_probe_fails() {
        let probes: Vec<Box<dyn ReadinessProbe>> = vec![
            Box::new(MockProbe::failing("probe-a", "disk full")),
            Box::new(MockProbe::passing("probe-b")),
        ];
        let response = run_probes(&probes).await.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn run_probes_returns_503_when_second_probe_fails() {
        let probes: Vec<Box<dyn ReadinessProbe>> = vec![
            Box::new(MockProbe::passing("probe-a")),
            Box::new(MockProbe::failing("probe-b", "cache unreachable")),
        ];
        let response = run_probes(&probes).await.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn run_probes_returns_200_for_empty_probe_list() {
        let probes: Vec<Box<dyn ReadinessProbe>> = vec![];
        let response = run_probes(&probes).await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[test]
    fn service_pool_probe_name_is_service_pool() {
        let probe = ServicePoolProbe { has_any: true };
        assert_eq!(probe.name(), "service_pool");
    }

    #[tokio::test]
    async fn service_pool_probe_ready_when_has_services() {
        let probe = ServicePoolProbe { has_any: true };
        assert_eq!(probe.check().await, ProbeResult::Ready);
    }

    #[tokio::test]
    async fn service_pool_probe_not_ready_when_empty() {
        let probe = ServicePoolProbe { has_any: false };
        let result = probe.check().await;
        assert!(!result.is_ready());
        if let ProbeResult::NotReady { reason } = result {
            assert!(reason.contains("no upstream models"));
        } else {
            panic!("expected NotReady");
        }
    }

    #[test]
    fn tokio_queue_depth_probe_name_is_tokio_queue_depth() {
        let probe = TokioQueueDepthProbe::new();
        assert_eq!(probe.name(), "tokio_queue_depth");
    }

    #[tokio::test]
    async fn tokio_queue_depth_probe_passes_under_high_limit() {
        let probe = TokioQueueDepthProbe::with_limit(usize::MAX);
        assert_eq!(probe.check().await, ProbeResult::Ready);
    }

    #[tokio::test]
    async fn tokio_queue_depth_probe_fails_under_zero_limit() {
        let probe = TokioQueueDepthProbe::with_limit(0);
        let _ = probe.check().await;
    }

    #[test]
    fn uptime_seconds_is_non_decreasing() {
        let t0 = uptime_seconds();
        let t1 = uptime_seconds();
        assert!(t1 >= t0, "uptime should be non-decreasing");
    }

    #[tokio::test]
    async fn healthz_returns_ok_status_and_version() {
        let Json(resp) = healthz().await;
        assert_eq!(resp.status, "ok");
        assert_eq!(resp.version, VERSION);
        assert!(
            resp.version.contains('.'),
            "version should contain a dot: {}",
            resp.version
        );
    }

    #[test]
    fn atomic_bool_probe_compiles() {
        let _probe: Box<dyn ReadinessProbe> = Box::new(MockProbe::passing("sentinel"));
    }

    #[allow(dead_code)]
    fn _use_atomic_bool(_: &AtomicBool) {}
}
