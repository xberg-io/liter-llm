//! The detail a provider puts in an HTTP error reply survives on the error.
//!
//! These tests go through a mock reply rather than a hand-built error so the
//! assertion covers the reply path that reads the status, headers and body.

#![cfg(feature = "native-http")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

use liter_llm::LiterLlmError;
use liter_llm::client::{ClientConfigBuilder, DefaultClient, LlmClient};
use liter_llm::error::UPSTREAM_ERROR_BODY_MAX_BYTES;
use liter_llm::types::{ChatCompletionRequest, Message, UserMessage};

const API_KEY: &str = "sk-secret-abc123";

fn request() -> ChatCompletionRequest {
    ChatCompletionRequest {
        model: "gpt-4".into(),
        messages: vec![Message::User(UserMessage {
            content: "Hello".into(),
            ..Default::default()
        })],
        ..Default::default()
    }
}

/// A client whose server answers every request with `status`, `headers` and `body`.
fn serve(status: &'static str, headers: &'static str, body: String) -> (DefaultClient, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind response server");
    let base_url = format!("http://{}", listener.local_addr().expect("server address"));
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept request");
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut content_length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read request headers");
            if line.trim().is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_length = value.trim().parse().expect("request content length");
            }
        }
        reader
            .read_exact(&mut vec![0; content_length])
            .expect("read request body");
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("write response");
    });
    let config = ClientConfigBuilder::new(API_KEY)
        .base_url(base_url)
        .max_retries(0)
        .build();
    let client = DefaultClient::new(config, Some("openai/gpt-4")).expect("create client");
    (client, handle)
}

#[tokio::test]
async fn a_429_reply_exposes_its_code_type_request_id_and_body() {
    let headers = "x-request-id: req_abc123\r\nretry-after: 3\r\n";
    let body = r#"{"error":{"message":"Rate limit reached","type":"rate_limit_error","code":"rate_limit_exceeded"}}"#;
    let (client, server) = serve("429 Too Many Requests", headers, body.to_owned());

    let err = client.chat(request()).await.expect_err("the reply is a 429");
    server.join().expect("response server completed");

    let upstream = err.upstream().expect("a 429 reply carries upstream detail");
    assert_eq!(upstream.code.as_deref(), Some("rate_limit_exceeded"));
    assert_eq!(upstream.error_type.as_deref(), Some("rate_limit_error"));
    assert_eq!(upstream.request_id.as_deref(), Some("req_abc123"));
    assert_eq!(upstream.status, 429);
    assert_eq!(upstream.provider.as_deref(), Some("custom"));
    assert!(upstream.body.contains("Rate limit reached"), "{}", upstream.body);
    assert!(
        upstream
            .headers
            .iter()
            .any(|(name, value)| name == "x-request-id" && value == "req_abc123"),
        "{:?}",
        upstream.headers
    );
    assert_eq!(err.status_code(), 429);
    assert_eq!(err.retry_after(), Some(Duration::from_secs(3)));
    assert_eq!(err.to_string(), "rate limited: Rate limit reached");
}

#[tokio::test]
async fn a_408_and_a_500_reply_expose_their_status() {
    let (client, server) = serve(
        "408 Request Timeout",
        "",
        r#"{"error":{"message":"took too long"}}"#.to_owned(),
    );
    let err = client.chat(request()).await.expect_err("the reply is a 408");
    server.join().expect("response server completed");
    assert_eq!(err.status_code(), 408);
    assert_eq!(err.to_string(), "request timeout");
    assert!(err.upstream().is_none(), "a timeout keeps its message-only shape");

    let (client, server) = serve(
        "500 Internal Server Error",
        "",
        r#"{"error":{"message":"backend broke"}}"#.to_owned(),
    );
    let err = client.chat(request()).await.expect_err("the reply is a 500");
    server.join().expect("response server completed");
    assert_eq!(err.status_code(), 500);
    assert_eq!(err.to_string(), "server error: backend broke");
    let upstream = err.upstream().expect("a 500 reply carries upstream detail");
    assert_eq!(upstream.status, 500);
    assert!(upstream.body.contains("backend broke"), "{}", upstream.body);
}

#[tokio::test]
async fn a_secret_echoed_in_the_body_is_redacted() {
    let body =
        format!(r#"{{"error":{{"message":"Incorrect API key provided: {API_KEY}","type":"invalid_request_error"}}}}"#);
    let (client, server) = serve("401 Unauthorized", "", body);

    let err = client.chat(request()).await.expect_err("the reply is a 401");
    server.join().expect("response server completed");

    let upstream = err.upstream().expect("a 401 reply carries upstream detail");
    assert!(
        !upstream.body.contains(API_KEY),
        "the key survived in {}",
        upstream.body
    );
    assert!(upstream.body.contains("[REDACTED]"), "{}", upstream.body);
    assert_eq!(
        err.to_string(),
        "authentication failed: Incorrect API key provided: [REDACTED]"
    );
}

#[tokio::test]
async fn an_oversized_body_is_truncated() {
    let padding = "x".repeat(UPSTREAM_ERROR_BODY_MAX_BYTES * 2);
    let body = format!(r#"{{"error":{{"message":"{padding}"}}}}"#);
    let (client, server) = serve("500 Internal Server Error", "", body);

    let err = client.chat(request()).await.expect_err("the reply is a 500");
    server.join().expect("response server completed");

    let upstream = err.upstream().expect("a 500 reply carries upstream detail");
    assert!(
        upstream.body.len() <= UPSTREAM_ERROR_BODY_MAX_BYTES + '…'.len_utf8(),
        "body was {} bytes",
        upstream.body.len()
    );
    assert!(
        upstream.body.ends_with('…'),
        "{}",
        &upstream.body[upstream.body.len().saturating_sub(16)..]
    );
}

/// A reply without detail still keeps the normal shape: `upstream()` is `None`.
#[test]
fn a_local_error_carries_no_upstream_detail() {
    let err = LiterLlmError::Network {
        message: "connection reset".into(),
    };
    assert!(err.upstream().is_none());
}
