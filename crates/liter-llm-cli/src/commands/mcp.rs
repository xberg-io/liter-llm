use std::path::PathBuf;
use std::sync::Arc;

use clap::Args;
use liter_llm_proxy::auth::{KeyContext, KeyStore};
use liter_llm_proxy::config::ProxyConfig;
use liter_llm_proxy::file_store::FileStore;
use liter_llm_proxy::mcp::{LiterLlmMcp, McpTransportKind};
use liter_llm_proxy::service_pool::ServicePool;

#[derive(Args)]
pub struct McpArgs {
    /// Path to config file.
    #[arg(long, short)]
    pub config: Option<PathBuf>,
    /// Transport mode: stdio or http.
    #[arg(long, default_value = "stdio")]
    pub transport: String,
    /// Host for HTTP transport.
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,
    /// Port for HTTP transport.
    #[arg(long, default_value_t = 3001)]
    pub port: u16,
}

pub async fn run(args: McpArgs) -> Result<(), String> {
    // ~keep Hold the guard for the whole server so the OTLP providers flush on exit.
    let _telemetry_guard = crate::telemetry::init("info");

    let config = if let Some(path) = &args.config {
        ProxyConfig::from_toml_file(path)?
    } else {
        ProxyConfig::discover()?.unwrap_or_default()
    };

    let service_pool = Arc::new(ServicePool::from_config(&config, None)?);
    let key_store = Arc::new(KeyStore::from_config(config.general.master_key.clone(), &config.keys));
    let file_store = Arc::new(FileStore::from_config(
        config.files.as_ref().unwrap_or(&Default::default()),
    )?);

    match args.transport.as_str() {
        "stdio" => run_stdio(&config, service_pool, key_store, file_store).await,
        "http" => run_http(&args, &config, service_pool, key_store, file_store).await,
        other => Err(format!("unknown transport '{other}', use 'stdio' or 'http'")),
    }
}

async fn run_stdio(
    config: &ProxyConfig,
    service_pool: Arc<ServicePool>,
    key_store: Arc<KeyStore>,
    file_store: Arc<FileStore>,
) -> Result<(), String> {
    use rmcp::ServiceExt;

    let default_ctx = stdio_key_context(config, &key_store)?;

    let mcp = LiterLlmMcp::new(service_pool, file_store, default_ctx, McpTransportKind::Stdio);

    tracing::info!("starting MCP server with stdio transport");
    let service = mcp
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|e| format!("MCP stdio serve failed: {e}"))?;
    service.waiting().await.map_err(|e| format!("MCP server error: {e}"))?;

    Ok(())
}

fn stdio_key_context(config: &ProxyConfig, key_store: &KeyStore) -> Result<KeyContext, String> {
    match (&config.mcp.stdio_key_id, config.mcp.stdio_trust_local) {
        (Some(key_id), _) => {
            let key_cfg = key_store.get(key_id).ok_or_else(|| {
                format!(
                    "mcp.stdio_key_id '{key_id}' not found in the virtual key store; \
                     add it under [[keys]] in your config"
                )
            })?;
            Ok(KeyContext::from_config(&key_cfg))
        }
        (None, true) => Ok(KeyContext::master()),
        (None, false) => Err("stdio MCP transport requires authentication configuration; set either \
                 `mcp.stdio_key_id` (to bind a specific virtual key) or \
                 `mcp.stdio_trust_local = true` (for fully trusted local environments) \
                 in your liter-llm-proxy.toml"
            .into()),
    }
}

async fn run_http(
    args: &McpArgs,
    config: &ProxyConfig,
    service_pool: Arc<ServicePool>,
    key_store: Arc<KeyStore>,
    file_store: Arc<FileStore>,
) -> Result<(), String> {
    use arc_swap::ArcSwap;
    use liter_llm_proxy::auth::validate_api_key;
    use liter_llm_proxy::secrets::{EnvVarSecretManager, SecretManagerRegistry};
    use liter_llm_proxy::state::AppState;
    use rmcp::transport::streamable_http_server::StreamableHttpService;
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;

    let addr: std::net::SocketAddr = format!("{}:{}", args.host, args.port)
        .parse()
        .map_err(|e| format!("invalid MCP listen address: {e}"))?;

    let app_state = AppState {
        key_store: key_store.clone(),
        key_resolver: key_store.clone(),
        guardrails: service_pool.guardrails(),
        service_pool: service_pool.clone(),
        file_store: file_store.clone(),
        config: Arc::new(ArcSwap::new(Arc::new(config.clone()))),
        secret_registry: Arc::new(
            SecretManagerRegistry::builder()
                .register("env", Arc::new(EnvVarSecretManager::new()))
                .default_backend(Arc::new(EnvVarSecretManager::new()))
                .build(),
        ),
        shutdown: None,
        readiness_probes: Default::default(),
        usage_sink: None,
    };

    let http_service = StreamableHttpService::new(
        move || {
            let sp = service_pool.clone();
            let fs = file_store.clone();
            Ok(LiterLlmMcp::new(sp, fs, KeyContext::master(), McpTransportKind::Http))
        },
        LocalSessionManager::default().into(),
        Default::default(),
    );

    let router = axum::Router::new()
        .nest_service("/mcp", http_service)
        .layer(axum::middleware::from_fn_with_state(
            app_state.clone(),
            validate_api_key,
        ))
        .with_state(app_state);

    tracing::info!("starting MCP server with HTTP transport on {addr}");
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("failed to bind MCP HTTP {addr}: {e}"))?;
    axum::serve(listener, router)
        .await
        .map_err(|e| format!("MCP HTTP server error: {e}"))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::stdio_key_context;
    use liter_llm_proxy::auth::KeyStore;
    use liter_llm_proxy::config::ProxyConfig;

    #[test]
    fn should_resolve_default_local_stdio_as_master() {
        let config = ProxyConfig::default();
        let key_store = KeyStore::from_config(None, &[]);
        assert!(stdio_key_context(&config, &key_store).unwrap().is_master);
    }

    #[test]
    fn should_require_a_key_when_local_trust_is_disabled() {
        let config = ProxyConfig::from_toml_str("[mcp]\nstdio_trust_local = false\n").unwrap();
        let key_store = KeyStore::from_config(None, &[]);
        assert!(
            stdio_key_context(&config, &key_store)
                .unwrap_err()
                .contains("requires authentication")
        );
    }

    #[test]
    fn should_restrict_explicit_virtual_key_even_when_local_trust_is_enabled() {
        let config = ProxyConfig::from_toml_str(
            "[mcp]\nstdio_key_id = 'restricted'\n[[keys]]\nkey = 'restricted'\nmodels = ['allowed']\n",
        )
        .unwrap();
        let key_store = KeyStore::from_config(None, &config.keys);
        let context = stdio_key_context(&config, &key_store).unwrap();
        assert!(!context.is_master);
        assert_eq!(context.allowed_models, Some(vec!["allowed".to_owned()]));
    }

    #[test]
    fn should_fail_when_explicit_stdio_key_is_unknown() {
        let config = ProxyConfig::from_toml_str("[mcp]\nstdio_key_id = 'missing'\n").unwrap();
        let key_store = KeyStore::from_config(None, &[]);
        assert!(
            stdio_key_context(&config, &key_store)
                .unwrap_err()
                .contains("not found")
        );
    }
}
