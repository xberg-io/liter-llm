//! AWS STS Web Identity credential provider for Bedrock.
//!
//! Exchanges a web identity token (JWT from a file) for temporary AWS
//! credentials via the STS `AssumeRoleWithWebIdentity` API.  This is the
//! standard authentication flow for EKS pods using IAM Roles for Service
//! Accounts (IRSA) and for other OIDC federation scenarios.
//!
//! Credentials are cached and refreshed automatically when they are within
//! 5 minutes of expiry.  The cache lifetime is the `Expiration` returned by
//! STS, not the requested duration: a role session limit shorter than the
//! request still refreshes on time.
//!
//! # Environment variables
//!
//! | Variable | Description |
//! |----------|-------------|
//! | `AWS_ROLE_ARN` | ARN of the IAM role to assume |
//! | `AWS_WEB_IDENTITY_TOKEN_FILE` | Path to a file containing the OIDC JWT |
//! | `AWS_ROLE_SESSION_NAME` | Session name (defaults to `liter-llm-session`) |
//! | `AWS_ROLE_DURATION_SECONDS` | Session duration to request; omitted by default so STS uses the role default |
//! | `AWS_REGION` or `AWS_DEFAULT_REGION` | AWS region (defaults to `us-east-1`) |

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use secrecy::SecretString;
use tokio::sync::RwLock;

use super::{Credential, CredentialContext, CredentialProvider};
use crate::client::BoxFuture;
use crate::error::LiterLlmError;

/// Default session name when `AWS_ROLE_SESSION_NAME` is not set.
const DEFAULT_SESSION_NAME: &str = "liter-llm-session";

/// Default AWS region when neither `AWS_REGION` nor `AWS_DEFAULT_REGION` is set.
const DEFAULT_REGION: &str = "us-east-1";

/// Minimum remaining lifetime before cached credentials are considered expired.
const EXPIRY_BUFFER_SECS: u64 = 300;

/// Cached temporary credentials.
pub(crate) struct CachedCredentials {
    pub(crate) access_key_id: SecretString,
    pub(crate) secret_access_key: SecretString,
    pub(crate) session_token: SecretString,
    pub(crate) acquired_at: Instant,
    pub(crate) expires_in_secs: u64,
}

impl CachedCredentials {
    /// Returns `true` if the credentials are still valid with the safety buffer.
    fn is_valid(&self) -> bool {
        let elapsed = self.acquired_at.elapsed().as_secs();
        elapsed + EXPIRY_BUFFER_SECS < self.expires_in_secs
    }
}

/// AWS STS Web Identity credential provider.
///
/// Reads a JWT from a token file, sends it to the STS
/// `AssumeRoleWithWebIdentity` endpoint, and returns temporary AWS credentials
/// suitable for SigV4 signing.
pub struct WebIdentityCredentialProvider {
    role_arn: String,
    token_file: PathBuf,
    session_name: String,
    region: String,
    endpoint: Option<String>,
    duration_seconds: Option<u64>,
    cached: RwLock<Option<CachedCredentials>>,
    http_client: Option<reqwest::Client>,
}

impl WebIdentityCredentialProvider {
    /// Create a new provider with explicit parameters.
    #[must_use]
    pub fn new(
        role_arn: impl Into<String>,
        token_file: impl Into<PathBuf>,
        session_name: impl Into<String>,
        region: impl Into<String>,
    ) -> Self {
        Self {
            role_arn: role_arn.into(),
            token_file: token_file.into(),
            session_name: session_name.into(),
            region: region.into(),
            endpoint: None,
            duration_seconds: None,
            cached: RwLock::new(None),
            http_client: None,
        }
    }

    /// Create a provider from standard AWS environment variables.
    ///
    /// # Errors
    ///
    /// Returns [`LiterLlmError::Authentication`] if `AWS_ROLE_ARN` or
    /// `AWS_WEB_IDENTITY_TOKEN_FILE` are not set.
    pub fn from_env() -> Result<Self, LiterLlmError> {
        let role_arn = env_var_required("AWS_ROLE_ARN")?;
        let token_file = env_var_required("AWS_WEB_IDENTITY_TOKEN_FILE")?;

        let session_name = std::env::var("AWS_ROLE_SESSION_NAME").unwrap_or_else(|_| DEFAULT_SESSION_NAME.to_owned());

        let region = crate::provider::non_blank_env("AWS_REGION")
            .or_else(|| crate::provider::non_blank_env("AWS_DEFAULT_REGION"))
            .unwrap_or_else(|| DEFAULT_REGION.to_owned());

        let mut provider = Self::new(role_arn, token_file, session_name, region);
        if let Some(seconds) = std::env::var("AWS_ROLE_DURATION_SECONDS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|seconds| *seconds > 0)
        {
            provider.duration_seconds = Some(seconds);
        }

        Ok(provider)
    }

    /// Override the STS endpoint.
    ///
    /// Intended for tests and private STS deployments.  The default is
    /// `https://sts.{region}.amazonaws.com/`.
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }

    /// Request a specific session duration.
    ///
    /// By default no `DurationSeconds` is sent, so STS applies the role's own
    /// maximum.  Set this only when the role allows the requested duration.
    #[must_use]
    pub fn with_duration_seconds(mut self, seconds: u64) -> Self {
        self.duration_seconds = (seconds > 0).then_some(seconds);
        self
    }

    /// Override the HTTP client used for STS requests.
    ///
    /// This is a trusted transport override; policy-aware callers should use
    /// [`crate::provider::configure_outbound_client_builder`].
    #[must_use]
    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = Some(client);
        self
    }

    /// The form body of the `AssumeRoleWithWebIdentity` exchange.
    fn web_identity_form(&self, token: &str) -> Vec<(&'static str, String)> {
        let mut form = vec![
            ("Action", "AssumeRoleWithWebIdentity".to_owned()),
            ("Version", "2011-06-15".to_owned()),
            ("RoleArn", self.role_arn.clone()),
            ("RoleSessionName", self.session_name.clone()),
            ("WebIdentityToken", token.to_owned()),
        ];
        if let Some(duration) = self.duration_seconds {
            form.push(("DurationSeconds", duration.to_string()));
        }
        form
    }

    /// Read the web identity token from the token file and exchange it for
    /// temporary AWS credentials.
    pub(crate) async fn fetch_credentials(
        &self,
        policy: Option<&Arc<crate::provider::OutboundPolicy>>,
    ) -> Result<CachedCredentials, LiterLlmError> {
        let token = tokio::fs::read_to_string(&self.token_file)
            .await
            .map_err(|e| LiterLlmError::Authentication {
                message: format!(
                    "failed to read web identity token file {}: {e}",
                    self.token_file.display()
                ),
                status: 401,
                upstream: None,
            })?;
        let token = token.trim();

        validate_region(&self.region)?;
        let url = self
            .endpoint
            .clone()
            .unwrap_or_else(|| format!("https://sts.{}.amazonaws.com/", self.region));
        crate::provider::validate_outbound_url_for(&url, policy.map(|policy| policy.as_ref())).await?;
        let http_client = match &self.http_client {
            Some(client) => client.clone(),
            None => crate::provider::authenticated_outbound_client_for(policy)?,
        };

        let form = self.web_identity_form(token);

        let resp = http_client
            .post(&url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .form(&form)
            .send()
            .await
            .map_err(|e| {
                crate::provider::outbound_forbidden_from_reqwest(&e).unwrap_or_else(|| LiterLlmError::Authentication {
                    message: format!("STS AssumeRoleWithWebIdentity request failed: {e}"),
                    status: 401,
                    upstream: None,
                })
            })?;

        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp.text().await.map_err(|e| LiterLlmError::Authentication {
            message: format!("STS response unreadable: {e}"),
            status: 401,
            upstream: None,
        })?;

        if !status.is_success() {
            return Err(crate::http::request::auth_reply_error(
                "bedrock",
                status,
                &body,
                &headers,
                &[token],
                format!("STS AssumeRoleWithWebIdentity returned {status}: {body}"),
            ));
        }

        let (creds, expires_in_secs) = validate_sts_reply(status, &body, &headers, token)?;

        Ok(CachedCredentials {
            access_key_id: SecretString::from(creds.access_key_id),
            secret_access_key: SecretString::from(creds.secret_access_key),
            session_token: SecretString::from(creds.session_token),
            acquired_at: Instant::now(),
            expires_in_secs,
        })
    }
}

fn validate_region(region: &str) -> Result<(), LiterLlmError> {
    let valid = !region.is_empty()
        && region.len() <= 63
        && !region.starts_with('-')
        && !region.ends_with('-')
        && region
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && region.bytes().filter(|byte| *byte == b'-').count() >= 2;
    if valid {
        return Ok(());
    }
    Err(LiterLlmError::OutboundForbidden {
        url: format!("aws-region:{region}"),
        reason: "AWS region must contain only lowercase ASCII letters, digits, and interior hyphens".into(),
    })
}

impl CredentialProvider for WebIdentityCredentialProvider {
    fn resolve(&self) -> BoxFuture<'_, crate::error::Result<Credential>> {
        Box::pin(self.resolve_with(None))
    }

    fn resolve_for<'a>(&'a self, context: CredentialContext<'a>) -> BoxFuture<'a, crate::error::Result<Credential>> {
        Box::pin(async move { self.resolve_with(context.outbound_policy()).await })
    }
}

impl WebIdentityCredentialProvider {
    async fn resolve_with(
        &self,
        policy: Option<&Arc<crate::provider::OutboundPolicy>>,
    ) -> Result<Credential, LiterLlmError> {
        {
            let guard = self.cached.read().await;
            if let Some(ref cached) = *guard
                && cached.is_valid()
            {
                return Ok(Credential::AwsCredentials {
                    access_key_id: cached.access_key_id.clone(),
                    secret_access_key: cached.secret_access_key.clone(),
                    session_token: Some(cached.session_token.clone()),
                });
            }
        }

        let mut guard = self.cached.write().await;

        if let Some(ref cached) = *guard
            && cached.is_valid()
        {
            return Ok(Credential::AwsCredentials {
                access_key_id: cached.access_key_id.clone(),
                secret_access_key: cached.secret_access_key.clone(),
                session_token: Some(cached.session_token.clone()),
            });
        }

        let fresh = self.fetch_credentials(policy).await?;
        let credential = Credential::AwsCredentials {
            access_key_id: fresh.access_key_id.clone(),
            secret_access_key: fresh.secret_access_key.clone(),
            session_token: Some(fresh.session_token.clone()),
        };
        *guard = Some(fresh);

        Ok(credential)
    }
}

/// Parsed STS temporary credentials.
#[derive(Debug)]
struct StsCredentials {
    access_key_id: String,
    secret_access_key: String,
    session_token: String,
    expiration: String,
}

/// Validate an HTTP 200 STS reply, keeping its detail on any failure.
fn validate_sts_reply(
    status: reqwest::StatusCode,
    body: &str,
    headers: &reqwest::header::HeaderMap,
    token: &str,
) -> Result<(StsCredentials, u64), LiterLlmError> {
    let creds = parse_sts_response(body).map_err(|err| {
        let message = match &err {
            LiterLlmError::Authentication { message, .. } => message.clone(),
            other => other.to_string(),
        };
        sts_validation_error(status, body, headers, token, None, message)
    })?;
    let expires_in_secs = super::aws_expiry::remaining_secs(&creds.expiration).ok_or_else(|| {
        sts_validation_error(
            status,
            body,
            headers,
            token,
            Some(&creds),
            format!(
                "STS AssumeRoleWithWebIdentity returned an unusable Expiration: {}",
                creds.expiration
            ),
        )
    })?;
    Ok((creds, expires_in_secs))
}

/// Turn a reply that arrived with HTTP 200 but failed validation into an auth error.
///
/// The body is retained with every credential value redacted, including the values
/// already present in a partially parsed reply.
fn sts_validation_error(
    status: reqwest::StatusCode,
    body: &str,
    headers: &reqwest::header::HeaderMap,
    token: &str,
    creds: Option<&StsCredentials>,
    message: String,
) -> LiterLlmError {
    let values = sts_credential_values(body);
    let mut sensitive: Vec<&str> = values.iter().map(String::as_str).collect();
    sensitive.push(token);
    if let Some(creds) = creds {
        sensitive.push(creds.access_key_id.as_str());
        sensitive.push(creds.secret_access_key.as_str());
        sensitive.push(creds.session_token.as_str());
    }
    crate::http::request::auth_reply_error("bedrock", status, body, headers, &sensitive, message)
}

/// Credential values an STS reply may carry, for redaction before the body is stored.
///
/// The scan does not depend on a successful parse: a partial reply can already carry
/// a credential element.
fn sts_credential_values(xml: &str) -> Vec<String> {
    ["AccessKeyId", "SecretAccessKey", "SessionToken"]
        .into_iter()
        .filter_map(|tag| {
            extract_xml_element(xml, tag).ok().or_else(|| {
                let open = format!("<{tag}>");
                let start = xml.find(&open)? + open.len();
                Some(xml[start..].to_owned())
            })
        })
        .collect()
}

/// Extract credential fields from the STS XML response using simple string
/// matching.  We avoid pulling in a full XML parser for four fixed elements.
fn parse_sts_response(xml: &str) -> Result<StsCredentials, LiterLlmError> {
    let access_key_id = extract_xml_element(xml, "AccessKeyId")?;
    let secret_access_key = extract_xml_element(xml, "SecretAccessKey")?;
    let session_token = extract_xml_element(xml, "SessionToken")?;
    let expiration = extract_xml_element(xml, "Expiration")?;

    Ok(StsCredentials {
        access_key_id,
        secret_access_key,
        session_token,
        expiration,
    })
}

/// Extract the text content of a simple XML element `<tag>value</tag>`.
fn extract_xml_element(xml: &str, tag: &str) -> Result<String, LiterLlmError> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");

    let start = xml.find(&open).ok_or_else(|| LiterLlmError::Authentication {
        message: format!("STS response missing <{tag}> element"),
        status: 401,
        upstream: None,
    })? + open.len();

    let end = xml[start..].find(&close).ok_or_else(|| LiterLlmError::Authentication {
        message: format!("STS response missing </{tag}> element"),
        status: 401,
        upstream: None,
    })? + start;

    Ok(xml[start..end].to_owned())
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
    fn cached_credentials_validity() {
        let cached = CachedCredentials {
            access_key_id: SecretString::from("AKIA...".to_owned()),
            secret_access_key: SecretString::from("secret".to_owned()),
            session_token: SecretString::from("token".to_owned()),
            acquired_at: Instant::now(),
            expires_in_secs: 3600,
        };
        assert!(cached.is_valid());
    }

    #[test]
    fn cached_credentials_expired() {
        let cached = CachedCredentials {
            access_key_id: SecretString::from("AKIA...".to_owned()),
            secret_access_key: SecretString::from("secret".to_owned()),
            session_token: SecretString::from("token".to_owned()),
            // ~keep Zero lifetime means immediately expired and avoids Windows Instant subtraction panics.
            acquired_at: Instant::now(),
            expires_in_secs: 0,
        };
        assert!(!cached.is_valid());
    }

    #[test]
    fn a_partial_sts_reply_exposes_its_credential_values_for_redaction() {
        let body = "<AccessKeyId>AKIA1</AccessKeyId><SecretAccessKey>SECRET</SecretAccessKey>";
        assert_eq!(sts_credential_values(body), vec!["AKIA1", "SECRET"]);
    }

    #[test]
    fn an_unterminated_sts_credential_value_is_collected() {
        let body = "<AccessKeyId>AKIA1</AccessKeyId><SecretAccessKey>SECRET";
        assert_eq!(sts_credential_values(body), vec!["AKIA1", "SECRET"]);
    }

    #[test]
    fn a_malformed_sts_reply_keeps_one_authentication_prefix_and_redacts_its_body() {
        let body = "<AccessKeyId>AKIA1</AccessKeyId><SecretAccessKey>SECRET";
        let error = validate_sts_reply(
            reqwest::StatusCode::OK,
            body,
            &reqwest::header::HeaderMap::new(),
            "TOKEN",
        )
        .expect_err("an unterminated credential fails validation");
        assert_eq!(
            error.to_string(),
            "authentication failed: STS response missing </SecretAccessKey> element"
        );
        let detail = error.upstream().expect("validation failure keeps detail");
        assert!(!detail.body.contains("SECRET"), "{}", detail.body);
    }

    #[test]
    fn parse_sts_xml_response() {
        let xml = r#"
        <AssumeRoleWithWebIdentityResponse xmlns="https://sts.amazonaws.com/doc/2011-06-15/">
          <AssumeRoleWithWebIdentityResult>
            <Credentials>
              <AccessKeyId>AKIAIOSFODNN7EXAMPLE</AccessKeyId>
              <SecretAccessKey>wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY</SecretAccessKey>
              <SessionToken>FwoGZXIvYXdzEBYaDGlY...</SessionToken>
              <Expiration>2024-01-01T00:00:00Z</Expiration>
            </Credentials>
          </AssumeRoleWithWebIdentityResult>
        </AssumeRoleWithWebIdentityResponse>
        "#;

        let creds = parse_sts_response(xml).expect("should parse");
        assert_eq!(creds.access_key_id, "AKIAIOSFODNN7EXAMPLE");
        assert_eq!(creds.secret_access_key, "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY");
        assert_eq!(creds.session_token, "FwoGZXIvYXdzEBYaDGlY...");
        assert_eq!(creds.expiration, "2024-01-01T00:00:00Z");
    }

    #[test]
    fn session_duration_is_opt_in() {
        let provider = WebIdentityCredentialProvider::new("arn:aws:iam::1:role/R", "/token", "s", "eu-west-1");
        assert_eq!(
            provider.duration_seconds, None,
            "STS must use the role default by default"
        );
        assert_eq!(provider.with_duration_seconds(900).duration_seconds, Some(900));
        assert_eq!(
            WebIdentityCredentialProvider::new("arn:aws:iam::1:role/R", "/token", "s", "eu-west-1")
                .with_duration_seconds(0)
                .duration_seconds,
            None,
            "zero is not a requestable duration"
        );
    }

    #[test]
    fn parse_sts_xml_missing_element() {
        let xml = r"<Response><AccessKeyId>AKIA</AccessKeyId></Response>";
        let err = parse_sts_response(xml).unwrap_err();
        assert!(err.to_string().contains("SecretAccessKey"));
    }

    #[test]
    fn extract_xml_element_success() {
        let xml = "<Root><Foo>bar</Foo></Root>";
        assert_eq!(extract_xml_element(xml, "Foo").expect("should work"), "bar");
    }

    #[test]
    fn extract_xml_element_missing_open() {
        let err = extract_xml_element("<Root></Root>", "Missing").unwrap_err();
        assert!(err.to_string().contains("<Missing>"));
    }

    #[test]
    fn constructor_defaults() {
        let provider = WebIdentityCredentialProvider::new(
            "arn:aws:iam::123456789012:role/TestRole",
            "/var/run/secrets/token",
            "test-session",
            "eu-west-1",
        );
        assert_eq!(provider.role_arn, "arn:aws:iam::123456789012:role/TestRole");
        assert_eq!(provider.session_name, "test-session");
        assert_eq!(provider.region, "eu-west-1");
    }

    #[test]
    fn sts_region_rejects_url_authority_injection() {
        for region in [
            "us-east-1@169.254.169.254",
            "us-east-1/path",
            "us-east-1?host=x",
            ".evil.test",
        ] {
            assert!(
                validate_region(region).is_err(),
                "region must reject URL syntax: {region}"
            );
        }
        assert!(validate_region("us-gov-west-1").is_ok());
        assert!(validate_region("ap-southeast-7").is_ok());
    }

    #[tokio::test]
    #[ignore]
    async fn live_sts_web_identity_exchange() {
        let Ok(provider) = WebIdentityCredentialProvider::from_env() else {
            return;
        };
        let credential = provider.resolve().await.expect("STS exchange failed");
        assert!(matches!(credential, Credential::AwsCredentials { .. }));
    }
}
