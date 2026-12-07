use super::tests::one_shot_server;
use super::*;
use crate::provider::{OutboundPolicy, set_outbound_policy};
use base64::Engine;
use serial_test::serial;
use std::io::{Read, Write};
use std::net::TcpListener;
/// The fixtures listen on loopback, so ambient proxy variables must not route around them.
fn local_client() -> ReqwestTransport {
    ReqwestTransport::new(reqwest::Client::builder().no_proxy().build().expect("local client"))
}

async fn get_response(url: &str) -> TransportResponse {
    let transport = local_client();
    let request = build_request(
        http::Method::GET,
        url,
        RequestHeaders {
            auth: None,
            extra: &[],
            request_headers: &[],
            defaults: &[],
        },
        None,
        Bytes::new(),
    )
    .expect("build the request");
    transport.execute(request).await.expect("HTTP response")
}

fn read_request_headers(stream: &mut std::net::TcpStream) {
    const MAX_REQUEST_HEADER_BYTES: usize = 4096;
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") {
        assert!(
            headers.len() < MAX_REQUEST_HEADER_BYTES,
            "bounded fixture request headers"
        );
        let mut byte = [0_u8; 1];
        stream.read_exact(&mut byte).expect("read fixture request header byte");
        headers.push(byte[0]);
    }
    assert!(headers.starts_with(b"GET "), "expected fixture GET request");
}

#[tokio::test]
#[serial(outbound_policy)]
async fn should_reject_binary_response_above_configured_limit() {
    const RESPONSE_LIMIT: usize = 4;
    set_outbound_policy(OutboundPolicy::Off);
    let (address, server) = one_shot_server("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nabcde".to_string());
    let result = get_binary_bounded(
        &local_client(),
        &format!("http://{address}/"),
        None,
        &[],
        ResponseReadOptions {
            max_retries: 0,
            max_response_bytes: Some(RESPONSE_LIMIT),
            timeout: None,
            invalid_key_as_400: false,
            provider: None,
            network_rule: None,
            outbound_policy: None,
            retry_policy: crate::http::retry::default_retry_policy(),
            default_headers: &[],
            request_headers: &[],
        },
    )
    .await;
    server.join().expect("join response server");
    assert!(
        result.is_err(),
        "response above {RESPONSE_LIMIT} bytes must be rejected; got {result:?}"
    );
}

const BODY_LIMIT: usize = 2;

#[derive(Clone, Copy, Debug)]
enum BodyOperation {
    PostJson,
    PostBinary,
    Multipart,
    GetJson,
    DeleteJson,
    GetBinary,
}

async fn request_body(operation: BodyOperation, url: &str, limit: Option<usize>) -> Result<Bytes> {
    let client = local_client();
    let body = Bytes::from_static(b"{}");
    match operation {
        BodyOperation::PostBinary => {
            post_binary_bounded(
                &client,
                url,
                None,
                &[],
                body,
                ResponseReadOptions {
                    max_retries: 0,
                    max_response_bytes: limit,
                    timeout: None,
                    invalid_key_as_400: false,
                    provider: None,
                    network_rule: None,
                    outbound_policy: None,
                    retry_policy: crate::http::retry::default_retry_policy(),
                    default_headers: &[],
                    request_headers: &[],
                },
            )
            .await
        }
        BodyOperation::GetBinary => {
            get_binary_bounded(
                &client,
                url,
                None,
                &[],
                ResponseReadOptions {
                    max_retries: 0,
                    max_response_bytes: limit,
                    timeout: None,
                    invalid_key_as_400: false,
                    provider: None,
                    network_rule: None,
                    outbound_policy: None,
                    retry_policy: crate::http::retry::default_retry_policy(),
                    default_headers: &[],
                    request_headers: &[],
                },
            )
            .await
        }
        operation => {
            let value = match operation {
                BodyOperation::PostJson => {
                    post_json_raw_bounded(
                        &client,
                        url,
                        None,
                        &[],
                        body,
                        ResponseReadOptions {
                            max_retries: 0,
                            max_response_bytes: limit,
                            timeout: None,
                            invalid_key_as_400: false,
                            provider: None,
                            network_rule: None,
                            outbound_policy: None,
                            retry_policy: crate::http::retry::default_retry_policy(),
                            default_headers: &[],
                            request_headers: &[],
                        },
                    )
                    .await
                }
                BodyOperation::Multipart => {
                    post_multipart_bounded(
                        &client,
                        url,
                        None,
                        &[],
                        &[],
                        ResponseReadOptions {
                            max_retries: 0,
                            max_response_bytes: limit,
                            timeout: None,
                            invalid_key_as_400: false,
                            provider: None,
                            network_rule: None,
                            outbound_policy: None,
                            retry_policy: crate::http::retry::default_retry_policy(),
                            default_headers: &[],
                            request_headers: &[],
                        },
                    )
                    .await
                }
                BodyOperation::GetJson => {
                    get_json_raw_bounded(
                        &client,
                        url,
                        None,
                        &[],
                        ResponseReadOptions {
                            max_retries: 0,
                            max_response_bytes: limit,
                            timeout: None,
                            invalid_key_as_400: false,
                            provider: None,
                            network_rule: None,
                            outbound_policy: None,
                            retry_policy: crate::http::retry::default_retry_policy(),
                            default_headers: &[],
                            request_headers: &[],
                        },
                    )
                    .await
                }
                BodyOperation::DeleteJson => {
                    delete_json_bounded(
                        &client,
                        url,
                        None,
                        &[],
                        ResponseReadOptions {
                            max_retries: 0,
                            max_response_bytes: limit,
                            timeout: None,
                            invalid_key_as_400: false,
                            provider: None,
                            network_rule: None,
                            outbound_policy: None,
                            retry_policy: crate::http::retry::default_retry_policy(),
                            default_headers: &[],
                            request_headers: &[],
                        },
                    )
                    .await
                }
                _ => unreachable!(),
            }?;
            Ok(Bytes::from(serde_json::to_vec(&value).expect("serialize response")))
        }
    }
}

fn assert_body_limit(error: LiterLlmError, limit: usize) {
    assert!(
        matches!(error, LiterLlmError::Streaming { ref message }
            if message == &format!("HTTP response body exceeds configured limit of {limit} bytes")),
        "expected exact body-limit error, got {error:?}"
    );
}

#[tokio::test]
#[serial(outbound_policy)]
async fn successful_non_json_response_is_a_serialization_error() {
    set_outbound_policy(OutboundPolicy::Off);
    let (address, server) =
        one_shot_server("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 13\r\n\r\n<html></html>".into());
    let result = get_json_raw_bounded(
        &local_client(),
        &format!("http://{address}/"),
        None,
        &[],
        ResponseReadOptions {
            max_retries: 0,
            max_response_bytes: None,
            timeout: None,
            invalid_key_as_400: false,
            provider: None,
            network_rule: None,
            outbound_policy: None,
            retry_policy: crate::http::retry::default_retry_policy(),
            default_headers: &[],
            request_headers: &[],
        },
    )
    .await;
    server.join().expect("join malformed response server");
    assert!(matches!(result, Err(LiterLlmError::Serialization { .. })));
}

#[tokio::test]
#[serial(outbound_policy)]
async fn should_enforce_exact_success_and_final_error_bounds_on_all_six_readers() {
    set_outbound_policy(OutboundPolicy::Off);
    let operations = [
        BodyOperation::PostJson,
        BodyOperation::PostBinary,
        BodyOperation::Multipart,
        BodyOperation::GetJson,
        BodyOperation::DeleteJson,
        BodyOperation::GetBinary,
    ];
    let mut assertions = 0;
    for operation in operations {
        for (status, payload) in [(200, "{}"), (200, "123"), (400, "{}"), (400, "err")] {
            let response = format!(
                "HTTP/1.1 {status} response\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            );
            let (address, server) = one_shot_server(response);
            let result = request_body(operation, &format!("http://{address}/"), Some(BODY_LIMIT)).await;
            server.join().expect("join body server");
            if payload.len() > BODY_LIMIT {
                assert_body_limit(result.expect_err("oversized body"), BODY_LIMIT);
            } else if status == 200 {
                assert_eq!(result.expect("exact-bound response"), Bytes::from_static(b"{}"));
            } else {
                assert!(
                    matches!(result, Err(LiterLlmError::BadRequest { status: 400, .. })),
                    "{operation:?}: {result:?}"
                );
            }
            assertions += 1;
        }
    }
    assert_eq!(assertions, 24);
}

#[tokio::test]
async fn should_bound_chunked_and_close_delimited_bodies_without_content_length() {
    let responses = [
        (
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n1\r\nb\r\n0\r\n\r\n",
            true,
        ),
        (
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n2\r\nbc\r\n0\r\n\r\n",
            false,
        ),
        ("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nab", true),
        ("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nabc", false),
    ];
    for (response, accepted) in responses {
        let (address, server) = one_shot_server(response.into());
        let response = get_response(&format!("http://{address}/")).await;
        assert!(response.headers().get(http::header::CONTENT_LENGTH).is_none());
        let result = read_response_body(response, Some(BODY_LIMIT)).await;
        server.join().expect("join framing server");
        if accepted {
            assert_eq!(result.expect("exact bound"), Bytes::from_static(b"ab"));
        } else {
            assert_body_limit(result.expect_err("over bound"), BODY_LIMIT);
        }
    }
}

#[tokio::test]
async fn should_reject_oversized_headers_before_waiting_for_body() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("header listener");
    let address = listener.local_addr().expect("header address");
    let (release, held) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("header request");
        read_request_headers(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n")
            .expect("write headers only");
        held.recv_timeout(std::time::Duration::from_secs(2))
            .expect("release held body");
    });
    let transport = local_client();
    let request = build_request(
        http::Method::GET,
        &format!("http://{address}/"),
        RequestHeaders {
            auth: None,
            extra: &[],
            request_headers: &[],
            defaults: &[],
        },
        None,
        Bytes::new(),
    )
    .expect("build the request");
    let response = transport.execute(request).await;
    let result = match response {
        Ok(response) => {
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                read_response_body(response, Some(BODY_LIMIT)),
            )
            .await
        }
        Err(error) => {
            release.send(()).expect("release error");
            server.join().expect("join error");
            panic!("headers: {error}");
        }
    };
    release.send(()).expect("release body");
    server.join().expect("join held body");
    assert_body_limit(
        result
            .expect("must reject with body withheld")
            .expect_err("oversized headers"),
        BODY_LIMIT,
    );
}

#[tokio::test]
#[serial(outbound_policy)]
async fn should_bound_final_stream_errors_without_limiting_successful_streams() {
    set_outbound_policy(OutboundPolicy::Off);
    let (address, server) = one_shot_server("HTTP/1.1 400 error\r\nContent-Length: 3\r\n\r\nerr".into());
    let url = format!("http://{address}/");
    let result = crate::http::streaming::post_stream_bounded::<_, serde_json::Value>(
        &local_client(),
        crate::http::request::StreamingPost {
            url: &url,
            auth_header: None,
            extra_headers: &[],
            body: Bytes::from_static(b"{}"),
        },
        |_| Ok(None),
        None,
        ResponseReadOptions {
            max_retries: 0,
            max_response_bytes: Some(BODY_LIMIT),
            timeout: None,
            invalid_key_as_400: false,
            provider: None,
            network_rule: None,
            outbound_policy: None,
            retry_policy: crate::http::retry::default_retry_policy(),
            default_headers: &[],
            request_headers: &[],
        },
    )
    .await;
    server.join().expect("join stream error");
    assert_body_limit(result.err().expect("oversized stream error"), BODY_LIMIT);
    let (address, server) = one_shot_server("HTTP/1.1 400 error\r\nContent-Length: 3\r\n\r\nerr".into());
    let url = format!("http://{address}/");
    let result = crate::http::eventstream::post_eventstream_bounded(
        &local_client(),
        crate::http::request::StreamingPost {
            url: &url,
            auth_header: None,
            extra_headers: &[],
            body: Bytes::from_static(b"{}"),
        },
        |_, _| Ok(None),
        ResponseReadOptions {
            max_retries: 0,
            max_response_bytes: Some(BODY_LIMIT),
            timeout: None,
            invalid_key_as_400: false,
            provider: None,
            network_rule: None,
            outbound_policy: None,
            retry_policy: crate::http::retry::default_retry_policy(),
            default_headers: &[],
            request_headers: &[],
        },
    )
    .await;
    server.join().expect("join eventstream error");
    assert_body_limit(result.err().expect("oversized eventstream error"), BODY_LIMIT);
}

#[tokio::test]
#[serial(outbound_policy)]
async fn should_propagate_native_client_limit_and_preserve_unconfigured_defaults() {
    use crate::client::{ClientConfig, ClientConfigBuilder, DefaultClient, FileClient};
    set_outbound_policy(OutboundPolicy::Off);
    assert_eq!(ClientConfig::new("synthetic").max_response_bytes, None);
    assert!(ClientConfigBuilder::new("synthetic").max_response_bytes(0).is_err());
    assert!(crate::ClientBuilder::new().max_response_bytes(0).is_err());
    for limit in [None, Some(BODY_LIMIT)] {
        let (address, server) = one_shot_server("HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc".into());
        let mut builder = ClientConfigBuilder::new("synthetic")
            .base_url(format!("http://{address}"))
            .load_env(false);
        if let Some(limit) = limit {
            builder = builder.max_response_bytes(limit).expect("nonzero limit");
        }
        let config = builder.build();
        assert_eq!(config.max_response_bytes, limit);
        let client = DefaultClient::new(config, None).expect("local client");
        let result = client.file_content("synthetic").await;
        server.join().expect("join client server");
        if limit.is_some() {
            assert_body_limit(result.expect_err("configured client"), BODY_LIMIT);
        } else {
            assert_eq!(result.expect("legacy unbounded client"), Bytes::from_static(b"abc"));
        }
    }
}

#[tokio::test]
#[serial(outbound_policy)]
async fn should_preserve_nonzero_limit_through_native_type_state_builder() {
    use crate::client::FileClient;
    set_outbound_policy(OutboundPolicy::Off);
    let (address, server) = one_shot_server("HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc".into());
    let client = crate::ClientBuilder::new()
        .max_response_bytes(BODY_LIMIT)
        .expect("nonzero limit")
        .api_key("synthetic")
        .provider("openai")
        .base_url(format!("http://{address}"))
        .build()
        .expect("local type-state client");
    let result = client.file_content("synthetic").await;
    server.join().expect("join type-state server");
    assert_body_limit(result.expect_err("limit survives both type transitions"), BODY_LIMIT);
    let mut invalid = crate::client::ClientConfig::new("synthetic");
    invalid.load_env = false;
    invalid.max_response_bytes = Some(0);
    assert!(matches!(
        crate::client::DefaultClient::new(invalid, None),
        Err(LiterLlmError::BadRequest { status: 400, .. })
    ));
}

#[tokio::test]
#[serial(outbound_policy)]
async fn should_discard_oversized_retry_body_before_reading_bounded_final_success() {
    set_outbound_policy(OutboundPolicy::Off);
    let listener = TcpListener::bind("127.0.0.1:0").expect("retry listener");
    let address = listener.local_addr().expect("retry address");
    let server = std::thread::spawn(move || {
        for response in [
            "HTTP/1.1 503 unavailable\r\nRetry-After: 0\r\nContent-Length: 3\r\nConnection: close\r\n\r\nerr",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}",
        ] {
            let (mut stream, _) = listener.accept().expect("retry request");
            read_request_headers(&mut stream);
            stream.write_all(response.as_bytes()).expect("retry response");
        }
    });
    let result = get_json_raw_bounded(
        &local_client(),
        &format!("http://{address}/"),
        None,
        &[],
        ResponseReadOptions {
            max_retries: 1,
            max_response_bytes: Some(BODY_LIMIT),
            timeout: None,
            invalid_key_as_400: false,
            provider: None,
            network_rule: None,
            outbound_policy: None,
            retry_policy: crate::http::retry::default_retry_policy(),
            default_headers: &[],
            request_headers: &[],
        },
    )
    .await;
    server.join().expect("join retry server");
    assert_eq!(result.expect("discard retry body"), serde_json::json!({}));
}

#[tokio::test]
#[serial(outbound_policy)]
async fn should_keep_successful_stream_traffic_above_retained_body_limit() {
    use futures_util::StreamExt;
    set_outbound_policy(OutboundPolicy::Off);
    const SSE_BODY: &str = "data: 123\n\ndata: [DONE]\n\n";
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{SSE_BODY}",
        SSE_BODY.len()
    );
    let (address, server) = one_shot_server(response);
    let url = format!("http://{address}/");
    let result = crate::http::streaming::post_stream_bounded::<_, serde_json::Value>(
        &local_client(),
        crate::http::request::StreamingPost {
            url: &url,
            auth_header: None,
            extra_headers: &[],
            body: Bytes::from_static(b"{}"),
        },
        |event| {
            serde_json::from_str(event)
                .map(|value| Some(value))
                .map_err(LiterLlmError::serialization)
        },
        None,
        ResponseReadOptions {
            max_retries: 0,
            max_response_bytes: Some(BODY_LIMIT),
            timeout: None,
            invalid_key_as_400: false,
            provider: None,
            network_rule: None,
            outbound_policy: None,
            retry_policy: crate::http::retry::default_retry_policy(),
            default_headers: &[],
            request_headers: &[],
        },
    )
    .await;
    server.join().expect("join healthy stream");
    let mut stream = result.expect("successful stream ignores aggregate body limit");
    assert_eq!(
        stream.next().await.expect("one event").expect("valid event"),
        serde_json::json!(123)
    );
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn should_bound_decoded_gzip_expansion_and_preserve_unconfigured_payload() {
    const DECODED_LENGTH: usize = 128;
    const DECODED_LIMIT: usize = 32;
    const GZIP_BODY: &[u8] = &[
        31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 75, 76, 28, 88, 0, 0, 140, 54, 43, 241, 128, 0, 0, 0,
    ];
    assert!(GZIP_BODY.len() < DECODED_LIMIT);
    for limit in [None, Some(DECODED_LIMIT)] {
        let listener = TcpListener::bind("127.0.0.1:0").expect("gzip listener");
        let address = listener.local_addr().expect("gzip address");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("gzip request");
            read_request_headers(&mut stream);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
                GZIP_BODY.len()
            )
            .expect("gzip headers");
            stream.write_all(GZIP_BODY).expect("gzip body");
        });
        let transport = ReqwestTransport::new(
            reqwest::Client::builder()
                .no_proxy()
                .gzip(true)
                .build()
                .expect("decompression client"),
        );
        let request = build_request(
            http::Method::GET,
            &format!("http://{address}/"),
            RequestHeaders {
                auth: None,
                extra: &[],
                request_headers: &[],
                defaults: &[],
            },
            None,
            Bytes::new(),
        )
        .expect("build the request");
        let response = transport.execute(request).await.expect("gzip response");
        assert!(
            response.headers().get(http::header::CONTENT_LENGTH).is_none(),
            "the fixture must exercise a body whose decoded length is unknown"
        );
        let result = read_response_body(response, limit).await;
        server.join().expect("join gzip server");
        if limit.is_some() {
            assert_body_limit(result.expect_err("decoded expansion"), DECODED_LIMIT);
        } else {
            assert_eq!(
                result.expect("known decoded payload"),
                Bytes::from(vec![b'a'; DECODED_LENGTH])
            );
        }
    }
}

#[test]
fn a_multipart_filename_cannot_inject_part_headers() {
    let parts = [MultipartPart {
        field: "file",
        filename: Some("upload.txt\r\nX-Injected: yes\r\n\r\ncontent"),
        bytes: Bytes::from_static(b"content"),
    }];
    let (_, body) = multipart_body(&parts);
    let body = String::from_utf8(body.to_vec()).expect("the multipart body is text");

    assert!(
        !body.contains("\r\nX-Injected"),
        "a line break in the filename must not start a header: {body}"
    );
    assert!(
        body.contains("filename=\"upload.txt%0D%0AX-Injected: yes%0D%0A%0D%0Acontent\""),
        "the line breaks must be encoded in place: {body}"
    );
    assert_eq!(
        body.matches("\r\n\r\n").count(),
        1,
        "only the part separator may be a blank line: {body}"
    );
}

#[test]
fn a_multipart_filename_escapes_quotes_and_backslashes() {
    let parts = [MultipartPart {
        field: "file",
        filename: Some(r#"a"b\c.txt"#),
        bytes: Bytes::new(),
    }];
    let (_, body) = multipart_body(&parts);
    let body = String::from_utf8(body.to_vec()).expect("the multipart body is text");

    assert!(
        body.contains("filename=\"a\\\"b\\\\c.txt\""),
        "quotes and backslashes must be escaped inside the quoted parameter: {body}"
    );
}

#[test]
fn a_configured_default_header_does_not_replace_a_request_header() {
    let defaults = [
        ("x-test".to_owned(), "default".to_owned()),
        ("x-only-default".to_owned(), "kept".to_owned()),
    ];
    let request = build_request(
        http::Method::GET,
        "https://example.test/",
        RequestHeaders {
            auth: None,
            extra: &[("x-test", "explicit")],
            request_headers: &[],
            defaults: &defaults,
        },
        None,
        Bytes::new(),
    )
    .expect("build the request");

    assert_eq!(
        request.headers().get_all("x-test").iter().count(),
        1,
        "a configured default must not add a second value next to the request's own"
    );
    assert_eq!(
        request.headers().get("x-test").and_then(|value| value.to_str().ok()),
        Some("explicit")
    );
    assert_eq!(
        request
            .headers()
            .get("x-only-default")
            .and_then(|value| value.to_str().ok()),
        Some("kept"),
        "a configured default the request does not set must be applied"
    );
}

#[test]
fn a_repeated_configured_default_header_uses_its_last_value() {
    let defaults = [
        ("x-test".to_owned(), "first".to_owned()),
        ("x-test".to_owned(), "last".to_owned()),
    ];
    let request = build_request(
        http::Method::GET,
        "https://example.test/",
        RequestHeaders {
            auth: None,
            extra: &[],
            request_headers: &[],
            defaults: &defaults,
        },
        None,
        Bytes::new(),
    )
    .expect("build the request");

    assert_eq!(
        request.headers().get_all("x-test").iter().count(),
        1,
        "the last configured value replaces earlier ones, as client defaults do"
    );
    assert_eq!(
        request.headers().get("x-test").and_then(|value| value.to_str().ok()),
        Some("last")
    );
}

#[test]
fn a_caller_supplied_url_value_is_percent_encoded_not_rejected() {
    let request = build_request(
        http::Method::GET,
        "https://example.test/files/a b\u{00e9}.txt",
        RequestHeaders {
            auth: None,
            extra: &[],
            request_headers: &[],
            defaults: &[],
        },
        None,
        Bytes::new(),
    )
    .expect("a value reqwest used to encode must still build");

    assert_eq!(
        request.uri().to_string(),
        "https://example.test/files/a%20b%C3%A9.txt",
        "the value must reach the transport percent-encoded, as reqwest sent it"
    );
}

#[test]
fn an_invalid_url_is_still_a_bad_request() {
    let result = build_request(
        http::Method::GET,
        "not a url",
        RequestHeaders {
            auth: None,
            extra: &[],
            request_headers: &[],
            defaults: &[],
        },
        None,
        Bytes::new(),
    );

    assert!(
        matches!(result, Err(LiterLlmError::BadRequest { status: 400, .. })),
        "an unparseable URL stays a BadRequest: {result:?}"
    );
}

#[test]
fn url_credentials_become_a_basic_authorization_header() {
    let request = build_request(
        http::Method::GET,
        "https://alice:open%20sesame@example.test/v1/models",
        RequestHeaders {
            auth: None,
            extra: &[],
            request_headers: &[],
            defaults: &[],
        },
        None,
        Bytes::new(),
    )
    .expect("build the request");

    assert_eq!(
        request.uri().to_string(),
        "https://example.test/v1/models",
        "the credentials must not stay in the request URL"
    );
    let expected = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("alice:open sesame")
    );
    assert_eq!(
        request
            .headers()
            .get(http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
        Some(expected.as_str()),
        "the percent-decoded credentials must become the Basic header reqwest sent"
    );
}

#[test]
fn an_explicit_authorization_header_wins_over_url_credentials() {
    let request = build_request(
        http::Method::GET,
        "https://alice:secret@example.test/v1/models",
        RequestHeaders {
            auth: Some(("Authorization", "Bearer provider-token")),
            extra: &[],
            request_headers: &[],
            defaults: &[],
        },
        None,
        Bytes::new(),
    )
    .expect("build the request");

    assert_eq!(
        request.uri().to_string(),
        "https://example.test/v1/models",
        "the credentials must not stay in the request URL even when they lose"
    );
    let values: Vec<&str> = request
        .headers()
        .get_all(http::header::AUTHORIZATION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect();
    assert_eq!(
        values,
        vec!["Bearer provider-token"],
        "an explicit Authorization header must take precedence over URL credentials"
    );
}

#[test]
fn url_credentials_beat_a_configured_default_authorization_header() {
    let defaults = [("authorization".to_owned(), "Bearer configured".to_owned())];
    let request = build_request(
        http::Method::GET,
        "https://alice:secret@example.test/v1/models",
        RequestHeaders {
            auth: None,
            extra: &[],
            request_headers: &[],
            defaults: &defaults,
        },
        None,
        Bytes::new(),
    )
    .expect("build the request");

    let expected = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("alice:secret")
    );
    assert_eq!(
        request
            .headers()
            .get(http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
        Some(expected.as_str()),
        "the URL's own credentials are a request header, so a configured default must not win"
    );
}
