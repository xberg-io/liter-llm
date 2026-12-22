use std::borrow::Cow;

use serde::{Deserialize, Serialize};

/// A chat message in a conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role")]
pub enum Message {
    #[serde(rename = "system")]
    System(SystemMessage),
    #[serde(rename = "user")]
    User(UserMessage),
    #[serde(rename = "assistant")]
    Assistant(AssistantMessage),
    #[serde(rename = "tool")]
    Tool(ToolMessage),
    #[serde(rename = "developer")]
    Developer(DeveloperMessage),
}

#[cfg_attr(alef, alef(skip))]
impl Default for Message {
    fn default() -> Self {
        Self::Assistant(AssistantMessage::default())
    }
}

/// System message guiding model behavior for the entire conversation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SystemMessage {
    /// Instructions or context that apply throughout the conversation.
    ///
    /// Accepts either a plain text string or an array of content parts,
    /// mirroring [`UserContent`] so that `Message::system_with_parts` works.
    pub content: UserContent,
    /// Optional name for the system message source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Prompt-cache breakpoint after this system message.
    ///
    /// Only providers with prompt caching read it; the client drops it from the
    /// request sent to the others.
    #[cfg_attr(alef, alef(skip))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

/// User message in the conversation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UserMessage {
    /// Message content as plain text or array of content parts (text, images, documents, audio).
    pub content: UserContent,
    /// Optional name for the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// User message content as either plain text or a list of multimodal parts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserContent {
    /// Plain text content.
    Text(String),
    /// Array of content parts (text, images, documents, audio).
    Parts(Vec<ContentPart>),
}

#[cfg_attr(alef, alef(skip))]
impl Default for UserContent {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

impl UserContent {
    /// Return the text content as a borrowed `Cow<str>`. For `Text` returns the
    /// inner string; for `Parts` concatenates every `ContentPart::Text` in order.
    /// Returns `None` when the content carries no textual data (e.g. an
    /// image-only `Parts` vec).
    ///
    /// Use [`Self::into_text`] when an owned `String` is needed.
    pub fn as_text(&self) -> Option<Cow<'_, str>> {
        match self {
            UserContent::Text(s) => Some(Cow::Borrowed(s.as_str())),
            UserContent::Parts(parts) => join_text_parts(parts.iter().filter_map(|p| match p {
                ContentPart::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })),
        }
    }

    /// Consume the content and return its text as an owned `String`.
    pub fn into_text(self) -> Option<String> {
        match self {
            UserContent::Text(s) => Some(s),
            UserContent::Parts(parts) => {
                let mut texts = parts.into_iter().filter_map(|p| match p {
                    ContentPart::Text { text, .. } => Some(text),
                    _ => None,
                });
                let first = texts.next()?;
                let mut joined = first;
                for text in texts {
                    joined.push_str(&text);
                }
                Some(joined)
            }
        }
    }
}

impl From<String> for UserContent {
    fn from(s: String) -> Self {
        Self::Text(s)
    }
}

impl From<&str> for UserContent {
    fn from(s: &str) -> Self {
        Self::Text(s.to_owned())
    }
}

/// Prompt-cache breakpoint: the prefix up to and including the marked block is
/// cached by providers that support prompt caching.
///
/// Set it on a [`ContentPart`], a [`SystemMessage`] or a [`ChatCompletionTool`].
/// Anthropic reads it on each of those; providers without prompt caching drop it
/// from the outgoing request.
///
/// The carrier fields on [`SystemMessage`] and [`ChatCompletionTool`] are marked
/// `alef(skip)`: alef 0.132.8 emits a mismatched keyword for this serde-renamed
/// enum field on a converted struct, which fails the generated Python type check.
/// [`ContentPart`] carries it in every binding; the other two carriers are Rust-only
/// in the bindings that honour the skip.
///
/// # Example
///
/// ```
/// use liter_llm::types::{CacheControl, CacheTtl, ContentPart};
///
/// let part = ContentPart::text("Long, reused instructions")
///     .with_cache_control(CacheControl::ephemeral_for(CacheTtl::OneHour));
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CacheControl {
    /// Cache type. `ephemeral` is the only value providers define today.
    #[serde(rename = "type")]
    pub cache_type: CacheType,
    /// How long the cached prefix stays available, when the provider accepts one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<CacheTtl>,
}

impl CacheControl {
    /// An ephemeral cache marker with the provider's default lifetime.
    pub fn ephemeral() -> Self {
        Self {
            cache_type: CacheType::Ephemeral,
            ttl: None,
        }
    }

    /// An ephemeral cache marker with an explicit lifetime.
    pub fn ephemeral_for(ttl: CacheTtl) -> Self {
        Self {
            cache_type: CacheType::Ephemeral,
            ttl: Some(ttl),
        }
    }
}

/// The cache type discriminator; `ephemeral` is the only value in use.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheType {
    /// The cache entry expires after its lifetime.
    #[default]
    Ephemeral,
}

/// Lifetime of a cached prompt prefix.
// ~keep Deserialization also accepts `five_minutes` and `one_hour`: the generated Elixir encoder
// ~keep writes enum atoms by their Elixir names, not the `5m`/`1h` serde wire values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheTtl {
    /// Five minutes.
    #[serde(rename = "5m", alias = "five_minutes")]
    #[default]
    FiveMinutes,
    /// One hour.
    #[serde(rename = "1h", alias = "one_hour")]
    OneHour,
}

impl<'de> Deserialize<'de> for CacheControl {
    /// Accepts both the object form providers use (`{"type": "ephemeral"}`) and the
    /// bare `"ephemeral"` shorthand, so JSON written against either still loads.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Object(Fields),
            Shorthand(CacheType),
        }

        #[derive(Deserialize)]
        struct Fields {
            /// `cache_type` is the generated Elixir encoder's key.
            #[serde(rename = "type", alias = "cache_type", default)]
            cache_type: CacheType,
            #[serde(default)]
            ttl: Option<CacheTtl>,
        }

        Ok(match Repr::deserialize(deserializer)? {
            Repr::Object(fields) => Self {
                cache_type: fields.cache_type,
                ttl: fields.ttl,
            },
            Repr::Shorthand(cache_type) => Self { cache_type, ttl: None },
        })
    }
}

/// A single content part in a user message — text, image, document, or audio.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ContentPart {
    /// Plain text.
    #[serde(rename = "text")]
    Text {
        text: String,
        /// Prompt-cache breakpoint after this part.
        // ~keep Raw-JSON bindings (WASM) pass content parts through in their camelCase form.
        #[serde(default, alias = "cacheControl", skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    /// Image identified by URL (with optional detail level).
    #[serde(rename = "image_url")]
    ImageUrl {
        image_url: ImageUrl,
        /// Prompt-cache breakpoint after this part.
        // ~keep Raw-JSON bindings (WASM) pass content parts through in their camelCase form.
        #[serde(default, alias = "cacheControl", skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    /// Document file (PDF, CSV, etc.) as base64 or URL.
    #[serde(rename = "document")]
    Document {
        document: DocumentContent,
        /// Prompt-cache breakpoint after this part.
        // ~keep Raw-JSON bindings (WASM) pass content parts through in their camelCase form.
        #[serde(default, alias = "cacheControl", skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    /// Audio input as base64.
    #[serde(rename = "input_audio")]
    InputAudio {
        input_audio: AudioContent,
        /// Prompt-cache breakpoint after this part.
        // ~keep Raw-JSON bindings (WASM) pass content parts through in their camelCase form.
        #[serde(default, alias = "cacheControl", skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
}

impl ContentPart {
    /// Attach a prompt-cache breakpoint to this part.
    #[must_use]
    pub fn with_cache_control(mut self, cache_control: CacheControl) -> Self {
        match &mut self {
            Self::Text { cache_control: cc, .. }
            | Self::ImageUrl { cache_control: cc, .. }
            | Self::Document { cache_control: cc, .. }
            | Self::InputAudio { cache_control: cc, .. } => *cc = Some(cache_control),
        }
        self
    }
}

#[cfg_attr(alef, alef(skip))]
impl Default for ContentPart {
    fn default() -> Self {
        Self::Text {
            text: String::new(),
            cache_control: None,
        }
    }
}

/// An image URL reference with optional detail level for processing.
///
/// ~keep No `deny_unknown_fields`: this type is shared with the response side
/// (see [`AssistantPart::OutputImage`]) where it is deserialized from
/// provider output, not just constructed as request input (see #51). A
/// provider adding a new field to its image-output object must not hard-fail
/// the whole response.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ImageUrl {
    /// URL of the image (data URI or HTTP/HTTPS URL).
    pub url: String,
    /// Detail level: low (512x512), high (2x2 tiles), or auto (model-selected).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<ImageDetail>,
}

/// Image detail level controlling token cost and processing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageDetail {
    /// Low detail: scales image to 512x512, uses fewer tokens.
    Low,
    /// High detail: processes up to 2x2 grid of tiles, higher token cost.
    High,
    /// Auto: model chooses low or high based on image dimensions.
    Auto,
}

/// PDF/document content part for vision-capable models.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocumentContent {
    /// Base64-encoded document data or URL.
    pub data: String,
    /// MIME type (e.g., "application/pdf", "text/csv").
    pub media_type: String,
}

/// Audio content part for speech-capable models.
///
/// ~keep No `deny_unknown_fields`: shared with the response side (see
/// [`AssistantPart::OutputAudio`]), same rationale as [`ImageUrl`] (#51).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AudioContent {
    /// Base64-encoded audio data.
    pub data: String,
    /// Audio format (e.g., "wav", "mp3", "ogg").
    pub format: String,
}

/// Content shape for assistant messages.
///
/// `#[serde(untagged)]` means providers returning a plain scalar string for the
/// `content` field still deserialise correctly into `AssistantContent::Text(_)`.
/// Providers returning an array of typed parts (e.g. after an image-generation
/// or audio-synthesis request) deserialise into `AssistantContent::Parts(_)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AssistantContent {
    /// Plain text response (the common case for text-only models).
    Text(String),
    /// Structured parts — text, refusals, output images, output audio.
    Parts(Vec<AssistantPart>),
}

#[cfg_attr(alef, alef(skip))]
impl Default for AssistantContent {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

impl AssistantContent {
    /// Return the text content as a borrowed `Cow<str>`. For `Text` returns the
    /// inner string; for `Parts` concatenates every `AssistantPart::Text` in order.
    /// Returns `None` when the content carries no textual data (e.g. an
    /// image-only `Parts` vec).
    ///
    /// Use [`Self::into_text`] when an owned `String` is needed.
    pub fn as_text(&self) -> Option<Cow<'_, str>> {
        match self {
            AssistantContent::Text(s) => Some(Cow::Borrowed(s.as_str())),
            AssistantContent::Parts(parts) => join_text_parts(parts.iter().filter_map(|p| match p {
                AssistantPart::Text { text } => Some(text.as_str()),
                _ => None,
            })),
        }
    }

    /// Consume the content and return its text as an owned `String`.
    pub fn into_text(self) -> Option<String> {
        match self {
            AssistantContent::Text(s) => Some(s),
            AssistantContent::Parts(parts) => {
                let mut texts = parts.into_iter().filter_map(|p| match p {
                    AssistantPart::Text { text } => Some(text),
                    _ => None,
                });
                let first = texts.next()?;
                let mut joined = first;
                for text in texts {
                    joined.push_str(&text);
                }
                Some(joined)
            }
        }
    }
}

/// Join text parts, borrowing the single-part case and allocating only for several.
fn join_text_parts<'a>(mut parts: impl Iterator<Item = &'a str>) -> Option<Cow<'a, str>> {
    let first = parts.next()?;
    match parts.next() {
        None => Some(Cow::Borrowed(first)),
        Some(second) => {
            let mut joined = String::with_capacity(first.len() + second.len());
            joined.push_str(first);
            joined.push_str(second);
            joined.extend(parts);
            Some(Cow::Owned(joined))
        }
    }
}

impl std::fmt::Display for AssistantContent {
    /// Writes the textual content (see [`AssistantContent::as_text`]). Image-only
    /// or refusal-only `Parts` carry no text and render as an empty string.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_text().as_deref().unwrap_or(""))
    }
}

impl From<String> for AssistantContent {
    fn from(s: String) -> Self {
        Self::Text(s)
    }
}

impl From<&str> for AssistantContent {
    fn from(s: &str) -> Self {
        Self::Text(s.to_owned())
    }
}

/// One part of a structured assistant response.
///
/// `#[serde(tag = "type", rename_all = "snake_case")]` matches OpenAI's
/// parts-spec discriminator (`"type": "text"`, `"type": "output_image"`, …).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AssistantPart {
    /// A text segment of the response.
    Text {
        /// The text content of this part.
        text: String,
    },
    /// A refusal — the model declined to respond.
    Refusal {
        /// The refusal reason.
        refusal: String,
    },
    /// An image produced by the model (e.g. `gpt-image-1`, Gemini Imagen).
    OutputImage {
        /// Image URL or data URI referencing the generated image.
        image_url: ImageUrl,
    },
    /// Audio produced by the model (e.g. `gpt-4o-audio-preview`).
    OutputAudio {
        /// Base64-encoded audio data and its format.
        audio: AudioContent,
    },
}

#[cfg_attr(alef, alef(skip))]
impl Default for AssistantPart {
    fn default() -> Self {
        Self::Text { text: String::new() }
    }
}

/// Assistant's response to a user message.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AssistantMessage {
    /// The assistant's response: plain text, structured parts, or absent.
    ///
    /// `None` is valid when the model replies with tool calls only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<AssistantContent>,
    /// Optional name for the assistant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Tool calls the model wants to execute, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    /// Refusal reason, if the model declined to respond per safety policies.
    ///
    /// Omitted when `None`, so assistant turns re-sent as request history do not
    /// carry a response-only key that strict providers (e.g. Groq) reject (#292).
    /// OpenAI's response schema requires the key on `choices[].message`, so
    /// [`crate::Choice`] serialization restores it as `null`. ~keep
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
    /// Reasoning/thinking tokens returned by the provider, if any (e.g. DeepSeek R1, Qwen
    /// `reasoning_content`, or Anthropic extended thinking).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    /// Reasoning blocks the provider requires back unchanged on the next turn: Anthropic
    /// `thinking` blocks with their `signature`, and `redacted_thinking` blocks. Mistral's
    /// thinking chunks are kept here too, as `mistral_thinking` blocks.
    ///
    /// Leave them on the message when you send the turn back: Anthropic requires thinking
    /// blocks to be returned unchanged, for example alongside tool results. Each block goes
    /// back at its `index` in the turn. A block only goes back to the provider family that
    /// produced it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_blocks: Option<Vec<ThinkingBlock>>,
    /// Gemini 3 `thoughtSignature`s that the provider requires back unchanged: one
    /// entry per [`Self::tool_calls`] item, in order, with an empty string for a call
    /// that carried none.
    ///
    /// Leave them on the message when you send the turn back: Gemini rejects a replayed
    /// function-call turn whose part lost its signature. A streaming reply carries each
    /// signature on the streamed tool call's thought-signature field instead. Other
    /// providers never receive them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signatures: Option<Vec<String>>,
    /// Blocks of a turn that Anthropic's hosted tools produced: `server_tool_use` blocks
    /// and their results (`web_search_tool_result`, `code_execution_tool_result`, ...).
    ///
    /// A hosted tool runs on Anthropic's side, so these are not `tool_calls`: they are kept
    /// here verbatim and sent back unchanged on the next turn, as Anthropic requires. Each
    /// block goes back at its `index` in the turn, or where its offsets put it. Other
    /// providers never receive them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_tool_blocks: Option<Vec<ServerToolBlock>>,
    /// Citations of the turn's text, in the order the provider returned them.
    ///
    /// Anthropic emits these on text blocks, or as `citations_delta` events in a stream.
    /// Each entry carries the provider's citation as compact JSON text and the offset of
    /// the text block it belongs to; the Anthropic request puts it back on that block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citations: Option<Vec<CitationEntry>>,
}

impl AssistantMessage {
    /// Return the assistant's textual response, concatenating all `Text` parts
    /// if the content is structured.
    ///
    /// Returns `None` for `Refusal`-only or `OutputImage`-only responses.
    pub fn text(&self) -> Option<Cow<'_, str>> {
        self.content.as_ref()?.as_text()
    }

    /// Consume the message and return its text as an owned `String`.
    pub fn into_text(self) -> Option<String> {
        self.content?.into_text()
    }

    /// Return the refusal message, if the model declined to respond.
    ///
    /// Checks both the top-level `refusal` field and any `Refusal` parts
    /// inside a structured `content`.
    pub fn refusal_text(&self) -> Option<&str> {
        if let Some(r) = self.refusal.as_deref() {
            return Some(r);
        }
        if let Some(AssistantContent::Parts(parts)) = self.content.as_ref() {
            for part in parts {
                if let AssistantPart::Refusal { refusal } = part {
                    return Some(refusal.as_str());
                }
            }
        }
        None
    }

    /// Return the model's reasoning/thinking tokens, if the provider returned any.
    pub fn reasoning_text(&self) -> Option<&str> {
        self.reasoning_content.as_deref()
    }

    /// Borrow every [`AssistantPart::OutputImage`] part in the response.
    ///
    /// Use [`Self::into_output_images`] to take ownership of them instead (that is
    /// the form the language bindings expose).
    #[cfg_attr(alef, alef(skip))]
    pub fn output_images(&self) -> impl Iterator<Item = &ImageUrl> {
        const EMPTY: &[AssistantPart] = &[];
        let parts = match self.content.as_ref() {
            Some(AssistantContent::Parts(parts)) => parts.as_slice(),
            _ => EMPTY,
        };
        parts.iter().filter_map(|p| match p {
            AssistantPart::OutputImage { image_url } => Some(image_url),
            _ => None,
        })
    }

    /// Take ownership of every [`AssistantPart::OutputImage`] part in the response.
    pub fn into_output_images(self) -> Vec<ImageUrl> {
        match self.content {
            Some(AssistantContent::Parts(parts)) => parts
                .into_iter()
                .filter_map(|p| match p {
                    AssistantPart::OutputImage { image_url } => Some(image_url),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Borrow every [`AssistantPart::OutputAudio`] part in the response.
    ///
    /// Use [`Self::into_output_audio`] to take ownership of them instead (that is
    /// the form the language bindings expose).
    #[cfg_attr(alef, alef(skip))]
    pub fn output_audio(&self) -> impl Iterator<Item = &AudioContent> {
        const EMPTY: &[AssistantPart] = &[];
        let parts = match self.content.as_ref() {
            Some(AssistantContent::Parts(parts)) => parts.as_slice(),
            _ => EMPTY,
        };
        parts.iter().filter_map(|p| match p {
            AssistantPart::OutputAudio { audio } => Some(audio),
            _ => None,
        })
    }

    /// Take ownership of every [`AssistantPart::OutputAudio`] part in the response.
    pub fn into_output_audio(self) -> Vec<AudioContent> {
        match self.content {
            Some(AssistantContent::Parts(parts)) => parts
                .into_iter()
                .filter_map(|p| match p {
                    AssistantPart::OutputAudio { audio } => Some(audio),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// Tool execution result returned to the model.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolMessage {
    /// Result of the tool execution as plain text or an array of content parts
    /// (text, images, documents, audio), mirroring [`UserMessage::content`].
    ///
    /// `#[serde(untagged)]` on [`UserContent`] means a bare JSON string still
    /// deserialises into `Text`, so tool results persisted before this field
    /// carried structured content continue to round-trip.
    pub content: UserContent,
    /// ID of the tool call this result responds to.
    pub tool_call_id: String,
    /// Optional tool/function name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Whether the tool call failed.
    ///
    /// Providers with a distinct error status for tool results (Anthropic,
    /// Bedrock) send it as such; the client drops it from the request sent to
    /// the others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
}

/// Developer message (system-like message for Claude models).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DeveloperMessage {
    /// Developer-specific instructions or context.
    pub content: String,
    /// Optional name for the developer message source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl Message {
    /// Build a user message with multimodal content parts.
    ///
    /// # Example
    ///
    /// ```
    /// use liter_llm::types::{Message, ContentPart};
    ///
    /// let msg = Message::user_with_parts(vec![
    ///     ContentPart::text("Describe this image:"),
    ///     ContentPart::image_png(b"\x89PNG"),
    /// ]);
    /// ```
    pub fn user_with_parts(parts: Vec<ContentPart>) -> Self {
        Self::User(UserMessage {
            content: UserContent::Parts(parts),
            name: None,
        })
    }

    /// Build a system message with multimodal content parts.
    ///
    /// Most providers accept plain-text system messages; this constructor is
    /// for providers (e.g. Anthropic) that support structured system content.
    ///
    /// # Example
    ///
    /// ```
    /// use liter_llm::types::{Message, ContentPart};
    ///
    /// let msg = Message::system_with_parts(vec![
    ///     ContentPart::text("You are a helpful assistant."),
    /// ]);
    /// ```
    pub fn system_with_parts(parts: Vec<ContentPart>) -> Self {
        Self::System(SystemMessage {
            content: UserContent::Parts(parts),
            name: None,
            cache_control: None,
        })
    }

    /// Build an assistant message with structured output parts.
    ///
    /// Use when constructing synthetic assistant turns that include images,
    /// audio, or refusals alongside text.
    ///
    /// # Example
    ///
    /// ```
    /// use liter_llm::types::{Message, AssistantPart};
    ///
    /// let msg = Message::assistant_with_parts(vec![
    ///     AssistantPart::Text { text: "Here is the image:".into() },
    /// ]);
    /// ```
    pub fn assistant_with_parts(parts: Vec<AssistantPart>) -> Self {
        Self::Assistant(AssistantMessage {
            content: Some(AssistantContent::Parts(parts)),
            name: None,
            tool_calls: None,
            refusal: None,
            reasoning_content: None,
            thinking_blocks: None,
            ..Default::default()
        })
    }

    /// Build a tool-result message.
    ///
    /// `content` accepts anything convertible to [`UserContent`] — a plain
    /// string via `.into()`, or `UserContent::Parts(vec![...])` for a
    /// multimodal result (e.g. a tool that returns a screenshot).
    ///
    /// # Example
    ///
    /// ```
    /// use liter_llm::types::{Message, ContentPart, UserContent};
    ///
    /// let text_result = Message::tool_result("call_123", "72°F, sunny");
    ///
    /// let image_result = Message::tool_result(
    ///     "call_456",
    ///     UserContent::Parts(vec![ContentPart::image_png(b"\x89PNG")]),
    /// );
    /// ```
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<UserContent>) -> Self {
        Self::Tool(ToolMessage {
            content: content.into(),
            tool_call_id: tool_call_id.into(),
            name: None,
            is_error: None,
        })
    }
}

impl ContentPart {
    /// Create a text content part.
    ///
    /// # Example
    ///
    /// ```
    /// use liter_llm::types::ContentPart;
    ///
    /// let part = ContentPart::text("Hello, world!");
    /// ```
    pub fn text(s: impl Into<String>) -> Self {
        Self::Text {
            text: s.into(),
            cache_control: None,
        }
    }

    /// Create an image content part from a data URL or HTTP/HTTPS URL.
    ///
    /// Both `image_data_url` and `image_url` produce identical output —
    /// `ImageUrl { url, detail: None }`. The two names exist for caller
    /// clarity: use `image_data_url` when passing a `data:` URI and
    /// `image_url` when passing an HTTPS URL.
    ///
    /// # Example
    ///
    /// ```
    /// use liter_llm::types::ContentPart;
    /// use liter_llm::image::{encode_data_url, IMAGE_PNG};
    ///
    /// let url = encode_data_url(b"\x89PNG", Some(IMAGE_PNG));
    /// let part = ContentPart::image_data_url(url);
    /// ```
    pub fn image_data_url(url: impl Into<String>) -> Self {
        Self::ImageUrl {
            image_url: ImageUrl {
                url: url.into(),
                detail: None,
            },
            cache_control: None,
        }
    }

    /// Create an image content part from an HTTP/HTTPS URL.
    ///
    /// Both `image_url` and `image_data_url` produce identical output —
    /// `ImageUrl { url, detail: None }`. The two names exist for caller
    /// clarity: use `image_url` when passing an HTTPS URL and
    /// `image_data_url` when passing a `data:` URI.
    ///
    /// # Example
    ///
    /// ```
    /// use liter_llm::types::ContentPart;
    ///
    /// let part = ContentPart::image_url("https://example.com/photo.jpg");
    /// ```
    pub fn image_url(url: impl Into<String>) -> Self {
        Self::ImageUrl {
            image_url: ImageUrl {
                url: url.into(),
                detail: None,
            },
            cache_control: None,
        }
    }

    /// Create an image content part with an explicit [`ImageDetail`] level.
    ///
    /// # Example
    ///
    /// ```
    /// use liter_llm::types::{ContentPart, ImageDetail};
    ///
    /// let part = ContentPart::image_with_detail(
    ///     "https://example.com/photo.jpg",
    ///     ImageDetail::High,
    /// );
    /// ```
    pub fn image_with_detail(url: impl Into<String>, detail: ImageDetail) -> Self {
        Self::ImageUrl {
            image_url: ImageUrl {
                url: url.into(),
                detail: Some(detail),
            },
            cache_control: None,
        }
    }

    /// Create an image content part from raw PNG bytes, encoding as a data URL.
    ///
    /// # Example
    ///
    /// ```
    /// use liter_llm::types::ContentPart;
    ///
    /// let part = ContentPart::image_png(b"\x89PNG\r\n\x1a\n");
    /// ```
    pub fn image_png(bytes: &[u8]) -> Self {
        Self::image_data_url(crate::image::encode_data_url(bytes, Some(crate::image::IMAGE_PNG)))
    }

    /// Create an image content part from raw JPEG bytes, encoding as a data URL.
    ///
    /// # Example
    ///
    /// ```
    /// use liter_llm::types::ContentPart;
    ///
    /// let part = ContentPart::image_jpeg(b"\xff\xd8\xff");
    /// ```
    pub fn image_jpeg(bytes: &[u8]) -> Self {
        Self::image_data_url(crate::image::encode_data_url(bytes, Some(crate::image::IMAGE_JPEG)))
    }

    /// Create an image content part from raw WebP bytes, encoding as a data URL.
    ///
    /// # Example
    ///
    /// ```
    /// use liter_llm::types::ContentPart;
    ///
    /// let part = ContentPart::image_webp(b"RIFF");
    /// ```
    pub fn image_webp(bytes: &[u8]) -> Self {
        Self::image_data_url(crate::image::encode_data_url(bytes, Some(crate::image::IMAGE_WEBP)))
    }

    /// Create an image content part from raw TIFF bytes, encoding as a data URL.
    ///
    /// # Example
    ///
    /// ```
    /// use liter_llm::types::ContentPart;
    ///
    /// let part = ContentPart::image_tiff(b"II*\0");
    /// ```
    pub fn image_tiff(bytes: &[u8]) -> Self {
        Self::image_data_url(crate::image::encode_data_url(bytes, Some(crate::image::IMAGE_TIFF)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_content_text_borrows_and_into_text_takes_ownership() {
        let content = UserContent::Text("hello".into());
        assert!(matches!(content.as_text(), Some(Cow::Borrowed("hello"))));
        assert_eq!(content.into_text().as_deref(), Some("hello"));

        let content = UserContent::Parts(vec![
            ContentPart::Text {
                text: "foo".into(),
                cache_control: None,
            },
            ContentPart::ImageUrl {
                image_url: ImageUrl {
                    url: "https://example.com/a.png".into(),
                    detail: None,
                },
                cache_control: None,
            },
            ContentPart::Text {
                text: "bar".into(),
                cache_control: None,
            },
        ]);
        assert!(matches!(content.as_text(), Some(Cow::Owned(ref joined)) if joined == "foobar"));
        assert_eq!(content.into_text().as_deref(), Some("foobar"));
    }

    #[test]
    fn assistant_content_text_borrows_a_single_part() {
        let content = AssistantContent::Parts(vec![AssistantPart::Text { text: "solo".into() }]);
        assert!(matches!(content.as_text(), Some(Cow::Borrowed("solo"))));
        assert_eq!(content.into_text().as_deref(), Some("solo"));
    }

    #[test]
    fn content_part_text_constructor() {
        let part = ContentPart::text("hi");
        let json = serde_json::to_string(&part).expect("serialization should not fail");
        assert_eq!(json, r#"{"type":"text","text":"hi"}"#);
    }

    #[test]
    fn content_part_image_data_url_constructor() {
        let part = ContentPart::image_data_url("data:image/png;base64,aGk=");
        let json = serde_json::to_string(&part).expect("serialization should not fail");
        assert_eq!(
            json,
            r#"{"type":"image_url","image_url":{"url":"data:image/png;base64,aGk="}}"#
        );
    }

    #[test]
    fn content_part_image_with_detail() {
        let part = ContentPart::image_with_detail("https://example.com/img.png", ImageDetail::High);
        let json = serde_json::to_string(&part).expect("serialization should not fail");
        assert_eq!(
            json,
            r#"{"type":"image_url","image_url":{"url":"https://example.com/img.png","detail":"high"}}"#
        );
    }

    #[test]
    fn content_part_image_png_round_trip() {
        let part = ContentPart::image_png(b"hi");
        match &part {
            ContentPart::ImageUrl { image_url, .. } => {
                assert!(
                    image_url.url.starts_with("data:image/png;base64,"),
                    "expected png data URL, got: {}",
                    image_url.url
                );
            }
            other => panic!("expected ImageUrl variant, got: {other:?}"),
        }
    }

    #[test]
    fn message_user_with_parts() {
        let msg = Message::user_with_parts(vec![
            ContentPart::text("hello"),
            ContentPart::image_data_url("data:image/png;base64,aGk="),
        ]);
        let json = serde_json::to_string(&msg).expect("serialization should not fail");
        assert_eq!(
            json,
            r#"{"role":"user","content":[{"type":"text","text":"hello"},{"type":"image_url","image_url":{"url":"data:image/png;base64,aGk="}}]}"#
        );
    }

    #[test]
    fn json_schema_new_defaults_strict_true() {
        let fmt = JsonSchemaFormat::new("S", serde_json::json!({}));
        assert_eq!(fmt.strict, Some(true));
        assert_eq!(fmt.description, None);
        assert_eq!(fmt.name, "S");
    }

    #[test]
    fn json_schema_strict_toggle() {
        let fmt = JsonSchemaFormat::new("S", serde_json::json!({})).strict(false);
        assert_eq!(fmt.strict, Some(false));
    }

    #[test]
    fn json_schema_description_attaches() {
        let fmt = JsonSchemaFormat::new("S", serde_json::json!({})).description("d");
        assert_eq!(fmt.description.as_deref(), Some("d"));
    }

    #[test]
    fn response_format_json_schema_serializes() {
        let fmt = ResponseFormat::json_schema("S", serde_json::json!({"type": "object"}));
        let value = serde_json::to_value(&fmt).expect("serialization must succeed");
        assert_eq!(
            value,
            serde_json::json!({
                "type": "json_schema",
                "json_schema": {
                    "name": "S",
                    "schema": {"type": "object"},
                    "strict": true
                }
            })
        );
        assert!(value["json_schema"].get("description").is_none());
    }

    #[test]
    fn response_format_json_object_serializes() {
        let value = serde_json::to_value(ResponseFormat::json_object()).expect("serialization must succeed");
        assert_eq!(value, serde_json::json!({"type": "json_object"}));
    }

    #[test]
    fn response_format_text_serializes() {
        let value = serde_json::to_value(ResponseFormat::text()).expect("serialization must succeed");
        assert_eq!(value, serde_json::json!({"type": "text"}));
    }

    #[test]
    fn chat_request_serializes_response_format() {
        use crate::types::chat::ChatCompletionRequest;
        let request = ChatCompletionRequest {
            model: "gpt-4o".into(),
            messages: vec![],
            response_format: Some(ResponseFormat::json_schema(
                "PersonSchema",
                serde_json::json!({"type": "object", "properties": {"name": {"type": "string"}}}),
            )),
            ..Default::default()
        };
        let value = serde_json::to_value(&request).expect("serialization must succeed");
        let rf = &value["response_format"];
        assert_eq!(rf["type"], "json_schema");
        assert_eq!(rf["json_schema"]["name"], "PersonSchema");
        assert_eq!(rf["json_schema"]["strict"], true);
    }

    #[test]
    fn assistant_content_text_deserializes_from_scalar_string() {
        let json = r#"{"role":"assistant","content":"hi"}"#;
        let msg: Message = serde_json::from_str(json).expect("must deserialise");
        let Message::Assistant(a) = msg else {
            panic!("expected assistant")
        };
        assert_eq!(a.content, Some(AssistantContent::Text("hi".into())));
    }

    #[test]
    fn assistant_content_parts_deserializes_from_array() {
        let json = r#"{"role":"assistant","content":[{"type":"text","text":"hi"}]}"#;
        let msg: Message = serde_json::from_str(json).expect("must deserialise");
        let Message::Assistant(a) = msg else {
            panic!("expected assistant")
        };
        assert_eq!(
            a.content,
            Some(AssistantContent::Parts(vec![AssistantPart::Text { text: "hi".into() }]))
        );
    }

    #[test]
    fn assistant_content_display_renders_text() {
        assert_eq!(AssistantContent::Text("hi there".into()).to_string(), "hi there");
        let parts = AssistantContent::Parts(vec![
            AssistantPart::Text { text: "a".into() },
            AssistantPart::OutputImage {
                image_url: ImageUrl::default(),
            },
            AssistantPart::Text { text: "b".into() },
        ]);
        assert_eq!(parts.to_string(), "ab");
        let image_only = AssistantContent::Parts(vec![AssistantPart::OutputImage {
            image_url: ImageUrl::default(),
        }]);
        assert_eq!(image_only.to_string(), "");
    }

    #[test]
    fn assistant_message_text_helper_with_text() {
        let a = AssistantMessage {
            content: Some(AssistantContent::Text("hello".into())),
            ..Default::default()
        };
        assert!(matches!(a.text(), Some(Cow::Borrowed("hello"))));
        assert_eq!(a.clone().into_text().as_deref(), Some("hello"));
    }

    #[test]
    fn assistant_message_text_helper_with_parts() {
        let a = AssistantMessage {
            content: Some(AssistantContent::Parts(vec![
                AssistantPart::Text { text: "foo".into() },
                AssistantPart::Text { text: "bar".into() },
            ])),
            ..Default::default()
        };
        assert!(matches!(a.text(), Some(Cow::Owned(ref joined)) if joined == "foobar"));
        assert_eq!(a.into_text().as_deref(), Some("foobar"));
    }

    #[test]
    fn assistant_message_text_helper_with_refusal_only_is_none() {
        let a = AssistantMessage {
            content: Some(AssistantContent::Parts(vec![AssistantPart::Refusal {
                refusal: "I cannot do that.".into(),
            }])),
            ..Default::default()
        };
        assert_eq!(a.text(), None);
    }

    #[test]
    fn assistant_part_output_image_serializes() {
        let part = AssistantPart::OutputImage {
            image_url: ImageUrl {
                url: "data:image/png;base64,aGk=".into(),
                detail: None,
            },
        };
        let json = serde_json::to_string(&part).expect("must serialise");
        assert_eq!(
            json,
            r#"{"type":"output_image","image_url":{"url":"data:image/png;base64,aGk="}}"#
        );
    }

    #[test]
    fn assistant_part_output_audio_serializes() {
        let part = AssistantPart::OutputAudio {
            audio: AudioContent {
                data: "aGk=".into(),
                format: "wav".into(),
            },
        };
        let json = serde_json::to_string(&part).expect("must serialise");
        assert_eq!(
            json,
            r#"{"type":"output_audio","audio":{"data":"aGk=","format":"wav"}}"#
        );
    }

    #[test]
    fn message_system_with_parts_serializes() {
        let msg = Message::system_with_parts(vec![ContentPart::text("You are helpful.")]);
        let json = serde_json::to_string(&msg).expect("must serialise");
        assert_eq!(
            json,
            r#"{"role":"system","content":[{"type":"text","text":"You are helpful."}]}"#
        );
    }

    /// A `None` refusal is omitted from request messages: strict
    /// OpenAI-compatible providers reject the response-only key in assistant
    /// history (#292). `Choice` restores it for responses.
    #[test]
    fn message_assistant_with_parts_round_trips() {
        let msg = Message::assistant_with_parts(vec![AssistantPart::Text { text: "ok".into() }]);
        let json = serde_json::to_string(&msg).expect("must serialise");
        assert_eq!(json, r#"{"role":"assistant","content":[{"type":"text","text":"ok"}]}"#);

        let back: Message = serde_json::from_str(&json).expect("must round-trip");
        assert_eq!(back, msg);

        let with_null: Message =
            serde_json::from_str(r#"{"role":"assistant","content":"ok","refusal":null}"#).expect("must parse");
        assert!(
            matches!(with_null, Message::Assistant(ref a) if a.refusal.is_none()),
            "an explicit null from a provider must still deserialise to None"
        );
    }

    #[test]
    fn assistant_history_omits_absent_refusal_but_keeps_present_one() {
        let request = crate::ChatCompletionRequest {
            model: "groq/llama-3.3-70b-versatile".into(),
            messages: vec![
                Message::user_with_parts(vec![ContentPart::text("hi")]),
                Message::Assistant(AssistantMessage {
                    content: Some(AssistantContent::Text("hello".into())),
                    ..Default::default()
                }),
                Message::user_with_parts(vec![ContentPart::text("bye")]),
            ],
            ..Default::default()
        };
        let value = serde_json::to_value(&request).expect("must serialise");
        for message in value["messages"].as_array().expect("messages array") {
            assert!(message.get("refusal").is_none(), "unexpected refusal key in {message}");
        }

        let refused = Message::Assistant(AssistantMessage {
            refusal: Some("I cannot help with that.".into()),
            ..Default::default()
        });
        let value = serde_json::to_value(&refused).expect("must serialise");
        assert_eq!(value["refusal"], "I cannot help with that.");
    }

    #[test]
    fn assistant_output_images_and_audio_helpers() {
        let url = ImageUrl {
            url: "data:image/png;base64,aGk=".into(),
            detail: None,
        };
        let audio = AudioContent {
            data: "aGk=".into(),
            format: "wav".into(),
        };
        let a = AssistantMessage {
            content: Some(AssistantContent::Parts(vec![
                AssistantPart::OutputImage { image_url: url.clone() },
                AssistantPart::OutputAudio { audio: audio.clone() },
            ])),
            ..Default::default()
        };
        assert_eq!(a.output_images().collect::<Vec<_>>(), vec![&url]);
        assert_eq!(a.output_audio().collect::<Vec<_>>(), vec![&audio]);
        assert_eq!(a.clone().into_output_images(), vec![url.clone()]);
        assert_eq!(a.into_output_audio(), vec![audio.clone()]);
    }

    #[test]
    fn system_message_content_from_string_back_compat() {
        let json = r#"{"role":"system","content":"You are a helpful assistant."}"#;
        let msg: Message = serde_json::from_str(json).expect("must deserialise");
        let Message::System(s) = msg else {
            panic!("expected system")
        };
        assert_eq!(s.content, UserContent::Text("You are a helpful assistant.".into()));
    }

    /// Critical backward-compatibility test: persisted/serialized tool messages from
    /// before `ToolMessage::content` became `UserContent` are a bare JSON string.
    /// `UserContent`'s `#[serde(untagged)]` must still parse that into `Text`.
    #[test]
    fn tool_message_content_deserializes_from_bare_string_back_compat() {
        let json = r#"{"role":"tool","tool_call_id":"call_789","content":"15°C, sunny"}"#;
        let msg: Message = serde_json::from_str(json).expect("bare string content must deserialise");
        let Message::Tool(t) = msg else {
            panic!("expected tool message, got: {msg:?}")
        };
        assert_eq!(t.content, UserContent::Text("15°C, sunny".into()));
        assert_eq!(t.tool_call_id, "call_789");
        assert_eq!(t.name, None);
    }

    #[test]
    fn tool_message_content_parts_round_trip() {
        let msg = Message::Tool(ToolMessage {
            content: UserContent::Parts(vec![
                ContentPart::text("Here is a screenshot:"),
                ContentPart::image_data_url("data:image/png;base64,aGk="),
            ]),
            tool_call_id: "call_screenshot".into(),
            is_error: None,
            name: Some("take_screenshot".into()),
        });
        let json = serde_json::to_string(&msg).expect("serialization should not fail");
        assert_eq!(
            json,
            r#"{"role":"tool","content":[{"type":"text","text":"Here is a screenshot:"},{"type":"image_url","image_url":{"url":"data:image/png;base64,aGk="}}],"tool_call_id":"call_screenshot","name":"take_screenshot"}"#
        );
        let parsed: Message = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(msg, parsed);
    }

    #[test]
    fn message_tool_result_helper_builds_text_tool_message() {
        let msg = Message::tool_result("call_123", "72°F, sunny");
        let Message::Tool(t) = msg else {
            panic!("expected tool message")
        };
        assert_eq!(t.content, UserContent::Text("72°F, sunny".into()));
        assert_eq!(t.tool_call_id, "call_123");
        assert_eq!(t.name, None);
    }

    #[test]
    fn message_tool_result_helper_builds_parts_tool_message() {
        let msg = Message::tool_result(
            "call_456",
            UserContent::Parts(vec![ContentPart::image_data_url("data:image/png;base64,aGk=")]),
        );
        let Message::Tool(t) = msg else {
            panic!("expected tool message")
        };
        assert_eq!(
            t.content,
            UserContent::Parts(vec![ContentPart::image_data_url("data:image/png;base64,aGk=")])
        );
        assert_eq!(t.tool_call_id, "call_456");
    }

    #[test]
    fn assistant_message_reasoning_content_omitted_when_none() {
        let a = AssistantMessage {
            content: Some(AssistantContent::Text("answer".into())),
            ..Default::default()
        };
        let json = serde_json::to_string(&a).expect("serialization should not fail");
        assert!(
            !json.contains("reasoning_content"),
            "reasoning_content key must be absent when None, got: {json}"
        );
    }

    #[test]
    fn assistant_message_reasoning_content_deserializes_and_is_exposed_via_helper() {
        let json = r#"{"content":"answer","reasoning_content":"because..."}"#;
        let a: AssistantMessage = serde_json::from_str(json).expect("valid assistant message shape");
        assert_eq!(a.reasoning_content.as_deref(), Some("because..."));
        assert_eq!(a.reasoning_text(), Some("because..."));
    }

    #[test]
    fn output_image_part_tolerates_unknown_field_in_image_url() {
        // ~keep Regression test for #51: `ImageUrl` is shared between request-side
        // `ContentPart::ImageUrl` and response-side `AssistantPart::OutputImage`.
        // A provider adding a new field to its image-output object (e.g. an `id`
        // or `expires_at`) must not hard-fail the whole response.
        let json = r#"{"type":"output_image","image_url":{"url":"https://example.com/x.png","future_field":"x"}}"#;
        let part: AssistantPart =
            serde_json::from_str(json).expect("unknown field in nested image_url must not fail deserialization");
        match part {
            AssistantPart::OutputImage { image_url } => {
                assert_eq!(image_url.url, "https://example.com/x.png");
            }
            other => panic!("expected OutputImage, got {other:?}"),
        }
    }

    #[test]
    fn output_audio_part_tolerates_unknown_field_in_audio() {
        // ~keep Regression test for #51: same rationale as the ImageUrl case above,
        // for `AudioContent` / `AssistantPart::OutputAudio`.
        let json = r#"{"type":"output_audio","audio":{"data":"YWJj","format":"wav","future_field":42}}"#;
        let part: AssistantPart =
            serde_json::from_str(json).expect("unknown field in nested audio object must not fail deserialization");
        match part {
            AssistantPart::OutputAudio { audio } => {
                assert_eq!(audio.format, "wav");
            }
            other => panic!("expected OutputAudio, got {other:?}"),
        }
    }

    #[test]
    fn cache_control_serializes_as_the_provider_object() {
        assert_eq!(
            serde_json::to_value(CacheControl::ephemeral()).expect("serialization should not fail"),
            serde_json::json!({"type": "ephemeral"})
        );
        assert_eq!(
            serde_json::to_value(CacheControl::ephemeral_for(CacheTtl::OneHour))
                .expect("serialization should not fail"),
            serde_json::json!({"type": "ephemeral", "ttl": "1h"})
        );
    }

    #[test]
    fn cache_control_deserializes_the_object_and_the_shorthand() {
        let typed: CacheControl =
            serde_json::from_str(r#"{"type":"ephemeral","ttl":"5m"}"#).expect("object form should load");
        assert_eq!(typed, CacheControl::ephemeral_for(CacheTtl::FiveMinutes));

        let shorthand: CacheControl = serde_json::from_str(r#""ephemeral""#).expect("shorthand should load");
        assert_eq!(shorthand, CacheControl::ephemeral());
    }

    #[test]
    fn cache_fields_are_omitted_when_unset() {
        let system = Message::System(SystemMessage {
            content: "You are helpful.".into(),
            name: None,
            cache_control: None,
        });
        assert_eq!(
            serde_json::to_value(&system).expect("serialization should not fail"),
            serde_json::json!({"role": "system", "content": "You are helpful."})
        );

        let tool = Message::tool_result("call_1", "sunny");
        assert_eq!(
            serde_json::to_value(&tool).expect("serialization should not fail"),
            serde_json::json!({"role": "tool", "content": "sunny", "tool_call_id": "call_1"})
        );

        let part = ContentPart::text("hi");
        assert_eq!(
            serde_json::to_value(&part).expect("serialization should not fail"),
            serde_json::json!({"type": "text", "text": "hi"})
        );
    }

    #[test]
    fn json_without_cache_fields_deserializes_unchanged() {
        let system: Message = serde_json::from_str(r#"{"role":"system","content":"hi"}"#)
            .expect("a system message without cache_control should load");
        let Message::System(system) = system else {
            panic!("expected a system message");
        };
        assert_eq!(system.cache_control, None);

        let tool: Message = serde_json::from_str(r#"{"role":"tool","content":"out","tool_call_id":"c1"}"#)
            .expect("a tool message without is_error should load");
        let Message::Tool(tool) = tool else {
            panic!("expected a tool message");
        };
        assert_eq!(tool.is_error, None);

        let part: ContentPart = serde_json::from_str(r#"{"type":"text","text":"hi"}"#)
            .expect("a content part without cache_control should load");
        assert_eq!(part, ContentPart::text("hi"));
    }

    #[test]
    fn json_with_raw_cache_control_deserializes_into_the_typed_field() {
        let system: Message =
            serde_json::from_str(r#"{"role":"system","content":"hi","cache_control":{"type":"ephemeral","ttl":"1h"}}"#)
                .expect("the raw cache_control object should load");
        let Message::System(system) = system else {
            panic!("expected a system message");
        };
        assert_eq!(
            system.cache_control,
            Some(CacheControl::ephemeral_for(CacheTtl::OneHour))
        );

        let part: ContentPart = serde_json::from_str(r#"{"type":"text","text":"hi","cache_control":"ephemeral"}"#)
            .expect("the cache_control shorthand should load");
        assert_eq!(
            part,
            ContentPart::text("hi").with_cache_control(CacheControl::ephemeral())
        );
    }

    #[test]
    fn content_part_accepts_the_camel_case_cache_key() {
        // The WASM binding passes content parts through as raw JSON, so the caller's
        // camelCase key must reach the same field as `cache_control`.
        let part: ContentPart =
            serde_json::from_str(r#"{"type":"text","text":"hi","cacheControl":{"type":"ephemeral","ttl":"1h"}}"#)
                .expect("the camelCase cacheControl key should load");
        assert_eq!(
            part,
            ContentPart::text("hi").with_cache_control(CacheControl::ephemeral_for(CacheTtl::OneHour))
        );
    }

    #[test]
    fn cache_control_accepts_the_binding_spellings() {
        // The generated Elixir encoder writes `cache_type` and atom-named TTLs.
        let encoded: CacheControl = serde_json::from_str(r#"{"cache_type":"ephemeral","ttl":"one_hour"}"#)
            .expect("the Elixir encoder's key and TTL spelling should load");
        assert_eq!(encoded, CacheControl::ephemeral_for(CacheTtl::OneHour));

        assert_eq!(
            serde_json::from_str::<CacheTtl>(r#""five_minutes""#).expect("the Elixir TTL spelling should load"),
            CacheTtl::FiveMinutes
        );
    }

    #[test]
    fn prompt_tokens_details_accepts_openai_cache_write_tokens() {
        // OpenAI (GPT-5.6+) and OpenRouter report prompt-cache writes as
        // `cache_write_tokens`; they must land in `cache_creation_tokens`
        // so cost calculation can bill them.
        let details: PromptTokensDetails = serde_json::from_str(r#"{"cached_tokens":100,"cache_write_tokens":400}"#)
            .expect("the OpenAI cache-write key should load");
        assert_eq!(details.cached_tokens, 100);
        assert_eq!(details.cache_creation_tokens, 400);
    }

    #[test]
    fn usage_accepts_null_token_counts() {
        // Some OpenAI-compatible providers send explicit `null` for counters
        // they do not track; these must load as 0 instead of failing the
        // whole response.
        let usage: Usage = serde_json::from_str(
            r#"{"prompt_tokens":null,"completion_tokens":5,"total_tokens":null,
                "prompt_tokens_details":{"cached_tokens":null,"audio_tokens":null,"cache_creation_tokens":null},
                "completion_tokens_details":{"reasoning_tokens":null}}"#,
        )
        .expect("null token counts should load as 0");
        assert_eq!(usage.prompt_tokens, 0);
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.total_tokens, 0);
        assert_eq!(usage.prompt_tokens_details, Some(PromptTokensDetails::default()));
        assert_eq!(
            usage.completion_tokens_details,
            Some(CompletionTokensDetails::default())
        );
    }
}

/// The type discriminator for tool/tool-call objects.
///
/// Per the OpenAI spec this is always `"function"`. Using an enum enforces
/// that constraint at the type level and rejects any other value on
/// deserialization.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolType {
    #[default]
    #[serde(rename = "function")]
    Function,
}

/// A tool the model can invoke (currently, all tools are functions).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatCompletionTool {
    /// Tool type (always "function" in OpenAI spec).
    #[serde(rename = "type")]
    pub tool_type: ToolType,
    /// Function definition with name, description, and JSON schema parameters.
    pub function: FunctionDefinition,
    /// Prompt-cache breakpoint after this tool definition.
    ///
    /// Only providers with prompt caching read it; the client drops it from the
    /// request sent to the others.
    #[cfg_attr(alef, alef(skip))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

/// Function definition exposed to the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FunctionDefinition {
    /// Name of the function. Required and must be alphanumeric + underscores.
    pub name: String,
    /// Human-readable description explaining what the function does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// JSON Schema defining the function's parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<serde_json::Value>,
    /// If true, enforce strict JSON schema validation for arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
}

/// A reasoning block a provider requires back unchanged: an Anthropic `thinking` block
/// with its `signature`, or a `redacted_thinking` block with its encrypted `data`. A Mistral
/// thinking chunk is a `mistral_thinking` block.
///
/// In a stream, each [`crate::types::StreamDelta::thinking_blocks`] entry is a fragment:
/// the first carries `type` (and all of a `redacted_thinking` block), later ones carry
/// `thinking` text to append and, once, the `signature`. In Rust,
/// [`crate::types::ThinkingBlockAccumulator`] merges them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingBlock {
    /// Block type: `thinking`, `redacted_thinking` or `mistral_thinking`. An Anthropic stream
    /// sends it in the first fragment of a block only.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub block_type: Option<String>,
    /// The reasoning text (a summary, or empty, on models that do not return it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    /// Opaque token that verifies the block; required when the block is sent back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// Encrypted reasoning of a `redacted_thinking` block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    /// Position of the block among the content blocks of the provider's turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u32>,
    /// UTF-8 bytes of the turn's text `content` that come before the block. With
    /// `tool_call_offset`, it puts the block back between the right text and tool calls.
    /// Replies without streaming set both, and so does the Rust
    /// [`crate::types::ThinkingBlockAccumulator`]; stream fragments do not. Blocks without
    /// both offsets, or with offsets that do not fit the text, are put back in `index` order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_offset: Option<u32>,
    /// Number of the turn's `tool_calls` that come before the block (see `text_offset`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_offset: Option<u32>,
}

/// A block a provider ran on its own side (a hosted tool), kept for the next turn.
///
/// In a stream, each [server tool block fragment](crate::types::StreamDelta::server_tool_blocks)
/// is a fragment: an opening or whole block carries the block, and the input of a streamed
/// `server_tool_use` block follows as [fragment strings](crate::types::ServerToolBlock::partial_json)
/// to append. The Rust [`crate::types::ChatStreamAccumulator`] merges them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ServerToolBlock {
    /// The content block as the provider returned it. It is the compact JSON text of the
    /// block; the Anthropic request puts the block itself back.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::types::raw_json::option::deserialize"
    )]
    pub block: Option<String>,
    /// Part of the `input` JSON of a streamed `server_tool_use` block, appended in order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_json: Option<String>,
    /// Position of the block among the content blocks of the provider's turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u32>,
    /// UTF-8 bytes of the turn's text `content` that come before the block. With
    /// `tool_call_offset`, it puts the block back between the right text and tool calls.
    /// Replies without streaming set both, and so does the Rust
    /// [`crate::types::ChatStreamAccumulator`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_offset: Option<u32>,
    /// Number of the turn's `tool_calls` that come before the block (see `text_offset`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_offset: Option<u32>,
}

/// One citation of the turn's text, with the text block it belongs to.
///
/// Anthropic requires a web search citation's `encrypted_index` back in later turns, so the
/// block a citation was returned on is kept with it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CitationEntry {
    /// The citation as the provider returned it, as compact JSON text.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::types::raw_json::option::deserialize"
    )]
    pub citation: Option<String>,
    /// UTF-8 byte offset in the turn's `content` of the text block the citation belongs to.
    ///
    /// A reply without streaming records the end of that block. A raw stream chunk leaves
    /// this unset; [`crate::types::ChatStreamAccumulator`] fills it with the text streamed
    /// before the citation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_offset: Option<u32>,
}

/// A tool call the model wants to execute.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Unique ID for this call, used to reference in tool result messages.
    pub id: String,
    /// Tool type (always "function").
    #[serde(rename = "type")]
    pub call_type: ToolType,
    /// Function name and arguments.
    pub function: FunctionCall,
}

/// Function call details.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FunctionCall {
    /// Function name.
    pub name: String,
    /// Arguments as a JSON string (parse with serde_json::from_str).
    pub arguments: String,
}

/// Tool usage mode or a specific tool to call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolChoice {
    /// Predefined mode: auto, required, or none.
    Mode(ToolChoiceMode),
    /// Force a specific tool to be called.
    Specific(SpecificToolChoice),
}

#[cfg_attr(alef, alef(skip))]
impl Default for ToolChoice {
    fn default() -> Self {
        Self::Mode(ToolChoiceMode::default())
    }
}

/// Tool choice mode.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolChoiceMode {
    /// Model may or may not call tools; default behavior.
    #[default]
    Auto,
    /// Model must call at least one tool.
    Required,
    /// Model must not call any tools.
    None,
}

/// Directive to call a specific tool.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpecificToolChoice {
    /// Tool type (always "function").
    #[serde(rename = "type")]
    pub choice_type: ToolType,
    /// The specific function to invoke.
    pub function: SpecificFunction,
}

/// Name of the specific function to invoke.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpecificFunction {
    /// Function name.
    pub name: String,
}

/// Wire format for the chat completions `response_format` field.
///
/// # Provider mapping
///
/// - **OpenAI** (and OpenAI-compatible providers): emitted verbatim as
///   `{"type": "json_schema", "json_schema": {...}}` per the
///   chat-completions spec.
/// - **Gemini / Vertex AI**: translated to
///   `generationConfig.responseMimeType = "application/json"` and
///   `generationConfig.responseJsonSchema = <schema>`. The `name`,
///   `description`, and `strict` fields are dropped — Gemini's
///   structured-output API does not consume them.
/// - **Anthropic**: no native JSON mode. A system instruction is
///   prepended asking the model to respond with valid JSON.
///   `strict` is advisory only; callers should still validate the
///   returned JSON if the schema is load-bearing.
///
/// # Example
///
/// ```no_run
/// # use liter_llm::types::{ResponseFormat, ChatCompletionRequest};
/// # use serde_json::json;
/// let request = ChatCompletionRequest {
///     model: "gpt-4o".into(),
///     messages: vec![],
///     response_format: Some(ResponseFormat::json_schema(
///         "PersonSchema",
///         json!({ "type": "object", "properties": { "name": { "type": "string" } } }),
///     )),
///     ..Default::default()
/// };
/// # let _ = request;
/// ```
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ResponseFormat {
    /// Plain text output (default).
    #[default]
    #[serde(rename = "text")]
    Text,
    /// Output must be valid JSON object (no schema validation).
    #[serde(rename = "json_object")]
    JsonObject,
    /// Output must conform to the specified JSON schema.
    #[serde(rename = "json_schema")]
    JsonSchema { json_schema: JsonSchemaFormat },
}

impl ResponseFormat {
    /// Construct a `json_schema` response format with `strict = true`.
    ///
    /// # Example
    ///
    /// ```
    /// # use liter_llm::types::ResponseFormat;
    /// # use serde_json::json;
    /// let fmt = ResponseFormat::json_schema("MySchema", json!({"type": "object"}));
    /// ```
    pub fn json_schema(name: impl Into<String>, schema: serde_json::Value) -> Self {
        Self::JsonSchema {
            json_schema: JsonSchemaFormat::new(name, schema),
        }
    }

    /// Construct a `json_object` response format (unvalidated JSON).
    ///
    /// # Example
    ///
    /// ```
    /// # use liter_llm::types::ResponseFormat;
    /// let fmt = ResponseFormat::json_object();
    /// ```
    pub fn json_object() -> Self {
        Self::JsonObject
    }

    /// Construct a plain-text response format (the default).
    ///
    /// # Example
    ///
    /// ```
    /// # use liter_llm::types::ResponseFormat;
    /// let fmt = ResponseFormat::text();
    /// ```
    pub fn text() -> Self {
        Self::Text
    }
}

/// JSON Schema specification for constrained output.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JsonSchemaFormat {
    /// Name of the schema (must be unique in the request).
    pub name: String,
    /// Description of what the schema represents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// JSON Schema object defining the output structure.
    pub schema: serde_json::Value,
    /// If true, enforce strict schema validation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
}

impl JsonSchemaFormat {
    /// Create a strict `json_schema` response format with the given name and schema.
    ///
    /// Defaults: `strict = Some(true)`, `description = None`.
    ///
    /// # Example
    ///
    /// ```
    /// # use liter_llm::types::JsonSchemaFormat;
    /// # use serde_json::json;
    /// let fmt = JsonSchemaFormat::new("PersonSchema", json!({"type": "object"}));
    /// assert_eq!(fmt.strict, Some(true));
    /// ```
    pub fn new(name: impl Into<String>, schema: serde_json::Value) -> Self {
        Self {
            name: name.into(),
            description: None,
            schema,
            strict: Some(true),
        }
    }

    /// Override the strict-mode flag.
    ///
    /// # Example
    ///
    /// ```
    /// # use liter_llm::types::JsonSchemaFormat;
    /// # use serde_json::json;
    /// let fmt = JsonSchemaFormat::new("S", json!({})).strict(false);
    /// assert_eq!(fmt.strict, Some(false));
    /// ```
    // ~keep Owned-self builder methods are skipped because they are not FFI-expressible.
    #[cfg_attr(alef, alef(skip))]
    #[must_use]
    pub fn strict(mut self, on: bool) -> Self {
        self.strict = Some(on);
        self
    }

    /// Attach a description shown to the model.
    ///
    /// # Example
    ///
    /// ```
    /// # use liter_llm::types::JsonSchemaFormat;
    /// # use serde_json::json;
    /// let fmt = JsonSchemaFormat::new("S", json!({})).description("A person object");
    /// assert_eq!(fmt.description.as_deref(), Some("A person object"));
    /// ```
    // ~keep Owned-self builder methods are skipped because they are not FFI-expressible.
    // ~keep The method name also collides with the `description` field.
    #[cfg_attr(alef, alef(skip))]
    #[must_use]
    pub fn description(mut self, d: impl Into<String>) -> Self {
        self.description = Some(d.into());
        self
    }
}

/// Deserialize a token counter, treating an explicit JSON `null` as 0.
///
/// `#[serde(default)]` only covers an absent key; some providers send `null`
/// for counters they do not track.
fn u64_or_null<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<u64>::deserialize(deserializer)?.unwrap_or_default())
}

/// Token-usage accounting returned by the provider on each completion / embedding call.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Prompt tokens used. Defaults to 0 when absent (some providers omit this).
    #[serde(default, deserialize_with = "u64_or_null")]
    pub prompt_tokens: u64,
    /// Completion tokens used. Defaults to 0 when absent (e.g. embedding responses).
    #[serde(default, deserialize_with = "u64_or_null")]
    pub completion_tokens: u64,
    /// Total tokens used. Defaults to 0 when absent (some providers omit this).
    #[serde(default, deserialize_with = "u64_or_null")]
    pub total_tokens: u64,
    /// Breakdown of tokens used in the prompt, including cached tokens served
    /// at the provider's discounted cache-read rate. Absent when the provider
    /// does not return prompt-token details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens_details: Option<PromptTokensDetails>,
    /// Breakdown of tokens used in the completion, including reasoning tokens.
    /// Absent when the provider does not return completion-token details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens_details: Option<CompletionTokensDetails>,
}

/// Breakdown of tokens used in the prompt portion of a request.
///
/// `cached_tokens` is included in `Usage::prompt_tokens` — it is *not* an
/// additional charge on top of the prompt token count. When pricing supports
/// a `cache_read_input_token_cost`, the cached portion is billed at the
/// discounted rate and the remainder at the regular input rate.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptTokensDetails {
    /// Cached tokens present in the prompt. Defaults to 0 when absent.
    #[serde(default, deserialize_with = "u64_or_null")]
    pub cached_tokens: u64,
    /// Tokens written to the provider prompt cache. Defaults to 0 when absent.
    /// Also accepts `cache_write_tokens`, the key used by OpenAI and OpenRouter.
    #[serde(default, alias = "cache_write_tokens", deserialize_with = "u64_or_null")]
    pub cache_creation_tokens: u64,
    /// Audio input tokens present in the prompt. Defaults to 0 when absent.
    #[serde(default, deserialize_with = "u64_or_null")]
    pub audio_tokens: u64,
}

/// Breakdown of tokens used in the completion portion of a request.
///
/// `reasoning_tokens` is included in `Usage::completion_tokens` — it is not
/// additional usage on top of the completion token count.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionTokensDetails {
    /// Reasoning or thinking tokens present in the completion. Defaults to 0 when absent.
    #[serde(default, deserialize_with = "u64_or_null")]
    pub reasoning_tokens: u64,
}

/// Stop sequence(s) that cause the model to stop generating.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StopSequence {
    /// Single stop sequence.
    Single(String),
    /// Multiple stop sequences.
    Multiple(Vec<String>),
}

#[cfg_attr(alef, alef(skip))]
impl Default for StopSequence {
    fn default() -> Self {
        Self::Single(String::new())
    }
}
