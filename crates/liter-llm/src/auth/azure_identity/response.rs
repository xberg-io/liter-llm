//! Parsing of the managed identity and App Service identity token responses.
//!
//! The absolute `expires_on` is authoritative: IMDS may return a token it issued
//! earlier, so `expires_in` can overstate the remaining lifetime. A value that is
//! already past is rejected rather than cached.

use bytes::Bytes;
use secrecy::SecretString;

use super::{CachedToken, auth_error, send_auth_request, unix_timestamp_secs};
use crate::error::LiterLlmError;
use crate::http::transport::HttpTransport;

/// Minimal deserialization of the managed identity token response.
#[derive(serde::Deserialize)]
struct ManagedIdentityResponse {
    access_token: String,
    #[serde(default)]
    expires_in: Option<FlexibleNumber>,
    #[serde(default, deserialize_with = "deserialize_present")]
    expires_on: Option<Option<FlexibleNumber>>,
}

/// Keep an absent field (`None`) distinct from an explicit `null` (`Some(None)`).
///
/// The `expires_in` fallback is reserved for an absent `expires_on`; a null is
/// a malformed response.
fn deserialize_present<'de, D>(deserializer: D) -> Result<Option<Option<FlexibleNumber>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    <Option<FlexibleNumber> as serde::Deserialize>::deserialize(deserializer).map(Some)
}

/// A numeric field that Azure returns as either a number or a string.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum FlexibleNumber {
    Number(u64),
    Text(String),
}

impl FlexibleNumber {
    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(value) => Some(*value),
            Self::Text(value) => value.parse().ok(),
        }
    }

    /// Epoch seconds, from a number, a numeric string or an offset date-time.
    fn as_epoch_secs(&self) -> Option<u64> {
        match self {
            Self::Number(value) => Some(*value),
            Self::Text(value) => value.parse().ok().or_else(|| epoch_secs_from_datetime(value)),
        }
    }
}

/// Parse an offset date-time, the form some App Service endpoints return for
/// `expires_on`, into epoch seconds.
fn epoch_secs_from_datetime(value: &str) -> Option<u64> {
    let value = value.trim();
    // ~keep The endpoint separates the date and time with a space; RFC 3339 uses `T`.
    let normalized = value.replacen(' ', "T", 1);
    let candidate = if value.contains('T') {
        value
    } else {
        normalized.as_str()
    };
    let timestamp: jiff::Timestamp = candidate.parse().ok()?;
    u64::try_from(timestamp.as_second()).ok()
}

pub(super) async fn managed_identity_token(
    transport: &dyn HttpTransport,
    request: http::Request<Bytes>,
    source: &str,
) -> Result<CachedToken, LiterLlmError> {
    let (status, _headers, body) = send_auth_request(transport, request, source).await?;
    if !status.is_success() {
        return Err(auth_error(format!("{source} token request returned {status}: {body}")));
    }
    parse_managed_identity_response(&body, source)
}

pub(super) fn parse_managed_identity_response(body: &str, source: &str) -> Result<CachedToken, LiterLlmError> {
    let parsed: ManagedIdentityResponse = serde_json::from_str(body)
        .map_err(|error| auth_error(format!("{source} token response parse error: {error}")))?;
    let expires_in = parsed.expires_in.as_ref().and_then(FlexibleNumber::as_u64);
    // ~keep A present `expires_on` must parse: falling back to the relative lifetime
    // ~keep could cache a token the endpoint already considers near-expiry.
    let expires_on = match parsed.expires_on {
        Some(Some(value)) => Some(
            value
                .as_epoch_secs()
                .ok_or_else(|| auth_error(format!("{source} token response has an invalid expires_on")))?,
        ),
        Some(None) => return Err(auth_error(format!("{source} token response has a null expires_on"))),
        None => None,
    };
    // ~keep IMDS may return a token it issued earlier, so `expires_in` can overstate
    // ~keep the lifetime. The absolute `expires_on` is authoritative when present.
    let now = unix_timestamp_secs();
    let expires_at = match (expires_on, expires_in) {
        (Some(expires_on), _) => expires_on,
        (None, Some(seconds)) => CachedToken::expiry_after(seconds),
        (None, None) => return Err(auth_error(format!("{source} token response has no expiry"))),
    };
    if expires_at <= now {
        return Err(auth_error(format!("{source} token response is already expired")));
    }
    Ok(CachedToken::new(SecretString::from(parsed.access_token), expires_at))
}
