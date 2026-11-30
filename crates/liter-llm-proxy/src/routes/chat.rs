use axum::Extension;
use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use tower::Service;

use liter_llm::tower::types::{LlmRequest, LlmResponse};
use liter_llm::types::ChatCompletionRequest;

use crate::auth::KeyContext;
use crate::error::ProxyError;
use crate::state::AppState;
use crate::streaming;

/// POST /v1/chat/completions
///
/// Accepts an OpenAI-compatible chat completion request, checks model access
/// for the authenticated key, and dispatches to the appropriate Tower service.
/// When `"stream": true` is present in the request body the response is
/// returned as an SSE stream; otherwise a single JSON body is returned.
#[utoipa::path(
    post,
    path = "/v1/chat/completions",
    tag = "chat",
    request_body(content_type = "application/json", description = "Chat completion request"),
    responses(
        (status = 200, description = "Chat completion response"),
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
pub async fn chat_completions(
    State(state): State<AppState>,
    Extension(key_ctx): Extension<KeyContext>,
    Json(body): Json<serde_json::Value>,
) -> Result<Response, ProxyError> {
    // ~keep Read `stream` and `model` from raw JSON because the typed `stream` field is pub(crate).
    let is_stream = body.get("stream").and_then(serde_json::Value::as_bool).unwrap_or(false);

    let model = body
        .get("model")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| ProxyError::bad_request("missing 'model' field"))?
        .to_owned();

    if !key_ctx.can_access_model(&model) {
        return Err(ProxyError::forbidden(format!(
            "key '{}' is not allowed to access model '{model}'",
            key_ctx.redacted_id()
        )));
    }

    let mut req: ChatCompletionRequest =
        serde_json::from_value(body.clone()).map_err(|e| ProxyError::bad_request(e.to_string()))?;

    let llm_req = if is_stream {
        request_stream_usage(&mut req);
        LlmRequest::ChatStream(req)
    } else {
        LlmRequest::Chat(req)
    };
    let llm_req = llm_req.with_tenant_id(key_ctx.tenant_id.clone());

    let mut svc = state.service_pool.get_service(&model)?;
    let resp = svc.call(llm_req).await?;

    match resp {
        LlmResponse::ChatStream(stream) => Ok(streaming::sse_response(stream)),
        LlmResponse::Chat(completion) => Ok(Json(completion).into_response()),
        other => Err(ProxyError::internal(format!("unexpected response variant: {other:?}"))),
    }
}

/// Make a proxy-originated streaming request ask the upstream for its final
/// usage chunk.
///
/// ~keep The client already requests usage for OpenAI, Azure and custom
/// ~keep endpoints by default (issue #266), but it preserves an explicit caller
/// ~keep override. The proxy enforces per-key `tpm`, so it must see usage even
/// ~keep when the caller disabled it: without a usage chunk the limit cannot
/// ~keep count a streamed response (issue #523). Providers that do not support
/// ~keep `stream_options` strip it in their request transform.
fn request_stream_usage(req: &mut ChatCompletionRequest) {
    req.stream_options.get_or_insert_default().include_usage = Some(true);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat_request(body: serde_json::Value) -> ChatCompletionRequest {
        serde_json::from_value(body).expect("request body must deserialize")
    }

    #[test]
    fn streaming_request_adds_usage_when_the_caller_sent_no_options() {
        let mut req = chat_request(serde_json::json!({"model": "gpt-4o", "messages": [], "stream": true}));

        request_stream_usage(&mut req);

        assert_eq!(
            req.stream_options.and_then(|options| options.include_usage),
            Some(true),
            "a proxy-originated stream must request usage so per-key tpm can count it"
        );
    }

    #[test]
    fn streaming_request_overrides_a_caller_that_disabled_usage() {
        let mut req = chat_request(serde_json::json!({
            "model": "gpt-4o",
            "messages": [],
            "stream": true,
            "stream_options": {"include_usage": false},
        }));

        request_stream_usage(&mut req);

        assert_eq!(
            req.stream_options.and_then(|options| options.include_usage),
            Some(true),
            "the proxy's token accounting cannot be disabled by the caller"
        );
    }
}
