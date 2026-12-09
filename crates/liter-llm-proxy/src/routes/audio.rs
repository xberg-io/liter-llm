use axum::extract::{FromRequest, Multipart, Request, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use base64::{Engine, engine::general_purpose::STANDARD};

use liter_llm::tower::types::{LlmRequest, LlmResponse};
use liter_llm::types::audio::{CreateSpeechRequest, CreateTranscriptionRequest};

use crate::auth::KeyContext;
use crate::error::ProxyError;
use crate::state::AppState;

/// POST /v1/audio/speech
///
/// Generate speech audio from text input. Returns raw audio bytes with
/// `Content-Type: audio/mpeg`.
#[utoipa::path(
    post,
    path = "/v1/audio/speech",
    tag = "audio",
    request_body(content_type = "application/json", description = "Speech generation request"),
    responses(
        (status = 200, description = "Audio bytes", content_type = "audio/mpeg"),
        (status = 400, description = "Bad request", body = crate::openapi::ProxyErrorBody),
        (status = 404, description = "Model not found", body = crate::openapi::ProxyErrorBody),
        (status = 422, description = "Unprocessable entity", body = crate::openapi::ProxyErrorBody),
        (status = 401, description = "Unauthorized", body = crate::openapi::ProxyErrorBody),
        (status = 429, description = "Rate limited", body = crate::openapi::ProxyErrorBody),
        (status = 500, description = "Internal server error", body = crate::openapi::ProxyErrorBody),
        (status = 415, description = "Unsupported media type", body = crate::openapi::ProxyErrorBody),
        (status = 503, description = "Service unavailable", body = crate::openapi::ProxyErrorBody),
    ),
    security(("bearer_auth" = [])),
)]
pub async fn create_speech(
    State(state): State<AppState>,
    Extension(key_ctx): Extension<KeyContext>,
    Json(req): Json<CreateSpeechRequest>,
) -> Result<Response, ProxyError> {
    let model = req.model.clone();
    let resp = super::dispatch(&state, &key_ctx, &model, LlmRequest::Speech(req)).await?;

    match resp {
        LlmResponse::Speech(audio_bytes) => Ok(([(header::CONTENT_TYPE, "audio/mpeg")], audio_bytes).into_response()),
        other => Err(ProxyError::internal(format!("unexpected response variant: {other:?}"))),
    }
}

/// POST /v1/audio/transcriptions
///
/// Transcribe audio into text. Returns a JSON transcription response.
#[utoipa::path(
    post,
    path = "/v1/audio/transcriptions",
    tag = "audio",
    request_body(content(
        (serde_json::Value = "application/json"),
        (MultipartTranscription = "multipart/form-data"),
    )),
    responses(
        (status = 200, description = "Transcription response"),
        (status = 400, description = "Bad request", body = crate::openapi::ProxyErrorBody),
        (status = 404, description = "Model not found", body = crate::openapi::ProxyErrorBody),
        (status = 422, description = "Unprocessable entity", body = crate::openapi::ProxyErrorBody),
        (status = 401, description = "Unauthorized", body = crate::openapi::ProxyErrorBody),
        (status = 429, description = "Rate limited", body = crate::openapi::ProxyErrorBody),
        (status = 500, description = "Internal server error", body = crate::openapi::ProxyErrorBody),
        (status = 415, description = "Unsupported media type", body = crate::openapi::ProxyErrorBody),
        (status = 503, description = "Service unavailable", body = crate::openapi::ProxyErrorBody),
    ),
    security(("bearer_auth" = [])),
)]
pub async fn create_transcription(
    State(state): State<AppState>,
    Extension(key_ctx): Extension<KeyContext>,
    request: Request,
) -> Result<Response, Response> {
    let multipart = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("multipart/form-data"));
    let req = if multipart {
        let form = Multipart::from_request(request, &state)
            .await
            .map_err(IntoResponse::into_response)?;
        read_transcription_form(form).await?
    } else {
        Json::<CreateTranscriptionRequest>::from_request(request, &state)
            .await
            .map_err(IntoResponse::into_response)?
            .0
    };
    let model = req.model.clone();
    let resp = super::dispatch(&state, &key_ctx, &model, LlmRequest::Transcribe(req))
        .await
        .map_err(IntoResponse::into_response)?;

    match resp {
        LlmResponse::Transcribe(r) => Ok(Json(r).into_response()),
        other => Err(ProxyError::internal(format!("unexpected response variant: {other:?}")).into_response()),
    }
}

#[derive(utoipa::ToSchema)]
#[allow(dead_code)]
struct MultipartTranscription {
    model: String,
    #[schema(value_type = String, format = Binary)]
    file: Vec<u8>,
    language: Option<String>,
    prompt: Option<String>,
    response_format: Option<String>,
    temperature: Option<f64>,
}

async fn read_transcription_form(mut form: Multipart) -> Result<CreateTranscriptionRequest, Response> {
    let mut request = CreateTranscriptionRequest::default();
    while let Some(field) = form.next_field().await.map_err(IntoResponse::into_response)? {
        let name = field.name().unwrap_or_default();
        if name == "file" {
            let bytes = field.bytes().await.map_err(IntoResponse::into_response)?;
            request.file = STANDARD.encode(bytes);
            continue;
        }

        let name = name.to_owned();
        let value = field.text().await.map_err(IntoResponse::into_response)?;
        match name.as_str() {
            "model" => request.model = value,
            "language" => request.language = Some(value),
            "prompt" => request.prompt = Some(value),
            "response_format" => request.response_format = Some(value),
            "temperature" => {
                let temperature = value
                    .parse::<f64>()
                    .ok()
                    .filter(|value| (0.0..=1.0).contains(value))
                    .ok_or_else(|| ProxyError::bad_request("temperature must be between 0 and 1").into_response())?;
                request.temperature = Some(temperature);
            }
            "stream" if value == "false" => {}
            _ => return Err(ProxyError::bad_request("unsupported transcription form field").into_response()),
        }
    }

    if request.model.trim().is_empty() || request.file.is_empty() {
        return Err(ProxyError::bad_request("model and a non-empty file are required").into_response());
    }
    Ok(request)
}
