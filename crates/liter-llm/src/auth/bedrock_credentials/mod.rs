//! Default AWS credential provider chain for Bedrock.
//!
//! Installed automatically for a Bedrock client that has no static credential
//! configured, so a workload running on AWS authenticates with the platform
//! identity it already has.  Sources are tried in the AWS default order:
//!
//! 1. environment (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, optional
//!    `AWS_SESSION_TOKEN` and `AWS_CREDENTIAL_EXPIRATION`);
//! 2. the shared config and credentials files (`AWS_PROFILE`), including
//!    `sso_session` / `sso_start_url` profiles and `credential_process`;
//! 3. web identity (`AWS_WEB_IDENTITY_TOKEN_FILE` with `AWS_ROLE_ARN`), which
//!    is the EKS IRSA flow;
//! 4. container credentials (`AWS_CONTAINER_CREDENTIALS_RELATIVE_URI` /
//!    `AWS_CONTAINER_CREDENTIALS_FULL_URI`, including EKS pod identity);
//! 5. EC2 instance metadata (IMDSv2).
//!
//! Every network source returns an absolute `Expiration`; the cache refreshes
//! five minutes before it rather than assuming a one-hour lifetime.  The
//! default HTTP client applies the process outbound policy.  The well-known
//! link-local metadata addresses are the only private addresses the
//! [`crate::provider::OutboundPolicy::DenyPrivate`] mode lets through.

mod profile;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use secrecy::SecretString;
use tokio::sync::RwLock;

use super::aws_expiry::remaining_secs;
use super::bedrock_sts::WebIdentityCredentialProvider;
use super::{Credential, CredentialContext, CredentialProvider};
use crate::client::BoxFuture;
use crate::error::LiterLlmError;
use profile::Section;

/// Default AWS region when neither `AWS_REGION` nor `AWS_DEFAULT_REGION` is set.
const DEFAULT_REGION: &str = "us-east-1";

/// Default session name for web identity when `AWS_ROLE_SESSION_NAME` is unset.
const DEFAULT_SESSION_NAME: &str = "liter-llm-session";

/// Minimum remaining lifetime before cached credentials are considered expired.
const EXPIRY_BUFFER_SECS: u64 = 300;

/// The instance metadata service and the ECS credentials endpoint are local and
/// should answer quickly or yield to the next source.
const METADATA_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

/// Base URL of the ECS container credentials endpoint for a relative URI.
const CONTAINER_RELATIVE_HOST: &str = "http://169.254.170.2";

/// Base URL of the EC2 instance metadata service.
const DEFAULT_IMDS_ENDPOINT: &str = "http://169.254.169.254";

/// A resolved set of AWS credentials and the lifetime the source reported.
struct AwsSession {
    access_key_id: SecretString,
    secret_access_key: SecretString,
    session_token: Option<SecretString>,
    /// `None` for long-lived credentials; `Some(0)` is an already expired session.
    expires_in_secs: Option<u64>,
}

impl AwsSession {
    fn credential(&self) -> Credential {
        Credential::AwsCredentials {
            access_key_id: self.access_key_id.clone(),
            secret_access_key: self.secret_access_key.clone(),
            session_token: self.session_token.clone(),
        }
    }

    fn is_valid(&self, acquired_at: Instant) -> bool {
        match self.expires_in_secs {
            None => true,
            Some(expires_in) => acquired_at.elapsed().as_secs() + EXPIRY_BUFFER_SECS < expires_in,
        }
    }
}

struct CachedSession {
    session: AwsSession,
    acquired_at: Instant,
}

impl CachedSession {
    fn is_valid(&self) -> bool {
        self.session.is_valid(self.acquired_at)
    }
}

/// The default AWS credential provider chain.
///
/// Enable the `bedrock-credentials` feature.  A [`crate::DefaultClient`] for a
/// `bedrock/` model installs it when no static key is configured; it can also be
/// passed to [`crate::ClientConfigBuilder::credential_provider`] explicitly.
#[cfg_attr(alef, alef(skip))]
pub struct AwsCredentialChain {
    region: String,
    http_client: Option<reqwest::Client>,
    imds_endpoint: String,
    sts_endpoint: Option<String>,
    sso_endpoint: Option<String>,
    sso_cache_dir: Option<PathBuf>,
    profile_files: Option<(PathBuf, PathBuf)>,
    cached: RwLock<Option<CachedSession>>,
}

impl AwsCredentialChain {
    /// Build a chain whose STS and SSO defaults use `region`.
    #[must_use]
    pub fn new(region: impl Into<String>) -> Self {
        Self {
            region: region.into(),
            http_client: None,
            imds_endpoint: DEFAULT_IMDS_ENDPOINT.to_owned(),
            sts_endpoint: None,
            sso_endpoint: None,
            sso_cache_dir: None,
            profile_files: None,
            cached: RwLock::new(None),
        }
    }

    /// Build a chain using `AWS_DEFAULT_REGION`, then `AWS_REGION`, then `us-east-1`.
    #[must_use]
    pub fn from_env() -> Self {
        Self::new(region_from_env())
    }

    /// Override the HTTP client used for credential fetches.
    ///
    /// This is a trusted transport override: the default client applies the
    /// outbound policy, and an override skips those checks.
    #[must_use]
    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = Some(client);
        self
    }

    /// Override the EC2 instance metadata base URL (tests and metadata proxies).
    #[must_use]
    pub fn with_imds_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.imds_endpoint = endpoint.into();
        self
    }

    /// Override the STS endpoint used for web identity.
    #[must_use]
    pub fn with_sts_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.sts_endpoint = Some(endpoint.into());
        self
    }

    /// Override the IAM Identity Center (SSO) portal endpoint.
    #[must_use]
    pub fn with_sso_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.sso_endpoint = Some(endpoint.into());
        self
    }

    /// Override the directory holding cached SSO access tokens.
    #[must_use]
    pub fn with_sso_cache_dir(mut self, directory: impl Into<PathBuf>) -> Self {
        self.sso_cache_dir = Some(directory.into());
        self
    }

    /// Use explicit profile files instead of `AWS_CONFIG_FILE` and
    /// `AWS_SHARED_CREDENTIALS_FILE`.
    #[must_use]
    pub fn with_profile_files(mut self, config: impl Into<PathBuf>, credentials: impl Into<PathBuf>) -> Self {
        self.profile_files = Some((config.into(), credentials.into()));
        self
    }

    fn http_client(
        &self,
        policy: Option<&Arc<crate::provider::OutboundPolicy>>,
    ) -> Result<reqwest::Client, LiterLlmError> {
        match &self.http_client {
            Some(client) => Ok(client.clone()),
            None => crate::provider::authenticated_outbound_client_for(policy),
        }
    }

    /// Enforce the outbound policy for a credential endpoint reached without a
    /// caller-supplied client.
    async fn validate_target(
        &self,
        url: &str,
        policy: Option<&Arc<crate::provider::OutboundPolicy>>,
    ) -> Result<(), LiterLlmError> {
        if self.http_client.is_some() {
            return Ok(());
        }
        crate::provider::validate_outbound_url_for(url, policy.map(|policy| policy.as_ref())).await
    }

    fn environment_session(&self) -> Option<AwsSession> {
        let access_key_id = env_nonempty("AWS_ACCESS_KEY_ID")?;
        let secret_access_key = env_nonempty("AWS_SECRET_ACCESS_KEY")?;
        // ~keep A present but unparseable expiration is expired, never long-lived.
        let expires_in_secs =
            env_nonempty("AWS_CREDENTIAL_EXPIRATION").map(|expiration| remaining_secs(&expiration).unwrap_or(0));
        Some(AwsSession {
            access_key_id: SecretString::from(access_key_id),
            secret_access_key: SecretString::from(secret_access_key),
            session_token: env_nonempty("AWS_SESSION_TOKEN").map(SecretString::from),
            expires_in_secs,
        })
    }

    async fn profile_session(
        &self,
        policy: Option<&Arc<crate::provider::OutboundPolicy>>,
    ) -> Result<Option<AwsSession>, LiterLlmError> {
        let name = env_nonempty("AWS_PROFILE")
            .or_else(|| env_nonempty("AWS_DEFAULT_PROFILE"))
            .unwrap_or_else(|| "default".to_owned());
        let (config_path, credentials_path) = match &self.profile_files {
            Some((config, credentials)) => (Some(config.clone()), Some(credentials.clone())),
            None => (profile::config_path(), profile::credentials_path()),
        };
        let config_text = read_optional(config_path.as_deref()).await;
        let credentials_text = read_optional(credentials_path.as_deref()).await;
        let config = config_text.as_deref().map(profile::parse_sections).unwrap_or_default();
        let credentials = credentials_text
            .as_deref()
            .map(profile::parse_sections)
            .unwrap_or_default();
        let values = profile::profile_values(&config, &credentials, &name);
        if values.is_empty() {
            return Ok(None);
        }

        if let (Some(access_key_id), Some(secret_access_key)) = (
            section_value(&values, "aws_access_key_id"),
            section_value(&values, "aws_secret_access_key"),
        ) {
            return Ok(Some(AwsSession {
                access_key_id: SecretString::from(access_key_id),
                secret_access_key: SecretString::from(secret_access_key),
                session_token: section_value(&values, "aws_session_token").map(SecretString::from),
                expires_in_secs: None,
            }));
        }

        if let Some(command) = section_value(&values, "credential_process") {
            return self.run_credential_process(&command).await.map(Some);
        }

        if values.contains_key("sso_start_url") || values.contains_key("sso_session") {
            return self.sso_session(&config, &values, policy).await.map(Some);
        }

        if values.contains_key("role_arn") {
            tracing::debug!(
                profile = %name,
                "AWS profile requires role assumption; the credential chain continues to the next source"
            );
        }
        Ok(None)
    }

    async fn run_credential_process(&self, command: &str) -> Result<AwsSession, LiterLlmError> {
        let mut process = if cfg!(windows) {
            let mut process = tokio::process::Command::new("cmd");
            process.arg("/C").arg(command);
            process
        } else {
            let mut process = tokio::process::Command::new("sh");
            process.arg("-c").arg(command);
            process
        };
        let output = process
            .output()
            .await
            .map_err(|error| auth_error(format!("AWS credential_process could not run: {error}")))?;
        if !output.status.success() {
            return Err(auth_error(format!(
                "AWS credential_process exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let value: serde_json::Value = serde_json::from_slice(&output.stdout)
            .map_err(|error| auth_error(format!("AWS credential_process output is not JSON: {error}")))?;
        session_from_json(&value)
            .ok_or_else(|| auth_error("AWS credential_process output is missing credential fields"))
    }

    async fn sso_session(
        &self,
        config: &std::collections::BTreeMap<String, Section>,
        values: &Section,
        policy: Option<&Arc<crate::provider::OutboundPolicy>>,
    ) -> Result<AwsSession, LiterLlmError> {
        let session = values
            .get("sso_session")
            .and_then(|name| config.get(&format!("sso-session {name}")));
        let start_url = values
            .get("sso_start_url")
            .or_else(|| session.and_then(|session| session.get("sso_start_url")))
            .cloned()
            .ok_or_else(|| auth_error("AWS SSO profile is missing sso_start_url"))?;
        let account_id = values
            .get("sso_account_id")
            .cloned()
            .ok_or_else(|| auth_error("AWS SSO profile is missing sso_account_id"))?;
        let role_name = values
            .get("sso_role_name")
            .cloned()
            .ok_or_else(|| auth_error("AWS SSO profile is missing sso_role_name"))?;
        let region = values
            .get("sso_region")
            .or_else(|| session.and_then(|session| session.get("sso_region")))
            .cloned()
            .unwrap_or_else(|| self.region.clone());

        let access_token = self.sso_access_token(&start_url).await?.ok_or_else(|| {
            auth_error(format!(
                "no valid SSO access token for {start_url}; run `aws sso login` first"
            ))
        })?;
        let endpoint = self
            .sso_endpoint
            .clone()
            .unwrap_or_else(|| format!("https://portal.sso.{region}.amazonaws.com"));
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("role_name", &role_name)
            .append_pair("account_id", &account_id)
            .finish();
        let url = format!("{}/federation/credentials?{query}", endpoint.trim_end_matches('/'));
        self.validate_target(&url, policy).await?;
        let response = self
            .http_client(policy)?
            .get(&url)
            .header("x-amz-sso_bearer_token", access_token)
            .send()
            .await
            .map_err(|error| {
                crate::provider::outbound_forbidden_from_reqwest(&error)
                    .unwrap_or_else(|| auth_error(format!("AWS SSO GetRoleCredentials request failed: {error}")))
            })?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|error| auth_error(format!("AWS SSO GetRoleCredentials response unreadable: {error}")))?;
        if !status.is_success() {
            return Err(auth_error(format!(
                "AWS SSO GetRoleCredentials returned {status}: {body}"
            )));
        }
        let value: serde_json::Value = serde_json::from_str(&body)
            .map_err(|error| auth_error(format!("AWS SSO GetRoleCredentials response parse error: {error}")))?;
        sso_session_from_json(&value)
    }

    async fn sso_access_token(&self, start_url: &str) -> Result<Option<String>, LiterLlmError> {
        let Some(directory) = self.sso_cache_dir.clone().or_else(profile::sso_cache_dir) else {
            return Ok(None);
        };
        let Ok(mut entries) = tokio::fs::read_dir(&directory).await else {
            return Ok(None);
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            if entry.path().extension().and_then(|extension| extension.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = tokio::fs::read_to_string(entry.path()).await else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            if value.get("startUrl").and_then(|value| value.as_str()) != Some(start_url) {
                continue;
            }
            let Some(access_token) = value.get("accessToken").and_then(|value| value.as_str()) else {
                continue;
            };
            let usable = value
                .get("expiresAt")
                .and_then(|value| value.as_str())
                .and_then(remaining_secs)
                .is_some_and(|remaining| remaining > 0);
            if usable {
                return Ok(Some(access_token.to_owned()));
            }
        }
        Ok(None)
    }

    async fn web_identity_session(
        &self,
        policy: Option<&Arc<crate::provider::OutboundPolicy>>,
    ) -> Result<Option<AwsSession>, LiterLlmError> {
        let Some(role_arn) = env_nonempty("AWS_ROLE_ARN") else {
            return Ok(None);
        };
        let Some(token_file) = env_nonempty("AWS_WEB_IDENTITY_TOKEN_FILE") else {
            return Ok(None);
        };
        let session_name = env_nonempty("AWS_ROLE_SESSION_NAME").unwrap_or_else(|| DEFAULT_SESSION_NAME.to_owned());
        let region = env_nonempty("AWS_DEFAULT_REGION")
            .or_else(|| env_nonempty("AWS_REGION"))
            .unwrap_or_else(|| self.region.clone());
        let mut provider = WebIdentityCredentialProvider::new(role_arn, token_file, session_name, region);
        if let Some(seconds) = env_nonempty("AWS_ROLE_DURATION_SECONDS").and_then(|value| value.parse::<u64>().ok()) {
            provider = provider.with_duration_seconds(seconds);
        }
        if let Some(endpoint) = &self.sts_endpoint {
            provider = provider.with_endpoint(endpoint.clone());
        }
        if let Some(client) = &self.http_client {
            provider = provider.with_http_client(client.clone());
        }
        let credentials = provider.fetch_credentials(policy).await?;
        Ok(Some(AwsSession {
            access_key_id: credentials.access_key_id,
            secret_access_key: credentials.secret_access_key,
            session_token: Some(credentials.session_token),
            expires_in_secs: Some(credentials.expires_in_secs),
        }))
    }

    async fn container_session(
        &self,
        policy: Option<&Arc<crate::provider::OutboundPolicy>>,
    ) -> Result<Option<AwsSession>, LiterLlmError> {
        let Some(url) = container_url(
            env_nonempty("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI"),
            env_nonempty("AWS_CONTAINER_CREDENTIALS_FULL_URI"),
        ) else {
            return Ok(None);
        };
        self.validate_target(&url, policy).await?;

        let mut authorization = env_nonempty("AWS_CONTAINER_AUTHORIZATION_TOKEN");
        if authorization.is_none()
            && let Some(path) = env_nonempty("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE")
            && let Ok(token) = tokio::fs::read_to_string(path).await
        {
            authorization = Some(token.trim().to_owned());
        }

        let mut request = self.http_client(policy)?.get(&url).timeout(METADATA_REQUEST_TIMEOUT);
        if let Some(authorization) = authorization {
            request = request.header("Authorization", authorization);
        }
        let value = json_response(request, "AWS container credentials").await?;
        session_from_json(&value)
            .map(Some)
            .ok_or_else(|| auth_error("AWS container credentials response is missing fields"))
    }

    async fn imds_session(
        &self,
        policy: Option<&Arc<crate::provider::OutboundPolicy>>,
    ) -> Result<Option<AwsSession>, LiterLlmError> {
        if env_nonempty("AWS_EC2_METADATA_DISABLED").is_some_and(|value| value.eq_ignore_ascii_case("true")) {
            return Ok(None);
        }
        let base = self.imds_endpoint.trim_end_matches('/').to_owned();
        let client = self.http_client(policy)?;

        let token_url = format!("{base}/latest/api/token");
        self.validate_target(&token_url, policy).await?;
        let token = match client
            .put(&token_url)
            .header("X-aws-ec2-metadata-token-ttl-seconds", "21600")
            .timeout(METADATA_REQUEST_TIMEOUT)
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => response
                .text()
                .await
                .ok()
                .map(|token| token.trim().to_owned())
                .filter(|token| !token.is_empty()),
            Ok(_) => None,
            Err(error) => {
                if let Some(forbidden) = crate::provider::outbound_forbidden_from_reqwest(&error) {
                    return Err(forbidden);
                }
                // ~keep Not running on EC2 (or IMDS is disabled at the network level).
                return Ok(None);
            }
        };

        let roles_url = format!("{base}/latest/meta-data/iam/security-credentials/");
        self.validate_target(&roles_url, policy).await?;
        let mut roles_request = client.get(&roles_url).timeout(METADATA_REQUEST_TIMEOUT);
        if let Some(token) = &token {
            roles_request = roles_request.header("X-aws-ec2-metadata-token", token);
        }
        let roles_response = roles_request.send().await.map_err(|error| {
            crate::provider::outbound_forbidden_from_reqwest(&error)
                .unwrap_or_else(|| auth_error(format!("EC2 metadata role request failed: {error}")))
        })?;
        if !roles_response.status().is_success() {
            return Ok(None);
        }
        let role = roles_response
            .text()
            .await
            .map_err(|error| auth_error(format!("EC2 metadata role response unreadable: {error}")))?
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned();
        if role.is_empty() {
            return Ok(None);
        }

        let credentials_url = format!("{roles_url}{role}");
        self.validate_target(&credentials_url, policy).await?;
        let mut credentials_request = client.get(&credentials_url).timeout(METADATA_REQUEST_TIMEOUT);
        if let Some(token) = &token {
            credentials_request = credentials_request.header("X-aws-ec2-metadata-token", token);
        }
        let value = json_response(credentials_request, "EC2 metadata credentials").await?;
        session_from_json(&value)
            .map(Some)
            .ok_or_else(|| auth_error("EC2 metadata credentials response is missing fields"))
    }

    async fn fetch_session(
        &self,
        policy: Option<&Arc<crate::provider::OutboundPolicy>>,
    ) -> Result<AwsSession, LiterLlmError> {
        if let Some(session) = self.environment_session() {
            return Ok(session);
        }
        if let Some(session) = self.profile_session(policy).await? {
            return Ok(session);
        }
        if let Some(session) = self.web_identity_session(policy).await? {
            return Ok(session);
        }
        if let Some(session) = self.container_session(policy).await? {
            return Ok(session);
        }
        if let Some(session) = self.imds_session(policy).await? {
            return Ok(session);
        }
        Err(auth_error(
            "AWS Bedrock found no credentials: set a Bedrock API key in AWS_BEARER_TOKEN_BEDROCK, \
             configure AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, or provide a profile, web identity, \
             container or instance metadata source",
        ))
    }
}

impl AwsCredentialChain {
    async fn resolve_with(
        &self,
        policy: Option<&Arc<crate::provider::OutboundPolicy>>,
    ) -> Result<Credential, LiterLlmError> {
        {
            let guard = self.cached.read().await;
            if let Some(cached) = guard.as_ref()
                && cached.is_valid()
            {
                return Ok(cached.session.credential());
            }
        }

        let mut guard = self.cached.write().await;
        if let Some(cached) = guard.as_ref()
            && cached.is_valid()
        {
            return Ok(cached.session.credential());
        }

        let session = self.fetch_session(policy).await?;
        let credential = session.credential();
        *guard = Some(CachedSession {
            session,
            acquired_at: Instant::now(),
        });
        Ok(credential)
    }
}

impl CredentialProvider for AwsCredentialChain {
    fn resolve(&self) -> BoxFuture<'_, crate::error::Result<Credential>> {
        Box::pin(self.resolve_with(None))
    }

    #[cfg_attr(alef, alef(skip))]
    fn resolve_for<'a>(&'a self, context: CredentialContext<'a>) -> BoxFuture<'a, crate::error::Result<Credential>> {
        Box::pin(async move { self.resolve_with(context.outbound_policy()).await })
    }
}

fn region_from_env() -> String {
    env_nonempty("AWS_DEFAULT_REGION")
        .or_else(|| env_nonempty("AWS_REGION"))
        .unwrap_or_else(|| DEFAULT_REGION.to_owned())
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn section_value(values: &Section, key: &str) -> Option<String> {
    values
        .get(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// The container credentials URL: a relative URI targets the ECS endpoint, a
/// full URI is used as given (including the EKS pod identity endpoint).
fn container_url(relative: Option<String>, full: Option<String>) -> Option<String> {
    match (relative, full) {
        (Some(relative), _) => Some(format!("{CONTAINER_RELATIVE_HOST}{relative}")),
        (None, Some(full)) => Some(full),
        (None, None) => None,
    }
}

async fn read_optional(path: Option<&std::path::Path>) -> Option<String> {
    let path = path?;
    tokio::fs::read_to_string(path).await.ok()
}

fn auth_error(message: impl Into<String>) -> LiterLlmError {
    LiterLlmError::Authentication {
        message: message.into(),
        status: 401,
        upstream: None,
    }
}

async fn json_response(request: reqwest::RequestBuilder, context: &str) -> Result<serde_json::Value, LiterLlmError> {
    let response = request.send().await.map_err(|error| {
        crate::provider::outbound_forbidden_from_reqwest(&error)
            .unwrap_or_else(|| auth_error(format!("{context} request failed: {error}")))
    })?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|error| auth_error(format!("{context} response unreadable: {error}")))?;
    if !status.is_success() {
        return Err(auth_error(format!("{context} returned {status}: {body}")));
    }
    serde_json::from_str(&body).map_err(|error| auth_error(format!("{context} response parse error: {error}")))
}

fn sso_session_from_json(value: &serde_json::Value) -> Result<AwsSession, LiterLlmError> {
    let role = value
        .get("roleCredentials")
        .ok_or_else(|| auth_error("AWS SSO response is missing roleCredentials"))?;
    let access_key_id = role
        .get("accessKeyId")
        .and_then(|value| value.as_str())
        .ok_or_else(|| auth_error("AWS SSO response is missing accessKeyId"))?;
    let secret_access_key = role
        .get("secretAccessKey")
        .and_then(|value| value.as_str())
        .ok_or_else(|| auth_error("AWS SSO response is missing secretAccessKey"))?;
    let session_token = role.get("sessionToken").and_then(|value| value.as_str());
    // ~keep A present but unparseable expiration is expired, never long-lived.
    let expires_in_secs = role
        .get("expiration")
        .map(|value| value.as_i64().and_then(remaining_millis).unwrap_or(0));
    Ok(AwsSession {
        access_key_id: SecretString::from(access_key_id.to_owned()),
        secret_access_key: SecretString::from(secret_access_key.to_owned()),
        session_token: session_token.map(|token| SecretString::from(token.to_owned())),
        expires_in_secs,
    })
}

fn session_from_json(value: &serde_json::Value) -> Option<AwsSession> {
    let access_key_id = value.get("AccessKeyId")?.as_str()?.trim().to_owned();
    let secret_access_key = value.get("SecretAccessKey")?.as_str()?.trim().to_owned();
    if access_key_id.is_empty() || secret_access_key.is_empty() {
        return None;
    }
    let session_token = value
        .get("SessionToken")
        .or_else(|| value.get("Token"))
        .and_then(|value| value.as_str())
        .filter(|token| !token.is_empty())
        .map(ToOwned::to_owned);
    // ~keep A present but unparseable expiration is expired, never long-lived.
    let expires_in_secs = value
        .get("Expiration")
        .map(|value| value.as_str().and_then(remaining_secs).unwrap_or(0));
    Some(AwsSession {
        access_key_id: SecretString::from(access_key_id),
        secret_access_key: SecretString::from(secret_access_key),
        session_token: session_token.map(SecretString::from),
        expires_in_secs,
    })
}

fn remaining_millis(expiration: i64) -> Option<u64> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_millis() as i64;
    Some(u64::try_from((expiration - now).max(0) / 1_000).unwrap_or_default())
}

#[cfg(test)]
mod tests;
