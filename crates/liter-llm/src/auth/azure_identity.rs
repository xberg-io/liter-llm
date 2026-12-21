//! Azure credential providers that do not require a long-lived client secret.
//!
//! - [`AzureManagedIdentityCredentialProvider`] uses the platform identity:
//!   the App Service / Container Apps `IDENTITY_ENDPOINT` with
//!   `IDENTITY_HEADER` when the platform sets them, and the Instance Metadata
//!   Service (`169.254.169.254`) otherwise.
//! - [`AzureWorkloadIdentityCredentialProvider`] exchanges the federated token
//!   in `AZURE_FEDERATED_TOKEN_FILE` for an access token, the AKS workload
//!   identity flow.
//! - [`AzureCertificateCredentialProvider`] signs a client assertion with a
//!   certificate private key instead of sending a secret.
//!
//! Every provider caches its token and refreshes it five minutes before
//! expiry. Token requests use the process outbound policy; the managed identity
//! endpoints are the only private origins exempt from it, and only for the
//! provider's own client.
//!
//! # Environment variables
//!
//! Each `from_env()` reads only what its provider needs:
//!
//! | Provider | Variables |
//! |----------|-----------|
//! | managed identity | `IDENTITY_ENDPOINT`, `IDENTITY_HEADER` (required with the endpoint), `AZURE_CLIENT_ID`, `AZURE_AD_SCOPE` |
//! | workload identity | `AZURE_TENANT_ID`, `AZURE_CLIENT_ID`, `AZURE_FEDERATED_TOKEN_FILE`, `AZURE_AUTHORITY_HOST`, `AZURE_AD_SCOPE` |
//!
//! Managed identity does not use a Microsoft Entra authority: it calls the
//! platform identity endpoint, or IMDS when the platform sets none. The
//! certificate provider has no `from_env()`; construct it with [`AzureCertificateCredentialProvider::new`],
//! [`AzureCertificateCredentialProvider::from_pem`] or
//! [`AzureCertificateCredentialProvider::from_pem_files`] and select a
//! sovereign cloud with
//! [`AzureCertificateCredentialProvider::with_authority_host`].

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use secrecy::{ExposeSecret, SecretString};
use tokio::sync::RwLock;
use url::Url;

use super::{Credential, CredentialContext, CredentialProvider};
use crate::client::BoxFuture;
use crate::error::LiterLlmError;
use crate::http::request::{RequestHeaders, build_request};
use crate::http::transport::{HttpTransport, ReqwestTransport};
use crate::provider::outbound_policy::TrustedCredentialEndpoint;

use self::request::{EndpointGuards, exchange_is_direct, host_is_literal_ip, outbound_client, with_exchange_budget};
pub(super) use self::request::{is_plaintext_loopback, send_auth_request};
use self::response::managed_identity_token;
#[cfg(test)]
use self::response::parse_managed_identity_response;

/// Default OAuth2 scope for Azure Cognitive Services (including Azure OpenAI).
const DEFAULT_SCOPE: &str = "https://cognitiveservices.azure.com/.default";

/// Public Microsoft Entra authority used when `AZURE_AUTHORITY_HOST` is unset.
pub(super) const DEFAULT_AUTHORITY_HOST: &str = "https://login.microsoftonline.com";

/// Azure Instance Metadata Service base URL.
const IMDS_BASE_URL: &str = "http://169.254.169.254";

/// IMDS managed identity API version.
const IMDS_API_VERSION: &str = "2018-02-01";

/// App Service and Container Apps managed identity API version.
const IDENTITY_ENDPOINT_API_VERSION: &str = "2019-08-01";

/// Minimum remaining lifetime before a cached token is considered expired.
const EXPIRY_BUFFER_SECS: u64 = 300;

/// The metadata services are local and should answer quickly or fail.
const METADATA_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

/// The token exchange holds the provider's cache write lock, so a stalled
/// endpoint must not block every caller indefinitely.
const TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Cap on a token or metadata response body; a real response is a few KiB.
const TOKEN_RESPONSE_LIMIT: usize = 64 * 1024;

/// Client assertion type for a federated or certificate token.
const CLIENT_ASSERTION_TYPE: &str = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";

/// Lifetime of the certificate client assertion JWT.
const CERTIFICATE_ASSERTION_LIFETIME_SECS: u64 = 600;

/// Cached token and its absolute expiry.
///
/// Expiry is wall-clock, not `Instant`: a monotonic clock does not advance while
/// the host is suspended, so a suspended process would otherwise keep serving a
/// token past its expiry.
struct CachedToken {
    token: SecretString,
    expires_at: u64,
}

impl CachedToken {
    fn new(token: SecretString, expires_at: u64) -> Self {
        Self { token, expires_at }
    }

    /// Returns `true` if the token is still valid with the safety buffer.
    fn is_valid(&self) -> bool {
        unix_timestamp_secs().saturating_add(EXPIRY_BUFFER_SECS) < self.expires_at
    }

    /// Absolute expiry for a lifetime counted from now.
    fn expiry_after(expires_in_secs: u64) -> u64 {
        unix_timestamp_secs().saturating_add(expires_in_secs)
    }

    /// Build a token from a relative lifetime, rejecting one already expired.
    fn from_lifetime(token: SecretString, expires_in_secs: u64, source: &str) -> Result<Self, LiterLlmError> {
        let expires_at = Self::expiry_after(expires_in_secs);
        if expires_at <= unix_timestamp_secs() {
            return Err(auth_error(format!("{source} token response is already expired")));
        }
        Ok(Self::new(token, expires_at))
    }
}

/// Minimal deserialization of the Microsoft Entra token response.
#[derive(serde::Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
}

/// Managed identity credential provider for Azure.
///
/// Prefers the App Service / Container Apps identity endpoint when
/// `IDENTITY_ENDPOINT` and `IDENTITY_HEADER` are set, and falls back to the
/// Instance Metadata Service otherwise.
pub struct AzureManagedIdentityCredentialProvider {
    endpoint: ManagedIdentityEndpoint,
    client_id: Option<String>,
    scope: String,
    cached: RwLock<Option<CachedToken>>,
    http_client: Option<reqwest::Client>,
}

enum ManagedIdentityEndpoint {
    Imds {
        base_url: String,
        trusted: Option<TrustedCredentialEndpoint>,
    },
    Identity {
        url: Url,
        header: SecretString,
        trusted: Option<TrustedCredentialEndpoint>,
    },
}

impl ManagedIdentityEndpoint {
    fn trusted(&self) -> Vec<TrustedCredentialEndpoint> {
        match self {
            Self::Imds { trusted, .. } | Self::Identity { trusted, .. } => trusted.iter().cloned().collect(),
        }
    }
}

impl AzureManagedIdentityCredentialProvider {
    /// Create a provider that uses the Instance Metadata Service.
    #[must_use]
    pub fn new() -> Self {
        Self {
            endpoint: ManagedIdentityEndpoint::Imds {
                base_url: IMDS_BASE_URL.to_owned(),
                trusted: Some(TrustedCredentialEndpoint::azure_imds()),
            },
            client_id: None,
            scope: DEFAULT_SCOPE.to_owned(),
            cached: RwLock::new(None),
            http_client: None,
        }
    }

    /// Create a provider from the platform environment.
    ///
    /// Uses `IDENTITY_ENDPOINT` with `IDENTITY_HEADER` when both are set, and
    /// the Instance Metadata Service otherwise. `AZURE_CLIENT_ID` selects a
    /// user-assigned identity and `AZURE_AD_SCOPE` overrides the scope.
    ///
    /// # Errors
    ///
    /// Returns [`LiterLlmError::Authentication`] when `IDENTITY_ENDPOINT` is
    /// set without `IDENTITY_HEADER`, or when the endpoint is not a valid
    /// absolute http(s) URL.
    pub fn from_env() -> Result<Self, LiterLlmError> {
        let mut provider = match crate::provider::non_blank_env("IDENTITY_ENDPOINT") {
            Some(endpoint) => {
                let header = env_var_required("IDENTITY_HEADER")?;
                Self::from_identity_endpoint(&endpoint, SecretString::from(header))?
            }
            None => Self::new(),
        };
        if let Ok(client_id) = std::env::var("AZURE_CLIENT_ID") {
            provider.client_id = Some(client_id);
        }
        if let Ok(scope) = std::env::var("AZURE_AD_SCOPE") {
            provider.scope = scope;
        }
        Ok(provider)
    }

    fn from_identity_endpoint(endpoint: &str, header: SecretString) -> Result<Self, LiterLlmError> {
        let url =
            Url::parse(endpoint).map_err(|error| auth_error(format!("invalid IDENTITY_ENDPOINT value: {error}")))?;
        let trusted = TrustedCredentialEndpoint::azure_identity_endpoint(endpoint)
            .ok_or_else(|| auth_error("IDENTITY_ENDPOINT must be an absolute http(s) URL"))?;
        Ok(Self {
            endpoint: ManagedIdentityEndpoint::Identity {
                url,
                header,
                trusted: Some(trusted),
            },
            client_id: None,
            scope: DEFAULT_SCOPE.to_owned(),
            cached: RwLock::new(None),
            http_client: None,
        })
    }

    /// Select a user-assigned managed identity by client ID.
    #[must_use]
    pub fn with_client_id(mut self, client_id: impl Into<String>) -> Self {
        self.client_id = Some(client_id.into());
        self.cached = RwLock::new(None);
        self
    }

    /// Override the OAuth2 scope (default: `https://cognitiveservices.azure.com/.default`).
    #[must_use]
    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        self.scope = scope.into();
        self.cached = RwLock::new(None);
        self
    }

    /// Override the HTTP client used for token requests.
    ///
    /// This is a trusted transport override; the provider's default client is
    /// the supported transport. A supplied client keeps its own redirect policy,
    /// and a redirect can replay the credential body, so disable redirects on it
    /// (for example by building it with
    /// [`crate::provider::configure_outbound_client_builder`]) or use the
    /// default client. A supplied client does not inherit the trusted-host
    /// resolver, so it must be able to reach the managed identity origin under
    /// the active outbound policy.
    #[must_use]
    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = Some(client);
        self.cached = RwLock::new(None);
        self
    }

    /// Override the Instance Metadata Service base URL (tests and metadata proxies).
    ///
    /// A caller-controlled override does not inherit the well-known endpoint's
    /// outbound-policy exemption.
    #[must_use]
    pub fn with_imds_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = ManagedIdentityEndpoint::Imds {
            base_url: endpoint.into(),
            trusted: None,
        };
        self.cached = RwLock::new(None);
        self
    }

    #[cfg(test)]
    fn with_trusted_imds_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        let endpoint = endpoint.into();
        self.endpoint = ManagedIdentityEndpoint::Imds {
            trusted: TrustedCredentialEndpoint::azure_identity_endpoint(&endpoint),
            base_url: endpoint,
        };
        self.cached = RwLock::new(None);
        self
    }

    /// Retrieve a credential, refreshing it with the calling client's network rule.
    async fn resolve_with(
        &self,
        rule: Option<&crate::provider::NetworkRule>,
        _proxies_disabled: bool,
        policy: Option<&Arc<crate::provider::OutboundPolicy>>,
    ) -> Result<Credential, LiterLlmError> {
        {
            let guard = self.cached.read().await;
            if let Some(ref cached) = *guard
                && cached.is_valid()
            {
                return Ok(Credential::BearerToken(cached.token.clone()));
            }
        }

        let mut guard = self.cached.write().await;

        if let Some(ref cached) = *guard
            && cached.is_valid()
        {
            return Ok(Credential::BearerToken(cached.token.clone()));
        }

        let fresh = with_exchange_budget(self.fetch_token(rule, policy)).await?;
        let token = fresh.token.clone();
        *guard = Some(fresh);

        Ok(Credential::BearerToken(token))
    }

    async fn fetch_token(
        &self,
        rule: Option<&crate::provider::NetworkRule>,
        policy: Option<&Arc<crate::provider::OutboundPolicy>>,
    ) -> Result<CachedToken, LiterLlmError> {
        let trusted = self.endpoint.trusted();
        let resource = resource_from_scope(&self.scope);

        let (url, extra, source) = match &self.endpoint {
            ManagedIdentityEndpoint::Imds { base_url, .. } => {
                let mut url = Url::parse(&format!(
                    "{}/metadata/identity/oauth2/token",
                    base_url.trim_end_matches('/')
                ))
                .map_err(|error| auth_error(format!("invalid managed identity endpoint: {error}")))?;
                add_identity_query(&mut url, IMDS_API_VERSION, resource, self.client_id.as_deref());
                (url, vec![("Metadata", "true")], "Azure IMDS")
            }
            ManagedIdentityEndpoint::Identity { url, header, .. } => {
                let mut url = url.clone();
                add_identity_query(
                    &mut url,
                    IDENTITY_ENDPOINT_API_VERSION,
                    resource,
                    self.client_id.as_deref(),
                );
                (
                    url,
                    vec![("X-IDENTITY-HEADER", header.expose_secret())],
                    "Azure identity endpoint",
                )
            }
        };

        crate::provider::validate_outbound_url_with_trusted_for(
            url.as_str(),
            &trusted,
            policy.map(|policy| policy.as_ref()),
        )
        .await?;
        crate::provider::validate_literal_host_for(url.as_str(), rule)?;
        // ~keep The metadata services must answer on the host itself: a proxy would
        // ~keep receive the request and the token it returns.
        let client = outbound_client(
            &trusted,
            self.http_client.as_ref(),
            EndpointGuards { rule, policy },
            true,
            METADATA_REQUEST_TIMEOUT,
            host_is_literal_ip(url.as_str()),
        )?;
        let request = build_request(
            http::Method::GET,
            url.as_str(),
            RequestHeaders {
                auth: None,
                extra: &extra,
                request_headers: &[],
                defaults: &[],
            },
            None,
            Bytes::new(),
        )?;
        managed_identity_token(&ReqwestTransport::new(client), request, source).await
    }
}

impl Default for AzureManagedIdentityCredentialProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl CredentialProvider for AzureManagedIdentityCredentialProvider {
    fn resolve(&self) -> BoxFuture<'_, crate::error::Result<Credential>> {
        Box::pin(self.resolve_with(None, false, None))
    }

    fn resolve_for<'a>(&'a self, context: CredentialContext<'a>) -> BoxFuture<'a, crate::error::Result<Credential>> {
        Box::pin(async move {
            self.resolve_with(
                context.blocked_networks(),
                context.proxies_disabled(),
                context.outbound_policy(),
            )
            .await
        })
    }
}

/// Workload identity credential provider for Azure (AKS federated identity).
///
/// Reads the projected federated token from `AZURE_FEDERATED_TOKEN_FILE` and
/// exchanges it for an access token at the tenant token endpoint. The token
/// file is read again on every refresh, so the platform's rotation is picked
/// up without rebuilding the provider.
pub struct AzureWorkloadIdentityCredentialProvider {
    tenant_id: String,
    client_id: String,
    token_file: PathBuf,
    authority_host: String,
    scope: String,
    cached: RwLock<Option<CachedToken>>,
    http_client: Option<reqwest::Client>,
}

impl AzureWorkloadIdentityCredentialProvider {
    /// Create a provider with explicit parameters.
    #[must_use]
    pub fn new(tenant_id: impl Into<String>, client_id: impl Into<String>, token_file: impl Into<PathBuf>) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            client_id: client_id.into(),
            token_file: token_file.into(),
            authority_host: DEFAULT_AUTHORITY_HOST.to_owned(),
            scope: DEFAULT_SCOPE.to_owned(),
            cached: RwLock::new(None),
            http_client: None,
        }
    }

    /// Create a provider from the standard workload identity environment.
    ///
    /// # Errors
    ///
    /// Returns [`LiterLlmError::Authentication`] when `AZURE_TENANT_ID`,
    /// `AZURE_CLIENT_ID` or `AZURE_FEDERATED_TOKEN_FILE` is missing.
    pub fn from_env() -> Result<Self, LiterLlmError> {
        let tenant_id = env_var_required("AZURE_TENANT_ID")?;
        let client_id = env_var_required("AZURE_CLIENT_ID")?;
        let token_file = env_var_required("AZURE_FEDERATED_TOKEN_FILE")?;
        let mut provider = Self::new(tenant_id, client_id, token_file);
        if let Some(authority_host) = crate::provider::non_blank_env("AZURE_AUTHORITY_HOST") {
            provider.authority_host = authority_host;
        }
        if let Ok(scope) = std::env::var("AZURE_AD_SCOPE") {
            provider.scope = scope;
        }
        Ok(provider)
    }

    /// Override the authority host (for example `https://login.microsoftonline.us`).
    #[must_use]
    pub fn with_authority_host(mut self, authority_host: impl Into<String>) -> Self {
        self.authority_host = authority_host.into();
        self.cached = RwLock::new(None);
        self
    }

    /// Override the OAuth2 scope (default: `https://cognitiveservices.azure.com/.default`).
    #[must_use]
    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        self.scope = scope.into();
        self.cached = RwLock::new(None);
        self
    }

    /// Override the HTTP client used for token requests.
    ///
    /// This is a trusted transport override; the provider's default client is
    /// the supported transport. A supplied client keeps its own redirect policy,
    /// and a redirect can replay the credential body, so disable redirects on it
    /// (for example by building it with
    /// [`crate::provider::configure_outbound_client_builder`]). When the calling
    /// client has blocked networks, an override is refused for a hostname
    /// endpoint: only the client this crate builds checks resolved addresses.
    #[must_use]
    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = Some(client);
        self.cached = RwLock::new(None);
        self
    }

    /// Retrieve a credential, refreshing it with the calling client's network rule.
    async fn resolve_with(
        &self,
        rule: Option<&crate::provider::NetworkRule>,
        proxies_disabled: bool,
        policy: Option<&Arc<crate::provider::OutboundPolicy>>,
    ) -> Result<Credential, LiterLlmError> {
        {
            let guard = self.cached.read().await;
            if let Some(ref cached) = *guard
                && cached.is_valid()
            {
                return Ok(Credential::BearerToken(cached.token.clone()));
            }
        }

        let mut guard = self.cached.write().await;

        if let Some(ref cached) = *guard
            && cached.is_valid()
        {
            return Ok(Credential::BearerToken(cached.token.clone()));
        }

        let fresh = with_exchange_budget(self.fetch_token(rule, proxies_disabled, policy)).await?;
        let token = fresh.token.clone();
        *guard = Some(fresh);

        Ok(Credential::BearerToken(token))
    }

    async fn fetch_token(
        &self,
        rule: Option<&crate::provider::NetworkRule>,
        proxies_disabled: bool,
        policy: Option<&Arc<crate::provider::OutboundPolicy>>,
    ) -> Result<CachedToken, LiterLlmError> {
        let assertion = tokio::fs::read_to_string(&self.token_file).await.map_err(|error| {
            auth_error(format!(
                "failed to read federated token file {}: {error}",
                self.token_file.display()
            ))
        })?;
        let assertion = assertion.trim();
        let endpoint = token_endpoint(&self.authority_host, &self.tenant_id)?;
        crate::provider::validate_outbound_url_for(&endpoint, policy.map(|policy| policy.as_ref())).await?;
        crate::provider::validate_literal_host_for(&endpoint, rule)?;
        let client = outbound_client(
            &[],
            self.http_client.as_ref(),
            EndpointGuards { rule, policy },
            exchange_is_direct(&endpoint, proxies_disabled),
            TOKEN_REQUEST_TIMEOUT,
            host_is_literal_ip(&endpoint),
        )?;
        post_token_request(
            &ReqwestTransport::new(client),
            &endpoint,
            &[
                ("grant_type", "client_credentials"),
                ("client_id", self.client_id.as_str()),
                ("client_assertion_type", CLIENT_ASSERTION_TYPE),
                ("client_assertion", assertion),
                ("scope", self.scope.as_str()),
            ],
            "Azure workload identity",
        )
        .await
    }
}

impl CredentialProvider for AzureWorkloadIdentityCredentialProvider {
    fn resolve(&self) -> BoxFuture<'_, crate::error::Result<Credential>> {
        Box::pin(self.resolve_with(None, false, None))
    }

    fn resolve_for<'a>(&'a self, context: CredentialContext<'a>) -> BoxFuture<'a, crate::error::Result<Credential>> {
        Box::pin(async move {
            self.resolve_with(
                context.blocked_networks(),
                context.proxies_disabled(),
                context.outbound_policy(),
            )
            .await
        })
    }
}

/// Certificate credential provider for Azure.
///
/// Signs a short-lived client assertion JWT with the certificate private key
/// and exchanges it for an access token, so no client secret is stored in
/// configuration.
pub struct AzureCertificateCredentialProvider {
    tenant_id: String,
    client_id: String,
    certificate_der: Vec<u8>,
    private_key_pem: SecretString,
    authority_host: String,
    scope: String,
    cached: RwLock<Option<CachedToken>>,
    http_client: Option<reqwest::Client>,
}

impl AzureCertificateCredentialProvider {
    /// Create a provider from a DER-encoded certificate and a PKCS#8 PEM private key.
    #[must_use]
    pub fn new(
        tenant_id: impl Into<String>,
        client_id: impl Into<String>,
        certificate_der: Vec<u8>,
        private_key_pem: SecretString,
    ) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            client_id: client_id.into(),
            certificate_der,
            private_key_pem,
            authority_host: DEFAULT_AUTHORITY_HOST.to_owned(),
            scope: DEFAULT_SCOPE.to_owned(),
            cached: RwLock::new(None),
            http_client: None,
        }
    }

    /// Create a provider from PEM-encoded certificate and PKCS#8 private key strings.
    ///
    /// # Errors
    ///
    /// Returns [`LiterLlmError::Authentication`] when the certificate PEM does
    /// not contain a valid `CERTIFICATE` block.
    pub fn from_pem(
        tenant_id: impl Into<String>,
        client_id: impl Into<String>,
        certificate_pem: &str,
        private_key_pem: SecretString,
    ) -> Result<Self, LiterLlmError> {
        Ok(Self::new(
            tenant_id,
            client_id,
            certificate_der_from_pem(certificate_pem)?,
            private_key_pem,
        ))
    }

    /// Create a provider from a PEM certificate file and a PKCS#8 PEM private key file.
    ///
    /// # Errors
    ///
    /// Returns [`LiterLlmError::Authentication`] when a file cannot be read or
    /// the certificate PEM is invalid.
    pub fn from_pem_files(
        tenant_id: impl Into<String>,
        client_id: impl Into<String>,
        certificate_path: impl AsRef<Path>,
        private_key_path: impl AsRef<Path>,
    ) -> Result<Self, LiterLlmError> {
        let certificate_pem = read_secret_file(certificate_path.as_ref())?;
        let private_key_pem = read_secret_file(private_key_path.as_ref())?;
        Self::from_pem(
            tenant_id,
            client_id,
            &certificate_pem,
            SecretString::from(private_key_pem),
        )
    }

    /// Override the authority host (for example `https://login.microsoftonline.us`).
    #[must_use]
    pub fn with_authority_host(mut self, authority_host: impl Into<String>) -> Self {
        self.authority_host = authority_host.into();
        self.cached = RwLock::new(None);
        self
    }

    /// Override the OAuth2 scope (default: `https://cognitiveservices.azure.com/.default`).
    #[must_use]
    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        self.scope = scope.into();
        self.cached = RwLock::new(None);
        self
    }

    /// Override the HTTP client used for token requests.
    ///
    /// This is a trusted transport override; the provider's default client is
    /// the supported transport. A supplied client keeps its own redirect policy,
    /// and a redirect can replay the credential body, so disable redirects on it
    /// (for example by building it with
    /// [`crate::provider::configure_outbound_client_builder`]). When the calling
    /// client has blocked networks, an override is refused for a hostname
    /// endpoint: only the client this crate builds checks resolved addresses.
    #[must_use]
    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = Some(client);
        self.cached = RwLock::new(None);
        self
    }

    /// Retrieve a credential, refreshing it with the calling client's network rule.
    async fn resolve_with(
        &self,
        rule: Option<&crate::provider::NetworkRule>,
        proxies_disabled: bool,
        policy: Option<&Arc<crate::provider::OutboundPolicy>>,
    ) -> Result<Credential, LiterLlmError> {
        {
            let guard = self.cached.read().await;
            if let Some(ref cached) = *guard
                && cached.is_valid()
            {
                return Ok(Credential::BearerToken(cached.token.clone()));
            }
        }

        let mut guard = self.cached.write().await;

        if let Some(ref cached) = *guard
            && cached.is_valid()
        {
            return Ok(Credential::BearerToken(cached.token.clone()));
        }

        let fresh = with_exchange_budget(self.fetch_token(rule, proxies_disabled, policy)).await?;
        let token = fresh.token.clone();
        *guard = Some(fresh);

        Ok(Credential::BearerToken(token))
    }

    fn client_assertion(&self, endpoint: &str) -> Result<String, LiterLlmError> {
        use base64::Engine as _;
        use sha1::{Digest, Sha1};

        let header = serde_json::json!({
            "alg": "RS256",
            "typ": "JWT",
            "x5t": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha1::digest(&self.certificate_der)),
        });
        let now = unix_timestamp_secs();
        let claims = serde_json::json!({
            "aud": endpoint,
            "iss": &self.client_id,
            "sub": &self.client_id,
            "jti": format!("{now}-{}", SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.subsec_nanos())),
            "nbf": now,
            "exp": now + CERTIFICATE_ASSERTION_LIFETIME_SECS,
        });
        let signing_input = format!("{}.{}", encode_jwt_part(&header)?, encode_jwt_part(&claims)?);

        let key_pair = ring::signature::RsaKeyPair::from_pkcs8(&private_key_der(self.private_key_pem.expose_secret())?)
            .map_err(|error| auth_error(format!("invalid Azure certificate private key: {error}")))?;
        let mut signature = vec![0; key_pair.public().modulus_len()];
        key_pair
            .sign(
                &ring::signature::RSA_PKCS1_SHA256,
                &ring::rand::SystemRandom::new(),
                signing_input.as_bytes(),
                &mut signature,
            )
            .map_err(|error| auth_error(format!("Azure certificate assertion signing failed: {error}")))?;

        Ok(format!(
            "{signing_input}.{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(signature)
        ))
    }

    async fn fetch_token(
        &self,
        rule: Option<&crate::provider::NetworkRule>,
        proxies_disabled: bool,
        policy: Option<&Arc<crate::provider::OutboundPolicy>>,
    ) -> Result<CachedToken, LiterLlmError> {
        let endpoint = token_endpoint(&self.authority_host, &self.tenant_id)?;
        crate::provider::validate_outbound_url_for(&endpoint, policy.map(|policy| policy.as_ref())).await?;
        crate::provider::validate_literal_host_for(&endpoint, rule)?;
        let assertion = self.client_assertion(&endpoint)?;
        let client = outbound_client(
            &[],
            self.http_client.as_ref(),
            EndpointGuards { rule, policy },
            exchange_is_direct(&endpoint, proxies_disabled),
            TOKEN_REQUEST_TIMEOUT,
            host_is_literal_ip(&endpoint),
        )?;
        post_token_request(
            &ReqwestTransport::new(client),
            &endpoint,
            &[
                ("grant_type", "client_credentials"),
                ("client_id", self.client_id.as_str()),
                ("client_assertion_type", CLIENT_ASSERTION_TYPE),
                ("client_assertion", assertion.as_str()),
                ("scope", self.scope.as_str()),
            ],
            "Azure certificate",
        )
        .await
    }
}

impl CredentialProvider for AzureCertificateCredentialProvider {
    fn resolve(&self) -> BoxFuture<'_, crate::error::Result<Credential>> {
        Box::pin(self.resolve_with(None, false, None))
    }

    fn resolve_for<'a>(&'a self, context: CredentialContext<'a>) -> BoxFuture<'a, crate::error::Result<Credential>> {
        Box::pin(async move {
            self.resolve_with(
                context.blocked_networks(),
                context.proxies_disabled(),
                context.outbound_policy(),
            )
            .await
        })
    }
}

fn encode_jwt_part(value: &serde_json::Value) -> Result<String, LiterLlmError> {
    use base64::Engine as _;

    let bytes = serde_json::to_vec(value)
        .map_err(|error| auth_error(format!("Azure certificate assertion serialization failed: {error}")))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

fn private_key_der(pem: &str) -> Result<Vec<u8>, LiterLlmError> {
    let block = pem::parse(pem).map_err(|error| auth_error(format!("private key is not valid PEM: {error}")))?;
    if block.tag() != "PRIVATE KEY" {
        return Err(auth_error(format!(
            "private key PEM must be a PKCS#8 PRIVATE KEY block, got {}",
            block.tag()
        )));
    }
    Ok(block.contents().to_vec())
}

async fn post_token_request(
    transport: &dyn HttpTransport,
    endpoint: &str,
    form: &[(&str, &str)],
    source: &str,
) -> Result<CachedToken, LiterLlmError> {
    let encoded = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish();
    let request = build_request(
        http::Method::POST,
        endpoint,
        RequestHeaders {
            auth: None,
            extra: &[],
            request_headers: &[],
            defaults: &[],
        },
        Some("application/x-www-form-urlencoded"),
        Bytes::from(encoded),
    )?;
    let (status, _headers, body) = send_auth_request(transport, request, source).await?;
    if !status.is_success() {
        return Err(auth_error(format!("{source} token request returned {status}: {body}")));
    }
    let parsed: TokenResponse = serde_json::from_str(&body)
        .map_err(|error| auth_error(format!("{source} token response parse error: {error}")))?;
    CachedToken::from_lifetime(SecretString::from(parsed.access_token), parsed.expires_in, source)
}

/// Build the Microsoft Entra token endpoint for an authority host and tenant.
///
/// The exchange carries a client secret or assertion, so the authority must be
/// HTTPS. A plaintext authority is accepted only on the loopback interface,
/// where the credential never leaves the host.
pub(super) fn token_endpoint(authority_host: &str, tenant_id: &str) -> Result<String, LiterLlmError> {
    let mut authority =
        Url::parse(authority_host).map_err(|error| auth_error(format!("invalid Azure authority host: {error}")))?;
    let secure = match authority.scheme() {
        "https" => true,
        "http" => authority.host().is_some_and(|host| match host {
            url::Host::Ipv4(address) => address.is_loopback(),
            url::Host::Ipv6(address) => address.is_loopback(),
            url::Host::Domain(_) => false,
        }),
        _ => false,
    };
    let valid = secure
        && authority.host().is_some()
        && authority.username().is_empty()
        && authority.password().is_none()
        && authority.query().is_none()
        && authority.fragment().is_none()
        && matches!(authority.path(), "" | "/");
    if !valid {
        return Err(auth_error(format!("invalid Azure authority host: {authority_host}")));
    }
    if !valid_tenant_id(tenant_id) {
        return Err(auth_error(format!("invalid Azure tenant id: {tenant_id}")));
    }
    // ~keep The path is set on the parsed URL: `authority_host` is only validated
    // ~keep input and may carry whitespace the parser removed.
    authority.set_path(&format!("/{tenant_id}/oauth2/v2.0/token"));
    Ok(authority.to_string())
}

fn valid_tenant_id(tenant_id: &str) -> bool {
    !tenant_id.is_empty()
        && tenant_id.len() <= 255
        && tenant_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'.')
}

/// The managed identity `resource` parameter is the scope without its
/// `/.default` suffix.
fn resource_from_scope(scope: &str) -> &str {
    scope.strip_suffix("/.default").unwrap_or(scope)
}

/// Add the managed identity query parameters to `url`.
fn add_identity_query(url: &mut Url, api_version: &str, resource: &str, client_id: Option<&str>) {
    let mut query = url.query_pairs_mut();
    query.append_pair("api-version", api_version);
    query.append_pair("resource", resource);
    if let Some(client_id) = client_id {
        query.append_pair("client_id", client_id);
    }
}

fn certificate_der_from_pem(pem: &str) -> Result<Vec<u8>, LiterLlmError> {
    use base64::Engine as _;

    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let start = pem
        .find(BEGIN)
        .ok_or_else(|| auth_error("certificate PEM is missing a CERTIFICATE block"))?
        + BEGIN.len();
    let end = pem[start..]
        .find(END)
        .ok_or_else(|| auth_error("certificate PEM is missing the CERTIFICATE end marker"))?
        + start;
    let encoded: String = pem[start..end]
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|error| auth_error(format!("certificate PEM is not valid base64: {error}")))
}

fn read_secret_file(path: &Path) -> Result<String, LiterLlmError> {
    std::fs::read_to_string(path).map_err(|error| auth_error(format!("failed to read {}: {error}", path.display())))
}

fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn auth_error(message: impl Into<String>) -> LiterLlmError {
    LiterLlmError::Authentication {
        message: message.into(),
        status: 401,
        upstream: None,
    }
}

/// Read a required environment variable, returning an auth error if missing.
fn env_var_required(name: &str) -> Result<String, LiterLlmError> {
    std::env::var(name).map_err(|_| auth_error(format!("missing required environment variable: {name}")))
}

mod request;
mod response;

#[cfg(test)]
mod tests;
