//! Request plumbing shared by the Azure credential providers.
//!
//! Every credential request is built with the crate's request builder and sent
//! through the HTTP transport abstraction, with the caller's blocked networks
//! applied and the exchange bounded as a whole.

use std::time::Duration;

use bytes::Bytes;
use url::Url;

use super::{CachedToken, TOKEN_REQUEST_TIMEOUT, TOKEN_RESPONSE_LIMIT, auth_error};
use crate::error::LiterLlmError;
use crate::http::request::read_response_body;
use crate::http::transport::HttpTransport;
use crate::provider::outbound_policy::TrustedCredentialEndpoint;

/// Send one credential request through the client transport and read its body.
///
/// The request is built with [`build_request`], the same builder every model
/// call uses, so URL normalization and header rules match the rest of the crate.
pub(crate) async fn send_auth_request(
    transport: &dyn HttpTransport,
    request: http::Request<Bytes>,
    source: &str,
) -> Result<(http::StatusCode, http::HeaderMap, String), LiterLlmError> {
    let response = transport
        .execute(request)
        .await
        .map_err(|error| match error.outbound_forbidden() {
            Some(policy) => policy,
            None => auth_error(format!("{source} token request failed: {error}")),
        })?;
    let status = response.status();
    let headers = response.headers().clone();
    let body = read_response_body(response, Some(TOKEN_RESPONSE_LIMIT))
        .await
        .map_err(|error| auth_error(format!("{source} token response unreadable: {error}")))?;
    Ok((status, headers, String::from_utf8_lossy(&body).into_owned()))
}

/// The client guards that apply to a credential exchange.
pub(super) struct EndpointGuards<'a> {
    /// The calling client's blocked networks.
    pub rule: Option<&'a crate::provider::NetworkRule>,
    /// The calling client's own outbound policy, when it sets one.
    pub policy: Option<&'a std::sync::Arc<crate::provider::OutboundPolicy>>,
}

pub(super) fn outbound_client(
    trusted: &[TrustedCredentialEndpoint],
    override_client: Option<&reqwest::Client>,
    guards: EndpointGuards<'_>,
    direct: bool,
    timeout: Duration,
    endpoint_is_literal: bool,
) -> Result<reqwest::Client, LiterLlmError> {
    let EndpointGuards { rule, policy } = guards;
    match override_client {
        Some(client) => {
            // ~keep A built client carries the resolver that checks a caller's blocked
            // ~keep networks; a hostname endpoint checked only as a literal could resolve
            // ~keep to a blocked address, so refuse the pair instead of sending a credential.
            if rule.is_some() && !endpoint_is_literal {
                return Err(LiterLlmError::BadRequest {
                    message: "blocked_networks cannot be enforced through a caller-supplied HTTP client: \
                              only the client this crate builds checks resolved addresses"
                        .into(),
                    status: 400,
                    upstream: None,
                });
            }
            // ~keep A caller-supplied transport keeps its own deadline and proxies.
            Ok(client.clone())
        }
        None => crate::provider::credential_outbound_client(trusted, rule, Some(timeout), direct, policy),
    }
}

/// True when `endpoint`'s host is an IP literal, so a blocked-network rule can be
/// checked without a resolver.
pub(super) fn host_is_literal_ip(endpoint: &str) -> bool {
    Url::parse(endpoint).is_ok_and(|url| matches!(url.host(), Some(url::Host::Ipv4(_) | url::Host::Ipv6(_))))
}

/// Run one token exchange under its total deadline.
///
/// The deadline covers the outbound URL preflight, including DNS under
/// `DenyPrivate`, as well as the request, so a slow resolver cannot hold the
/// cache write lock past the exchange budget.
pub(super) async fn with_exchange_budget<F>(exchange: F) -> Result<CachedToken, LiterLlmError>
where
    F: std::future::Future<Output = Result<CachedToken, LiterLlmError>>,
{
    match tokio::time::timeout(TOKEN_REQUEST_TIMEOUT, exchange).await {
        Ok(result) => result,
        Err(_) => Err(LiterLlmError::Timeout),
    }
}

/// Whether the credential exchange must connect directly.
///
/// The calling client's proxy opt-out applies to its credential traffic too; a
/// plaintext loopback authority is always direct so the credential cannot leave
/// the host.
pub(super) fn exchange_is_direct(endpoint: &str, proxies_disabled: bool) -> bool {
    proxies_disabled || is_plaintext_loopback(endpoint)
}

/// True when `endpoint` is a plaintext loopback URL, where the credential must
/// not leave the host through a proxy.
pub(crate) fn is_plaintext_loopback(endpoint: &str) -> bool {
    let Ok(url) = Url::parse(endpoint) else {
        return false;
    };
    if url.scheme() != "http" {
        return false;
    }
    match url.host() {
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        Some(url::Host::Domain(_)) | None => false,
    }
}
