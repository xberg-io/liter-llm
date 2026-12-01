#[cfg(any(feature = "bedrock-auth", feature = "bedrock-credentials"))]
mod aws_expiry;
#[cfg(feature = "azure-auth")]
pub mod azure_ad;
#[cfg(feature = "azure-auth")]
pub mod azure_identity;
#[cfg(feature = "bedrock-credentials")]
pub mod bedrock_credentials;
#[cfg(feature = "bedrock-auth")]
pub mod bedrock_sts;
#[cfg(feature = "copilot-auth")]
pub mod github_copilot;
#[cfg(feature = "native-http")]
pub mod vertex_adc;
#[cfg(feature = "vertex-auth")]
pub mod vertex_oauth;

use std::sync::Arc;

use secrecy::SecretString;

use crate::client::BoxFuture;
use crate::error::Result;

/// Dynamic credential provider for providers that use token-based auth
/// (Azure AD, Vertex OAuth2) or refreshable credentials (AWS STS).
///
/// Implementations handle caching, refresh, and expiry internally.
/// The client calls [`resolve_for`](CredentialProvider::resolve_for) before each
/// request when a credential provider is configured.
#[cfg_attr(alef, alef(skip))]
pub trait CredentialProvider: Send + Sync {
    /// Retrieve a valid credential.
    ///
    /// Implementations should cache credentials and only refresh when
    /// expired or about to expire.
    fn resolve(&self) -> BoxFuture<'_, Result<Credential>>;

    /// Retrieve a credential for one request from `context`.
    ///
    /// The default ignores the context and calls [`resolve`](Self::resolve).
    /// A provider that fetches its credential over the network overrides this
    /// to apply the calling client's blocked networks to that fetch, so a
    /// credential request cannot reach an address the client refuses.
    fn resolve_for<'a>(&'a self, _context: CredentialContext<'a>) -> BoxFuture<'a, Result<Credential>> {
        self.resolve()
    }
}

/// The calling client's context for one credential resolution.
///
/// The fields are crate-private: a credential provider receives the context and
/// applies what it can, while external implementations may ignore it.
#[cfg_attr(alef, alef(skip))]
pub struct CredentialContext<'a> {
    /// The networks the calling client refuses to connect to.
    #[cfg_attr(
        not(feature = "azure-auth"),
        allow(dead_code, reason = "the credential providers that read it are feature-gated")
    )]
    #[cfg(any(feature = "native-http", feature = "wasm-http"))]
    pub(crate) blocked_networks: Option<&'a Arc<crate::provider::NetworkRule>>,
    /// The calling client's outbound policy, when it sets its own.
    #[cfg_attr(
        not(feature = "native-http"),
        allow(dead_code, reason = "the credential providers that read it need native HTTP")
    )]
    #[cfg(any(feature = "native-http", feature = "wasm-http"))]
    pub(crate) outbound_policy: Option<&'a Arc<crate::provider::OutboundPolicy>>,
    /// The calling client does not route its own requests through a proxy.
    #[cfg_attr(
        not(feature = "azure-auth"),
        allow(dead_code, reason = "the credential providers that read it are feature-gated")
    )]
    pub(crate) proxies_disabled: bool,
    /// Keeps the lifetime when no HTTP transport is compiled in.
    #[cfg(not(any(feature = "native-http", feature = "wasm-http")))]
    pub(crate) lifetime: std::marker::PhantomData<&'a ()>,
}

impl CredentialContext<'_> {
    /// The calling client does not route its own requests through a proxy.
    ///
    /// A provider that builds its own transport applies the same setting, so
    /// model traffic and credential traffic take the same route.
    #[cfg_attr(
        not(feature = "azure-auth"),
        allow(dead_code, reason = "the credential providers that read it are feature-gated")
    )]
    #[must_use]
    pub(crate) fn proxies_disabled(&self) -> bool {
        self.proxies_disabled
    }
}

#[cfg(any(feature = "native-http", feature = "wasm-http"))]
impl CredentialContext<'_> {
    /// The networks the calling client refuses to connect to, when it has a rule.
    #[cfg_attr(
        not(feature = "azure-auth"),
        allow(dead_code, reason = "the credential providers that read it are feature-gated")
    )]
    #[must_use]
    pub(crate) fn blocked_networks(&self) -> Option<&crate::provider::NetworkRule> {
        self.blocked_networks.map(|rule| rule.as_ref())
    }

    /// The calling client's outbound policy, when it sets its own.
    #[cfg_attr(
        not(feature = "native-http"),
        allow(dead_code, reason = "the credential providers that read it need native HTTP")
    )]
    #[must_use]
    pub(crate) fn outbound_policy(&self) -> Option<&Arc<crate::provider::OutboundPolicy>> {
        self.outbound_policy
    }
}

/// Blanket implementation so `Arc<dyn CredentialProvider>` is itself a
/// `CredentialProvider`, making it convenient to share providers across
/// clients.
impl CredentialProvider for Arc<dyn CredentialProvider> {
    fn resolve(&self) -> BoxFuture<'_, Result<Credential>> {
        (**self).resolve()
    }

    fn resolve_for<'a>(&'a self, context: CredentialContext<'a>) -> BoxFuture<'a, Result<Credential>> {
        (**self).resolve_for(context)
    }
}

/// A resolved credential ready for use in request authentication.
#[derive(Debug, Clone)]
#[cfg_attr(alef, alef(skip))]
pub enum Credential {
    /// Bearer token (Azure AD, Vertex OAuth2, generic OIDC).
    BearerToken(SecretString),
    /// AWS credentials for SigV4 signing.
    AwsCredentials {
        /// Access key ID half of the SigV4 credential pair.
        access_key_id: SecretString,
        /// Secret access key half of the SigV4 credential pair.
        secret_access_key: SecretString,
        /// Optional session token for STS-issued temporary credentials.
        session_token: Option<SecretString>,
    },
}

/// A static credential provider that always returns the same bearer token.
/// Useful for testing or when tokens are managed externally.
#[cfg_attr(alef, alef(skip))]
pub struct StaticTokenProvider {
    token: SecretString,
}

impl StaticTokenProvider {
    /// Build a [`StaticTokenProvider`] that always resolves to `token`.
    #[must_use]
    pub fn new(token: SecretString) -> Self {
        Self { token }
    }
}

impl CredentialProvider for StaticTokenProvider {
    fn resolve(&self) -> BoxFuture<'_, Result<Credential>> {
        let token = self.token.clone();
        Box::pin(async move { Ok(Credential::BearerToken(token)) })
    }
}
