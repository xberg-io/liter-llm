//! Outbound HTTP request policy guard.
//!
//! Allows callers (the proxy server in particular) to constrain which upstream
//! URLs can be reached.  The library default is [`OutboundPolicy::Off`] —
//! preserves backward-compatibility for FFI consumers and embedded applications
//! where the application owner registers their own providers and is trusted.
//! The proxy switches the policy to [`OutboundPolicy::DenyPrivate`] at startup
//! so multi-tenant deployments cannot SSRF into cloud metadata services or
//! private networks. Native HTTP clients enforce the policy before each
//! request, on redirects, and again after connection-time DNS resolution.

#[cfg(all(any(feature = "native-http", feature = "wasm-http"), not(target_arch = "wasm32")))]
use std::error::Error as _;
use std::net::IpAddr;
use std::sync::{OnceLock, RwLock};

#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
use std::sync::Arc;

use url::Url;

use crate::error::LiterLlmError;
use crate::provider::embedded_ip::{embedded_ipv4, is_isatap};

/// Link-local endpoints of the well-known cloud instance credential services.
///
/// `169.254.169.254` is the EC2, ECS task and GCE metadata address,
/// `169.254.170.2` the ECS container credentials endpoint and
/// `169.254.170.23` the EKS pod identity endpoint.  Credential providers must
/// reach these while [`OutboundPolicy::DenyPrivate`] is active; no other
/// private address is exempt.
const WELL_KNOWN_METADATA_V4: [std::net::Ipv4Addr; 3] = [
    std::net::Ipv4Addr::new(169, 254, 169, 254),
    std::net::Ipv4Addr::new(169, 254, 170, 2),
    std::net::Ipv4Addr::new(169, 254, 170, 23),
];

/// Returns `true` for the exact link-local addresses of the well-known cloud
/// instance credential services.
///
/// The exemption is scoped to these literals: a hostname that resolves to a
/// metadata address is still refused, so DNS rebinding cannot reach them.
#[cfg_attr(alef, alef(skip))]
pub fn is_well_known_metadata(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(v4) if WELL_KNOWN_METADATA_V4.contains(&v4))
}

/// Whether `url` is the exact origin of a well-known metadata service.
///
/// The exemption exists for the defaults the built-in credential providers call:
/// plain HTTP on the default port. Those services ignore the path, so a
/// non-default port is not the service the exemption was written for and must
/// stay subject to the private-address rule.
#[cfg_attr(alef, alef(skip))]
pub fn is_well_known_metadata_origin(url: &Url) -> bool {
    url.scheme() == "http"
        && url.port_or_known_default() == Some(80)
        && url
            .host_str()
            .and_then(|host| host.parse::<IpAddr>().ok())
            .is_some_and(is_well_known_metadata)
}

/// A provider-owned credential endpoint that must stay reachable while an
/// outbound policy denies private addresses.
///
/// The exemption is one exact origin, named for diagnostics. It never becomes a
/// general allowance for a private address range, and a hostname that merely
/// resolves to a metadata address does not inherit it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(alef, alef(skip))]
pub struct TrustedCredentialEndpoint {
    name: &'static str,
    origin: Url,
}

impl TrustedCredentialEndpoint {
    /// The Azure Instance Metadata Service origin (`http://169.254.169.254`).
    #[must_use]
    pub fn azure_imds() -> Self {
        Self {
            name: "azure-imds",
            origin: Url::parse("http://169.254.169.254").expect("the IMDS origin is a valid URL"),
        }
    }

    /// The platform-injected Azure App Service or Container Apps identity endpoint.
    ///
    /// Returns `None` when `endpoint` is not an absolute http(s) URL without
    /// credentials, a query or a fragment.
    #[must_use]
    pub fn azure_identity_endpoint(endpoint: &str) -> Option<Self> {
        let origin = Url::parse(endpoint).ok()?;
        let valid = matches!(origin.scheme(), "http" | "https")
            && origin.host().is_some()
            && origin.username().is_empty()
            && origin.password().is_none()
            && origin.query().is_none()
            && origin.fragment().is_none();
        if !valid {
            return None;
        }
        Some(Self {
            name: "azure-identity-endpoint",
            origin,
        })
    }

    /// The endpoint's name, for logs and error context.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.name
    }

    fn matches(&self, url: &Url) -> bool {
        same_origin(&self.origin, url)
    }

    // ~keep Only the native resolver installs trusted hosts; a wasm build compiles no caller.
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    fn host(&self) -> Option<&str> {
        self.origin.host_str()
    }
}

/// Controls which upstream URLs the library is allowed to connect to.
///
/// Set once at application startup via [`set_outbound_policy`].  Checked at
/// provider registration time, immediately before each effective request, on
/// native redirect hops, and at every native TCP connection attempt (defense
/// in depth against DNS rebinding).
#[derive(Debug, Clone, Default)]
#[cfg_attr(alef, alef(skip))]
#[non_exhaustive]
pub enum OutboundPolicy {
    /// No restrictions — library default.  Use only when the application is
    /// the sole registrar of provider URLs and trusts itself.
    #[default]
    Off,

    /// Reject URLs whose host resolves to any private / loopback / link-local
    /// / multicast / CGNAT address. Recommended for native multi-tenant proxies.
    /// WASM can reject literal addresses but browser-owned DNS and redirects
    /// cannot be inspected by this policy.
    DenyPrivate,

    /// Apply [`OutboundPolicy::DenyPrivate`] except to explicitly trusted
    /// exact hosts or domain suffixes. A suffix starts with `.` and matches
    /// both the bare domain and its subdomains. Trusted hosts may resolve to
    /// private addresses; other public hosts remain available.
    DenyPrivateExceptHosts(Vec<String>),

    /// Only allow URLs whose origin (scheme + host + port) matches one of the
    /// provided entries. Allowlisted hostnames may resolve to any address,
    /// including private, loopback, and link-local addresses. Only allowlist
    /// hostnames whose DNS is trusted: this mode does not prevent an allowed
    /// hostname from rebinding into a private network. Literal forbidden IP
    /// addresses remain rejected by URL validation.
    Allowlist(Vec<Url>),
}

static GLOBAL_POLICY: OnceLock<RwLock<OutboundPolicy>> = OnceLock::new();

fn policy_lock() -> &'static RwLock<OutboundPolicy> {
    GLOBAL_POLICY.get_or_init(|| RwLock::new(OutboundPolicy::default()))
}

/// Set the global outbound policy.
///
/// Subsequent calls to [`validate_outbound_url`] and the per-connection DNS
/// resolver use this policy.  Intended to be called once at application
/// startup before any provider is registered.
#[cfg_attr(alef, alef(skip))]
#[tracing::instrument(level = "info")]
pub fn set_outbound_policy(policy: OutboundPolicy) {
    // ~keep A poisoned lock must not permanently disable outbound-policy enforcement:
    // recover the guard and keep going rather than propagate the panic.
    let mut guard = policy_lock().write().unwrap_or_else(|poisoned| {
        tracing::warn!("outbound policy lock poisoned; recovering");
        poisoned.into_inner()
    });
    *guard = policy;
}

/// Read a snapshot of the current outbound policy.
#[cfg_attr(alef, alef(skip))]
pub fn current_policy() -> OutboundPolicy {
    // ~keep See `set_outbound_policy`: recover rather than panic on a poisoned lock.
    policy_lock()
        .read()
        .unwrap_or_else(|poisoned| {
            tracing::warn!("outbound policy lock poisoned; recovering");
            poisoned.into_inner()
        })
        .clone()
}

/// The policy a call applies: its own when it has one, the process-wide policy otherwise.
pub(crate) fn resolve_policy(policy: Option<&OutboundPolicy>) -> OutboundPolicy {
    policy.cloned().unwrap_or_else(current_policy)
}

// ~keep Every caller is a native-only validation or resolver path, so a wasm build
// ~keep compiles this and none of its uses.
#[allow(dead_code)]
fn policy_is_active(policy: Option<&OutboundPolicy>) -> bool {
    match policy {
        Some(policy) => !matches!(policy, OutboundPolicy::Off),
        None => !matches!(current_policy(), OutboundPolicy::Off),
    }
}

/// Validate `raw_url` against the current outbound policy.
///
/// Under [`OutboundPolicy::DenyPrivate`] the host is resolved via DNS; if
/// *any* returned address is forbidden the call returns
/// [`LiterLlmError::OutboundForbidden`].  This defeats DNS rebinding at
/// registration time.
///
/// Under [`OutboundPolicy::Off`] the function is a no-op and always returns
/// `Ok(())`.
///
/// Native builds without the `native-http` feature have no resolver, so this
/// checks literal addresses and the allow/deny rules but cannot reject a
/// hostname that resolves to a private address. Enable `native-http` (the
/// default) when that DNS guarantee is required.
#[cfg_attr(alef, alef(skip))]
pub async fn validate_outbound_url(raw_url: &str) -> Result<(), LiterLlmError> {
    validate_outbound_url_with_trusted(raw_url, &[]).await
}

/// Validate `raw_url` against `policy`, or the process-wide policy when it is `None`.
pub(crate) async fn validate_outbound_url_for(
    raw_url: &str,
    policy: Option<&OutboundPolicy>,
) -> Result<(), LiterLlmError> {
    validate_outbound_url_with_trusted_for(raw_url, &[], policy).await
}

/// Validate `raw_url` against the current outbound policy, allowing the exact
/// origins in `trusted`.
///
/// The exemption is scoped to this validation call and to private-address
/// denial: a caller-supplied trusted origin does not change the process policy,
/// is not bound to an HTTP client, and does not bypass
/// [`OutboundPolicy::Allowlist`]. Callers must supply only endpoints they own.
#[cfg_attr(alef, alef(skip))]
pub async fn validate_outbound_url_with_trusted(
    raw_url: &str,
    trusted: &[TrustedCredentialEndpoint],
) -> Result<(), LiterLlmError> {
    validate_outbound_url_with_trusted_for(raw_url, trusted, None).await
}

/// Validate `raw_url` against `policy`, allowing the exact origins in `trusted`.
///
/// `None` uses the process-wide policy.
pub(crate) async fn validate_outbound_url_with_trusted_for(
    raw_url: &str,
    trusted: &[TrustedCredentialEndpoint],
    policy: Option<&OutboundPolicy>,
) -> Result<(), LiterLlmError> {
    let policy = resolve_policy(policy);
    if matches!(policy, OutboundPolicy::Off) {
        return Ok(());
    }

    let url = Url::parse(raw_url).map_err(|e| LiterLlmError::OutboundForbidden {
        url: "<invalid URL>".to_owned(),
        reason: format!("invalid URL: {e}"),
    })?;

    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(LiterLlmError::OutboundForbidden {
                url: endpoint_label(&url),
                reason: format!("scheme '{other}' is not allowed; only http/https"),
            });
        }
    }

    // ~keep An allowlist names the complete set of reachable origins, so a
    // ~keep credential endpoint must be listed there like any other origin.
    if !matches!(policy, OutboundPolicy::Allowlist(_))
        && let Some(endpoint) = trusted.iter().find(|endpoint| endpoint.matches(&url))
    {
        tracing::debug!(
            endpoint = endpoint.name(),
            "allowing a trusted credential endpoint under the outbound policy"
        );
        return Ok(());
    }

    match policy {
        OutboundPolicy::Off => Ok(()),
        OutboundPolicy::DenyPrivate => {
            validate_literal_host(&url, raw_url)?;
            check_deny_private(&url, raw_url).await
        }
        OutboundPolicy::DenyPrivateExceptHosts(allowed) => {
            if host_is_allowed(&url, &allowed) {
                Ok(())
            } else {
                validate_literal_host(&url, raw_url)?;
                check_deny_private(&url, raw_url).await
            }
        }
        OutboundPolicy::Allowlist(allowed) => {
            validate_literal_host(&url, raw_url)?;
            check_allowlist(&url, raw_url, &allowed)
        }
    }
}

#[cfg(target_arch = "wasm32")]
async fn check_deny_private(_url: &Url, _raw: &str) -> Result<(), LiterLlmError> {
    // ~keep Literal private hosts are rejected before this function. WASM has no Rust DNS or
    // ~keep redirect hook, so hostname resolution and redirect enforcement remain browser-owned.
    Ok(())
}

/// Synchronous URL validation — parse + scheme check + literal-IP private range
/// check only.  Does not perform DNS resolution.
///
/// Used from synchronous registration paths.  Catches the obvious
/// `http://169.254.169.254/` literal-IP case without requiring an async
/// context.  DNS-based checks still happen at connect time via
/// [`GuardedResolver`].
#[cfg_attr(alef, alef(skip))]
pub fn validate_outbound_url_sync(raw_url: &str) -> Result<(), LiterLlmError> {
    validate_outbound_url_sync_for(raw_url, None)
}

/// Validate `raw_url` synchronously against `policy`, or the process-wide policy when it is `None`.
pub(crate) fn validate_outbound_url_sync_for(
    raw_url: &str,
    policy: Option<&OutboundPolicy>,
) -> Result<(), LiterLlmError> {
    let policy = resolve_policy(policy);
    if matches!(policy, OutboundPolicy::Off) {
        return Ok(());
    }

    let url = Url::parse(raw_url).map_err(|e| LiterLlmError::OutboundForbidden {
        url: "<invalid URL>".to_owned(),
        reason: format!("invalid URL: {e}"),
    })?;

    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(LiterLlmError::OutboundForbidden {
                url: endpoint_label(&url),
                reason: format!("scheme '{other}' is not allowed; only http/https"),
            });
        }
    }

    match policy {
        OutboundPolicy::DenyPrivateExceptHosts(allowed) if host_is_allowed(&url, &allowed) => Ok(()),
        OutboundPolicy::Allowlist(allowed) => {
            validate_literal_host(&url, raw_url)?;
            check_allowlist(&url, raw_url, &allowed)
        }
        _ => validate_literal_host(&url, raw_url),
    }
}

fn host_is_allowed(url: &Url, allowed: &[String]) -> bool {
    url.host_str()
        .is_some_and(|host| allowed.iter().any(|entry| host_matches(host, entry)))
}

fn host_matches(host: &str, entry: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let bare = entry.trim_start_matches('.').trim_end_matches('.').to_ascii_lowercase();
    !bare.is_empty()
        && (host == bare
            || (entry.starts_with('.') && host.strip_suffix(&bare).is_some_and(|prefix| prefix.ends_with('.'))))
}

fn endpoint_label(url: &Url) -> String {
    let host = match url.host() {
        Some(url::Host::Domain(host)) => host.to_owned(),
        Some(url::Host::Ipv4(address)) => address.to_string(),
        Some(url::Host::Ipv6(address)) => format!("[{address}]"),
        None => return "<missing host>".to_owned(),
    };
    match url.port_or_known_default() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    }
}

fn validate_literal_host(url: &Url, _raw_url: &str) -> Result<(), LiterLlmError> {
    let host = match url.host() {
        Some(url::Host::Ipv4(v4)) => Some(IpAddr::V4(v4)),
        Some(url::Host::Ipv6(v6)) => Some(IpAddr::V6(v6)),
        _ => None,
    };
    if let Some(ip) = host
        && is_forbidden(ip)
        && !is_well_known_metadata_origin(url)
    {
        return Err(LiterLlmError::OutboundForbidden {
            url: endpoint_label(url),
            reason: format!("host is a forbidden address {ip}"),
        });
    }
    Ok(())
}

/// Refuse a URL whose host is an IP address in `rule`; a host name is checked when it resolves.
#[cfg(any(feature = "native-http", feature = "wasm-http"))]
pub(crate) fn validate_literal_host_for(
    raw_url: &str,
    rule: Option<&crate::provider::network_rule::NetworkRule>,
) -> Result<(), LiterLlmError> {
    let Some(rule) = rule else {
        return Ok(());
    };
    let url = Url::parse(raw_url).map_err(|e| LiterLlmError::OutboundForbidden {
        url: "<invalid URL>".to_owned(),
        reason: format!("invalid URL: {e}"),
    })?;
    let address = match url.host() {
        Some(url::Host::Ipv4(v4)) => IpAddr::V4(v4),
        Some(url::Host::Ipv6(v6)) => IpAddr::V6(v6),
        _ => return Ok(()),
    };
    if rule.refuses(address) {
        return Err(LiterLlmError::OutboundForbidden {
            url: endpoint_label(&url),
            reason: format!("host is a blocked address {address}"),
        });
    }
    Ok(())
}

#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
fn outbound_redirect_policy(
    allow_cross_origin: bool,
    policy: Option<Arc<OutboundPolicy>>,
) -> reqwest::redirect::Policy {
    let default_policy = reqwest::redirect::Policy::default();
    reqwest::redirect::Policy::custom(move |attempt| {
        match validate_redirect(
            attempt.previous().last(),
            attempt.url(),
            allow_cross_origin,
            policy.as_deref(),
        ) {
            Ok(()) => default_policy.redirect(attempt),
            Err(error) => attempt.error(error),
        }
    })
}

#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
fn validate_redirect(
    previous: Option<&Url>,
    next: &Url,
    allow_cross_origin: bool,
    policy: Option<&OutboundPolicy>,
) -> Result<(), LiterLlmError> {
    if let Some(previous) = previous
        && previous.scheme() == "https"
        && next.scheme() == "http"
    {
        return Err(LiterLlmError::OutboundForbidden {
            url: endpoint_label(next),
            reason: "HTTPS-to-HTTP redirects are forbidden".into(),
        });
    }

    if !policy_is_active(policy) {
        return Ok(());
    }

    if let Some(previous) = previous
        && !allow_cross_origin
        && !same_origin(previous, next)
    {
        return Err(LiterLlmError::OutboundForbidden {
            url: endpoint_label(next),
            reason: "cross-origin redirects are forbidden while an outbound policy is active".into(),
        });
    }

    validate_outbound_url_sync_for(next.as_str(), policy)
}

fn same_origin(left: &Url, right: &Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port_or_known_default() == right.port_or_known_default()
}

#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
async fn check_deny_private(url: &Url, _raw: &str) -> Result<(), LiterLlmError> {
    let host = url.host_str().ok_or_else(|| LiterLlmError::OutboundForbidden {
        url: endpoint_label(url),
        reason: "URL has no host".into(),
    })?;

    // ~keep Only the exact metadata origin (plain HTTP, default port) is exempt. A
    // ~keep hostname whose DNS answer is a metadata address still takes the resolution
    // ~keep check below, and a non-default port is not the service the exemption covers.
    if is_well_known_metadata_origin(url) {
        return Ok(());
    }

    let port = url.port_or_known_default().unwrap_or(0);

    let addrs =
        tokio::net::lookup_host(format!("{host}:{port}"))
            .await
            .map_err(|e| LiterLlmError::OutboundForbidden {
                url: endpoint_label(url),
                reason: format!("DNS resolution failed: {e}"),
            })?;

    for sa in addrs {
        if is_forbidden(sa.ip()) {
            return Err(LiterLlmError::OutboundForbidden {
                url: endpoint_label(url),
                reason: format!("host resolves to forbidden address {}", sa.ip()),
            });
        }
    }
    Ok(())
}

#[cfg(all(not(feature = "native-http"), not(target_arch = "wasm32")))]
async fn check_deny_private(_url: &Url, _raw: &str) -> Result<(), LiterLlmError> {
    // ~keep Without `native-http` there is no transport that could reach the resolved
    // ~keep address, so a DNS-rebinding check protects nothing; literal private hosts are
    // ~keep still rejected by `validate_literal_host`. Keeping the stub lets featureless
    // ~keep builds (for example `--no-default-features --features tower`) compile without tokio.
    Ok(())
}

fn check_allowlist(url: &Url, _raw: &str, allowed: &[Url]) -> Result<(), LiterLlmError> {
    let origin_match = allowed.iter().any(|allowed_url| same_origin(allowed_url, url));
    if origin_match {
        Ok(())
    } else {
        Err(LiterLlmError::OutboundForbidden {
            url: endpoint_label(url),
            reason: "URL not in outbound allowlist".into(),
        })
    }
}

/// Returns `true` if `ip` is in a range that must not be reached from a
/// multi-tenant proxy.
///
/// Covers loopback, unspecified, private (RFC 1918), link-local, multicast,
/// broadcast, CGNAT (100.64/10), ULA (fc00::/7), IPv6 link-local (fe80::/10),
/// every ISATAP address, and any IPv6 form that carries a forbidden IPv4 address
/// (IPv4-mapped, SIIT, NAT64, 6to4, Teredo, IPv4-compatible).
#[cfg_attr(alef, alef(skip))]
pub fn is_forbidden(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_v4(v4),
        IpAddr::V6(v6) => is_isatap(v6) || is_forbidden_v6(v6) || embedded_ipv4(v6).is_some_and(is_forbidden_v4),
    }
}

/// Inclusive `(a, b, c)` octet ranges that must not be reached; the fourth octet is never inspected.
type ForbiddenV4Range = ((u8, u8), (u8, u8), (u8, u8));

const ANY: (u8, u8) = (0, 255);

const FORBIDDEN_V4_RANGES: [ForbiddenV4Range; 13] = [
    ((0, 0), ANY, ANY),
    ((10, 10), ANY, ANY),
    ((100, 100), (64, 127), ANY),
    ((127, 127), ANY, ANY),
    ((169, 169), (254, 254), ANY),
    ((172, 172), (16, 31), ANY),
    ((192, 192), (0, 0), (0, 0)),
    ((192, 192), (0, 0), (2, 2)),
    ((192, 192), (168, 168), ANY),
    ((198, 198), (18, 19), ANY),
    ((198, 198), (51, 51), (100, 100)),
    ((203, 203), (0, 0), (113, 113)),
    ((224, 255), ANY, ANY),
];

fn is_forbidden_v4(ip: std::net::Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let within = |value: u8, (lo, hi): (u8, u8)| (lo..=hi).contains(&value);
    FORBIDDEN_V4_RANGES
        .iter()
        .any(|&(ra, rb, rc)| within(a, ra) && within(b, rb) && within(c, rc))
}

fn is_forbidden_v6(ip: std::net::Ipv6Addr) -> bool {
    let segments = ip.segments();
    (segments[0] == 0
        && segments[1] == 0
        && segments[2] == 0
        && segments[3] == 0
        && segments[4] == 0
        && segments[5] == 0)
        || (segments[0] == 0x0064
            && segments[1] == 0xff9b
            && segments[2] == 0
            && segments[3] == 0
            && segments[4] == 0
            && segments[5] == 0)
        || segments[0] == 0x2002
        || (segments[0] & 0xfe00) == 0xfc00
        || (segments[0] & 0xffc0) == 0xfe80
        || (segments[0] & 0xff00) == 0xff00
}

/// A `reqwest` DNS resolver that filters resolved addresses through the
/// current [`OutboundPolicy`].
///
/// Install via `reqwest::Client::builder().dns_resolver(Arc::new(GuardedResolver))`.
/// Only active when the policy is not [`OutboundPolicy::Off`].  When the
/// policy is `Off` the resolver skips filtering entirely, falling back to
/// standard system behaviour.
///
/// A client with its own policy pins it with [`GuardedResolver::with_policy`]
/// instead of reading the process-wide value on every lookup.
#[cfg_attr(alef, alef(skip))]
pub struct GuardedResolver;

#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
mod resolver_impl {
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use reqwest::dns::{Addrs, Name, Resolve, Resolving};

    use super::{
        GuardedResolver, LiterLlmError, OutboundPolicy, TrustedCredentialEndpoint, current_policy, is_forbidden,
    };
    use crate::provider::network_rule::NetworkRule;

    #[derive(Clone)]
    struct DnsCacheEntry {
        expires_at: Instant,
        addrs: Vec<SocketAddr>,
    }

    struct CachedGuardedResolver {
        cache_ttl: Option<Duration>,
        cache: Arc<Mutex<HashMap<String, DnsCacheEntry>>>,
        lookup: Arc<dyn Resolve>,
        /// Exact host names of provider-owned credential endpoints.
        trusted_hosts: Vec<String>,
        /// The client's own policy, or `None` to read the process-wide policy per lookup.
        policy: Option<Arc<OutboundPolicy>>,
    }

    impl CachedGuardedResolver {
        fn new(cache_ttl: Option<Duration>) -> Self {
            Self::with_lookup(cache_ttl, Arc::new(SystemLookup))
        }

        fn with_lookup(cache_ttl: Option<Duration>, lookup: Arc<dyn Resolve>) -> Self {
            Self::with_trusted(cache_ttl, lookup, Vec::new(), None)
        }

        fn with_trusted(
            cache_ttl: Option<Duration>,
            lookup: Arc<dyn Resolve>,
            trusted_hosts: Vec<String>,
            policy: Option<Arc<OutboundPolicy>>,
        ) -> Self {
            Self {
                cache_ttl,
                cache: Arc::new(Mutex::new(HashMap::new())),
                lookup,
                trusted_hosts,
                policy,
            }
        }

        fn policy(&self) -> OutboundPolicy {
            super::resolve_policy(self.policy.as_deref())
        }
    }

    /// The system DNS lookup, with no policy check.
    struct SystemLookup;

    impl Resolve for SystemLookup {
        fn resolve(&self, name: Name) -> Resolving {
            Box::pin(async move {
                let addrs = resolve_system(name.as_str()).await?;
                let iter: Addrs = Box::new(addrs.into_iter());
                Ok(iter)
            })
        }
    }

    /// Refuses a host when any address its inner resolver answers is in the client's [`NetworkRule`].
    ///
    /// It checks the answer after the inner resolver returns, so a process policy exemption for
    /// the host never removes a per-client network.
    struct PolicyResolver {
        rule: Arc<NetworkRule>,
        inner: Arc<dyn Resolve>,
    }

    impl Resolve for PolicyResolver {
        fn resolve(&self, name: Name) -> Resolving {
            let rule = Arc::clone(&self.rule);
            let inner = Arc::clone(&self.inner);
            Box::pin(async move {
                let host = name.as_str().to_owned();
                let addrs: Vec<SocketAddr> = inner.resolve(name).await?.collect();
                if let Some(blocked) = addrs.iter().find(|sa| rule.refuses(sa.ip())) {
                    let err: Box<dyn std::error::Error + Send + Sync> = Box::new(LiterLlmError::OutboundForbidden {
                        url: format!("dns://{host}"),
                        reason: format!("DNS resolution produced blocked address {}", blocked.ip()),
                    });
                    return Err(err);
                }
                let iter: Addrs = Box::new(addrs.into_iter());
                Ok(iter)
            })
        }
    }

    /// The resolver a client installs, or `None` to keep reqwest's own.
    ///
    /// The process check and the DNS cache run inside, and `rule` runs on the answer they return.
    /// `lookup` replaces the system lookup under both; `None` keeps the system lookup.
    pub(crate) fn outbound_resolver(
        cache_ttl: Option<Duration>,
        rule: Option<Arc<NetworkRule>>,
        lookup: Option<Arc<dyn Resolve>>,
        trusted: &[TrustedCredentialEndpoint],
        policy: Option<Arc<OutboundPolicy>>,
    ) -> Option<Arc<dyn Resolve>> {
        let inner: Option<Arc<dyn Resolve>> = if super::policy_is_active(policy.as_deref()) || cache_ttl.is_some() {
            let lookup = lookup.unwrap_or_else(|| Arc::new(SystemLookup));
            let trusted_hosts = trusted
                .iter()
                .filter_map(|endpoint| endpoint.host())
                .map(str::to_ascii_lowercase)
                .collect();
            Some(Arc::new(CachedGuardedResolver::with_trusted(
                cache_ttl,
                lookup,
                trusted_hosts,
                policy,
            )))
        } else {
            lookup
        };
        match rule {
            Some(rule) => Some(Arc::new(PolicyResolver {
                rule,
                inner: inner.unwrap_or_else(|| Arc::new(SystemLookup)),
            })),
            None => inner,
        }
    }

    fn cached_addrs(
        cache: &Mutex<HashMap<String, DnsCacheEntry>>,
        cache_ttl: Option<Duration>,
        host: &str,
    ) -> Option<Vec<SocketAddr>> {
        cache_ttl?;

        let now = Instant::now();
        let mut guard = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard.get(host)?;
        if entry.expires_at > now {
            return Some(entry.addrs.clone());
        }
        guard.remove(host);
        None
    }

    fn store_addrs(
        cache: &Mutex<HashMap<String, DnsCacheEntry>>,
        cache_ttl: Option<Duration>,
        host: String,
        addrs: Vec<SocketAddr>,
    ) {
        let Some(ttl) = cache_ttl else {
            return;
        };
        if ttl.is_zero() {
            return;
        }

        let expires_at = Instant::now().checked_add(ttl).unwrap_or_else(Instant::now);
        let mut guard = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(host, DnsCacheEntry { expires_at, addrs });
    }

    async fn resolve_system(host: &str) -> Result<Vec<SocketAddr>, Box<dyn std::error::Error + Send + Sync>> {
        let addrs = tokio::net::lookup_host((host, 0))
            .await
            .map_err(|e| {
                let err: Box<dyn std::error::Error + Send + Sync> = Box::new(e);
                err
            })?
            .collect();
        Ok(addrs)
    }

    pub(super) fn validate_addrs(
        policy: &OutboundPolicy,
        host: &str,
        addrs: &[SocketAddr],
        trusted_hosts: &[String],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // DNS only exposes the hostname, so callers must validate the initial
        // URL's full origin separately. Trust private DNS answers only for an
        // explicitly listed hostname, including when rechecking cached answers.
        match policy {
            OutboundPolicy::Off => return Ok(()),
            OutboundPolicy::DenyPrivateExceptHosts(allowed)
                if allowed.iter().any(|entry| super::host_matches(host, entry)) =>
            {
                return Ok(());
            }
            OutboundPolicy::Allowlist(allowed) if allowed.iter().any(|url| url.host_str() == Some(host)) => {
                return Ok(());
            }
            _ => {}
        }

        // ~keep Only a credential provider's own client installs this list. The exact
        // ~keep host is exempt from the private-address rule, not any other host, and
        // ~keep never from an allowlist that names every reachable origin.
        if !matches!(policy, OutboundPolicy::Allowlist(_))
            && trusted_hosts.iter().any(|trusted| trusted.eq_ignore_ascii_case(host))
        {
            return Ok(());
        }

        // ~keep Exempt only a literal well-known metadata address. The hostname form can
        // ~keep rebind, so a DNS answer does not inherit the exemption.
        let literal_metadata = host
            .parse::<std::net::IpAddr>()
            .is_ok_and(super::is_well_known_metadata);
        for sa in addrs {
            if is_forbidden(sa.ip()) && !(literal_metadata && super::is_well_known_metadata(sa.ip())) {
                let err: Box<dyn std::error::Error + Send + Sync> = Box::new(LiterLlmError::OutboundForbidden {
                    url: format!("dns://{host}"),
                    reason: format!("DNS resolution produced forbidden address {}", sa.ip()),
                });
                return Err(err);
            }
        }

        Ok(())
    }

    impl Resolve for GuardedResolver {
        fn resolve(&self, name: Name) -> Resolving {
            Box::pin(async move {
                let policy = current_policy();
                let host = name.as_str().to_string();

                let addrs = resolve_system(&host).await?;
                validate_addrs(&policy, &host, &addrs, &[])?;

                let iter: Addrs = Box::new(addrs.into_iter());
                Ok(iter)
            })
        }
    }

    impl Resolve for CachedGuardedResolver {
        fn resolve(&self, name: Name) -> Resolving {
            let policy = self.policy();
            let host = name.as_str().to_string();
            let cache_ttl = self.cache_ttl;
            let cache = Arc::clone(&self.cache);
            let lookup = Arc::clone(&self.lookup);
            let trusted_hosts = self.trusted_hosts.clone();

            Box::pin(async move {
                if let Some(addrs) = cached_addrs(&cache, cache_ttl, &host) {
                    validate_addrs(&policy, &host, &addrs, &trusted_hosts)?;
                    let iter: Addrs = Box::new(addrs.into_iter());
                    return Ok(iter);
                }

                let addrs: Vec<SocketAddr> = lookup.resolve(host.parse::<Name>()?).await?.collect();
                validate_addrs(&policy, &host, &addrs, &trusted_hosts)?;
                store_addrs(&cache, cache_ttl, host, addrs.clone());

                let iter: Addrs = Box::new(addrs.into_iter());
                Ok(iter)
            })
        }
    }

    /// A resolver that applies one fixed [`OutboundPolicy`] rather than the process-wide one.
    ///
    /// Install via `reqwest::Client::builder().dns_resolver(Arc::new(resolver))`,
    /// or build one with [`GuardedResolver::with_policy`].
    #[cfg_attr(alef, alef(skip))]
    pub struct PolicyGuardedResolver {
        inner: CachedGuardedResolver,
    }

    #[cfg_attr(alef, alef(skip))]
    impl GuardedResolver {
        /// Build a resolver that applies `policy` to every DNS answer.
        ///
        /// [`GuardedResolver`] itself reads the process-wide policy on each lookup;
        /// this constructor pins the policy to one client.
        #[must_use]
        pub fn with_policy(policy: Arc<OutboundPolicy>) -> PolicyGuardedResolver {
            PolicyGuardedResolver {
                inner: CachedGuardedResolver::with_trusted(None, Arc::new(SystemLookup), Vec::new(), Some(policy)),
            }
        }
    }

    impl Resolve for PolicyGuardedResolver {
        fn resolve(&self, name: Name) -> Resolving {
            self.inner.resolve(name)
        }
    }

    /// Build an [`Arc`]-wrapped [`GuardedResolver`] ready for use with
    /// `reqwest::Client::builder().dns_resolver(...)`.
    #[cfg_attr(alef, alef(skip))]
    pub fn guarded_resolver() -> Arc<GuardedResolver> {
        Arc::new(GuardedResolver)
    }

    /// Build a resolver that applies the active outbound policy and optionally
    /// caches successful DNS lookups for the configured TTL.
    #[cfg_attr(alef, alef(skip))]
    pub fn cached_guarded_resolver(cache_ttl: Option<Duration>) -> Arc<dyn Resolve> {
        Arc::new(CachedGuardedResolver::new(cache_ttl))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::provider::outbound_policy::set_outbound_policy;
        use serial_test::serial;
        use url::Url;

        #[tokio::test]
        #[serial(outbound_policy)]
        async fn cached_private_addresses_follow_current_policy() {
            let resolver = CachedGuardedResolver::new(Some(Duration::from_secs(60)));
            let addresses = vec![
                "172.18.0.2:0".parse().expect("private IPv4"),
                "[fd00::2]:0".parse().expect("private IPv6"),
                "192.0.2.1:0".parse().expect("reserved IPv4"),
                "[64:ff9b::a9fe:a9fe]:0".parse().expect("NAT64 metadata"),
            ];
            store_addrs(
                &resolver.cache,
                resolver.cache_ttl,
                "internal-llm.invalid".into(),
                addresses.clone(),
            );
            set_outbound_policy(OutboundPolicy::Allowlist(vec![
                Url::parse("http://internal-llm.invalid:8000").expect("allowlisted origin"),
            ]));
            let allowed = resolver
                .resolve("internal-llm.invalid".parse().expect("DNS name"))
                .await;
            set_outbound_policy(OutboundPolicy::Allowlist(vec![
                Url::parse("http://other-service.invalid:8000").expect("different origin"),
            ]));
            let unlisted = resolver
                .resolve("internal-llm.invalid".parse().expect("DNS name"))
                .await;
            set_outbound_policy(OutboundPolicy::DenyPrivate);
            let denied = resolver
                .resolve("internal-llm.invalid".parse().expect("DNS name"))
                .await;
            set_outbound_policy(OutboundPolicy::Off);
            assert_eq!(
                allowed.expect("allowlisted cached addresses").collect::<Vec<_>>(),
                addresses
            );
            let error = unlisted
                .err()
                .expect("Allowlist must recheck cached hostname membership");
            assert!(matches!(
                error.downcast_ref::<LiterLlmError>(),
                Some(LiterLlmError::OutboundForbidden { .. })
            ));
            let error = denied.err().expect("DenyPrivate must recheck cached addresses");
            assert!(matches!(
                error.downcast_ref::<LiterLlmError>(),
                Some(LiterLlmError::OutboundForbidden { .. })
            ));
        }
    }
}

#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
pub(crate) use resolver_impl::outbound_resolver;
#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
pub use resolver_impl::{PolicyGuardedResolver, cached_guarded_resolver, guarded_resolver};

#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
/// Apply authenticated outbound-request protections to a native HTTP client.
///
/// The returned builder validates every resolved address and disables redirects
/// so credentials and request bodies cannot be forwarded to another origin.
/// Active policies also disable proxies;
/// otherwise the proxy could resolve the target outside the guarded resolver.
///
/// Callers must validate each initial request URL with [`validate_outbound_url_sync`]
/// or [`validate_outbound_url`] before sending it. The DNS resolver sees only the
/// hostname, not the scheme or port, and literal IP URLs bypass DNS entirely.
/// These hooks therefore do not enforce the complete initial-origin policy.
#[cfg_attr(alef, alef(skip))]
pub fn configure_outbound_client_builder(
    builder: reqwest::ClientBuilder,
    dns_cache_ttl: Option<std::time::Duration>,
) -> reqwest::ClientBuilder {
    configure_rule_client_builder(builder, dns_cache_ttl, None, None, None)
}

/// [`configure_outbound_client_builder`] for a client with its own blocked networks and policy.
///
/// `rule` is checked on every address the client connects to, and turns proxies off.
/// `lookup` replaces the system DNS lookup; `None` keeps it. `policy` is the client's own
/// outbound policy; `None` reads the process-wide policy.
#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
pub(crate) fn configure_rule_client_builder(
    mut builder: reqwest::ClientBuilder,
    dns_cache_ttl: Option<std::time::Duration>,
    rule: Option<std::sync::Arc<crate::provider::network_rule::NetworkRule>>,
    lookup: Option<std::sync::Arc<dyn reqwest::dns::Resolve>>,
    policy: Option<std::sync::Arc<OutboundPolicy>>,
) -> reqwest::ClientBuilder {
    builder = builder.redirect(reqwest::redirect::Policy::none());
    if rule.is_some() || policy_is_active(policy.as_deref()) {
        builder = builder.no_proxy();
    }
    if let Some(resolver) = outbound_resolver(dns_cache_ttl, rule, lookup, &[], policy) {
        builder = builder.dns_resolver(resolver);
    }
    builder
}

#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
pub(crate) fn configure_credential_free_outbound_client_builder(
    mut builder: reqwest::ClientBuilder,
) -> reqwest::ClientBuilder {
    builder = builder.redirect(outbound_redirect_policy(true, None));
    if policy_is_active(None) {
        builder = builder.no_proxy();
        builder = builder.dns_resolver(cached_guarded_resolver(None));
    }
    builder
}

/// An authenticated outbound client that applies `policy`, or the process-wide policy when it is `None`.
#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
pub(crate) fn authenticated_outbound_client_for(
    policy: Option<&std::sync::Arc<OutboundPolicy>>,
) -> Result<reqwest::Client, LiterLlmError> {
    crate::ensure_crypto_provider();
    configure_rule_client_builder(reqwest::Client::builder(), None, None, None, policy.cloned())
        .build()
        .map_err(LiterLlmError::from)
}

/// An outbound client for one credential provider's token or metadata endpoint.
///
/// The client applies the process policy with the provider's `trusted` endpoints
/// exempt, and the calling client's `rule` to every address it connects to, so a
/// credential request cannot reach an address the owning client refuses.
/// Redirects are disabled.
///
/// `direct` disables proxies regardless of the process policy: the metadata
/// services must be reached on the host, and a plaintext loopback token request
/// must not leave it. `timeout` caps the whole exchange, response body included,
/// when set.
#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
#[cfg_attr(
    not(feature = "azure-auth"),
    allow(dead_code, reason = "only the Azure credential providers use it today")
)]
pub(crate) fn credential_outbound_client(
    trusted: &[TrustedCredentialEndpoint],
    rule: Option<&crate::provider::NetworkRule>,
    timeout: Option<std::time::Duration>,
    direct: bool,
    policy: Option<&std::sync::Arc<OutboundPolicy>>,
) -> Result<reqwest::Client, LiterLlmError> {
    crate::ensure_crypto_provider();
    let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    if direct || rule.is_some() || policy_is_active(policy.map(|policy| policy.as_ref())) {
        builder = builder.no_proxy();
    }
    let rule = rule.map(|rule| std::sync::Arc::new(rule.clone()));
    if let Some(resolver) = resolver_impl::outbound_resolver(None, rule, None, trusted, policy.cloned()) {
        builder = builder.dns_resolver(resolver);
    }
    if let Some(timeout) = timeout {
        builder = builder.timeout(timeout);
    }
    builder.build().map_err(LiterLlmError::from)
}

#[cfg(all(any(feature = "native-http", feature = "wasm-http"), not(target_arch = "wasm32")))]
pub(crate) fn outbound_forbidden_from_reqwest(error: &reqwest::Error) -> Option<LiterLlmError> {
    let mut source = error.source();
    while let Some(current) = source {
        if let Some(LiterLlmError::OutboundForbidden { url, reason }) = current.downcast_ref::<LiterLlmError>() {
            return Some(LiterLlmError::OutboundForbidden {
                url: url.clone(),
                reason: reason.clone(),
            });
        }
        source = current.source();
    }
    None
}

// ~keep Only feature-gated auth modules call this; a WASM build without them leaves it unused.
#[cfg(all(feature = "wasm-http", target_arch = "wasm32"))]
#[allow(dead_code)]
pub(crate) fn outbound_forbidden_from_reqwest(_error: &reqwest::Error) -> Option<LiterLlmError> {
    // ~keep Browser fetch owns DNS and redirect handling, so reqwest cannot carry a native
    // ~keep guarded-resolver or redirect-policy error on WASM.
    None
}

#[cfg(test)]
mod tests {
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    use std::io::{Read, Write};
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    use std::net::{SocketAddr, TcpListener};
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    use std::sync::Arc;
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    use std::sync::atomic::{AtomicBool, Ordering};
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    use std::time::{Duration, Instant};

    use serial_test::serial;

    use super::*;

    #[tokio::test]
    #[serial(env, outbound_policy)]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    async fn policy_resolver_applies_its_own_policy_not_the_process_wide_one() {
        use reqwest::dns::Resolve as _;

        let resolver = GuardedResolver::with_policy(Arc::new(OutboundPolicy::DenyPrivate));
        let result = resolver.resolve("localhost".parse().expect("DNS name")).await;
        assert!(
            result.is_err(),
            "the pinned policy must refuse a loopback answer whatever the process-wide policy is"
        );
    }

    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    struct OneShotServer {
        address: SocketAddr,
        hit: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    impl OneShotServer {
        fn start(response: String) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind redirect test server");
            listener.set_nonblocking(true).expect("set redirect server nonblocking");
            let address = listener.local_addr().expect("redirect server address");
            let hit = Arc::new(AtomicBool::new(false));
            let hit_writer = Arc::clone(&hit);
            let handle = std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            hit_writer.store(true, Ordering::SeqCst);
                            stream.set_nonblocking(false).expect("set redirect stream blocking");
                            let mut request = [0_u8; 4096];
                            let _ = stream.read(&mut request).expect("read redirect request");
                            stream.write_all(response.as_bytes()).expect("write redirect response");
                            break;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if Instant::now() >= deadline {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("accept redirect request: {error}"),
                    }
                }
            });
            Self {
                address,
                hit,
                handle: Some(handle),
            }
        }

        fn finish(mut self) -> bool {
            self.handle
                .take()
                .expect("redirect server handle")
                .join()
                .expect("redirect server thread");
            self.hit.load(Ordering::SeqCst)
        }
    }

    /// Helper for sync tests — `#[serial(outbound_policy)]` on the test fn
    /// guarantees no other policy-mutating test is running concurrently.
    fn with_policy<T, F: FnOnce() -> T>(policy: OutboundPolicy, f: F) -> T {
        set_outbound_policy(policy);
        let value = f();
        set_outbound_policy(OutboundPolicy::Off);
        value
    }

    #[test]
    fn is_forbidden_recognizes_private_ranges() {
        let cases: &[(&str, bool)] = &[
            ("10.0.0.1", true),
            ("172.16.0.1", true),
            ("192.168.1.1", true),
            ("127.0.0.1", true),
            ("169.254.0.1", true),
            ("100.100.0.1", true),
            ("0.0.0.0", true),
            ("255.255.255.255", true),
            ("224.0.0.1", true),
            ("8.8.8.8", false),
            ("1.1.1.1", false),
        ];
        for (addr, expected) in cases {
            let ip: IpAddr = addr.parse().expect("valid IP");
            assert_eq!(is_forbidden(ip), *expected, "is_forbidden({addr}) should be {expected}");
        }
    }

    #[test]
    #[serial(outbound_policy)]
    fn deny_private_sync_validation_allows_only_well_known_metadata_literals() {
        with_policy(OutboundPolicy::DenyPrivate, || {
            for allowed in [
                "http://169.254.169.254/latest/api/token",
                "http://169.254.170.2/v2/credentials",
                "http://169.254.170.23/v1/credentials",
            ] {
                validate_outbound_url_sync(allowed)
                    .unwrap_or_else(|error| panic!("well-known metadata address {allowed} must be allowed: {error}"));
                assert!(
                    is_forbidden(allowed_addr(allowed)),
                    "the exemption must not change the blanket private-address predicate"
                );
            }
            for blocked in [
                "http://169.254.169.250/latest/api/token",
                "http://169.254.170.3/v2/credentials",
                "http://10.0.0.1/",
                "http://127.0.0.1/",
            ] {
                let error =
                    validate_outbound_url_sync(blocked).expect_err("every other private address must stay refused");
                assert!(
                    matches!(error, LiterLlmError::OutboundForbidden { .. }),
                    "blocked address {blocked} must fail with OutboundForbidden"
                );
            }
        });
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn deny_private_url_validation_exempts_only_metadata_literals() {
        set_outbound_policy(OutboundPolicy::DenyPrivate);
        let allowed = validate_outbound_url("http://169.254.169.254/latest/api/token").await;
        let other_port = validate_outbound_url("http://169.254.169.254:8080/latest/api/token").await;
        let link_local_sibling = validate_outbound_url("http://169.254.169.250/latest/api/token").await;
        let private = validate_outbound_url("http://10.0.0.1/").await;
        set_outbound_policy(OutboundPolicy::Off);

        allowed.expect("well-known metadata literal must be reachable under DenyPrivate");
        for rejected in [other_port, link_local_sibling, private] {
            assert!(
                matches!(rejected, Err(LiterLlmError::OutboundForbidden { .. })),
                "a private address that is not a well-known metadata endpoint must be refused"
            );
        }
    }

    #[test]
    fn is_well_known_metadata_is_exact() {
        for allowed in ["169.254.169.254", "169.254.170.2", "169.254.170.23"] {
            let ip: IpAddr = allowed.parse().expect("valid address");
            assert!(is_well_known_metadata(ip), "{allowed} must be well known");
        }
        for blocked in ["169.254.169.253", "169.254.170.1", "8.8.8.8", "::1"] {
            let ip: IpAddr = blocked.parse().expect("valid address");
            assert!(!is_well_known_metadata(ip), "{blocked} must not be well known");
        }
    }

    fn allowed_addr(url: &str) -> IpAddr {
        url::Url::parse(url)
            .expect("valid URL")
            .host_str()
            .expect("host")
            .parse()
            .expect("literal address")
    }

    #[test]
    fn is_forbidden_v4_range_boundaries() {
        let cases: &[(&str, bool)] = &[
            ("0.0.0.0", true),
            ("0.255.255.255", true),
            ("1.0.0.0", false),
            ("9.255.255.255", false),
            ("10.0.0.0", true),
            ("10.255.255.255", true),
            ("11.0.0.0", false),
            ("100.63.255.255", false),
            ("100.64.0.0", true),
            ("100.127.255.255", true),
            ("100.128.0.0", false),
            ("126.255.255.255", false),
            ("127.0.0.0", true),
            ("127.255.255.255", true),
            ("128.0.0.0", false),
            ("169.253.255.255", false),
            ("169.254.0.0", true),
            ("169.254.255.255", true),
            ("169.255.0.0", false),
            ("172.15.255.255", false),
            ("172.16.0.0", true),
            ("172.31.255.255", true),
            ("172.32.0.0", false),
            ("191.255.255.255", false),
            ("192.0.0.0", true),
            ("192.0.0.255", true),
            ("192.0.1.0", false),
            ("192.0.1.255", false),
            ("192.0.2.0", true),
            ("192.0.2.255", true),
            ("192.0.3.0", false),
            ("192.1.0.0", false),
            ("192.167.255.255", false),
            ("192.168.0.0", true),
            ("192.168.255.255", true),
            ("192.169.0.0", false),
            ("198.17.255.255", false),
            ("198.18.0.0", true),
            ("198.19.255.255", true),
            ("198.20.0.0", false),
            ("198.50.100.0", false),
            ("198.51.99.255", false),
            ("198.51.100.0", true),
            ("198.51.100.255", true),
            ("198.51.101.0", false),
            ("198.52.100.0", false),
            ("202.255.255.255", false),
            ("203.0.112.255", false),
            ("203.0.113.0", true),
            ("203.0.113.255", true),
            ("203.0.114.0", false),
            ("203.1.113.0", false),
            ("204.0.113.0", false),
            ("223.255.255.255", false),
            ("224.0.0.0", true),
            ("255.255.255.255", true),
        ];
        for (addr, expected) in cases {
            let ip: std::net::Ipv4Addr = addr.parse().expect("valid IPv4");
            assert_eq!(
                is_forbidden_v4(ip),
                *expected,
                "is_forbidden_v4({addr}) should be {expected}"
            );
            assert_eq!(
                is_forbidden(IpAddr::V4(ip)),
                *expected,
                "is_forbidden({addr}) should be {expected}"
            );
        }
    }

    #[test]
    fn is_forbidden_ipv4_mapped_ipv6_follows_v4_table() {
        for (addr, expected) in [("::ffff:10.0.0.1", true), ("::ffff:8.8.8.8", false)] {
            let ip: IpAddr = addr.parse().expect("valid IPv6");
            assert_eq!(is_forbidden(ip), expected, "is_forbidden({addr}) should be {expected}");
        }
    }

    /// Every form of the cloud metadata address 169.254.169.254 that an IPv6 literal can carry.
    const METADATA_FORMS: [(&str, &str); 4] = [
        ("IPv4-mapped", "::ffff:169.254.169.254"),
        ("SIIT", "::ffff:0:169.254.169.254"),
        ("Teredo", "2001:0:4136:e378:8000:63bf:5601:5601"),
        ("ISATAP", "2001:db8::5efe:a9fe:a9fe"),
    ];

    #[test]
    fn is_forbidden_refuses_ipv6_forms_of_the_metadata_address() {
        let allowed: Vec<&str> = METADATA_FORMS
            .iter()
            .filter(|(_, addr)| !is_forbidden(addr.parse().expect("valid IPv6")))
            .map(|(name, _)| *name)
            .collect();
        assert!(allowed.is_empty(), "forms of 169.254.169.254 allowed: {allowed:?}");
    }

    #[test]
    #[serial(outbound_policy)]
    fn validate_sync_deny_private_rejects_ipv6_forms_of_the_metadata_address() {
        let accepted: Vec<&str> = with_policy(OutboundPolicy::DenyPrivate, || {
            METADATA_FORMS
                .iter()
                .filter(|(_, addr)| validate_outbound_url_sync(&format!("http://[{addr}]/")).is_ok())
                .map(|(name, _)| *name)
                .collect()
        });
        assert!(accepted.is_empty(), "forms of 169.254.169.254 accepted: {accepted:?}");
    }

    #[test]
    fn is_forbidden_allows_ipv6_forms_of_a_public_address() {
        for addr in [
            "::ffff:8.8.8.8",
            "::ffff:0:8.8.8.8",
            "2001:0:4136:e378:8000:63bf:f7f7:f7f7",
        ] {
            let ip: IpAddr = addr.parse().expect("valid IPv6");
            assert!(!is_forbidden(ip), "{addr} carries a public IPv4 and must be allowed");
        }
    }

    #[test]
    fn is_forbidden_ipv6_loopback() {
        let ip: IpAddr = "::1".parse().expect("::1 is a valid IPv6 address");
        assert!(is_forbidden(ip));
    }

    #[test]
    fn is_forbidden_ipv6_ula() {
        let ip: IpAddr = "fc00::1".parse().expect("fc00::1 is a valid IPv6 address");
        assert!(is_forbidden(ip));
    }

    #[test]
    fn is_forbidden_ipv6_link_local() {
        let ip: IpAddr = "fe80::1".parse().expect("fe80::1 is a valid IPv6 address");
        assert!(is_forbidden(ip));
    }

    #[test]
    fn is_forbidden_ipv6_public() {
        let ip: IpAddr = "2001:4860:4860::8888"
            .parse()
            .expect("Google DNS is a valid IPv6 address");
        assert!(!is_forbidden(ip));
    }

    #[test]
    #[serial(outbound_policy)]
    fn validate_sync_off_passes_everything() {
        with_policy(OutboundPolicy::Off, || {
            assert!(validate_outbound_url_sync("http://127.0.0.1/").is_ok());
            assert!(validate_outbound_url_sync("http://169.254.169.254/").is_ok());
        });
    }

    #[test]
    #[serial(outbound_policy)]
    fn validate_sync_deny_private_rejects_loopback() {
        with_policy(OutboundPolicy::DenyPrivate, || {
            let result = validate_outbound_url_sync("http://127.0.0.1/");
            assert!(result.is_err(), "loopback should be rejected");
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("forbidden"),
                "error message should mention 'forbidden': {err}"
            );
        });
    }

    #[test]
    #[serial(outbound_policy)]
    fn outbound_rejection_reports_only_host_and_port() {
        with_policy(OutboundPolicy::DenyPrivate, || {
            let error = validate_outbound_url_sync("http://user:password@127.0.0.1:11434/private/path?token=secret")
                .expect_err("loopback should be rejected")
                .to_string();
            assert!(error.contains("127.0.0.1:11434"), "authority missing: {error}");
            for secret in ["user", "password", "private/path", "token", "secret"] {
                assert!(!error.contains(secret), "rejection leaked {secret}: {error}");
            }
        });
    }

    #[test]
    #[serial(outbound_policy)]
    fn validate_sync_deny_private_exempts_the_metadata_ip() {
        with_policy(OutboundPolicy::DenyPrivate, || {
            let result = validate_outbound_url_sync("http://169.254.169.254/");
            assert!(
                result.is_ok(),
                "the well-known metadata literal must stay reachable for credentials"
            );
            let other_port = validate_outbound_url_sync("http://169.254.169.254:8080/");
            assert!(
                matches!(other_port, Err(LiterLlmError::OutboundForbidden { .. })),
                "the exemption covers the metadata origin, not every port on its address"
            );
        });
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn trusted_credential_endpoint_exempts_only_its_exact_origin() {
        // ~keep A sibling link-local address, not the well-known metadata literal,
        // ~keep so only the trusted entry can make it reachable.
        let trusted =
            [TrustedCredentialEndpoint::azure_identity_endpoint("http://169.254.169.250").expect("valid endpoint")];
        set_outbound_policy(OutboundPolicy::DenyPrivate);
        let allowed =
            validate_outbound_url_with_trusted("http://169.254.169.250/metadata/identity/oauth2/token", &trusted).await;
        let sibling =
            validate_outbound_url_with_trusted("http://169.254.169.251/metadata/identity/oauth2/token", &trusted).await;
        let other_scheme =
            validate_outbound_url_with_trusted("https://169.254.169.250/metadata/identity/oauth2/token", &trusted)
                .await;
        let untrusted = validate_outbound_url("http://169.254.169.250/metadata/identity/oauth2/token").await;
        set_outbound_policy(OutboundPolicy::Off);

        allowed.expect("the named credential origin must stay reachable under DenyPrivate");
        for rejected in [sibling, other_scheme, untrusted] {
            assert!(
                matches!(rejected, Err(LiterLlmError::OutboundForbidden { .. })),
                "only the exact trusted origin may be exempt: {rejected:?}"
            );
        }
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn trusted_credential_endpoint_does_not_bypass_allowlist() {
        let trusted = [TrustedCredentialEndpoint::azure_imds()];
        let allowlist = vec![Url::parse("https://api.example.com").expect("allowlist origin")];
        set_outbound_policy(OutboundPolicy::Allowlist(allowlist));
        let result =
            validate_outbound_url_with_trusted("http://169.254.169.254/metadata/identity/oauth2/token", &trusted).await;
        set_outbound_policy(OutboundPolicy::Off);

        assert!(
            matches!(result, Err(LiterLlmError::OutboundForbidden { .. })),
            "an allowlist names every reachable origin: {result:?}"
        );
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn trusted_identity_endpoint_matches_host_and_port_exactly() {
        let trusted = [
            TrustedCredentialEndpoint::azure_identity_endpoint("http://127.0.0.1:42356/msi/token")
                .expect("valid identity endpoint"),
        ];
        set_outbound_policy(OutboundPolicy::DenyPrivate);
        let allowed = validate_outbound_url_with_trusted(
            "http://127.0.0.1:42356/msi/token?api-version=2019-08-01&resource=x",
            &trusted,
        )
        .await;
        let wrong_port = validate_outbound_url_with_trusted("http://127.0.0.1:42357/msi/token", &trusted).await;
        let wrong_host = validate_outbound_url_with_trusted("http://127.0.0.2:42356/msi/token", &trusted).await;
        set_outbound_policy(OutboundPolicy::Off);

        allowed.expect("the exact identity endpoint origin must be reachable");
        for rejected in [wrong_port, wrong_host] {
            assert!(
                matches!(rejected, Err(LiterLlmError::OutboundForbidden { .. })),
                "a different origin must not inherit the exemption: {rejected:?}"
            );
        }
    }

    #[test]
    fn identity_endpoint_rejects_url_syntax() {
        for invalid in [
            "not a url",
            "ftp://localhost/msi/token",
            "http://user:password@localhost/msi/token",
            "http://localhost/msi/token?api-version=2019-08-01",
        ] {
            assert!(
                TrustedCredentialEndpoint::azure_identity_endpoint(invalid).is_none(),
                "identity endpoint must reject URL syntax: {invalid}"
            );
        }
        assert!(TrustedCredentialEndpoint::azure_identity_endpoint("http://localhost:42356/msi/token").is_some());
    }

    #[test]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    fn trusted_resolver_exempts_only_listed_hosts() {
        let private = ["127.0.0.1:42356".parse().expect("loopback")];
        assert!(
            resolver_impl::validate_addrs(
                &OutboundPolicy::DenyPrivate,
                "localhost",
                &private,
                &["localhost".to_owned()],
            )
            .is_ok()
        );
        assert!(
            resolver_impl::validate_addrs(
                &OutboundPolicy::DenyPrivate,
                "other-service",
                &private,
                &["localhost".to_owned()],
            )
            .is_err()
        );
    }

    #[test]
    #[serial(outbound_policy)]
    fn validate_sync_deny_private_rejects_ula() {
        with_policy(OutboundPolicy::DenyPrivate, || {
            let result = validate_outbound_url_sync("http://[fc00::1]/");
            assert!(result.is_err(), "ULA address should be rejected");
        });
    }

    #[test]
    #[serial(outbound_policy)]
    fn validate_sync_deny_private_rejects_link_local_v6() {
        with_policy(OutboundPolicy::DenyPrivate, || {
            let result = validate_outbound_url_sync("http://[fe80::1]/");
            assert!(result.is_err(), "IPv6 link-local should be rejected");
        });
    }

    #[test]
    #[serial(outbound_policy)]
    fn validate_sync_deny_private_rejects_unknown_scheme() {
        with_policy(OutboundPolicy::DenyPrivate, || {
            let result = validate_outbound_url_sync("ftp://example.com/");
            assert!(result.is_err(), "ftp:// scheme should be rejected");
            let err = result.unwrap_err().to_string();
            assert!(err.contains("scheme"), "error should mention 'scheme': {err}");
        });
    }

    #[test]
    #[serial(outbound_policy)]
    fn validate_sync_allowlist_accepts_exact_origin() {
        let allowed = vec![Url::parse("https://api.openai.com").expect("openai URL should be valid")];
        with_policy(OutboundPolicy::Allowlist(allowed), || {
            let result = validate_outbound_url_sync("https://api.openai.com/v1/chat/completions");
            assert!(result.is_ok(), "same-origin with different path should pass");
        });
    }

    #[test]
    #[serial(outbound_policy)]
    fn validate_sync_allowlist_rejects_other_host() {
        let allowed = vec![Url::parse("https://api.openai.com").expect("openai URL should be valid")];
        with_policy(OutboundPolicy::Allowlist(allowed), || {
            let result = validate_outbound_url_sync("https://api.anthropic.com/");
            assert!(result.is_err(), "different host should be rejected");
        });
    }

    #[test]
    #[serial(outbound_policy)]
    fn validate_sync_allowlist_requires_exact_scheme_host_and_effective_port() {
        let allowed = vec![Url::parse("https://api.example.com").expect("allowlist URL")];
        with_policy(OutboundPolicy::Allowlist(allowed), || {
            assert!(validate_outbound_url_sync("https://api.example.com:443/v1").is_ok());
            for rejected in [
                "http://api.example.com/v1",
                "https://other.example.com/v1",
                "https://api.example.com:8443/v1",
            ] {
                assert!(
                    validate_outbound_url_sync(rejected).is_err(),
                    "allowlist must reject a different origin: {rejected}"
                );
            }
        });
    }

    #[test]
    #[serial(outbound_policy)]
    fn validate_sync_private_host_exceptions_preserve_public_hosts() {
        let allowed = vec![
            "llm.internal".into(),
            ".models.internal".into(),
            "169.254.169.254".into(),
        ];
        with_policy(OutboundPolicy::DenyPrivateExceptHosts(allowed), || {
            for accepted in [
                "http://llm.internal:11434/v1",
                "https://gpu.models.internal:8443/v1",
                "http://169.254.169.254/latest/meta-data/",
            ] {
                assert!(
                    validate_outbound_url_sync(accepted).is_ok(),
                    "allowlisted host rejected: {accepted}"
                );
            }
            assert!(
                validate_outbound_url_sync("https://public.example.com/v1").is_ok(),
                "public hosts must remain available when private-host exceptions are configured"
            );
            for rejected in ["http://169.254.169.253/latest/meta-data/", "http://127.0.0.1:11434/v1"] {
                assert!(
                    validate_outbound_url_sync(rejected).is_err(),
                    "unlisted private host accepted: {rejected}"
                );
            }
        });
    }

    #[test]
    #[serial(outbound_policy)]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    fn redirect_validation_rejects_cross_origin_under_deny_private() {
        with_policy(OutboundPolicy::DenyPrivate, || {
            let previous = Url::parse("https://api.example.com/v1/chat").expect("previous URL");
            let next = Url::parse("https://cdn.example.net/v1/chat").expect("next URL");
            let result = validate_redirect(Some(&previous), &next, false, None);
            assert!(
                matches!(result, Err(LiterLlmError::OutboundForbidden { .. })),
                "active policies must reject cross-origin redirects that could leak custom auth headers"
            );
        });
    }

    #[test]
    #[serial(outbound_policy)]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    fn redirect_validation_allows_same_origin_under_deny_private() {
        with_policy(OutboundPolicy::DenyPrivate, || {
            let previous = Url::parse("https://api.example.com/v1/chat").expect("previous URL");
            let next = Url::parse("https://api.example.com/v2/chat").expect("next URL");
            assert!(validate_redirect(Some(&previous), &next, false, None).is_ok());
        });
    }

    #[test]
    #[serial(outbound_policy)]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    fn credential_free_redirect_still_rejects_private_target() {
        with_policy(OutboundPolicy::DenyPrivate, || {
            let previous = Url::parse("https://github.com/example/catalog.json").expect("previous URL");
            let next = Url::parse("http://169.254.169.254/catalog.json").expect("next URL");
            let result = validate_redirect(Some(&previous), &next, true, None);
            assert!(
                matches!(result, Err(LiterLlmError::OutboundForbidden { .. })),
                "credential-free redirects must still validate the target policy"
            );
        });
    }

    #[test]
    #[serial(outbound_policy)]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    fn credential_free_redirect_rejects_https_to_http_downgrade_when_policy_is_off() {
        with_policy(OutboundPolicy::Off, || {
            let previous = Url::parse("https://github.com/example/catalog.json").expect("previous URL");
            let next = Url::parse("http://release-assets.example.com/catalog.json").expect("next URL");
            let result = validate_redirect(Some(&previous), &next, true, None);
            assert!(
                matches!(result, Err(LiterLlmError::OutboundForbidden { .. })),
                "catalog redirects must never downgrade transport security"
            );
        });
    }

    #[test]
    #[serial(outbound_policy)]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    fn resolver_allowlist_accepts_private_address_after_origin_check() {
        let origin = Url::parse("http://internal-llm:8000").expect("valid origin");
        let policy = OutboundPolicy::Allowlist(vec![origin]);
        with_policy(policy.clone(), || {
            assert!(validate_outbound_url_sync("http://internal-llm:8000/v1/embeddings").is_ok());
            for denied in [
                "http://other-service:8000/v1/embeddings",
                "http://internal-llm:8001/v1/embeddings",
                "https://internal-llm:8000/v1/embeddings",
            ] {
                assert!(matches!(
                    validate_outbound_url_sync(denied),
                    Err(LiterLlmError::OutboundForbidden { .. })
                ));
            }
            let addrs = [
                "172.18.0.2:8000".parse().expect("private IPv4"),
                "[fd00::2]:8000".parse().expect("private IPv6"),
                "[::1]:8000".parse().expect("loopback IPv6"),
                "[fe80::2]:8000".parse().expect("link-local IPv6"),
            ];
            assert!(resolver_impl::validate_addrs(&policy, "internal-llm", &addrs, &[]).is_ok());
        });
    }

    #[test]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    fn resolver_allowlist_rejects_unlisted_private_addresses() {
        let policy = OutboundPolicy::Allowlist(vec![Url::parse("http://internal-llm:8000").expect("origin")]);
        for host in ["other-service", "internal-llm.attacker.invalid", "internal-llm."] {
            for address in ["172.18.0.2:0", "[fd00::2]:0", "[::1]:0", "169.254.169.254:0"] {
                let error = resolver_impl::validate_addrs(&policy, host, &[address.parse().expect("address")], &[])
                    .expect_err("unlisted hostname must not bypass private-address filtering");
                assert!(matches!(
                    error.downcast_ref::<LiterLlmError>(),
                    Some(LiterLlmError::OutboundForbidden { .. })
                ));
            }
        }
    }

    #[test]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    fn resolver_host_allowlist_rechecks_suffix_before_private_address() {
        let policy = OutboundPolicy::DenyPrivateExceptHosts(vec![".models.internal".into()]);
        let private = [
            "172.18.0.2:0".parse().expect("private address"),
            "192.0.2.1:0".parse().expect("reserved address"),
            "[64:ff9b::a9fe:a9fe]:0".parse().expect("NAT64 metadata"),
        ];
        assert!(resolver_impl::validate_addrs(&policy, "gpu.models.internal", &private, &[]).is_ok());
        assert!(resolver_impl::validate_addrs(&policy, "models.internal.attacker.invalid", &private, &[]).is_err());
    }

    #[test]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    fn resolver_deny_private_still_rejects_private_address() {
        let addrs = [
            "172.18.0.2:8000".parse().expect("private IPv4"),
            "[fd00::2]:8000".parse().expect("private IPv6"),
            "[::1]:8000".parse().expect("loopback IPv6"),
            "[fe80::2]:8000".parse().expect("link-local IPv6"),
            "0.1.2.3:8000".parse().expect("this-network IPv4"),
            "192.0.2.1:8000".parse().expect("reserved IPv4"),
            "[64:ff9b::a9fe:a9fe]:8000".parse().expect("NAT64 metadata"),
            "[2002:a9fe:a9fe::1]:8000".parse().expect("6to4 metadata"),
        ];
        for address in addrs {
            let error = resolver_impl::validate_addrs(&OutboundPolicy::DenyPrivate, "private-service", &[address], &[])
                .expect_err("DenyPrivate must reject private DNS results");
            assert!(matches!(
                error.downcast_ref::<LiterLlmError>(),
                Some(LiterLlmError::OutboundForbidden { .. })
            ));
        }
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    async fn configured_builder_allows_allowlisted_private_hostname() {
        let target = OneShotServer::start(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}".to_string(),
        );
        let target_url = format!("http://localhost:{}/v1/models", target.address.port());
        set_outbound_policy(OutboundPolicy::Allowlist(vec![
            Url::parse(&target_url).expect("allowlisted origin"),
        ]));
        let client = configure_outbound_client_builder(reqwest::Client::builder(), None)
            .build()
            .expect("guarded client");
        let result = crate::http::request::get_json_raw(&client, &target_url, None, &[], 0).await;
        set_outbound_policy(OutboundPolicy::Off);
        assert_eq!(
            result.expect("allowlisted private hostname must be reachable"),
            serde_json::json!({})
        );
        assert!(target.finish(), "allowlisted target must receive a request");
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    async fn configured_builder_direct_request_checks_private_hostname_membership() {
        for allow_target in [false, true] {
            let target = OneShotServer::start("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_string());
            let target_url = format!("http://localhost:{}/", target.address.port());
            let allowed_url = if allow_target {
                target_url.as_str()
            } else {
                "http://allowed.invalid:8000"
            };
            set_outbound_policy(OutboundPolicy::Allowlist(vec![
                Url::parse(allowed_url).expect("allowlisted origin"),
            ]));
            let client = configure_outbound_client_builder(reqwest::Client::builder(), None)
                .build()
                .expect("guarded client");
            // Exercise the exported builder without the URL-validating request wrapper.
            let result = client.get(&target_url).send().await;
            set_outbound_policy(OutboundPolicy::Off);
            let received = target.finish();
            if allow_target {
                assert_eq!(result.expect("allowlisted hostname must be reachable").status(), 200);
                assert!(received, "allowlisted target must receive a request");
            } else {
                let error = LiterLlmError::from(result.expect_err("unlisted localhost must be blocked"));
                assert!(matches!(error, LiterLlmError::OutboundForbidden { .. }));
                assert!(!received, "unlisted target must not receive a request");
            }
        }
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    async fn allowlisted_private_origin_never_follows_cross_origin_redirect() {
        let target = OneShotServer::start("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_string());
        let target_url = format!("http://localhost:{}/done", target.address.port());
        let source = OneShotServer::start(format!(
            "HTTP/1.1 302 Found\r\nLocation: {target_url}\r\nContent-Length: 0\r\n\r\n"
        ));
        let source_url = format!("http://localhost:{}/start", source.address.port());
        set_outbound_policy(OutboundPolicy::Allowlist(vec![
            Url::parse(&source_url).expect("source origin"),
            Url::parse(&target_url).expect("target origin"),
        ]));
        let client = configure_outbound_client_builder(reqwest::Client::builder(), None)
            .build()
            .expect("guarded client");
        let result = crate::http::request::get_json_raw(&client, &source_url, None, &[], 0).await;
        set_outbound_policy(OutboundPolicy::Off);
        assert!(matches!(result, Err(LiterLlmError::ServerError { status: 302, .. })));
        assert!(source.finish(), "allowed private source must receive the request");
        assert!(!target.finish(), "different-origin target must not receive the request");
    }

    #[test]
    #[serial(outbound_policy)]
    fn allowlist_still_rejects_literal_private_addresses() {
        for url in ["http://127.0.0.1:8000", "http://[::1]:8000"] {
            with_policy(
                OutboundPolicy::Allowlist(vec![Url::parse(url).expect("origin")]),
                || {
                    assert!(matches!(
                        validate_outbound_url_sync(url),
                        Err(LiterLlmError::OutboundForbidden { .. })
                    ));
                },
            );
        }
        // ~keep The metadata endpoint is the one private literal an allowlist keeps
        // ~keep reachable: AWS credential resolution has no other route to it.
        let metadata = "http://169.254.169.254";
        with_policy(
            OutboundPolicy::Allowlist(vec![Url::parse(metadata).expect("origin")]),
            || {
                assert!(
                    validate_outbound_url_sync(metadata).is_ok(),
                    "the well-known metadata literal must stay reachable under an allowlist"
                );
            },
        );
    }

    #[test]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    fn guarded_resolver_rejects_private_connection_address() {
        let addresses = [SocketAddr::from(([127, 0, 0, 1], 443))];
        let result = resolver_impl::validate_addrs(&OutboundPolicy::DenyPrivate, "api.example.com", &addresses, &[]);
        assert!(
            result.is_err(),
            "connection-time DNS results must reject private addresses"
        );
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    async fn configured_builder_rejects_private_hostname_resolution() {
        let target = OneShotServer::start(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}".to_string(),
        );
        let target_url = format!("http://localhost:{}/", target.address.port());
        set_outbound_policy(OutboundPolicy::DenyPrivate);
        let client = configure_outbound_client_builder(reqwest::Client::builder(), None)
            .build()
            .expect("guarded client");

        let result = client.get(&target_url).send().await;
        set_outbound_policy(OutboundPolicy::Off);

        let error = LiterLlmError::from(result.expect_err("guarded builder must reject localhost DNS"));
        assert!(
            matches!(error, LiterLlmError::OutboundForbidden { .. }),
            "resolver policy failures must preserve OutboundForbidden: {error:?}"
        );
        assert!(!target.finish(), "a DNS-blocked target must not receive a request");
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    async fn credential_free_client_allows_policy_checked_cross_origin_redirect() {
        let target = OneShotServer::start(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}".to_string(),
        );
        let target_url = format!("http://catalog-assets.test:{}/catalog.json", target.address.port());
        let source = OneShotServer::start(format!(
            "HTTP/1.1 302 Found\r\nLocation: {target_url}\r\nContent-Length: 0\r\n\r\n"
        ));
        let source_url = format!("http://catalog-origin.test:{}/catalog.json", source.address.port());
        set_outbound_policy(OutboundPolicy::Allowlist(vec![
            Url::parse(&source_url).expect("source allowlist URL"),
            Url::parse(&target_url).expect("target allowlist URL"),
        ]));
        let client = reqwest::Client::builder()
            .resolve("catalog-origin.test", source.address)
            .resolve("catalog-assets.test", target.address)
            .redirect(outbound_redirect_policy(true, None))
            .build()
            .expect("credential-free redirect client");

        let result = crate::http::request::get_json_raw(&client, &source_url, None, &[], 0).await;
        set_outbound_policy(OutboundPolicy::Off);

        assert_eq!(result.expect("allowlisted catalog redirect"), serde_json::json!({}));
        assert!(source.finish(), "catalog origin must receive the initial request");
        assert!(
            target.finish(),
            "catalog asset origin must receive the redirected request"
        );
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    async fn redirect_policy_failure_is_outbound_forbidden_and_not_retried() {
        let target = OneShotServer::start(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}".to_string(),
        );
        let target_url = format!("http://blocked.test:{}/done", target.address.port());
        let source = OneShotServer::start(format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {target_url}\r\nContent-Length: 0\r\n\r\n"
        ));
        let source_url = format!("http://allowed.test:{}/start", source.address.port());
        set_outbound_policy(OutboundPolicy::Allowlist(vec![
            Url::parse(&source_url).expect("source allowlist URL"),
        ]));
        let client = reqwest::Client::builder()
            .resolve("allowed.test", source.address)
            .resolve("blocked.test", target.address)
            .redirect(outbound_redirect_policy(false, None))
            .build()
            .expect("redirect test client");
        let transport = crate::http::transport::ReqwestTransport::new(client);
        let request = crate::http::request::build_request(
            http::Method::POST,
            &source_url,
            crate::http::request::RequestHeaders {
                auth: Some(("authorization", "Bearer secret-token")),
                extra: &[("x-api-key", "secret-api-key")],
                request_headers: &[],
                defaults: &[],
            },
            None,
            bytes::Bytes::from_static(b"secret request body"),
        )
        .expect("build the redirect request");
        let result = crate::http::request::with_retry(&transport, request, 3).await;
        set_outbound_policy(OutboundPolicy::Off);

        assert!(
            matches!(result, Err(LiterLlmError::OutboundForbidden { .. })),
            "redirect policy errors must preserve their classification: {result:?}"
        );
        assert!(
            source.finish(),
            "allowed source must receive exactly the initial request"
        );
        assert!(!target.finish(), "blocked redirect target must not receive a request");
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    async fn authenticated_client_never_follows_redirects_when_policy_is_off() {
        let target = OneShotServer::start("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_string());
        let target_url = format!("http://target.test:{}/done", target.address.port());
        let source = OneShotServer::start(format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {target_url}\r\nContent-Length: 0\r\n\r\n"
        ));
        let source_url = format!("http://source.test:{}/start", source.address.port());
        set_outbound_policy(OutboundPolicy::Off);
        let client = configure_outbound_client_builder(
            reqwest::Client::builder()
                .resolve("source.test", source.address)
                .resolve("target.test", target.address),
            None,
        )
        .build()
        .expect("authenticated client");

        let response = client
            .post(source_url)
            .header("authorization", "Bearer secret-token")
            .body("secret prompt")
            .send()
            .await
            .expect("redirect response");

        assert_eq!(response.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
        assert!(source.finish(), "source must receive the initial request");
        assert!(!target.finish(), "redirect target must not receive credentials or body");
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    async fn redirect_policy_rejects_allowed_to_unallowed_public_origin() {
        let target = OneShotServer::start(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}".to_string(),
        );
        let target_url = format!("http://unallowed.test:{}/done", target.address.port());
        let source = OneShotServer::start(format!(
            "HTTP/1.1 302 Found\r\nLocation: {target_url}\r\nContent-Length: 0\r\n\r\n"
        ));
        let source_url = format!("http://allowed.test:{}/start", source.address.port());
        set_outbound_policy(OutboundPolicy::Allowlist(vec![
            Url::parse(&source_url).expect("source allowlist URL"),
        ]));
        let client = reqwest::Client::builder()
            .resolve("allowed.test", source.address)
            .resolve("unallowed.test", target.address)
            .redirect(outbound_redirect_policy(false, None))
            .build()
            .expect("redirect test client");

        let result = crate::http::request::get_json_raw(&client, &source_url, None, &[], 0).await;
        set_outbound_policy(OutboundPolicy::Off);

        assert!(result.is_err(), "redirect outside the allowlist must fail");
        assert!(source.finish(), "allowed source must receive the initial request");
        assert!(!target.finish(), "unallowed redirect target must not receive a request");
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    async fn redirect_policy_rejects_allowed_to_private_origin() {
        let target = OneShotServer::start(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}".to_string(),
        );
        let target_url = format!("http://127.0.0.1:{}/done", target.address.port());
        let source = OneShotServer::start(format!(
            "HTTP/1.1 302 Found\r\nLocation: {target_url}\r\nContent-Length: 0\r\n\r\n"
        ));
        let source_url = format!("http://allowed.test:{}/start", source.address.port());
        set_outbound_policy(OutboundPolicy::Allowlist(vec![
            Url::parse(&source_url).expect("source allowlist URL"),
        ]));
        let client = reqwest::Client::builder()
            .resolve("allowed.test", source.address)
            .redirect(outbound_redirect_policy(false, None))
            .build()
            .expect("redirect test client");

        let result = crate::http::request::get_json_raw(&client, &source_url, None, &[], 0).await;
        set_outbound_policy(OutboundPolicy::Off);

        assert!(result.is_err(), "redirect into private address space must fail");
        assert!(source.finish(), "allowed source must receive the initial request");
        assert!(!target.finish(), "private redirect target must not receive a request");
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn validate_async_off_passes_everything() {
        set_outbound_policy(OutboundPolicy::Off);
        assert!(validate_outbound_url("http://127.0.0.1/").await.is_ok());
        assert!(validate_outbound_url("http://169.254.169.254/").await.is_ok());
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn validate_async_deny_private_rejects_loopback() {
        set_outbound_policy(OutboundPolicy::DenyPrivate);
        let result = validate_outbound_url("http://127.0.0.1/").await;
        set_outbound_policy(OutboundPolicy::Off);
        assert!(result.is_err(), "loopback should be rejected by DenyPrivate");
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn validate_async_deny_private_exempts_the_metadata_ip() {
        set_outbound_policy(OutboundPolicy::DenyPrivate);
        let result = validate_outbound_url("http://169.254.169.254/").await;
        set_outbound_policy(OutboundPolicy::Off);
        assert!(
            result.is_ok(),
            "the well-known metadata literal must stay reachable for credentials"
        );
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn validate_async_deny_private_rejects_ula() {
        set_outbound_policy(OutboundPolicy::DenyPrivate);
        let result = validate_outbound_url("http://[fc00::1]/").await;
        set_outbound_policy(OutboundPolicy::Off);
        assert!(result.is_err(), "ULA address should be rejected");
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn validate_async_deny_private_rejects_link_local_v6() {
        set_outbound_policy(OutboundPolicy::DenyPrivate);
        let result = validate_outbound_url("http://[fe80::1]/").await;
        set_outbound_policy(OutboundPolicy::Off);
        assert!(result.is_err(), "IPv6 link-local should be rejected");
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn validate_async_deny_private_rejects_unknown_scheme() {
        set_outbound_policy(OutboundPolicy::DenyPrivate);
        let result = validate_outbound_url("ftp://example.com/").await;
        set_outbound_policy(OutboundPolicy::Off);
        assert!(result.is_err(), "ftp:// scheme should be rejected");
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn validate_async_allowlist_accepts_exact_origin() {
        let allowed = vec![Url::parse("https://api.openai.com").expect("openai URL should be valid")];
        set_outbound_policy(OutboundPolicy::Allowlist(allowed));
        let result = validate_outbound_url("https://api.openai.com/v1/chat/completions").await;
        set_outbound_policy(OutboundPolicy::Off);
        assert!(result.is_ok(), "same-origin with different path should pass");
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn validate_async_allowlist_rejects_other_host() {
        let allowed = vec![Url::parse("https://api.openai.com").expect("openai URL should be valid")];
        set_outbound_policy(OutboundPolicy::Allowlist(allowed));
        let result = validate_outbound_url("https://api.anthropic.com/").await;
        set_outbound_policy(OutboundPolicy::Off);
        assert!(result.is_err(), "different host should be rejected");
    }
}
