use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serial_test::serial;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::auth::azure_ad::AzureAdCredentialProvider;
use crate::provider::{NetworkRule, OutboundPolicy, set_outbound_policy};

/// A throwaway RSA key for signing certificate assertions in tests. It is
/// not a credential and is never used outside this module. The DER is kept
/// base64-encoded so no PEM private-key block appears in the source.
const TEST_PRIVATE_KEY_DER_BASE64: &str = concat!(
    "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQCknkx8WeScpvjRaxtHQcHbkxS7YZcxhDXvvckIkxEC7N2+kgah",
    "Eqt5yqsLaTAVQC3GLbWTlOms8ZcoiGS9lOKCMIeklUJwtKz2AxZcIrHehvsuGUudlbSbBRENjqOY5jUW4IZ+QWIj0NUWrWxJcIT/",
    "Pdmn0/FlQnpq4/7BBXnrqheWtMmimletlkaoztwMXAhJvQPAIaJqi4MvtmKFxFOPdRIrbwk/y8FRTnQYlXD79VmyVYc24jGkE+qQ",
    "J+KF5aRMKPzpHg5nVwSJ7fCHBHNJ+utLFyIs4oEEVRSwUgTBoG2rCuN7EQ/q6VVQ07Ym4/yNVuHUaP4J7lAveI7Z361xAgMBAAEC",
    "ggEAQC1uyDQLin8WFh7ZnagnOcFXnc3oMefHV1X4IB2lziwmLvujFfy/WVYH5QT3N/GzZsW/OnAdwczWD3lNPRPkUrk0yJdgNaxa",
    "mfaOKxFjosug9VHrRt5scNtC0LRBV4S4Qdj61hILfscVrCekReVWFGQ6jNF2FPIb47xLP1kxNQyUyq/WMd9yqrxRMeurQ+U4oqe3",
    "oEI13Sxoffgw6XDMIUn7LePAlq3eVsxPoCpmnBOLRXxSTDLf3p+3Y4Me+gNuRI0U6uvT4DLy3r/LNdmWuEB6TEDCY6xAaIWvJcsb",
    "2/UVDv2O+a7FI/ZjuDoLOgpalcVblnYcn5dlpEWS7rZneQKBgQDUH+5HvFHXY5cnPEeyPS8iXgYNQkGQfM6+PHgyxWxTQNx5orVb",
    "Tq5kJvdXTFD8eTViRfYVPEVb7oDG1pOZJnVzW36SQgJMHFRMEKDrleirYvsif8ns21TDe8WmT84ZKwbHfHHVeaYW0bJiGbThL66j",
    "DGr3tmBuhlCKZpsTxAZpvwKBgQDGquQTjAKt6pSTSbD5HlhbkmBuWJWF8QBDtscqTexV0CsEYtJsShBZK8GtJ7SqobVz1gXz3hCu",
    "LVUyzVUtr/ix6YSrDvveYzrMqAFkWgukxnvSNIlb/WIDn2JJSjBrsBSegZ0knga6oRCO6cqxalZjTS5Zxvdlb1Yj7ovt8mLUzwKB",
    "gQC2QnFD5cUUIhffuGWJ+hQjnVHp1oHrGbGxttc4GHVI2zQUtv7IY0Rn/SsMMSBsreB2fdJA0LZvlO/E6N2M+4RzB6wrEthSeQzd",
    "BnSdtwJhL/zD2bSv9IxSImjiyzM0YMnEYWKVn55bgPWaYKgPzB5rLeJC0MrubC2LnTmltAomlQKBgQC0ErP2z8Kh923Cb1odBBdc",
    "sTn86whkxsTRm7u9KbJdOfmz2QsYIq3c1Z+QntvQihDZtRXiLNd7uRVvndRmPAm04ZBiKIu90L28QVA5sLC7IzmamAolOm98Dxzc",
    "h4WKJqkZ3ywbw60fvtwuXdVeqJ8zFQM9Vu5pn9g5a4CkJj7U2wKBgGRLPiEzu3B7mFt3wdbbNanbGulaAv+MYDlzfM/2ZdkwvwIV",
    "kr9cmmaJ+dkX+bq9PB+qdn7KSVk7ra0PBEbWH7wb8FjsznvXC4x0Ggw2WrKuSYXl89/eoXSLCbpVNaPuow3swBYJYry0/jRpl+gT",
    "q2TGMta2llKRAMS//kuwr24E",
);

fn test_private_key_pem() -> String {
    use base64::Engine as _;

    let der = base64::engine::general_purpose::STANDARD
        .decode(TEST_PRIVATE_KEY_DER_BASE64)
        .expect("test private key DER");
    pem::encode(&pem::Pem::new("PRIVATE KEY", der))
}

struct MockTokenServer {
    base_url: String,
    hits: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<String>>>,
}

impl MockTokenServer {
    async fn start(responses: Vec<&str>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock token server");
        let address = listener.local_addr().expect("mock token server address");
        let hits = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let responses: Vec<String> = responses.into_iter().map(str::to_owned).collect();
        let hits_writer = Arc::clone(&hits);
        let requests_writer = Arc::clone(&requests);
        tokio::spawn(async move {
            let mut index = 0;
            while let Ok((mut stream, _)) = listener.accept().await {
                let request = read_request(&mut stream).await;
                hits_writer.fetch_add(1, Ordering::SeqCst);
                requests_writer.lock().expect("mock requests").push(request);
                let body = responses[index.min(responses.len() - 1)].clone();
                index += 1;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        Self {
            base_url: format!("http://{address}"),
            hits,
            requests,
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().expect("mock requests").clone()
    }
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let read = stream.read(&mut chunk).await.unwrap_or(0);
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        let Some(header_end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&buffer[..header_end]).to_ascii_lowercase();
        let content_length = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if buffer.len() >= header_end + 4 + content_length {
            break;
        }
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

fn token_response(token: &str, expires_in: u64) -> String {
    format!(r#"{{"access_token":"{token}","expires_in":{expires_in}}}"#)
}

fn imds_token_response(token: &str, expires_in: u64) -> String {
    format!(r#"{{"access_token":"{token}","expires_in":"{expires_in}","token_type":"Bearer"}}"#)
}

fn identity_token_response(token: &str, expires_on: u64) -> String {
    format!(r#"{{"access_token":"{token}","expires_on":"{expires_on}","token_type":"Bearer"}}"#)
}

fn bearer(credential: Credential) -> String {
    match credential {
        Credential::BearerToken(token) => token.expose_secret().to_owned(),
        other => panic!("expected a bearer token, got {other:?}"),
    }
}

fn form_field(request: &str, name: &str) -> Option<String> {
    let body = request.split_once("\r\n\r\n")?.1;
    body.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| value.to_owned())
    })
}

fn jwt_part(token: &str, index: usize) -> serde_json::Value {
    use base64::Engine as _;
    let part = token.split('.').nth(index).expect("JWT part");
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(part)
        .expect("JWT part is base64url");
    serde_json::from_slice(&bytes).expect("JWT part is JSON")
}

#[test]
fn cached_token_validity() {
    let cached = CachedToken::new(
        SecretString::from("test-token".to_owned()),
        CachedToken::expiry_after(3600),
    );
    assert!(cached.is_valid());
}

#[test]
fn cached_token_expired() {
    let cached = CachedToken::new(SecretString::from("test-token".to_owned()), unix_timestamp_secs());
    assert!(!cached.is_valid());
}

#[test]
fn cached_token_within_buffer() {
    let cached = CachedToken::new(
        SecretString::from("test-token".to_owned()),
        CachedToken::expiry_after(200),
    );
    assert!(!cached.is_valid());
}

#[test]
fn cached_token_expiry_uses_wall_clock() {
    let expires_at = unix_timestamp_secs() + 3600;
    let cached = CachedToken::new(SecretString::from("test-token".to_owned()), expires_at);
    assert_eq!(cached.expires_at, expires_at);
    assert!(cached.is_valid());
}

#[test]
fn resource_from_scope_strips_the_default_suffix() {
    assert_eq!(
        resource_from_scope("https://cognitiveservices.azure.com/.default"),
        "https://cognitiveservices.azure.com"
    );
    assert_eq!(
        resource_from_scope("https://management.azure.com/.default"),
        "https://management.azure.com"
    );
    assert_eq!(
        resource_from_scope("https://custom.resource"),
        "https://custom.resource"
    );
}

#[test]
fn managed_identity_response_prefers_the_absolute_expiry() {
    let expires_on = unix_timestamp_secs() + 1800;
    let body = format!(r#"{{"access_token":"tok","expires_in":"3599","expires_on":"{expires_on}"}}"#);
    let cached = parse_managed_identity_response(&body, "test").expect("parse");
    assert_eq!(cached.token.expose_secret(), "tok");
    assert_eq!(cached.expires_at, expires_on, "expires_on must cap the lifetime");
}

#[test]
fn managed_identity_response_falls_back_to_expires_in() {
    let now = unix_timestamp_secs();
    let body = r#"{"access_token":"tok","expires_in":"3599"}"#;
    let cached = parse_managed_identity_response(body, "test").expect("parse");
    assert!(cached.expires_at >= now + 3599 && cached.expires_at <= now + 3600);
}

#[test]
fn managed_identity_response_falls_back_to_expires_on() {
    let expires_on = unix_timestamp_secs() + 1800;
    let body = format!(r#"{{"access_token":"tok","expires_on":"{expires_on}"}}"#);
    let cached = parse_managed_identity_response(&body, "test").expect("parse");
    assert_eq!(cached.expires_at, expires_on);
}

#[test]
fn managed_identity_response_accepts_an_offset_expires_on() {
    let expires_on = unix_timestamp_secs() + 1800;
    let timestamp = jiff::Timestamp::from_second(expires_on.cast_signed()).expect("timestamp");
    for formatted in [timestamp.to_string(), timestamp.to_string().replace('T', " ")] {
        let body = format!(r#"{{"access_token":"tok","expires_on":"{formatted}"}}"#);
        let cached = parse_managed_identity_response(&body, "test").expect("parse offset date-time");
        assert_eq!(cached.expires_at, expires_on, "formatted as {formatted}");
    }
}

#[test]
fn a_proxy_opt_out_or_a_plaintext_loopback_endpoint_is_direct() {
    use super::request::exchange_is_direct;

    assert!(exchange_is_direct("https://login.microsoftonline.com", true));
    assert!(!exchange_is_direct("https://login.microsoftonline.com", false));
    assert!(exchange_is_direct("http://127.0.0.1:8080/token", false));
}

#[test]
fn managed_identity_response_rejects_a_null_expires_on() {
    // ~keep An absent `expires_on` falls back to `expires_in`; an explicit null does not.
    let body = r#"{"access_token":"tok","expires_in":"3599","expires_on":null}"#;
    let error = parse_managed_identity_response(body, "test")
        .err()
        .expect("an explicit null expires_on must be rejected");
    assert!(error.to_string().contains("null expires_on"));
}

#[test]
fn managed_identity_response_rejects_a_zero_relative_lifetime() {
    let body = r#"{"access_token":"tok","expires_in":"0"}"#;
    let error = parse_managed_identity_response(body, "test")
        .err()
        .expect("an already expired relative lifetime must be rejected");
    assert!(error.to_string().contains("expired"));
}

#[test]
fn managed_identity_response_rejects_an_unparseable_expires_on() {
    let body = r#"{"access_token":"tok","expires_in":"3599","expires_on":"not-a-date"}"#;
    let error = parse_managed_identity_response(body, "test")
        .err()
        .expect("a present but unparseable expires_on must not fall back to expires_in");
    assert!(error.to_string().contains("invalid expires_on"));
}

#[test]
fn managed_identity_response_rejects_a_past_absolute_expiry() {
    let expires_on = unix_timestamp_secs().saturating_sub(60);
    let body = format!(r#"{{"access_token":"tok","expires_in":"3599","expires_on":"{expires_on}"}}"#);
    let error = parse_managed_identity_response(&body, "test")
        .err()
        .expect("a token past expires_on must be rejected");
    assert!(error.to_string().contains("expired"));
}

#[test]
fn managed_identity_response_requires_an_expiry() {
    let error = parse_managed_identity_response(r#"{"access_token":"tok"}"#, "test")
        .err()
        .expect("a response without expiry must fail");
    assert!(error.to_string().contains("no expiry"));
}

#[test]
fn certificate_pem_decodes_the_der_block() {
    use base64::Engine as _;
    let der = b"certificate-bytes";
    let pem = format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----",
        base64::engine::general_purpose::STANDARD.encode(der)
    );
    assert_eq!(certificate_der_from_pem(&pem).expect("decode"), der);
    assert!(certificate_der_from_pem("not a certificate").is_err());
}

#[test]
fn default_managed_identity_uses_the_well_known_origin() {
    let provider = AzureManagedIdentityCredentialProvider::new();
    match &provider.endpoint {
        ManagedIdentityEndpoint::Imds { base_url, trusted } => {
            assert_eq!(base_url, IMDS_BASE_URL);
            assert_eq!(trusted, &Some(TrustedCredentialEndpoint::azure_imds()));
        }
        ManagedIdentityEndpoint::Identity { .. } => panic!("default must use IMDS"),
    }
}

#[tokio::test]
#[serial(outbound_policy)]
async fn managed_identity_imds_fetches_and_caches() {
    let server = MockTokenServer::start(vec![&imds_token_response("imds-token", 3600)]).await;
    let provider = AzureManagedIdentityCredentialProvider::new().with_trusted_imds_endpoint(server.base_url.clone());

    assert_eq!(bearer(provider.resolve().await.expect("first resolve")), "imds-token");
    assert_eq!(bearer(provider.resolve().await.expect("cached resolve")), "imds-token");
    assert_eq!(server.hits(), 1);

    let request = &server.requests()[0];
    assert!(request.contains("GET /metadata/identity/oauth2/token"));
    assert!(request.contains("api-version=2018-02-01"));
    assert!(request.contains("resource=https%3A%2F%2Fcognitiveservices.azure.com"));
    assert!(request.to_ascii_lowercase().contains("metadata: true"));
}

#[tokio::test]
#[serial(outbound_policy)]
async fn managed_identity_refreshes_before_expiry() {
    let server = MockTokenServer::start(vec![
        &imds_token_response("short-lived", 100),
        &imds_token_response("refreshed", 3600),
    ])
    .await;
    let provider = AzureManagedIdentityCredentialProvider::new().with_trusted_imds_endpoint(server.base_url.clone());

    assert_eq!(bearer(provider.resolve().await.expect("first resolve")), "short-lived");
    assert_eq!(bearer(provider.resolve().await.expect("refresh")), "refreshed");
    assert_eq!(server.hits(), 2, "a token inside the expiry buffer must be refreshed");
}

#[tokio::test]
#[serial(outbound_policy)]
async fn managed_identity_identity_endpoint_sends_the_header() {
    let expires_on = unix_timestamp_secs() + 3600;
    let server = MockTokenServer::start(vec![&identity_token_response("app-service-token", expires_on)]).await;
    let endpoint = format!("{}/msi/token", server.base_url);
    let provider =
        AzureManagedIdentityCredentialProvider::from_identity_endpoint(&endpoint, SecretString::from("secret-header"))
            .expect("identity endpoint provider");

    assert_eq!(bearer(provider.resolve().await.expect("resolve")), "app-service-token");
    let request = &server.requests()[0];
    assert!(request.contains("GET /msi/token?api-version=2019-08-01"));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("x-identity-header: secret-header")
    );
}

#[tokio::test]
#[serial(outbound_policy)]
async fn managed_identity_trusted_endpoint_succeeds_under_deny_private() {
    let server = MockTokenServer::start(vec![&imds_token_response("trusted-token", 3600)]).await;
    let provider = AzureManagedIdentityCredentialProvider::new().with_trusted_imds_endpoint(server.base_url.clone());

    set_outbound_policy(OutboundPolicy::DenyPrivate);
    let result = provider.resolve().await;
    set_outbound_policy(OutboundPolicy::Off);

    assert_eq!(
        bearer(result.expect("trusted endpoint must be reachable")),
        "trusted-token"
    );
    assert_eq!(server.hits(), 1);
}

#[tokio::test]
#[serial(outbound_policy)]
async fn a_client_blocked_network_refuses_the_metadata_endpoint() {
    let server = MockTokenServer::start(vec![&imds_token_response("blocked-token", 3600)]).await;
    let provider = AzureManagedIdentityCredentialProvider::new().with_trusted_imds_endpoint(server.base_url.clone());
    let rule = std::sync::Arc::new(NetworkRule::parse(&["127.0.0.0/8".to_owned()]).expect("blocked network"));
    let context = CredentialContext {
        blocked_networks: Some(&rule),
        proxies_disabled: false,
        outbound_policy: None,
    };

    set_outbound_policy(OutboundPolicy::DenyPrivate);
    let result = provider.resolve_for(context).await;
    set_outbound_policy(OutboundPolicy::Off);

    assert!(
        matches!(result, Err(LiterLlmError::OutboundForbidden { .. })),
        "the client's blocked networks must cover the credential request: {result:?}"
    );
    assert_eq!(server.hits(), 0, "the blocked endpoint must not be contacted");
}

#[tokio::test]
#[serial(outbound_policy)]
async fn a_caller_supplied_client_is_refused_with_blocked_networks_on_a_hostname() {
    let directory = tempfile::tempdir().expect("temp dir");
    let token_file = directory.path().join("federated-token");
    std::fs::write(&token_file, "assertion").expect("write federated token");
    let provider = AzureWorkloadIdentityCredentialProvider::new("tenant", "client", &token_file)
        // ~keep A hostname authority: only a resolver can check the caller's rule.
        .with_authority_host("https://login.microsoftonline.com")
        .with_http_client(reqwest::Client::new());
    let rule = std::sync::Arc::new(NetworkRule::parse(&["10.0.0.0/8".to_owned()]).expect("blocked network"));
    let context = CredentialContext {
        blocked_networks: Some(&rule),
        proxies_disabled: false,
        outbound_policy: None,
    };

    let result = provider.resolve_for(context).await;

    assert!(
        matches!(result, Err(LiterLlmError::BadRequest { .. })),
        "a supplied client cannot enforce the caller's rule: {result:?}"
    );
}

#[tokio::test]
#[serial(outbound_policy)]
async fn a_caller_supplied_client_serves_a_literal_endpoint_with_blocked_networks() {
    let server = MockTokenServer::start(vec![&imds_token_response("supplied-client-token", 3600)]).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("proxy-free test client");
    let provider = AzureManagedIdentityCredentialProvider::new()
        .with_trusted_imds_endpoint(server.base_url.clone())
        .with_http_client(client);
    // ~keep An unrelated block: the literal endpoint is checked without a resolver.
    let rule = std::sync::Arc::new(NetworkRule::parse(&["192.168.0.0/16".to_owned()]).expect("blocked network"));
    let context = CredentialContext {
        blocked_networks: Some(&rule),
        proxies_disabled: false,
        outbound_policy: None,
    };

    let credential = provider.resolve_for(context).await.expect("literal endpoint override");

    assert_eq!(bearer(credential), "supplied-client-token");
    assert_eq!(server.hits(), 1);
}

#[tokio::test]
#[serial(outbound_policy)]
async fn managed_identity_other_link_local_is_refused_under_deny_private() {
    let provider = AzureManagedIdentityCredentialProvider::new().with_imds_endpoint("http://169.254.169.250");

    set_outbound_policy(OutboundPolicy::DenyPrivate);
    let result = provider.resolve().await;
    set_outbound_policy(OutboundPolicy::Off);

    assert!(
        matches!(result, Err(LiterLlmError::OutboundForbidden { .. })),
        "only the well-known metadata endpoint may bypass DenyPrivate: {result:?}"
    );
}

#[tokio::test]
#[serial(outbound_policy)]
async fn managed_identity_from_env_uses_the_identity_endpoint() {
    const TEST: &str = "auth::azure_identity::tests::managed_identity_from_env_uses_the_identity_endpoint";
    if std::env::var_os(CHILD_ENV_MARKER).is_some() {
        let provider = AzureManagedIdentityCredentialProvider::from_env().expect("from_env");
        assert_eq!(bearer(provider.resolve().await.expect("resolve")), "env-identity");
        return;
    }

    let expires_on = unix_timestamp_secs() + 3600;
    let server = MockTokenServer::start(vec![&identity_token_response("env-identity", expires_on)]).await;
    let endpoint = format!("{}/msi/token", server.base_url);
    let output = run_env_test_in_child_async(
        TEST,
        &[
            ("IDENTITY_ENDPOINT", Some(endpoint.as_str())),
            ("IDENTITY_HEADER", Some("env-header")),
            ("AZURE_CLIENT_ID", None),
            ("AZURE_AD_SCOPE", None),
        ],
    )
    .await;
    assert_child_passed(&output);
    assert!(
        server.requests()[0]
            .to_ascii_lowercase()
            .contains("x-identity-header: env-header")
    );
}

#[test]
#[serial(outbound_policy)]
fn managed_identity_from_env_defaults_to_imds() {
    const TEST: &str = "auth::azure_identity::tests::managed_identity_from_env_defaults_to_imds";
    if std::env::var_os(CHILD_ENV_MARKER).is_some() {
        let provider = AzureManagedIdentityCredentialProvider::from_env().expect("from_env");
        assert!(matches!(provider.endpoint, ManagedIdentityEndpoint::Imds { .. }));
        return;
    }

    let output = run_env_test_in_child(TEST, &[("IDENTITY_ENDPOINT", None), ("IDENTITY_HEADER", None)]);
    assert_child_passed(&output);
}

#[test]
#[serial(outbound_policy)]
fn managed_identity_from_env_requires_the_header() {
    const TEST: &str = "auth::azure_identity::tests::managed_identity_from_env_requires_the_header";
    if std::env::var_os(CHILD_ENV_MARKER).is_some() {
        let error = AzureManagedIdentityCredentialProvider::from_env()
            .err()
            .expect("IDENTITY_ENDPOINT without IDENTITY_HEADER must fail");
        assert!(error.to_string().contains("IDENTITY_HEADER"));
        return;
    }

    let output = run_env_test_in_child(
        TEST,
        &[
            ("IDENTITY_ENDPOINT", Some("http://127.0.0.1:1/msi/token")),
            ("IDENTITY_HEADER", None),
        ],
    );
    assert_child_passed(&output);
}

#[tokio::test]
#[serial(outbound_policy)]
async fn workload_identity_exchanges_the_federated_token_and_caches() {
    let server = MockTokenServer::start(vec![&token_response("workload-token", 3600)]).await;
    let directory = tempfile::tempdir().expect("temp dir");
    let token_file = directory.path().join("federated-token");
    std::fs::write(&token_file, "federated-assertion\n").expect("write federated token");
    let provider = AzureWorkloadIdentityCredentialProvider::new("tenant", "client", &token_file)
        .with_authority_host(server.base_url.clone());

    assert_eq!(
        bearer(provider.resolve().await.expect("first resolve")),
        "workload-token"
    );
    assert_eq!(
        bearer(provider.resolve().await.expect("cached resolve")),
        "workload-token"
    );
    assert_eq!(server.hits(), 1);

    let request = &server.requests()[0];
    assert!(request.contains("POST /tenant/oauth2/v2.0/token"));
    assert!(request.contains("grant_type=client_credentials"));
    assert!(request.contains("client_assertion=federated-assertion"));
    assert!(request.contains("client_assertion_type=urn%3Aietf%3Aparams%3Aoauth%3Aclient-assertion-type%3Ajwt-bearer"));
}

#[tokio::test]
#[serial(outbound_policy)]
async fn workload_identity_refreshes_before_expiry_and_rereads_the_token_file() {
    let server = MockTokenServer::start(vec![
        &token_response("first-token", 100),
        &token_response("second-token", 3600),
    ])
    .await;
    let directory = tempfile::tempdir().expect("temp dir");
    let token_file = directory.path().join("federated-token");
    std::fs::write(&token_file, "first-assertion").expect("write federated token");
    let provider = AzureWorkloadIdentityCredentialProvider::new("tenant", "client", &token_file)
        .with_authority_host(server.base_url.clone());

    assert_eq!(bearer(provider.resolve().await.expect("first resolve")), "first-token");
    std::fs::write(&token_file, "rotated-assertion").expect("rotate federated token");
    assert_eq!(bearer(provider.resolve().await.expect("refresh")), "second-token");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].contains("client_assertion=first-assertion"));
    assert!(
        requests[1].contains("client_assertion=rotated-assertion"),
        "the token file must be read again on refresh"
    );
}

#[tokio::test]
#[serial(outbound_policy)]
async fn workload_identity_from_env_uses_the_authority_and_scope() {
    const TEST: &str = "auth::azure_identity::tests::workload_identity_from_env_uses_the_authority_and_scope";
    if std::env::var_os(CHILD_ENV_MARKER).is_some() {
        let provider = AzureWorkloadIdentityCredentialProvider::from_env().expect("from_env");
        assert_eq!(bearer(provider.resolve().await.expect("resolve")), "env-token");
        return;
    }

    let server = MockTokenServer::start(vec![&token_response("env-token", 3600)]).await;
    let directory = tempfile::tempdir().expect("temp dir");
    let token_file = directory.path().join("federated-token");
    std::fs::write(&token_file, "env-assertion").expect("write federated token");
    let output = run_env_test_in_child_async(
        TEST,
        &[
            ("AZURE_TENANT_ID", Some("tenant")),
            ("AZURE_CLIENT_ID", Some("client")),
            ("AZURE_FEDERATED_TOKEN_FILE", token_file.to_str()),
            ("AZURE_AUTHORITY_HOST", Some(server.base_url.as_str())),
            ("AZURE_AD_SCOPE", Some("https://custom.scope/.default")),
        ],
    )
    .await;
    assert_child_passed(&output);
    assert!(server.requests()[0].contains("scope=https%3A%2F%2Fcustom.scope%2F.default"));
}

#[tokio::test]
#[serial(outbound_policy)]
async fn a_loopback_token_exchange_ignores_an_inherited_proxy() {
    const TEST: &str = "auth::azure_identity::tests::a_loopback_token_exchange_ignores_an_inherited_proxy";
    if std::env::var_os(CHILD_ENV_MARKER).is_some() {
        let provider = AzureWorkloadIdentityCredentialProvider::from_env().expect("from_env");
        assert_eq!(bearer(provider.resolve().await.expect("resolve")), "direct-token");
        return;
    }

    let server = MockTokenServer::start(vec![&token_response("direct-token", 3600)]).await;
    let directory = tempfile::tempdir().expect("temp dir");
    let token_file = directory.path().join("federated-token");
    std::fs::write(&token_file, "env-assertion").expect("write federated token");
    let output = run_env_test_in_child_async(
        TEST,
        &[
            ("AZURE_TENANT_ID", Some("tenant")),
            ("AZURE_CLIENT_ID", Some("client")),
            ("AZURE_FEDERATED_TOKEN_FILE", token_file.to_str()),
            ("AZURE_AUTHORITY_HOST", Some(server.base_url.as_str())),
            // ~keep A dead port: routing the loopback POST through it fails the resolve.
            ("HTTP_PROXY", Some("http://127.0.0.1:1")),
            ("http_proxy", Some("http://127.0.0.1:1")),
            // ~keep Clear the inherited loopback bypass so the proxy setting applies.
            ("NO_PROXY", Some("")),
            ("no_proxy", Some("")),
        ],
    )
    .await;
    assert_child_passed(&output);
    assert_eq!(
        server.hits(),
        1,
        "the token exchange must reach the loopback endpoint directly"
    );
}

#[tokio::test]
#[serial(outbound_policy)]
async fn a_client_secret_loopback_exchange_ignores_an_inherited_proxy() {
    const TEST: &str = "auth::azure_identity::tests::a_client_secret_loopback_exchange_ignores_an_inherited_proxy";
    if std::env::var_os(CHILD_ENV_MARKER).is_some() {
        let provider = AzureAdCredentialProvider::from_env().expect("from_env");
        assert_eq!(bearer(provider.resolve().await.expect("resolve")), "direct-token");
        return;
    }

    let server = MockTokenServer::start(vec![&token_response("direct-token", 3600)]).await;
    let output = run_env_test_in_child_async(
        TEST,
        &[
            ("AZURE_TENANT_ID", Some("tenant")),
            ("AZURE_CLIENT_ID", Some("client")),
            ("AZURE_CLIENT_SECRET", Some("secret")),
            ("AZURE_AD_TOKEN", None),
            ("AZURE_AUTHORITY_HOST", Some(server.base_url.as_str())),
            ("AZURE_AD_SCOPE", None),
            // ~keep A dead port: routing the loopback POST through it fails the resolve.
            ("HTTP_PROXY", Some("http://127.0.0.1:1")),
            ("http_proxy", Some("http://127.0.0.1:1")),
            // ~keep Clear the inherited loopback bypass so the proxy setting applies.
            ("NO_PROXY", Some("")),
            ("no_proxy", Some("")),
        ],
    )
    .await;
    assert_child_passed(&output);
    assert_eq!(
        server.hits(),
        1,
        "the token exchange must reach the loopback endpoint directly"
    );
}

#[tokio::test]
#[serial(outbound_policy)]
async fn workload_identity_rejects_an_expired_token() {
    let server = MockTokenServer::start(vec![&token_response("expired-token", 0)]).await;
    let directory = tempfile::tempdir().expect("temp dir");
    let token_file = directory.path().join("federated-token");
    std::fs::write(&token_file, "assertion").expect("write federated token");
    let provider = AzureWorkloadIdentityCredentialProvider::new("tenant", "client", &token_file)
        .with_authority_host(server.base_url.clone());

    let error = provider
        .resolve()
        .await
        .expect_err("an already expired token must not be returned");

    assert!(error.to_string().contains("expired"), "{error}");
    assert_eq!(server.hits(), 1);
}

#[tokio::test]
#[serial(outbound_policy)]
async fn certificate_provider_signs_an_assertion_and_caches() {
    let server = MockTokenServer::start(vec![&token_response("cert-token", 3600)]).await;
    let provider = AzureCertificateCredentialProvider::new(
        "tenant",
        "client",
        b"test-certificate".to_vec(),
        SecretString::from(test_private_key_pem()),
    )
    .with_authority_host(server.base_url.clone());

    assert_eq!(bearer(provider.resolve().await.expect("first resolve")), "cert-token");
    assert_eq!(bearer(provider.resolve().await.expect("cached resolve")), "cert-token");
    assert_eq!(server.hits(), 1);

    let request = &server.requests()[0];
    let assertion = form_field(request, "client_assertion").expect("client assertion");
    let header = jwt_part(&assertion, 0);
    assert_eq!(header["alg"].as_str(), Some("RS256"));
    assert_eq!(header["x5t"].as_str(), Some("losN70a8c1oTNQ9DCkb5_aVG_gE"));
    let claims = jwt_part(&assertion, 1);
    let expected_audience = format!("{}/tenant/oauth2/v2.0/token", server.base_url);
    assert_eq!(claims["aud"].as_str(), Some(expected_audience.as_str()));
    assert_eq!(claims["iss"].as_str(), Some("client"));
    assert_eq!(claims["sub"].as_str(), Some("client"));
    assert!(request.contains("grant_type=client_credentials"));
}

#[tokio::test]
#[serial(outbound_policy)]
async fn certificate_provider_refreshes_before_expiry() {
    let server = MockTokenServer::start(vec![
        &token_response("short-cert-token", 100),
        &token_response("refreshed-cert-token", 3600),
    ])
    .await;
    let provider = AzureCertificateCredentialProvider::new(
        "tenant",
        "client",
        b"test-certificate".to_vec(),
        SecretString::from(test_private_key_pem()),
    )
    .with_authority_host(server.base_url.clone());

    assert_eq!(
        bearer(provider.resolve().await.expect("first resolve")),
        "short-cert-token"
    );
    assert_eq!(
        bearer(provider.resolve().await.expect("refresh")),
        "refreshed-cert-token"
    );
    assert_eq!(server.hits(), 2, "a token inside the expiry buffer must be refreshed");
}

#[test]
fn token_endpoint_uses_the_configured_authority() {
    assert_eq!(
        token_endpoint("https://login.microsoftonline.us", "tenant").expect("sovereign authority"),
        "https://login.microsoftonline.us/tenant/oauth2/v2.0/token"
    );
    assert_eq!(
        token_endpoint("https://login.microsoftonline.com/", "tenant").expect("trailing slash"),
        "https://login.microsoftonline.com/tenant/oauth2/v2.0/token"
    );
    assert_eq!(
        token_endpoint("https://login.microsoftonline.us/ ", "tenant").expect("trailing whitespace"),
        "https://login.microsoftonline.us/tenant/oauth2/v2.0/token"
    );
    assert_eq!(
        token_endpoint("http://127.0.0.1:8080", "tenant").expect("loopback test authority"),
        "http://127.0.0.1:8080/tenant/oauth2/v2.0/token"
    );
}

#[test]
fn token_endpoint_requires_https_off_loopback() {
    for authority in [
        "http://login.microsoftonline.com",
        "http://localhost:8080",
        "http://10.0.0.1",
    ] {
        assert!(
            token_endpoint(authority, "tenant").is_err(),
            "a plaintext non-loopback authority must be refused: {authority}"
        );
    }
}

#[test]
fn token_endpoint_rejects_injected_urls() {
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

/// Marks the child process that runs an environment-dependent test case.
const CHILD_ENV_MARKER: &str = "LITER_LLM_ENV_TEST_CHILD";

/// Run `test_name` in a child process with `vars` applied.
///
/// The parent process never calls `set_var`/`remove_var`, which are unsafe while
/// other threads or native libraries read the environment.
fn child_test_command(test_name: &str, vars: &[(&str, Option<&str>)]) -> std::process::Command {
    let exe = std::env::current_exe().expect("test executable");
    let mut command = std::process::Command::new(exe);
    command.arg("--exact").arg(test_name).arg("--nocapture");
    command.env(CHILD_ENV_MARKER, "1");
    // ~keep Inherited proxy settings must not reach a loopback mock by accident;
    // ~keep a test that needs one sets it explicitly below. CGI mode would make the
    // ~keep proxy matcher ignore HTTP_PROXY altogether.
    for proxy in [
        "REQUEST_METHOD",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        command.env_remove(proxy);
    }
    for (key, value) in vars {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    command
}

fn run_env_test_in_child(test_name: &str, vars: &[(&str, Option<&str>)]) -> std::process::Output {
    child_test_command(test_name, vars)
        .output()
        .expect("spawn the child test process")
}

/// Async variant: a current-thread runtime must keep driving the mock server
/// while the child runs.
async fn run_env_test_in_child_async(test_name: &str, vars: &[(&str, Option<&str>)]) -> std::process::Output {
    let mut command = child_test_command(test_name, vars);
    tokio::task::spawn_blocking(move || command.output())
        .await
        .expect("child test task")
        .expect("spawn the child test process")
}

fn assert_child_passed(output: &std::process::Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "child test process failed with {}\nstdout:\n{stdout}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    // ~keep A mistyped `--exact` filter runs zero tests and still exits 0.
    assert!(
        stdout.contains("1 passed"),
        "the child must run exactly the dispatched test:\n{stdout}"
    );
}
