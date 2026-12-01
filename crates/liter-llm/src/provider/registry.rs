//! Runtime registration of the custom providers one client routes to.
//!
//! [`ProviderRegistry`] is the per-client half of [`super::custom`]: a client built with
//! [`ClientConfigBuilder::provider_registry`](crate::ClientConfigBuilder::provider_registry)
//! consults it before the process-wide registry that `register_custom_provider` writes.

use std::sync::{Arc, RwLock};

use super::adapter::AdapterProvider;
use super::custom::{CustomProviderConfig, registry, validate_config};
use super::{Provider, ProviderAdapter};
use crate::error::{LiterLlmError, Result};

/// A provider a [`ProviderRegistry`] holds.
///
/// A config-defined provider routes by the model prefixes its [`CustomProviderConfig`] names; an
/// adapter-defined provider routes by its own `name/` prefix. Both kinds answer the same lookup,
/// so one registry can hold either.
#[derive(Clone)]
#[cfg_attr(alef, alef(skip))]
#[non_exhaustive]
pub enum RegisteredProvider {
    /// A provider declared as configuration.
    Config(CustomProviderConfig),
    /// A provider implemented through [`ProviderAdapter`].
    Adapter(Arc<dyn ProviderAdapter>),
}

impl RegisteredProvider {
    /// The provider's name: the `name/` model prefix, and the key of [`ProviderRegistry::get`].
    pub fn name(&self) -> &str {
        match self {
            Self::Config(config) => &config.name,
            Self::Adapter(adapter) => adapter.name(),
        }
    }

    /// The endpoint this provider sends a request to.
    pub fn base_url(&self) -> &str {
        match self {
            Self::Config(config) => &config.base_url,
            Self::Adapter(adapter) => adapter.base_url(),
        }
    }

    /// Whether this provider routes `model`.
    fn claims_model(&self, model: &str) -> bool {
        match self {
            Self::Config(config) => config.claims_model(model),
            Self::Adapter(adapter) => {
                let name = adapter.name();
                model
                    .strip_prefix(name)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            }
        }
    }

    /// This provider as the internal provider the client serves requests through.
    fn boxed(&self) -> Box<dyn Provider> {
        match self {
            Self::Config(config) => config.as_provider(),
            Self::Adapter(adapter) => Box::new(AdapterProvider::new(Arc::clone(adapter))),
        }
    }
}

impl std::fmt::Debug for RegisteredProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self {
            Self::Config(_) => "config",
            Self::Adapter(_) => "adapter",
        };
        f.debug_struct("RegisteredProvider")
            .field("name", &self.name())
            .field("kind", &kind)
            .finish()
    }
}

/// The custom providers one client routes to, in place of the process-wide registry.
///
/// A client built with [`ClientConfigBuilder::provider_registry`](crate::ClientConfigBuilder::provider_registry)
/// consults this registry first, then the process-wide registry that
/// [`register_custom_provider`](crate::register_custom_provider) writes, then the built-in
/// providers. Two clients with registries of their own therefore route the same model prefix to
/// different endpoints, and a registration in one registry changes no other client's routing.
///
/// Entries are matched in registration order and the first one that claims a model serves it. A
/// [`CustomProviderConfig`] claims the model prefixes it names; a [`ProviderAdapter`] claims its
/// own `name/` prefix.
///
/// # Example
///
/// ```
/// use std::sync::Arc;
///
/// use liter_llm::provider::ProviderRegistry;
/// use liter_llm::{ClientConfigBuilder, CustomProviderConfig, DefaultClient};
///
/// let registry = ProviderRegistry::new();
/// registry.register(
///     CustomProviderConfig::new("acme", "https://api.acme.example/v1").with_model_prefix("acme-"),
/// )?;
///
/// let client = DefaultClient::new(
///     ClientConfigBuilder::new("acme-key")
///         .provider_registry(Arc::new(registry))
///         .build(),
///     None,
/// )?;
/// # Ok::<(), liter_llm::LiterLlmError>(())
/// ```
#[cfg_attr(alef, alef(skip))]
pub struct ProviderRegistry {
    providers: RwLock<Vec<RegisteredProvider>>,
}

impl ProviderRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self {
            providers: RwLock::new(Vec::new()),
        }
    }

    /// A registry that holds a copy of the process-wide registry's providers as they are now.
    ///
    /// A later [`register_custom_provider`](crate::register_custom_provider) does not add to this
    /// registry, and this registry's registrations do not reach it. A client with this registry
    /// still falls back to the process-wide one for a prefix neither claims.
    pub fn from_global() -> Self {
        let providers = registry().iter().cloned().map(RegisteredProvider::Config).collect();
        Self {
            providers: RwLock::new(providers),
        }
    }

    /// Register a config-defined provider, replacing an entry with the same name.
    ///
    /// The provider is validated as [`register_custom_provider`](crate::register_custom_provider)
    /// validates one: a non-empty name and base URL, at least one non-empty model prefix, a valid
    /// API-key header name, and an outbound URL.
    ///
    /// # Errors
    ///
    /// Returns an error if the config is invalid or the registry cannot be updated.
    pub fn register(&self, config: CustomProviderConfig) -> Result<()> {
        validate_config(&config)?;
        // ~keep Sync outbound validation catches literal private IPs; GuardedResolver handles DNS SSRF.
        crate::provider::validate_outbound_url_sync(&config.base_url)?;
        self.put(RegisteredProvider::Config(config))
    }

    /// Register an adapter-defined provider, replacing an entry with the same name.
    ///
    /// # Errors
    ///
    /// Returns an error if the adapter's name is empty or whitespace-only, or the registry cannot
    /// be updated.
    pub fn register_adapter(&self, adapter: Arc<dyn ProviderAdapter>) -> Result<()> {
        if adapter.name().trim().is_empty() {
            return Err(LiterLlmError::BadRequest {
                message: "custom provider adapter name must not be empty or whitespace-only".into(),
                status: 400,
                upstream: None,
            });
        }
        self.put(RegisteredProvider::Adapter(adapter))
    }

    /// Remove the provider named `name`.
    ///
    /// Returns `true` if a provider with that name was found and removed.
    ///
    /// # Errors
    ///
    /// Returns an error if the registry cannot be updated.
    pub fn unregister(&self, name: &str) -> Result<bool> {
        let mut providers = self.providers.write().map_err(lock_error)?;
        let before = providers.len();
        providers.retain(|p| p.name() != name);
        Ok(providers.len() < before)
    }

    /// The provider registered under `name`, if any.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<RegisteredProvider> {
        read_registry(&self.providers)
            .iter()
            .find(|p| p.name() == name)
            .cloned()
    }

    /// Insert `provider`, replacing the entry with its name.
    fn put(&self, provider: RegisteredProvider) -> Result<()> {
        let name = provider.name().to_owned();
        let mut providers = self.providers.write().map_err(lock_error)?;
        match providers.iter_mut().find(|p| p.name() == name) {
            Some(existing) => *existing = provider,
            None => providers.push(provider),
        }
        Ok(())
    }

    /// The entry that claims `model`, if any.
    pub(crate) fn detect(&self, model: &str) -> Option<Box<dyn Provider>> {
        read_registry(&self.providers)
            .iter()
            .find(|p| p.claims_model(model))
            .map(RegisteredProvider::boxed)
    }
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for ProviderRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let providers = read_registry(&self.providers);
        let names: Vec<&str> = providers.iter().map(RegisteredProvider::name).collect();
        f.debug_struct("ProviderRegistry").field("providers", &names).finish()
    }
}

/// The error for a registry that cannot be written.
fn lock_error(error: impl std::fmt::Display) -> LiterLlmError {
    LiterLlmError::ServerError {
        message: format!("custom provider registry lock poisoned: {error}"),
        status: 500,
        upstream: None,
    }
}

/// The entries of `providers`, for reading.
///
/// A poisoned lock does not disable routing: the guard is recovered, as it is for the process-wide
/// registry.
fn read_registry<T>(providers: &RwLock<Vec<T>>) -> std::sync::RwLockReadGuard<'_, Vec<T>> {
    providers.read().unwrap_or_else(|poisoned| {
        tracing::warn!("custom provider registry lock poisoned; recovering");
        poisoned.into_inner()
    })
}
