//! Token counting via HuggingFace tokenizers.
//!
//! Feature-gated behind `tokenizer`. Provides lazy-cached tokenizer
//! loading and token counting for text and chat completion requests.
//!
//! # Architecture
//!
//! Tokenizers are loaded from HuggingFace Hub on first use and cached in a
//! process-global `LazyLock<RwLock<HashMap>>`, one cell per tokenizer ID. The
//! map lock is held only long enough to clone a cell: a cache hit returns
//! immediately, and a miss inserts a fresh cell before loading, so a slow load
//! never blocks callers for other models. A per-cell mutex makes concurrent
//! first callers for one model share a single load; a failed load leaves the
//! cell empty, so a later call retries.
//!
//! # Model Mapping
//!
//! Model name prefixes are mapped to HuggingFace tokenizer repository IDs via
//! [`resolve_tokenizer_id`]. Unknown models fall back to the GPT-4o tokenizer,
//! which gives a reasonable approximation for most modern LLMs.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, RwLock};

use tokenizers::{EncodeOptions, Tokenizer};

use crate::error::{LiterLlmError, Result};
use crate::types::{AssistantContent, AssistantPart, ChatCompletionRequest, ContentPart, Message, UserContent};

/// A lazily loaded tokenizer plus the lock that serializes its first load.
#[derive(Default)]
struct TokenizerSlot {
    /// Set once a load succeeds; stays empty after a failed load so a later call can retry.
    tokenizer: OnceLock<Arc<Tokenizer>>,
    /// Held only while loading, so concurrent first callers for this ID share one load.
    load: Mutex<()>,
}

/// Process-global tokenizer cache keyed by HuggingFace tokenizer ID.
static TOKENIZER_CACHE: LazyLock<RwLock<HashMap<String, Arc<TokenizerSlot>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Test-only override for the HuggingFace load, used to simulate slow and failing loads.
#[cfg(test)]
type TokenizerLoader = dyn Fn(&str) -> std::result::Result<Tokenizer, String> + Send + Sync;

#[cfg(test)]
static TOKENIZER_LOADER: LazyLock<Mutex<Option<Arc<TokenizerLoader>>>> = LazyLock::new(|| Mutex::new(None));

/// Map a model name to the HuggingFace tokenizer repository ID best
/// approximating its vocabulary.
///
/// The mapping is based on model name prefixes. When no prefix matches,
/// the GPT-4o tokenizer is used as a reasonable default for modern LLMs.
fn resolve_tokenizer_id(model: &str) -> &'static str {
    if model.starts_with("gpt-4")
        || model.starts_with("gpt-3.5")
        || model.starts_with("chatgpt")
        || model.starts_with("o1")
        || model.starts_with("o3")
        || model.starts_with("o4")
    {
        "Xenova/gpt-4o"
    } else if model.starts_with("claude") || model.starts_with("anthropic") {
        "Xenova/claude-tokenizer"
    } else if model.starts_with("gemini") || model.starts_with("vertex_ai") {
        "google/gemma-2b"
    } else if model.starts_with("mistral") || model.starts_with("codestral") {
        "mistralai/Mistral-7B-v0.1"
    } else if model.starts_with("command") || model.starts_with("cohere") {
        "Cohere/command-r-plus-tokenizer"
    } else if model.starts_with("llama") || model.starts_with("meta-llama") {
        "meta-llama/Meta-Llama-3-8B"
    } else {
        "Xenova/gpt-4o"
    }
}

/// Retrieve a cached tokenizer or load one from HuggingFace Hub.
///
/// The map lock only guards the cache map: it is released before any load, so
/// a slow load cannot block callers for other models. A per-cell mutex makes
/// concurrent first callers for the same model share one load.
fn get_or_load_tokenizer(model: &str) -> Result<Arc<Tokenizer>> {
    let tokenizer_id = resolve_tokenizer_id(model);
    let slot = tokenizer_slot(tokenizer_id)?;

    if let Some(tokenizer) = slot.tokenizer.get() {
        return Ok(Arc::clone(tokenizer));
    }

    let _load = slot.load.lock().map_err(|e| LiterLlmError::InternalError {
        message: format!("tokenizer load lock poisoned: {e}"),
    })?;

    // Another caller may have completed the load while this one waited for the cell's lock.
    if let Some(tokenizer) = slot.tokenizer.get() {
        return Ok(Arc::clone(tokenizer));
    }

    // A failed load returns before the cell is initialized, leaving it empty for a later retry.
    let tokenizer = load_tokenizer(tokenizer_id)?;
    Ok(Arc::clone(slot.tokenizer.get_or_init(|| tokenizer)))
}

/// Look up the cache cell for `tokenizer_id`, inserting an empty one on a miss.
fn tokenizer_slot(tokenizer_id: &str) -> Result<Arc<TokenizerSlot>> {
    {
        let cache = TOKENIZER_CACHE.read().map_err(|e| LiterLlmError::InternalError {
            message: format!("tokenizer cache lock poisoned: {e}"),
        })?;
        if let Some(slot) = cache.get(tokenizer_id) {
            return Ok(Arc::clone(slot));
        }
    }

    let mut cache = TOKENIZER_CACHE.write().map_err(|e| LiterLlmError::InternalError {
        message: format!("tokenizer cache lock poisoned: {e}"),
    })?;
    // A concurrent miss may have inserted the cell between the read and write locks.
    Ok(Arc::clone(cache.entry(tokenizer_id.to_owned()).or_default()))
}

/// Load a tokenizer from HuggingFace Hub, honoring the test-only loader override.
fn load_tokenizer(tokenizer_id: &str) -> Result<Arc<Tokenizer>> {
    #[cfg(test)]
    {
        let loader = TOKENIZER_LOADER
            .lock()
            .expect("tokenizer loader lock should not be poisoned")
            .clone();
        if let Some(loader) = loader {
            return loader(tokenizer_id)
                .map(Arc::new)
                .map_err(|e| tokenizer_load_error(tokenizer_id, &e));
        }
    }

    download_tokenizer(tokenizer_id)
        .map(Arc::new)
        .map_err(|e| tokenizer_load_error(tokenizer_id, &e))
}

/// Fetch `tokenizer.json` from the Hub's `main` revision, or its local cache, and load it.
///
/// The endpoint, cache directory and token come from `HF_ENDPOINT`, `HF_HOME` and the token file.
fn download_tokenizer(tokenizer_id: &str) -> std::result::Result<Tokenizer, Box<dyn std::error::Error + Send + Sync>> {
    let api = hf_hub::api::sync::ApiBuilder::from_env().build()?;
    let path = api.model(tokenizer_id.to_owned()).get("tokenizer.json")?;
    tokenizers::from_file(path)
}

/// A Hub load failure is an environment problem, not a bad request, so callers may retry it.
fn tokenizer_load_error(tokenizer_id: &str, error: &dyn std::fmt::Display) -> LiterLlmError {
    LiterLlmError::Network {
        message: format!("failed to load tokenizer '{tokenizer_id}': {error}"),
    }
}

/// Count tokens in a text string using the tokenizer for the given model.
///
/// The tokenizer is resolved from the model name prefix (e.g. `"gpt-4o"` maps
/// to the `Xenova/gpt-4o` HuggingFace tokenizer). Tokenizers are cached after
/// first load.
///
/// # Errors
///
/// Returns [`LiterLlmError::Network`] if the tokenizer cannot be loaded from
/// HuggingFace Hub (e.g. a network failure on first use),
/// [`LiterLlmError::InternalError`] if a tokenizer cache lock is poisoned, or
/// [`LiterLlmError::BadRequest`] if the text cannot be tokenized.
pub fn count_tokens(model: &str, text: &str) -> Result<usize> {
    let tokenizer = get_or_load_tokenizer(model)?;
    encoded_len(&tokenizer, text)
}

/// Number of tokens `text` encodes to, without the post-processor's special tokens.
fn encoded_len(tokenizer: &Tokenizer, text: &str) -> Result<usize> {
    let encodings = tokenizer
        .encode(text, &EncodeOptions::no_specials())
        .wait()
        .map_err(|e| LiterLlmError::BadRequest {
            message: format!("tokenization failed: {e}"),
            status: 400,
            upstream: None,
        })?;
    Ok(encodings.iter().map(|encoding| encoding.len()).sum())
}

/// Extract the text content from a single [`ContentPart`].
///
/// Returns `Some(&str)` for text parts, `None` for images/documents/audio.
fn content_part_text(part: &ContentPart) -> Option<&str> {
    match part {
        ContentPart::Text { text, .. } => Some(text.as_str()),
        ContentPart::ImageUrl { .. } | ContentPart::Document { .. } | ContentPart::InputAudio { .. } => None,
    }
}

/// Extract the text content from a single [`AssistantPart`].
///
/// Returns `Some(&str)` for `Text` parts, `None` for refusals / output media.
fn assistant_part_text(part: &AssistantPart) -> Option<&str> {
    match part {
        AssistantPart::Text { text } => Some(text.as_str()),
        AssistantPart::Refusal { .. } | AssistantPart::OutputImage { .. } | AssistantPart::OutputAudio { .. } => None,
    }
}

/// Count tokens for a full [`ChatCompletionRequest`].
///
/// Sums tokens across all message text contents plus a per-message overhead
/// of ~4 tokens (for role, separators, and formatting metadata). Tool
/// definitions and multimodal content parts (images, audio, documents) are
/// not counted — only textual content contributes to the token total.
///
/// # Errors
///
/// Returns [`LiterLlmError::Network`] if the tokenizer cannot be loaded,
/// [`LiterLlmError::InternalError`] if a tokenizer cache lock is poisoned, or
/// [`LiterLlmError::BadRequest`] if tokenization fails for any message.
pub fn count_request_tokens(model: &str, req: &ChatCompletionRequest) -> Result<usize> {
    let tokenizer = get_or_load_tokenizer(model)?;
    let mut total = 0usize;

    let encode = |t: &str| encoded_len(&tokenizer, t);

    for msg in &req.messages {
        match msg {
            Message::System(m) => total += user_content_token_count(&m.content, &encode)?,
            Message::User(m) => total += user_content_token_count(&m.content, &encode)?,
            Message::Assistant(m) => match &m.content {
                Some(content) => total += assistant_content_token_count(content, &encode)?,
                None => {
                    for call in m.tool_calls.iter().flatten() {
                        total += encode(call.function.arguments.as_str())?;
                    }
                }
            },
            Message::Tool(m) => total += user_content_token_count(&m.content, &encode)?,
            Message::Developer(m) => total += encode(&m.content)?,
        }
    }

    total += req.messages.len() * 4;

    Ok(total)
}

/// Token count of a [`UserContent`] value: the whole string for `Text`, or the
/// sum of every `ContentPart::Text` part for `Parts` (image/document/audio parts
/// carry no textual content and are not counted).
///
/// Shared by system, user, and tool messages — all three carry `UserContent`.
fn user_content_token_count(content: &UserContent, encode: &impl Fn(&str) -> Result<usize>) -> Result<usize> {
    match content {
        UserContent::Text(t) => encode(t),
        UserContent::Parts(parts) => {
            let mut total = 0usize;
            for part in parts {
                if let Some(text) = content_part_text(part) {
                    total += encode(text)?;
                }
            }
            Ok(total)
        }
    }
}

/// Token count of an [`AssistantContent`] value: the whole string for `Text`, or the
/// sum of every `AssistantPart::Text` part for `Parts` (refusal and output image/audio
/// parts carry no textual content and are not counted).
fn assistant_content_token_count(content: &AssistantContent, encode: &impl Fn(&str) -> Result<usize>) -> Result<usize> {
    match content {
        AssistantContent::Text(t) => encode(t),
        AssistantContent::Parts(parts) => {
            let mut total = 0usize;
            for part in parts {
                if let Some(text) = assistant_part_text(part) {
                    total += encode(text)?;
                }
            }
            Ok(total)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Barrier, mpsc};
    use std::thread;
    use std::time::Duration;

    use serial_test::serial;

    use super::*;
    use crate::types::{AssistantMessage, FunctionCall, ToolCall, ToolType};

    /// Model whose tokenizer cache key (`meta-llama/Meta-Llama-3-8B`) is not shared with the
    /// network-backed `#[ignore]`d tests, so seeding it cannot perturb them.
    const OFFLINE_TEST_MODEL: &str = "llama-3-70b";

    /// A `WordLevel` tokenizer whose vocabulary holds only the unknown-token entry, so every
    /// whitespace-separated word encodes to exactly one token.
    const WORD_LEVEL_TOKENIZER_SPEC: &str = r#"{
        "version": "1.0",
        "truncation": null,
        "padding": null,
        "added_tokens": [],
        "normalizer": null,
        "pre_tokenizer": { "type": "WhitespaceSplit" },
        "post_processor": null,
        "decoder": null,
        "model": { "type": "WordLevel", "vocab": { "[UNK]": 0 }, "unk_token": "[UNK]" }
    }"#;

    /// Seed the cache for `model` with a deterministic one-token-per-word tokenizer, so tests
    /// run offline. Idempotent: re-seeding writes the same value under the same key.
    fn seed_tokenizer(model: &str) {
        let tokenizer = tokenizers::from_str(WORD_LEVEL_TOKENIZER_SPEC).expect("tokenizer spec should parse");
        let mut cache = TOKENIZER_CACHE
            .write()
            .expect("tokenizer cache lock should not be poisoned");
        cache.insert(
            resolve_tokenizer_id(model).to_owned(),
            Arc::new(TokenizerSlot {
                tokenizer: OnceLock::from(Arc::new(tokenizer)),
                ..Default::default()
            }),
        );
    }

    /// Seed the process-global cache so `count_request_tokens` runs offline against a
    /// deterministic one-token-per-word tokenizer. Idempotent: re-seeding writes the same value
    /// under the same key, so tests stay order-independent. ~keep
    fn install_offline_tokenizer() {
        seed_tokenizer(OFFLINE_TEST_MODEL);
    }

    /// Drop any cached cell for `model`, so a test starts from a cold cache. ~keep
    fn clear_tokenizer(model: &str) {
        TOKENIZER_CACHE
            .write()
            .expect("tokenizer cache lock should not be poisoned")
            .remove(resolve_tokenizer_id(model));
    }

    /// Installs a test loader for the guard's lifetime and restores the real loader on drop. ~keep
    struct LoaderGuard;

    impl LoaderGuard {
        fn install(loader: impl Fn(&str) -> std::result::Result<Tokenizer, String> + Send + Sync + 'static) -> Self {
            let loader: Arc<TokenizerLoader> = Arc::new(loader);
            *TOKENIZER_LOADER
                .lock()
                .expect("tokenizer loader lock should not be poisoned") = Some(loader);
            Self
        }
    }

    impl Drop for LoaderGuard {
        fn drop(&mut self) {
            *TOKENIZER_LOADER
                .lock()
                .expect("tokenizer loader lock should not be poisoned") = None;
        }
    }

    fn assistant_request(message: AssistantMessage) -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: OFFLINE_TEST_MODEL.to_owned(),
            messages: vec![Message::Assistant(message)],
            ..Default::default()
        }
    }

    fn tool_call(arguments: &str) -> ToolCall {
        ToolCall {
            id: "call_1".to_owned(),
            call_type: ToolType::Function,
            function: FunctionCall {
                name: "lookup".to_owned(),
                arguments: arguments.to_owned(),
            },
        }
    }

    #[test]
    fn count_request_tokens_sums_assistant_text_parts_and_skips_non_text_parts() {
        install_offline_tokenizer();
        let request = assistant_request(AssistantMessage {
            content: Some(AssistantContent::Parts(vec![
                AssistantPart::Text {
                    text: "alpha beta gamma".to_owned(),
                },
                AssistantPart::Refusal {
                    refusal: "I cannot help with that".to_owned(),
                },
                AssistantPart::Text {
                    text: "delta".to_owned(),
                },
            ])),
            ..Default::default()
        });

        let count = count_request_tokens(OFFLINE_TEST_MODEL, &request).expect("counting should succeed");

        assert_eq!(count, 4 + 4, "4 text-part words plus the 4-token per-message overhead");
    }

    #[test]
    fn count_request_tokens_counts_assistant_text_content_and_ignores_tool_calls() {
        install_offline_tokenizer();
        let request = assistant_request(AssistantMessage {
            content: Some(AssistantContent::Text("alpha beta".to_owned())),
            tool_calls: Some(vec![tool_call("one two three four five")]),
            ..Default::default()
        });

        let count = count_request_tokens(OFFLINE_TEST_MODEL, &request).expect("counting should succeed");

        assert_eq!(count, 2 + 4, "present content suppresses tool-call arguments entirely");
    }

    #[test]
    fn count_request_tokens_counts_assistant_tool_call_arguments_when_content_is_absent() {
        install_offline_tokenizer();
        let request = assistant_request(AssistantMessage {
            content: None,
            tool_calls: Some(vec![tool_call("one two three"), tool_call("four five")]),
            ..Default::default()
        });

        let count = count_request_tokens(OFFLINE_TEST_MODEL, &request).expect("counting should succeed");

        assert_eq!(
            count,
            5 + 4,
            "every tool call's arguments are counted when content is absent"
        );
    }

    #[test]
    fn count_request_tokens_counts_nothing_for_an_assistant_message_without_content_or_tool_calls() {
        install_offline_tokenizer();
        let request = assistant_request(AssistantMessage::default());

        let count = count_request_tokens(OFFLINE_TEST_MODEL, &request).expect("counting should succeed");

        assert_eq!(count, 4, "only the per-message overhead remains");
    }

    #[test]
    fn test_resolve_tokenizer_id_openai() {
        assert_eq!(resolve_tokenizer_id("gpt-4o"), "Xenova/gpt-4o");
        assert_eq!(resolve_tokenizer_id("gpt-4-turbo"), "Xenova/gpt-4o");
        assert_eq!(resolve_tokenizer_id("gpt-3.5-turbo"), "Xenova/gpt-4o");
        assert_eq!(resolve_tokenizer_id("chatgpt-4o-latest"), "Xenova/gpt-4o");
        assert_eq!(resolve_tokenizer_id("o1-preview"), "Xenova/gpt-4o");
        assert_eq!(resolve_tokenizer_id("o3-mini"), "Xenova/gpt-4o");
    }

    #[test]
    fn test_resolve_tokenizer_id_anthropic() {
        assert_eq!(resolve_tokenizer_id("claude-3-opus"), "Xenova/claude-tokenizer");
        assert_eq!(resolve_tokenizer_id("anthropic/claude-3"), "Xenova/claude-tokenizer");
    }

    #[test]
    fn test_resolve_tokenizer_id_google() {
        assert_eq!(resolve_tokenizer_id("gemini-pro"), "google/gemma-2b");
        assert_eq!(resolve_tokenizer_id("vertex_ai/gemini-pro"), "google/gemma-2b");
    }

    #[test]
    fn test_resolve_tokenizer_id_mistral() {
        assert_eq!(resolve_tokenizer_id("mistral-large"), "mistralai/Mistral-7B-v0.1");
        assert_eq!(resolve_tokenizer_id("codestral-latest"), "mistralai/Mistral-7B-v0.1");
    }

    #[test]
    fn test_resolve_tokenizer_id_cohere() {
        assert_eq!(
            resolve_tokenizer_id("command-r-plus"),
            "Cohere/command-r-plus-tokenizer"
        );
    }

    #[test]
    fn test_resolve_tokenizer_id_llama() {
        assert_eq!(resolve_tokenizer_id("llama-3-70b"), "meta-llama/Meta-Llama-3-8B");
        assert_eq!(
            resolve_tokenizer_id("meta-llama/Meta-Llama-3-70B"),
            "meta-llama/Meta-Llama-3-8B"
        );
    }

    #[test]
    fn test_resolve_tokenizer_id_unknown_falls_back() {
        assert_eq!(resolve_tokenizer_id("some-unknown-model"), "Xenova/gpt-4o");
    }

    #[test]
    #[serial(tokenizer_loader)]
    fn tokenizer_load_failure_is_a_network_error() {
        clear_tokenizer("gpt-4o");
        let _loader = LoaderGuard::install(|_| Err("simulated hub failure".to_owned()));

        let error = count_tokens("gpt-4o", "hello").expect_err("loading the tokenizer should fail");

        assert!(
            matches!(&error, LiterLlmError::Network { message } if message.contains("simulated hub failure")),
            "a load failure must be Network, got {error:?}"
        );
    }

    #[test]
    #[serial(tokenizer_loader)]
    fn cached_model_returns_while_another_model_loads() {
        seed_tokenizer("mistral-large");
        clear_tokenizer("command-r-plus");

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let loader_entered = Arc::clone(&entered);
        let loader_release = Arc::clone(&release);
        let _loader = LoaderGuard::install(move |id| {
            if id == "Cohere/command-r-plus-tokenizer" {
                loader_entered.wait();
                loader_release.wait();
            }
            tokenizers::from_str(WORD_LEVEL_TOKENIZER_SPEC).map_err(|e| e.to_string())
        });

        let loading = thread::spawn(|| count_tokens("command-r-plus", "alpha beta"));
        entered.wait();

        let (result_tx, result_rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = result_tx.send(count_tokens("mistral-large", "alpha beta"));
        });
        let cached = result_rx.recv_timeout(Duration::from_secs(2));

        // Release the blocked load before asserting, so a failure cannot leave it holding the cache lock.
        release.wait();
        assert_eq!(
            cached
                .expect("a cached model must not wait for another model's load")
                .expect("cached count should succeed"),
            2
        );
        assert_eq!(
            loading
                .join()
                .expect("load thread should not panic")
                .expect("count should succeed"),
            2
        );
    }

    #[test]
    #[serial(tokenizer_loader)]
    fn concurrent_first_calls_share_one_load() {
        clear_tokenizer("claude-3-opus");
        let loads = Arc::new(AtomicUsize::new(0));
        let loader_loads = Arc::clone(&loads);
        let _loader = LoaderGuard::install(move |_| {
            loader_loads.fetch_add(1, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(50));
            tokenizers::from_str(WORD_LEVEL_TOKENIZER_SPEC).map_err(|e| e.to_string())
        });

        let callers: Vec<_> = (0..8)
            .map(|_| thread::spawn(|| count_tokens("claude-3-opus", "alpha beta gamma")))
            .collect();
        for caller in callers {
            assert_eq!(
                caller
                    .join()
                    .expect("caller should not panic")
                    .expect("count should succeed"),
                3
            );
        }

        assert_eq!(
            loads.load(Ordering::SeqCst),
            1,
            "concurrent first callers must share one load"
        );
    }

    /// Integration test: requires network access to download tokenizers from
    /// HuggingFace Hub. Run with `cargo test --features tokenizer -- --ignored`.
    #[test]
    #[ignore]
    fn test_count_tokens_gpt4() {
        let count = count_tokens("gpt-4o", "Hello, world!").expect("tokenization should succeed");
        assert!(count > 0, "token count should be positive");
        assert!(count < 20, "token count for short text should be small");
    }

    /// Integration test: requires network access.
    #[test]
    #[ignore]
    fn test_count_request_tokens() {
        let req = ChatCompletionRequest {
            model: "gpt-4o".to_owned(),
            messages: vec![
                Message::System(crate::types::SystemMessage {
                    content: UserContent::Text("You are a helpful assistant.".to_owned()),
                    name: None,
                    cache_control: None,
                }),
                Message::User(crate::types::UserMessage {
                    content: UserContent::Text("What is 2+2?".to_owned()),
                    name: None,
                }),
            ],
            ..Default::default()
        };
        let count = count_request_tokens("gpt-4o", &req).expect("tokenization should succeed");
        assert!(count >= 8, "should include per-message overhead");
        assert!(count < 100, "short conversation should not be many tokens");
    }
}
