//! Azure AD OAuth2 credential provider (client-credentials flow).
//!
//! Exchanges client credentials for a bearer token via the Microsoft Identity
//! Platform v2.0 token endpoint.  Tokens are cached and refreshed automatically
//! when they are within 5 minutes of expiry.
//!
//! # Environment variables
//!
//! | Variable | Description |
//! |----------|-------------|
//! | `AZURE_TENANT_ID` | Azure AD tenant ID |
//! | `AZURE_CLIENT_ID` | Application (client) ID |
//! | `AZURE_CLIENT_SECRET` | Client secret value |
//! | `AZURE_AD_TOKEN` | Static bearer token (skips OAuth flow) |
//! | `AZURE_AUTHORITY_HOST` | Authority host (defaults to `https://login.microsoftonline.com`) |
//! | `AZURE_AD_SCOPE` | OAuth scope (defaults to `https://cognitiveservices.azure.com/.default`) |

use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use secrecy::{ExposeSecret, SecretString};
use tokio::sync::RwLock;

use super::azure_identity::{DEFAULT_AUTHORITY_HOST, is_plaintext_loopback, send_auth_request, token_endpoint};
use super::{Credential, CredentialContext, CredentialProvider, StaticTokenProvider};
use crate::client::BoxFuture;
use crate::error::LiterLlmError;
use crate::http::request::{RequestHeaders, build_request};
use crate::http::transport::ReqwestTransport;

/// Default OAuth2 scope for Azure Cognitive Services (including Azure OpenAI).
const DEFAULT_SCOPE: &str = "https://cognitiveservices.azure.com/.default";

/// Minimum remaining lifetime before a cached token is considered expired.
const EXPIRY_BUFFER_SECS: u64 = 300;

/// Cached token and its acquisition timestamp + lifetime.
struct CachedToken {
    token: SecretString,
    acquired_at: Instant,
    expires_in_secs: u64,
}

impl CachedToken {
    /// Returns `true` if the token is still valid with the safety buffer.
    fn is_valid(&self) -> bool {
        let elapsed = self.acquired_at.elapsed().as_secs();
        elapsed + EXPIRY_BUFFER_SECS < self.expires_in_secs
    }
}

/// Azure AD OAuth2 credential provider using the client-credentials grant.
///
/// Obtains bearer tokens from `https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token`
/// and caches them until they are within 5 minutes of expiry.
pub struct AzureAdCredentialProvider {
    tenant_id: String,
    client_id: String,
    client_secret: SecretString,
    authority_host: String,
    scope: String,
    cached: RwLock<Option<CachedToken>>,
    http_client: Option<reqwest::Client>,
}

impl AzureAdCredentialProvider {
    /// Create a new provider with explicit credentials.
    ///
    /// Uses the default scope `https://cognitiveservices.azure.com/.default`.
    #[must_use]
    pub fn new(tenant_id: impl Into<String>, client_id: impl Into<String>, client_secret: SecretString) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            client_id: client_id.into(),
            client_secret,
            authority_host: DEFAULT_AUTHORITY_HOST.to_owned(),
            scope: DEFAULT_SCOPE.to_owned(),
            cached: RwLock::new(None),
            http_client: None,
        }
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
    /// [`crate::provider::configure_outbound_client_builder`]).
    #[must_use]
    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = Some(client);
        self.cached = RwLock::new(None);
        self
    }

    /// Create a provider from environment variables.
    ///
    /// If `AZURE_AD_TOKEN` is set, returns a [`StaticTokenProvider`] instead
    /// (no OAuth flow needed).
    ///
    /// # Errors
    ///
    /// Returns [`LiterLlmError::Authentication`] if required environment
    /// variables are missing.
    pub fn from_env() -> Result<Arc<dyn CredentialProvider>, LiterLlmError> {
        if let Ok(token) = std::env::var("AZURE_AD_TOKEN") {
            return Ok(Arc::new(StaticTokenProvider::new(SecretString::from(token))));
        }

        let tenant_id = env_var_required("AZURE_TENANT_ID")?;
        let client_id = env_var_required("AZURE_CLIENT_ID")?;
        let client_secret = SecretString::from(env_var_required("AZURE_CLIENT_SECRET")?);

        let mut provider = Self::new(tenant_id, client_id, client_secret);

        if let Some(authority_host) = crate::provider::non_blank_env("AZURE_AUTHORITY_HOST") {
            provider.authority_host = authority_host;
        }
        if let Ok(scope) = std::env::var("AZURE_AD_SCOPE") {
            provider.scope = scope;
        }

        Ok(Arc::new(provider))
    }

    /// Exchange client credentials for an access token.
    async fn fetch_token(
        &self,
        policy: Option<&Arc<crate::provider::OutboundPolicy>>,
    ) -> Result<CachedToken, LiterLlmError> {
        let url = token_endpoint(&self.authority_host, &self.tenant_id)?;
        crate::provider::validate_outbound_url_for(&url, policy.map(|policy| policy.as_ref())).await?;
        let http_client = match &self.http_client {
            Some(client) => client.clone(),
            // ~keep A plaintext loopback authority must not leave the host through a
            // ~keep proxy, which would read the client secret.
            None => crate::provider::credential_outbound_client(&[], None, None, is_plaintext_loopback(&url), policy)?,
        };

        let encoded = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs([
                ("grant_type", "client_credentials"),
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.expose_secret()),
                ("scope", self.scope.as_str()),
            ])
            .finish();
        let request = build_request(
            http::Method::POST,
            &url,
            RequestHeaders {
                auth: None,
                extra: &[],
                request_headers: &[],
                defaults: &[],
            },
            Some("application/x-www-form-urlencoded"),
            Bytes::from(encoded),
        )?;
        let (status, headers, body) =
            send_auth_request(&ReqwestTransport::new(http_client), request, "Azure AD").await?;

        if !status.is_success() {
            return Err(crate::http::request::auth_reply_error(
                "azure",
                status,
                &body,
                &headers,
                &[self.client_secret.expose_secret()],
                format!("Azure AD token request returned {status}: {body}"),
            ));
        }

        let parsed: TokenResponse = serde_json::from_str(&body).map_err(|e| {
            crate::http::request::auth_reply_error(
                "azure",
                status,
                &body,
                &headers,
                &[self.client_secret.expose_secret()],
                format!("Azure AD token response parse error: {e}"),
            )
        })?;

        Ok(CachedToken {
            token: SecretString::from(parsed.access_token),
            acquired_at: Instant::now(),
            expires_in_secs: parsed.expires_in,
        })
    }

    async fn resolve_with(
        &self,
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

        let fresh = self.fetch_token(policy).await?;
        let token = fresh.token.clone();
        *guard = Some(fresh);

        Ok(Credential::BearerToken(token))
    }
}

impl CredentialProvider for AzureAdCredentialProvider {
    fn resolve(&self) -> BoxFuture<'_, crate::error::Result<Credential>> {
        Box::pin(self.resolve_with(None))
    }

    fn resolve_for<'a>(&'a self, context: CredentialContext<'a>) -> BoxFuture<'a, crate::error::Result<Credential>> {
        Box::pin(async move { self.resolve_with(context.outbound_policy()).await })
    }
}

/// Minimal deserialization of the Azure AD token response.
#[derive(serde::Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
}

/// Read a required environment variable, returning an auth error if missing.
fn env_var_required(name: &str) -> Result<String, LiterLlmError> {
    std::env::var(name).map_err(|_| LiterLlmError::Authentication {
        message: format!("missing required environment variable: {name}"),
        status: 401,
        upstream: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_token_validity() {
        let cached = CachedToken {
            token: SecretString::from("test-token".to_owned()),
            acquired_at: Instant::now(),
            expires_in_secs: 3600,
        };
        assert!(cached.is_valid());
    }

    #[test]
    fn cached_token_expired() {
        let cached = CachedToken {
            token: SecretString::from("test-token".to_owned()),
            // ~keep Zero lifetime means immediately expired and avoids Windows Instant subtraction panics.
            acquired_at: Instant::now(),
            expires_in_secs: 0,
        };
        assert!(!cached.is_valid());
    }

    #[test]
    fn cached_token_within_buffer() {
        let cached = CachedToken {
            token: SecretString::from("test-token".to_owned()),
            acquired_at: Instant::now(),
            expires_in_secs: 200,
        };
        assert!(!cached.is_valid());
    }

    #[test]
    fn default_scope() {
        let provider = AzureAdCredentialProvider::new("tenant", "client", SecretString::from("secret".to_owned()));
        assert_eq!(provider.scope, DEFAULT_SCOPE);
    }

    #[test]
    fn with_scope_override() {
        let provider = AzureAdCredentialProvider::new("tenant", "client", SecretString::from("secret".to_owned()))
            .with_scope("https://custom.scope/.default");
        assert_eq!(provider.scope, "https://custom.scope/.default");
    }

    #[test]
    fn default_authority_host() {
        let provider = AzureAdCredentialProvider::new("tenant", "client", SecretString::from("secret".to_owned()));
        assert_eq!(provider.authority_host, DEFAULT_AUTHORITY_HOST);
        assert_eq!(
            token_endpoint(&provider.authority_host, &provider.tenant_id).expect("token endpoint"),
            "https://login.microsoftonline.com/tenant/oauth2/v2.0/token"
        );
    }

    #[test]
    fn with_authority_host_override() {
        let provider = AzureAdCredentialProvider::new("tenant", "client", SecretString::from("secret".to_owned()))
            .with_authority_host("https://login.microsoftonline.us/");
        assert_eq!(
            token_endpoint(&provider.authority_host, &provider.tenant_id).expect("token endpoint"),
            "https://login.microsoftonline.us/tenant/oauth2/v2.0/token"
        );
    }

    #[test]
    fn token_endpoint_rejects_authority_url_injection() {
        for authority in [
            "https://login.microsoftonline.com/tenant/extra",
            "https://user:password@login.microsoftonline.com",
            "https://login.microsoftonline.com?tenant=other",
            "ftp://login.microsoftonline.com",
        ] {
            assert!(
                token_endpoint(authority, "tenant").is_err(),
                "authority must reject URL syntax: {authority}"
            );
        }
        for tenant in ["tenant/other", "tenant?x", "tenant#fragment", ""] {
            assert!(
                token_endpoint(DEFAULT_AUTHORITY_HOST, tenant).is_err(),
                "tenant must reject URL syntax: {tenant}"
            );
        }
    }

    #[tokio::test]
    #[ignore]
    async fn live_azure_ad_token_exchange() {
        let Ok(provider) = AzureAdCredentialProvider::from_env() else {
            return;
        };
        let credential = provider.resolve().await.expect("token exchange failed");
        assert!(matches!(credential, Credential::BearerToken(_)));
    }
}
