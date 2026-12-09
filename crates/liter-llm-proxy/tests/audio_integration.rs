#[allow(dead_code)]
mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::{Json, Router, routing::post};
use http_body_util::BodyExt;
use liter_llm::DefaultClient;
use liter_llm::client::{ClientConfigBuilder, LlmClientRaw};
use liter_llm::types::audio::CreateTranscriptionRequest;
use serde_json::{Value, json};
use tower::ServiceExt;

const TRANSCRIPTION: &str = "/v1/audio/transcriptions";
const WAV: &str = "UklGRgAAAABXQVZF";
const FORM: &str = concat!(
    "--audio\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ntest-model\r\n",
    "--audio\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\nde\r\n",
    "--audio\r\nContent-Disposition: form-data; name=\"response_format\"\r\n\r\njson\r\n",
    "--audio\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\n",
    "Content-Type: audio/wav\r\n\r\nRIFF\0\0\0\0WAVE\r\n",
    "--audio--\r\n",
);

#[tokio::test]
async fn multipart_json_and_raw_transcription_dispatch_to_openrouter() {
    let upstream = Router::new().route(
        "/audio/transcriptions",
        post(|Json(body): Json<Value>| async move {
            if body
                != json!({
                    "model": "example/transcription-model",
                    "input_audio": { "data": WAV, "format": "wav" },
                    "language": "de",
                    "response_format": "json"
                })
            {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "unexpected request body" })),
                );
            }
            (StatusCode::OK, Json(json!({ "text": "Guten Morgen" })))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_url = format!("http://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let mut config = common::test_proxy::default_config(&upstream_url);
    config.models[0].provider_model = "openrouter/example/transcription-model".into();
    let proxy = common::test_proxy::TestProxy::with_config(config);
    let json_body =
        json!({ "model": "test-model", "file": WAV, "language": "de", "response_format": "json" }).to_string();

    for (content_type, body) in [
        ("multipart/form-data; boundary=audio", FORM),
        ("application/json", json_body.as_str()),
    ] {
        let response = proxy
            .router()
            .oneshot(
                Request::post(TRANSCRIPTION)
                    .header("authorization", "Bearer sk-test")
                    .header("content-type", content_type)
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            status,
            StatusCode::OK,
            "{content_type}: {}",
            String::from_utf8_lossy(&bytes)
        );
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["text"], "Guten Morgen");
    }
    let client = DefaultClient::new(
        ClientConfigBuilder::new("sk-test").base_url(upstream_url).build(),
        Some("openrouter/example/transcription-model"),
    )
    .unwrap();
    let exchange = client
        .transcribe_raw(CreateTranscriptionRequest {
            model: "openrouter/example/transcription-model".into(),
            file: WAV.into(),
            language: Some("de".into()),
            response_format: Some("json".into()),
            ..Default::default()
        })
        .await
        .expect("raw transcription sends the OpenRouter input_audio payload");
    assert_eq!(exchange.data.text, "Guten Morgen");
    assert_eq!(
        exchange.raw_request["input_audio"],
        json!({ "data": WAV, "format": "wav" })
    );
    upstream_task.abort();
}

#[tokio::test]
async fn multipart_transcription_requires_an_audio_file() {
    let proxy = common::test_proxy::TestProxy::new("http://127.0.0.1:1");
    let response = proxy
        .router()
        .oneshot(
            Request::post(TRANSCRIPTION)
                .header("authorization", "Bearer sk-test")
                .header("content-type", "multipart/form-data; boundary=audio")
                .body(Body::from(
                    "--audio\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ntest-model\r\n--audio--\r\n",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}
