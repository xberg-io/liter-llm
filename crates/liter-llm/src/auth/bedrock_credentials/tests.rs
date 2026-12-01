use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use secrecy::ExposeSecret;
use serial_test::serial;

use super::*;

/// Every AWS variable the chain reads.  Each test clears them first so an
/// ambient developer profile or key cannot decide the result.
const AWS_ENV: &[&str] = &[
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_CREDENTIAL_EXPIRATION",
    "AWS_PROFILE",
    "AWS_DEFAULT_PROFILE",
    "AWS_CONFIG_FILE",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AWS_ROLE_ARN",
    "AWS_WEB_IDENTITY_TOKEN_FILE",
    "AWS_ROLE_SESSION_NAME",
    "AWS_ROLE_DURATION_SECONDS",
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
    "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
    "AWS_EC2_METADATA_DISABLED",
    "AWS_BEARER_TOKEN_BEDROCK",
];

struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn clear() -> Self {
        let saved = AWS_ENV
            .iter()
            .map(|name| (*name, std::env::var(name).ok()))
            .collect::<Vec<_>>();
        for name in AWS_ENV {
            // ~keep SAFETY: every chain test is `#[serial(bedrock_env)]`, so no other test mutates env here.
            unsafe { std::env::remove_var(name) };
        }
        // ~keep Point the profile source at a path that does not exist so an ambient
        // ~keep ~/.aws/credentials cannot decide the result on a developer machine.
        let absent = std::env::temp_dir().join("liter-llm-absent-aws-profile");
        for name in ["AWS_CONFIG_FILE", "AWS_SHARED_CREDENTIALS_FILE"] {
            // ~keep SAFETY: every chain test is `#[serial(bedrock_env)]`.
            unsafe { std::env::set_var(name, &absent) };
        }
        Self { saved }
    }

    fn set(&self, name: &str, value: &str) {
        // ~keep SAFETY: every chain test is `#[serial(bedrock_env)]`.
        unsafe { std::env::set_var(name, value) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (name, value) in &self.saved {
            // ~keep SAFETY: the guard lowers the same exclusive env access the test held.
            unsafe {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}

/// A loopback HTTP server that answers with a caller-supplied responder.
struct MockServer {
    address: SocketAddr,
    hits: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockServer {
    fn start<F>(responder: F) -> Self
    where
        F: Fn(&str) -> (u16, String) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        listener.set_nonblocking(true).expect("nonblocking listener");
        let address = listener.local_addr().expect("mock address");
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));

        let thread_hits = Arc::clone(&hits);
        let thread_seen = Arc::clone(&seen);
        let thread_shutdown = Arc::clone(&shutdown);
        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !thread_shutdown.load(Ordering::SeqCst) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        thread_hits.fetch_add(1, Ordering::SeqCst);
                        thread_seen.lock().expect("seen lock").push(request.clone());
                        let (status, body) = responder(&request);
                        let reason = if status == 200 { "OK" } else { "Error" };
                        let response = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            address,
            hits,
            seen,
            shutdown,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.address)
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<String> {
        self.seen.lock().expect("seen lock").clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_request(stream: &mut TcpStream) -> String {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("read timeout");
    let mut data = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let read = stream.read(&mut buffer).unwrap_or(0);
        if read == 0 {
            break;
        }
        data.extend_from_slice(&buffer[..read]);
        if let Some(header_end) = find(&data, b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&data[..header_end]).to_ascii_lowercase();
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if data.len() >= header_end + 4 + length {
                break;
            }
        }
    }
    String::from_utf8_lossy(&data).into_owned()
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// RFC 3339 timestamp `seconds` from now.
fn rfc3339_after(seconds: i64) -> String {
    let total = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after the epoch")
        .as_secs() as i64
        + seconds;
    let days = total.div_euclid(86_400);
    let seconds_of_day = total.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        seconds_of_day / 3_600,
        (seconds_of_day % 3_600) / 60,
        seconds_of_day % 60
    )
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn metadata_json(access_key_id: &str, secret: &str, token: &str, expiration: &str) -> String {
    format!(
        r#"{{"AccessKeyId":"{access_key_id}","SecretAccessKey":"{secret}","Token":"{token}","Expiration":"{expiration}"}}"#
    )
}

fn sts_xml(access_key_id: &str, secret: &str, token: &str, expiration: &str) -> String {
    format!(
        "<AssumeRoleWithWebIdentityResponse><AssumeRoleWithWebIdentityResult><Credentials>\
         <AccessKeyId>{access_key_id}</AccessKeyId><SecretAccessKey>{secret}</SecretAccessKey>\
         <SessionToken>{token}</SessionToken><Expiration>{expiration}</Expiration>\
         </Credentials></AssumeRoleWithWebIdentityResult></AssumeRoleWithWebIdentityResponse>"
    )
}

fn aws_keys(credential: Credential) -> (String, String, Option<String>) {
    match credential {
        Credential::AwsCredentials {
            access_key_id,
            secret_access_key,
            session_token,
        } => (
            access_key_id.expose_secret().to_owned(),
            secret_access_key.expose_secret().to_owned(),
            session_token.map(|token| token.expose_secret().to_owned()),
        ),
        Credential::BearerToken(_) => panic!("expected AWS credentials"),
    }
}

#[tokio::test]
#[serial(bedrock_env, outbound_policy)]
async fn environment_source_uses_static_keys() {
    let env = EnvGuard::clear();
    env.set("AWS_ACCESS_KEY_ID", "AKIAENVIRONMENT");
    env.set("AWS_SECRET_ACCESS_KEY", "env-secret");
    env.set("AWS_SESSION_TOKEN", "env-token");

    let (access, secret, token) = aws_keys(AwsCredentialChain::new("us-east-1").resolve().await.expect("resolve"));

    assert_eq!(access, "AKIAENVIRONMENT", "the environment source must win");
    assert_eq!(secret, "env-secret");
    assert_eq!(token.as_deref(), Some("env-token"));
}

#[tokio::test]
#[serial(bedrock_env, outbound_policy)]
async fn shared_profile_source_reads_credentials_file() {
    let _env = EnvGuard::clear();
    let directory = tempfile::tempdir().expect("tempdir");
    let config = directory.path().join("config");
    let credentials = directory.path().join("credentials");
    std::fs::write(&config, "[default]\nregion = eu-west-1\n").expect("write config");
    std::fs::write(
        &credentials,
        "[default]\naws_access_key_id = AKIAPROFILE\naws_secret_access_key = profile-secret\n\
         aws_session_token = profile-token\n",
    )
    .expect("write credentials");

    let chain = AwsCredentialChain::new("us-east-1").with_profile_files(config, credentials);
    let (access, secret, token) = aws_keys(chain.resolve().await.expect("resolve"));

    assert_eq!(access, "AKIAPROFILE", "the shared profile must supply the key pair");
    assert_eq!(secret, "profile-secret");
    assert_eq!(token.as_deref(), Some("profile-token"));
}

#[cfg(unix)]
#[tokio::test]
#[serial(bedrock_env, outbound_policy)]
async fn credential_process_source_runs_the_command_and_honours_its_expiry() {
    let _env = EnvGuard::clear();
    let directory = tempfile::tempdir().expect("tempdir");
    let config = directory.path().join("config");
    let credentials = directory.path().join("credentials");
    let expiration = rfc3339_after(3_600);
    std::fs::write(
        &config,
        format!(
            "[default]\ncredential_process = printf '%s' '{{\"Version\": 1, \"AccessKeyId\": \"AKIAPROCESS\", \
             \"SecretAccessKey\": \"process-secret\", \"SessionToken\": \"process-token\", \
             \"Expiration\": \"{expiration}\"}}'\n"
        ),
    )
    .expect("write config");
    std::fs::write(&credentials, "").expect("write credentials");

    let chain = AwsCredentialChain::new("us-east-1").with_profile_files(config, credentials);
    let (access, secret, token) = aws_keys(chain.resolve().await.expect("resolve"));

    assert_eq!(access, "AKIAPROCESS", "credential_process must supply the key");
    assert_eq!(secret, "process-secret");
    assert_eq!(token.as_deref(), Some("process-token"));
}

#[tokio::test]
#[serial(bedrock_env, outbound_policy)]
async fn sso_source_fetches_role_credentials_and_sends_the_cached_token() {
    let env = EnvGuard::clear();
    env.set("AWS_PROFILE", "sso");
    let directory = tempfile::tempdir().expect("tempdir");
    let config = directory.path().join("config");
    let credentials = directory.path().join("credentials");
    std::fs::write(
        &config,
        "[profile sso]\nsso_start_url = https://example.awsapps.com/start\n\
         sso_account_id = 123456789012\nsso_role_name = BedrockRole\nsso_region = us-east-1\n",
    )
    .expect("write config");
    std::fs::write(&credentials, "").expect("write credentials");
    let cache = directory.path().join("sso-cache");
    std::fs::create_dir_all(&cache).expect("cache dir");
    std::fs::write(
        cache.join("token.json"),
        format!(
            r#"{{"startUrl":"https://example.awsapps.com/start","accessToken":"sso-token","expiresAt":"{}"}}"#,
            rfc3339_after(3_600)
        ),
    )
    .expect("write sso cache");

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after epoch")
        .as_millis() as i64;
    let server = MockServer::start(move |_| {
        (
            200,
            format!(
                r#"{{"roleCredentials":{{"accessKeyId":"AKIASSO","secretAccessKey":"sso-secret","sessionToken":"sso-session","expiration":{}}}}}"#,
                now_ms + 3_600_000
            ),
        )
    });

    let chain = AwsCredentialChain::new("us-east-1")
        .with_profile_files(config, credentials)
        .with_sso_cache_dir(cache)
        .with_sso_endpoint(server.base_url());
    let (access, _, token) = aws_keys(chain.resolve().await.expect("resolve"));

    assert_eq!(access, "AKIASSO", "the SSO source must return the role credentials");
    assert_eq!(token.as_deref(), Some("sso-session"));
    let request = server.requests().join("\n").to_ascii_lowercase();
    assert!(
        request.contains("role_name=bedrockrole"),
        "SSO request must name the role"
    );
    assert!(
        request.contains("account_id=123456789012"),
        "SSO request must name the account"
    );
    assert!(
        request.contains("x-amz-sso_bearer_token: sso-token"),
        "SSO request must carry the cached token"
    );

    chain.resolve().await.expect("cached resolve");
    assert_eq!(server.hits(), 1, "SSO credentials with a long expiry must be cached");
}

#[tokio::test]
#[serial(bedrock_env, outbound_policy)]
async fn web_identity_source_exchanges_the_token_without_forcing_a_duration() {
    let env = EnvGuard::clear();
    let directory = tempfile::tempdir().expect("tempdir");
    let token_file = directory.path().join("token");
    std::fs::write(&token_file, "jwt-token\n").expect("write token");
    env.set("AWS_ROLE_ARN", "arn:aws:iam::123456789012:role/Bedrock");
    env.set("AWS_WEB_IDENTITY_TOKEN_FILE", token_file.to_str().expect("utf-8 path"));
    env.set("AWS_ROLE_SESSION_NAME", "test-session");

    let expiration = rfc3339_after(3_600);
    let server = MockServer::start(move |_| (200, sts_xml("AKIAWEB", "web-secret", "web-token", &expiration)));

    let chain = AwsCredentialChain::new("us-east-1").with_sts_endpoint(server.base_url());
    let (access, _, token) = aws_keys(chain.resolve().await.expect("resolve"));

    assert_eq!(
        access, "AKIAWEB",
        "web identity must return the assumed-role credentials"
    );
    assert_eq!(token.as_deref(), Some("web-token"));
    let request = server.requests().join("\n");
    assert!(
        request.contains("WebIdentityToken=jwt-token"),
        "web identity request must carry the token file contents"
    );
    assert!(
        !request.contains("DurationSeconds"),
        "no DurationSeconds is requested unless the role allows it"
    );

    chain.resolve().await.expect("cached resolve");
    assert_eq!(server.hits(), 1, "web identity credentials must be cached until expiry");
}

#[tokio::test]
#[serial(bedrock_env, outbound_policy)]
async fn container_source_reads_full_uri_and_authorization_token() {
    let env = EnvGuard::clear();
    env.set("AWS_CONTAINER_AUTHORIZATION_TOKEN", "container-token");
    let expiration = rfc3339_after(3_600);
    let server = MockServer::start(move |_| {
        (
            200,
            metadata_json("AKIACONTAINER", "container-secret", "container-session", &expiration),
        )
    });
    env.set(
        "AWS_CONTAINER_CREDENTIALS_FULL_URI",
        &format!("{}/v2/credentials/abc", server.base_url()),
    );

    let chain = AwsCredentialChain::new("us-east-1").with_http_client(reqwest::Client::new());
    let (access, secret, token) = aws_keys(chain.resolve().await.expect("resolve"));
    assert_eq!(access, "AKIACONTAINER");
    assert_eq!(secret, "container-secret");
    assert_eq!(token.as_deref(), Some("container-session"));
    let request = server.requests().join("\n").to_ascii_lowercase();
    assert!(
        request.contains("/v2/credentials/abc"),
        "container request must use the configured path"
    );
    assert!(
        request.contains("authorization: container-token"),
        "container request must carry the authorization token"
    );
}

#[test]
fn relative_container_uri_targets_the_ecs_credentials_endpoint() {
    assert_eq!(
        container_url(Some("/v2/credentials/abc".to_owned()), None).as_deref(),
        Some("http://169.254.170.2/v2/credentials/abc"),
        "a relative container URI is served by the link-local ECS endpoint"
    );
    assert_eq!(
        container_url(None, Some("http://169.254.170.23/v1/credentials".to_owned())).as_deref(),
        Some("http://169.254.170.23/v1/credentials"),
        "a full container URI is used as given"
    );
    assert_eq!(container_url(None, None), None);
}

#[tokio::test]
#[serial(bedrock_env, outbound_policy)]
async fn eks_pod_identity_source_reads_the_token_file() {
    let env = EnvGuard::clear();
    let directory = tempfile::tempdir().expect("tempdir");
    let token_file = directory.path().join("eks-token");
    std::fs::write(&token_file, "eks-pod-token\n").expect("write token");
    env.set(
        "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
        token_file.to_str().expect("utf-8 path"),
    );
    let expiration = rfc3339_after(3_600);
    let server = MockServer::start(move |_| (200, metadata_json("AKIAEKS", "eks-secret", "eks-session", &expiration)));
    env.set(
        "AWS_CONTAINER_CREDENTIALS_FULL_URI",
        &format!("{}/v1/credentials", server.base_url()),
    );

    let chain = AwsCredentialChain::new("us-east-1").with_http_client(reqwest::Client::new());
    let (access, _, token) = aws_keys(chain.resolve().await.expect("resolve"));

    assert_eq!(access, "AKIAEKS", "the pod identity source must return credentials");
    assert_eq!(token.as_deref(), Some("eks-session"));
    let request = server.requests().join("\n").to_ascii_lowercase();
    assert!(
        request.contains("authorization: eks-pod-token"),
        "pod identity request must carry the token file contents"
    );
}

#[tokio::test]
#[serial(bedrock_env, outbound_policy)]
async fn imds_source_uses_imdsv2_token_and_role_credentials() {
    let _env = EnvGuard::clear();
    let expiration = rfc3339_after(3_600);
    let server = MockServer::start(move |request| {
        let first_line = request.lines().next().unwrap_or_default();
        if first_line.starts_with("PUT /latest/api/token") {
            (200, "imds-token".to_owned())
        } else if first_line.contains("/latest/meta-data/iam/security-credentials/MyRole") {
            (
                200,
                metadata_json("AKIAIMDS", "imds-secret", "imds-session", &expiration),
            )
        } else if first_line.contains("/latest/meta-data/iam/security-credentials/") {
            (200, "MyRole".to_owned())
        } else {
            (404, String::new())
        }
    });

    let chain = AwsCredentialChain::new("us-east-1")
        .with_http_client(reqwest::Client::new())
        .with_imds_endpoint(server.base_url());
    let (access, _, token) = aws_keys(chain.resolve().await.expect("resolve"));

    assert_eq!(access, "AKIAIMDS", "IMDS must return the instance-profile credentials");
    assert_eq!(token.as_deref(), Some("imds-session"));
    assert_eq!(
        server.hits(),
        3,
        "IMDSv2 needs a token, a role name and the credentials"
    );
    let requests = server.requests().join("\n").to_ascii_lowercase();
    assert!(
        requests.contains("x-aws-ec2-metadata-token: imds-token"),
        "credential reads must carry the IMDSv2 token"
    );
}

#[tokio::test]
#[serial(bedrock_env, outbound_policy)]
async fn credentials_within_the_refresh_buffer_are_refetched() {
    let env = EnvGuard::clear();
    env.set(
        "AWS_CONTAINER_CREDENTIALS_FULL_URI",
        "http://169.254.170.2/v2/credentials/refresh",
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let responder_calls = Arc::clone(&calls);
    let server = MockServer::start(move |_| {
        let call = responder_calls.fetch_add(1, Ordering::SeqCst);
        let key = if call == 0 { "AKIAFIRST" } else { "AKIASECOND" };
        let expiration = rfc3339_after(60);
        (
            200,
            metadata_json(key, "refresh-secret", "refresh-session", &expiration),
        )
    });
    env.set(
        "AWS_CONTAINER_CREDENTIALS_FULL_URI",
        &format!("{}/v2/credentials/refresh", server.base_url()),
    );

    let chain = AwsCredentialChain::new("us-east-1").with_http_client(reqwest::Client::new());
    let (first, _, _) = aws_keys(chain.resolve().await.expect("first resolve"));
    let (second, _, _) = aws_keys(chain.resolve().await.expect("second resolve"));

    assert_eq!(first, "AKIAFIRST");
    assert_eq!(
        second, "AKIASECOND",
        "credentials inside the five-minute buffer must refresh before they expire"
    );
    assert_eq!(server.hits(), 2, "the second resolve must hit the source again");
}

#[tokio::test]
#[serial(bedrock_env, outbound_policy)]
async fn credentials_outside_the_refresh_buffer_are_cached() {
    let env = EnvGuard::clear();
    let expiration = rfc3339_after(3_600);
    let server = MockServer::start(move |_| (200, metadata_json("AKIACACHED", "secret", "session", &expiration)));
    env.set(
        "AWS_CONTAINER_CREDENTIALS_FULL_URI",
        &format!("{}/v2/credentials/cached", server.base_url()),
    );

    let chain = AwsCredentialChain::new("us-east-1").with_http_client(reqwest::Client::new());
    chain.resolve().await.expect("first resolve");
    chain.resolve().await.expect("second resolve");

    assert_eq!(server.hits(), 1, "credentials far from expiry must come from the cache");
}

#[tokio::test]
#[serial(bedrock_env, outbound_policy)]
async fn blocked_metadata_address_is_refused_by_the_outbound_policy() {
    crate::provider::set_outbound_policy(crate::provider::OutboundPolicy::DenyPrivate);
    let result = AwsCredentialChain::new("us-east-1")
        .with_imds_endpoint("http://10.0.0.1")
        .imds_session(None)
        .await;
    crate::provider::set_outbound_policy(crate::provider::OutboundPolicy::Off);

    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("a private non-metadata address must be refused before any request"),
    };
    assert!(
        matches!(error, LiterLlmError::OutboundForbidden { .. }),
        "expected an outbound-policy refusal, got {error}"
    );
}

#[test]
fn session_validity_uses_the_reported_expiry() {
    let session = AwsSession {
        access_key_id: SecretString::from("key".to_owned()),
        secret_access_key: SecretString::from("secret".to_owned()),
        session_token: None,
        expires_in_secs: Some(100),
    };
    assert!(!session.is_valid(Instant::now()), "100s is inside the refresh buffer");
    let session = AwsSession {
        expires_in_secs: Some(3_600),
        ..session
    };
    assert!(session.is_valid(Instant::now()), "an hour is outside the buffer");
    let long_lived = AwsSession {
        expires_in_secs: None,
        ..session
    };
    assert!(long_lived.is_valid(Instant::now()), "static credentials do not expire");
}

#[test]
fn unparseable_metadata_expiration_is_treated_as_expired() {
    let unparseable = serde_json::json!({
        "AccessKeyId": "AKIAMETADATA",
        "SecretAccessKey": "metadata-secret",
        "Expiration": "not-a-time",
    });
    let session = session_from_json(&unparseable).expect("the credential fields are present");
    assert_eq!(
        session.expires_in_secs,
        Some(0),
        "an unreadable Expiration must expire at once so the source is refetched"
    );
    assert!(!session.is_valid(Instant::now()));

    let absent = serde_json::json!({
        "AccessKeyId": "AKIAMETADATA",
        "SecretAccessKey": "metadata-secret",
    });
    let session = session_from_json(&absent).expect("the credential fields are present");
    assert_eq!(
        session.expires_in_secs, None,
        "a missing Expiration leaves long-lived credentials alone"
    );
}

#[test]
#[serial(bedrock_env, outbound_policy)]
fn unparseable_environment_expiration_is_treated_as_expired() {
    let env = EnvGuard::clear();
    env.set("AWS_ACCESS_KEY_ID", "AKIAENVEXPIRY");
    env.set("AWS_SECRET_ACCESS_KEY", "env-secret");
    env.set("AWS_CREDENTIAL_EXPIRATION", "not-a-time");

    let session = AwsCredentialChain::new("us-east-1")
        .environment_session()
        .expect("the environment keys are present");

    assert_eq!(session.expires_in_secs, Some(0));
    assert!(!session.is_valid(Instant::now()));
}

#[test]
fn unparseable_sso_expiration_is_treated_as_expired() {
    let value = serde_json::json!({
        "roleCredentials": {
            "accessKeyId": "AKIASSOKEY",
            "secretAccessKey": "sso-secret",
            "sessionToken": "sso-session",
            "expiration": "not-a-millisecond-timestamp",
        }
    });

    let session = sso_session_from_json(&value).expect("the role credentials are present");

    assert_eq!(
        session.expires_in_secs,
        Some(0),
        "a non-integer SSO expiration must expire at once so the source is refetched"
    );
    assert!(!session.is_valid(Instant::now()));
}
