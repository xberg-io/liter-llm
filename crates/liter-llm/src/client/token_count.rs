//! Token counts reported by the provider, before a request is dispatched for generation.

use serde::{Deserialize, Serialize};

use super::{BoxFuture, ChatCompletionRequest, MaybeSendSync, Result};
#[cfg(any(feature = "native-http", feature = "wasm-http"))]
use super::{DefaultClient, LiterLlmError, http, provider, str_pair};

/// A provider's own count of the input tokens of a request.
///
/// This is never a local estimate; for one, see the `tokenizer` feature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[cfg_attr(alef, alef(skip))]
pub struct ProviderTokenCount {
    /// The provider that counted, such as `vertex_ai`.
    pub provider: String,
    /// The publisher model id the count was requested for, without the provider prefix.
    pub model: String,
    /// Input tokens of the request.
    pub total_tokens: u64,
    /// Billable characters of the request, when the provider reports them.
    pub total_billable_characters: Option<u64>,
}

/// Asks the provider how many input tokens a chat request holds, without generating.
///
/// Only Gemini models on Vertex AI are supported. The call uses the same provider routing,
/// project, location, credentials and request translation as [`LlmClient::chat`](super::LlmClient::chat).
/// It goes straight to the provider: Tower middleware (budgets, rate limits, hooks,
/// guardrails, cache) does not see it.
#[cfg_attr(alef, alef(skip))]
pub trait TokenCountClient: MaybeSendSync {
    /// Count the input tokens of `req` with the provider's `countTokens` call.
    ///
    /// `toolConfig` and safety settings are not sent, because `countTokens` does not accept them.
    ///
    /// # Errors
    ///
    /// - [`LiterLlmError::EndpointNotSupported`](crate::LiterLlmError::EndpointNotSupported) for
    ///   another provider, or a Vertex AI model that is not a Gemini model.
    /// - [`LiterLlmError::BadRequest`](crate::LiterLlmError::BadRequest) for a request with
    ///   `extra_body.cached_content`, whose tokens the count would leave out.
    /// - [`LiterLlmError::Authentication`](crate::LiterLlmError::Authentication) when the
    ///   provider denies the call, and the other provider errors as for `chat`.
    fn count_provider_tokens(&self, req: ChatCompletionRequest) -> BoxFuture<'_, Result<ProviderTokenCount>>;
}

/// The `countTokens` reply. `total_tokens` has no default: a reply without it is not a count.
#[cfg(any(feature = "native-http", feature = "wasm-http"))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CountTokensReply {
    total_tokens: u64,
    total_billable_characters: Option<u64>,
}

#[cfg(any(feature = "native-http", feature = "wasm-http"))]
fn unsupported(provider: &str, model: &str) -> LiterLlmError {
    LiterLlmError::EndpointNotSupported {
        endpoint: format!("count_tokens for model {model:?}"),
        provider: provider.to_owned(),
    }
}

/// Reduce a `generateContent` body to the fields `countTokens` accepts.
#[cfg(any(feature = "native-http", feature = "wasm-http"))]
fn count_tokens_body(mut body: serde_json::Value) -> Result<bytes::Bytes> {
    if let Some(fields) = body.as_object_mut() {
        if fields.contains_key("cachedContent") {
            return Err(LiterLlmError::BadRequest {
                message: "Vertex AI countTokens does not accept cachedContent, so the count would leave out the \
                          cached tokens"
                    .into(),
                status: 400,
                upstream: None,
            });
        }
        // ~keep Neither field is prompt content, and `countTokens` rejects unknown fields.
        fields.remove("toolConfig");
        fields.remove("safetySettings");
    }
    serde_json::to_vec(&body)
        .map(bytes::Bytes::from)
        .map_err(LiterLlmError::serialization)
}

#[cfg(any(feature = "native-http", feature = "wasm-http"))]
impl TokenCountClient for DefaultClient {
    fn count_provider_tokens(&self, req: ChatCompletionRequest) -> BoxFuture<'_, Result<ProviderTokenCount>> {
        Box::pin(async move {
            let resolved = self.resolve_provider_for_model(&req.model)?;
            let model = resolved.strip_model_prefix(&req.model).to_owned();
            if resolved.name() != "vertex_ai" || !model.starts_with("gemini-") {
                return Err(unsupported(resolved.name(), &model));
            }

            // ~keep Prepared as a generation request, so the count covers the payload `chat` sends.
            let prepared = self.prepare_request_raw(
                &req,
                |p| p.chat_completions_path(),
                &req.model,
                provider::Endpoint::Chat,
                Some(false),
            )?;
            let Some(model_url) = prepared.url.strip_suffix(":generateContent") else {
                return Err(unsupported(prepared.provider.name(), &model));
            };
            let url = format!("{model_url}:countTokens");
            let body = count_tokens_body(prepared.raw_body.unwrap_or_default())?;

            let (auth_header, credential) = self
                .resolve_auth_header_for_provider(prepared.provider.as_ref())
                .await?;
            let all_headers = self.all_headers_for_provider(
                prepared.provider.as_ref(),
                credential.as_ref(),
                "POST",
                &url,
                &prepared.dynamic_headers,
                &body,
            )?;
            let extra: Vec<(&str, &str)> = all_headers.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();

            let raw = http::request::post_json_raw_bounded(
                self.http.as_ref(),
                &url,
                auth_header.as_ref().map(str_pair),
                &extra,
                body,
                self.response_read_options(prepared.provider.as_ref()),
            )
            .await
            .map_err(|e| prepared.provider.transform_error(e))?;
            let reply = serde_json::from_value::<CountTokensReply>(raw).map_err(LiterLlmError::serialization)?;

            Ok(ProviderTokenCount {
                provider: prepared.provider.name().to_owned(),
                model,
                total_tokens: reply.total_tokens,
                total_billable_characters: reply.total_billable_characters,
            })
        })
    }
}
