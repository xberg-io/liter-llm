#[cfg(all(test, feature = "native-http"))]
#[ctor::ctor(unsafe)]
fn init_crypto_for_unit_tests() {
    crate::ensure_crypto_provider();
}

/// A loopback port that fails every request at once and that no other process can take.
///
/// The port listens and closes each connection without a reply, so a request to it fails with
/// a transport error on every platform. A bound socket that never listens is not enough: Linux
/// refuses a connect to it, but macOS drops the SYN and the connect waits for the operating
/// system timeout. The listener keeps the port while the value lives.
/// A port that a test binds and then frees can go to another test process before the test
/// connects to it. Keep the value in a named binding until the test ends, inside a Tokio runtime.
#[cfg(test)]
pub(crate) struct ClosingPort {
    server: tokio::task::JoinHandle<()>,
    address: std::net::SocketAddr,
    url: String,
}

#[cfg(test)]
impl ClosingPort {
    pub(crate) fn new() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the closing port");
        listener.set_nonblocking(true).expect("non-blocking listener");
        let address = listener.local_addr().expect("closing port address");
        let listener = tokio::net::TcpListener::from_std(listener).expect("register the closing port");
        let server = tokio::spawn(async move {
            loop {
                // An accept error must not end the loop: that would free the port.
                match listener.accept().await {
                    Ok((stream, _)) => drop(stream),
                    Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
                }
            }
        });
        Self {
            server,
            address,
            url: format!("http://{address}/"),
        }
    }

    pub(crate) fn address(&self) -> std::net::SocketAddr {
        self.address
    }

    pub(crate) fn url(&self) -> &str {
        &self.url
    }
}

#[cfg(test)]
impl Drop for ClosingPort {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[cfg(test)]
mod closing_port_tests {
    use super::ClosingPort;
    use tokio::io::AsyncReadExt as _;

    #[tokio::test]
    async fn a_held_closing_port_ends_connections_and_cannot_be_bound_again() {
        let port = ClosingPort::new();

        let bind = std::net::TcpListener::bind(port.address());
        assert_eq!(
            bind.err().map(|e| e.kind()),
            Some(std::io::ErrorKind::AddrInUse),
            "another socket cannot take the port while the guard lives"
        );
        let mut stream = tokio::net::TcpStream::connect(port.address())
            .await
            .expect("the held port accepts the connection");
        let mut buffer = [0_u8; 1];
        let read = tokio::time::timeout(std::time::Duration::from_secs(10), stream.read(&mut buffer))
            .await
            .expect("the held port ends the connection at once");
        assert!(
            matches!(read, Ok(0) | Err(_)),
            "the connection ends with no data, got {read:?}"
        );
    }
}

#[cfg(test)]
mod serde_tests {
    use crate::types::*;

    #[test]
    fn chat_request_round_trip() {
        let req = ChatCompletionRequest {
            model: "gpt-4".into(),
            messages: vec![
                Message::System(SystemMessage {
                    content: "You are helpful.".into(),
                    name: None,
                    cache_control: None,
                }),
                Message::User(UserMessage {
                    content: UserContent::Text("Hello!".into()),
                    name: None,
                }),
            ],
            temperature: Some(0.7),
            max_tokens: Some(100),
            ..Default::default()
        };

        let json = serde_json::to_string(&req).expect("serialization should not fail");
        let parsed: ChatCompletionRequest = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed.model, "gpt-4");
        assert_eq!(parsed.messages.len(), 2);
        assert_eq!(parsed.temperature, Some(0.7));
        assert_eq!(parsed.max_tokens, Some(100));
    }

    #[test]
    fn chat_response_deserialize() {
        let json = r#"{
            "id": "chatcmpl-abc123",
            "object": "chat.completion",
            "created": 1700000000,
            "model": "gpt-4",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "Hello!"
                },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15
            }
        }"#;

        let resp: ChatCompletionResponse = serde_json::from_str(json).expect("deserialization should not fail");
        assert_eq!(resp.id, "chatcmpl-abc123");
        assert_eq!(resp.choices.len(), 1);
        assert_eq!(resp.choices[0].message.text().as_deref(), Some("Hello!"));
        assert_eq!(resp.usage.as_ref().expect("usage should be present").total_tokens, 15);
    }

    #[test]
    fn stream_chunk_deserialize() {
        let json = r#"{
            "id": "chatcmpl-abc123",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "gpt-4",
            "choices": [{
                "index": 0,
                "delta": {
                    "content": "Hello"
                },
                "finish_reason": null
            }]
        }"#;

        let chunk: ChatCompletionChunk = serde_json::from_str(json).expect("deserialization should not fail");
        assert_eq!(chunk.choices[0].delta.content.as_deref(), Some("Hello"));
        assert!(chunk.choices[0].finish_reason.is_none());
    }

    #[test]
    fn tool_call_message_round_trip() {
        let msg = Message::Assistant(AssistantMessage {
            content: None,
            name: None,
            tool_calls: Some(vec![ToolCall {
                id: "call_123".into(),
                call_type: ToolType::Function,
                function: FunctionCall {
                    name: "get_weather".into(),
                    arguments: r#"{"location": "NYC"}"#.into(),
                },
            }]),
            refusal: None,
            reasoning_content: None,
            thinking_blocks: None,
            ..Default::default()
        });

        let json = serde_json::to_string(&msg).expect("serialization should not fail");
        let parsed: Message = serde_json::from_str(&json).expect("deserialization should not fail");

        if let Message::Assistant(a) = parsed {
            let calls = a.tool_calls.expect("tool_calls should be present");
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].function.name, "get_weather");
        } else {
            panic!("expected assistant message");
        }
    }

    #[test]
    fn multipart_content_round_trip() {
        let msg = Message::User(UserMessage {
            content: UserContent::Parts(vec![
                ContentPart::Text {
                    text: "What's in this image?".into(),
                    cache_control: None,
                },
                ContentPart::ImageUrl {
                    image_url: ImageUrl {
                        url: "https://example.com/image.png".into(),
                        detail: Some(ImageDetail::High),
                    },
                    cache_control: None,
                },
            ]),
            name: None,
        });

        let json = serde_json::to_string(&msg).expect("serialization should not fail");
        assert!(json.contains("image_url"));
        let _: Message = serde_json::from_str(&json).expect("deserialization should not fail");
    }

    #[test]
    fn embedding_request_round_trip() {
        let req = EmbeddingRequest {
            model: "text-embedding-3-small".into(),
            input: EmbeddingInput::Multiple(vec!["hello".into(), "world".into()]),
            encoding_format: None,
            dimensions: Some(256),
            user: None,
            extra_body: None,
        };

        let json = serde_json::to_string(&req).expect("serialization should not fail");
        let parsed: EmbeddingRequest = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed.model, "text-embedding-3-small");
        assert_eq!(parsed.dimensions, Some(256));
    }

    #[test]
    fn embedding_response_deserialize() {
        let json = r#"{
            "object": "list",
            "data": [{
                "object": "embedding",
                "embedding": [0.1, 0.2, 0.3],
                "index": 0
            }],
            "model": "text-embedding-3-small",
            "usage": {
                "prompt_tokens": 5,
                "completion_tokens": 0,
                "total_tokens": 5
            }
        }"#;

        let resp: EmbeddingResponse = serde_json::from_str(json).expect("deserialization should not fail");
        assert_eq!(resp.data.len(), 1);
        assert_eq!(resp.data[0].embedding.len(), 3);
    }

    #[test]
    fn developer_message_round_trip() {
        let msg = Message::Developer(DeveloperMessage {
            content: "You are a dev assistant.".into(),
            name: Some("devbot".into()),
        });
        let json = serde_json::to_string(&msg).expect("serialization should not fail");
        assert!(json.contains("\"role\":\"developer\""));
        let parsed: Message = serde_json::from_str(&json).expect("deserialization should not fail");
        if let Message::Developer(d) = parsed {
            assert_eq!(d.content, "You are a dev assistant.");
            assert_eq!(d.name.as_deref(), Some("devbot"));
        } else {
            panic!("expected developer message");
        }
    }

    #[test]
    fn assistant_message_with_refusal() {
        let msg = Message::Assistant(AssistantMessage {
            content: None,
            name: None,
            tool_calls: None,
            refusal: Some("I cannot help with that.".into()),
            reasoning_content: None,
            thinking_blocks: None,
            ..Default::default()
        });
        let json = serde_json::to_string(&msg).expect("serialization should not fail");
        assert!(json.contains("refusal"));
        let parsed: Message = serde_json::from_str(&json).expect("deserialization should not fail");
        if let Message::Assistant(a) = parsed {
            assert_eq!(a.refusal.as_deref(), Some("I cannot help with that."));
        } else {
            panic!("expected assistant message");
        }
    }

    #[test]
    fn service_tier_in_response() {
        let json = r#"{
            "id": "chatcmpl-abc",
            "object": "chat.completion",
            "created": 1700000000,
            "model": "gpt-4",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Hi"},
                "finish_reason": "stop"
            }],
            "service_tier": "default"
        }"#;
        let resp: ChatCompletionResponse = serde_json::from_str(json).expect("deserialization should not fail");
        assert_eq!(resp.service_tier.as_deref(), Some("default"));
    }

    #[test]
    fn response_format_json_schema() {
        let fmt = ResponseFormat::JsonSchema {
            json_schema: JsonSchemaFormat {
                name: "my_schema".into(),
                description: None,
                schema: serde_json::json!({"type": "object"}),
                strict: Some(true),
            },
        };

        let json = serde_json::to_string(&fmt).expect("serialization should not fail");
        assert!(json.contains("json_schema"));
        let _: ResponseFormat = serde_json::from_str(&json).expect("deserialization should not fail");
    }

    #[test]
    fn finish_reason_other_unknown_string() {
        let json = r#""custom_stop_reason""#;
        let reason: FinishReason = serde_json::from_str(json).expect("deserialization should not fail");
        assert_eq!(reason, FinishReason::Other);
    }

    #[test]
    fn finish_reason_stop_serde() {
        let reason = FinishReason::Stop;
        let json = serde_json::to_string(&reason).expect("serialization should not fail");
        assert_eq!(json, "\"stop\"");
        let parsed: FinishReason = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed, FinishReason::Stop);
    }

    #[test]
    fn finish_reason_length_serde() {
        let reason = FinishReason::Length;
        let json = serde_json::to_string(&reason).expect("serialization should not fail");
        assert_eq!(json, "\"length\"");
        let parsed: FinishReason = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed, FinishReason::Length);
    }

    #[test]
    fn embedding_format_float_serde() {
        let fmt = EmbeddingFormat::Float;
        let json = serde_json::to_string(&fmt).expect("serialization should not fail");
        assert_eq!(json, "\"float\"");
        let parsed: EmbeddingFormat = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed, EmbeddingFormat::Float);
    }

    #[test]
    fn embedding_format_base64_serde() {
        let fmt = EmbeddingFormat::Base64;
        let json = serde_json::to_string(&fmt).expect("serialization should not fail");
        assert_eq!(json, "\"base64\"");
        let parsed: EmbeddingFormat = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed, EmbeddingFormat::Base64);
    }

    #[test]
    fn embedding_input_single_string() {
        let input = EmbeddingInput::Single("hello world".into());
        let json = serde_json::to_string(&input).expect("serialization should not fail");
        assert_eq!(json, "\"hello world\"");
        let parsed: EmbeddingInput = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed, input);
    }

    #[test]
    fn embedding_input_multiple_strings() {
        let input = EmbeddingInput::Multiple(vec!["hello".into(), "world".into(), "test".into()]);
        let json = serde_json::to_string(&input).expect("serialization should not fail");
        assert!(json.contains("hello"));
        assert!(json.contains("world"));
        let parsed: EmbeddingInput = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed, input);
    }

    #[test]
    fn embedding_request_with_format_and_dimensions() {
        let req = EmbeddingRequest {
            model: "text-embedding-3-large".into(),
            input: EmbeddingInput::Single("test".into()),
            encoding_format: Some(EmbeddingFormat::Base64),
            dimensions: Some(1024),
            user: Some("user-123".into()),
            extra_body: None,
        };

        let json = serde_json::to_string(&req).expect("serialization should not fail");
        let parsed: EmbeddingRequest = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed.encoding_format, Some(EmbeddingFormat::Base64));
        assert_eq!(parsed.dimensions, Some(1024));
        assert_eq!(parsed.user, Some("user-123".into()));
    }

    #[test]
    fn stop_sequence_single_serde() {
        let stop = StopSequence::Single("\\n".into());
        let json = serde_json::to_string(&stop).expect("serialization should not fail");
        assert_eq!(json, "\"\\\\n\"");
        let parsed: StopSequence = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed, stop);
    }

    #[test]
    fn stop_sequence_multiple_serde() {
        let stop = StopSequence::Multiple(vec!["\\n".into(), "\\n\\n".into(), "[END]".into()]);
        let json = serde_json::to_string(&stop).expect("serialization should not fail");
        assert!(json.contains("END"));
        let parsed: StopSequence = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed, stop);
    }

    #[test]
    fn tool_choice_mode_auto_serde() {
        let choice = ToolChoice::Mode(ToolChoiceMode::Auto);
        let json = serde_json::to_string(&choice).expect("serialization should not fail");
        assert_eq!(json, "\"auto\"");
        let parsed: ToolChoice = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed, choice);
    }

    #[test]
    fn tool_choice_mode_required_serde() {
        let choice = ToolChoice::Mode(ToolChoiceMode::Required);
        let json = serde_json::to_string(&choice).expect("serialization should not fail");
        assert_eq!(json, "\"required\"");
        let parsed: ToolChoice = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed, choice);
    }

    #[test]
    fn tool_choice_mode_none_serde() {
        let choice = ToolChoice::Mode(ToolChoiceMode::None);
        let json = serde_json::to_string(&choice).expect("serialization should not fail");
        assert_eq!(json, "\"none\"");
        let parsed: ToolChoice = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed, choice);
    }

    #[test]
    fn tool_choice_specific_serde() {
        let choice = ToolChoice::Specific(SpecificToolChoice {
            choice_type: ToolType::Function,
            function: SpecificFunction {
                name: "get_weather".into(),
            },
        });
        let json = serde_json::to_string(&choice).expect("serialization should not fail");
        assert!(json.contains("get_weather"));
        let parsed: ToolChoice = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed, choice);
    }

    #[test]
    fn response_format_text_serde() {
        let fmt = ResponseFormat::Text;
        let json = serde_json::to_string(&fmt).expect("serialization should not fail");
        assert_eq!(json, "{\"type\":\"text\"}");
        let parsed: ResponseFormat = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed, fmt);
    }

    #[test]
    fn response_format_json_object_serde() {
        let fmt = ResponseFormat::JsonObject;
        let json = serde_json::to_string(&fmt).expect("serialization should not fail");
        assert_eq!(json, "{\"type\":\"json_object\"}");
        let parsed: ResponseFormat = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed, fmt);
    }

    #[test]
    fn chat_completion_request_default_round_trip() {
        let req = ChatCompletionRequest::default();
        let json = serde_json::to_string(&req).expect("serialization should not fail");
        let parsed: ChatCompletionRequest = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed, req);
        assert!(parsed.model.is_empty());
        assert!(parsed.messages.is_empty());
    }

    #[test]
    fn chat_completion_request_full_fields_partial_eq() {
        let req1 = ChatCompletionRequest {
            model: "gpt-4".into(),
            messages: vec![Message::System(SystemMessage {
                content: "You are helpful.".into(),
                name: None,
                cache_control: None,
            })],
            temperature: Some(0.7),
            max_tokens: Some(100),
            top_p: Some(0.95),
            n: Some(1),
            stream: Some(false),
            stop: Some(StopSequence::Single("\\n".into())),
            presence_penalty: Some(0.0),
            frequency_penalty: Some(0.0),
            logit_bias: None,
            user: Some("user-1".into()),
            tools: None,
            tool_choice: None,
            parallel_tool_calls: None,
            response_format: None,
            stream_options: None,
            seed: None,
            reasoning_effort: None,
            modalities: None,
            logprobs: Some(true),
            top_logprobs: Some(5),
            max_completion_tokens: Some(2048),
            service_tier: Some("flex".into()),
            store: Some(true),
            metadata: Some(std::collections::BTreeMap::from([(
                "run".to_owned(),
                "nightly".to_owned(),
            )])),
            prediction: Some(serde_json::json!({"type": "content", "content": "draft"})),
            audio: Some(serde_json::json!({"voice": "alloy", "format": "wav"})),
            web_search_options: Some(serde_json::json!({"search_context_size": "medium"})),
            extra_body: None,
        };

        let json = serde_json::to_string(&req1).expect("serialization should not fail");
        let req2: ChatCompletionRequest = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(req1, req2);
    }

    #[test]
    fn message_variant_equality() {
        let msg1 = Message::System(SystemMessage {
            content: "test".into(),
            name: None,
            cache_control: None,
        });
        let msg2 = Message::System(SystemMessage {
            content: "test".into(),
            name: None,
            cache_control: None,
        });
        assert_eq!(msg1, msg2);

        let msg3 = Message::System(SystemMessage {
            content: "different".into(),
            name: None,
            cache_control: None,
        });
        assert_ne!(msg1, msg3);
    }

    #[test]
    fn message_assistant_round_trip_equality() {
        let msg = Message::Assistant(AssistantMessage {
            content: Some("Hello!".into()),
            name: None,
            tool_calls: None,
            refusal: None,
            reasoning_content: None,
            thinking_blocks: None,
            ..Default::default()
        });
        let json = serde_json::to_string(&msg).expect("serialization should not fail");
        let parsed: Message = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(msg, parsed);
    }

    #[test]
    fn message_user_round_trip_equality() {
        let msg = Message::User(UserMessage {
            content: UserContent::Text("What's up?".into()),
            name: None,
        });
        let json = serde_json::to_string(&msg).expect("serialization should not fail");
        let parsed: Message = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(msg, parsed);
    }

    #[test]
    fn message_tool_round_trip() {
        let msg = Message::Tool(ToolMessage {
            content: r#"{"result": "sunny"}"#.into(),
            tool_call_id: "call_456".into(),
            name: Some("get_weather".into()),
            is_error: None,
        });
        let json = serde_json::to_string(&msg).expect("serialization should not fail");
        let parsed: Message = serde_json::from_str(&json).expect("deserialization should not fail");
        if let Message::Tool(t) = parsed {
            assert_eq!(t.content, UserContent::Text(r#"{"result": "sunny"}"#.into()));
            assert_eq!(t.tool_call_id, "call_456");
            assert_eq!(t.name.as_deref(), Some("get_weather"));
        } else {
            panic!("expected tool message");
        }
    }

    #[test]
    fn user_content_parts_image_detail_low() {
        let msg = Message::User(UserMessage {
            content: UserContent::Parts(vec![
                ContentPart::Text {
                    text: "Describe this".into(),
                    cache_control: None,
                },
                ContentPart::ImageUrl {
                    image_url: ImageUrl {
                        url: "https://example.com/img.png".into(),
                        detail: Some(ImageDetail::Low),
                    },
                    cache_control: None,
                },
            ]),
            name: None,
        });
        let json = serde_json::to_string(&msg).expect("serialization should not fail");
        let parsed: Message = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(msg, parsed);
    }

    #[test]
    fn user_content_parts_image_detail_auto() {
        let msg = Message::User(UserMessage {
            content: UserContent::Parts(vec![ContentPart::ImageUrl {
                image_url: ImageUrl {
                    url: "https://example.com/img.png".into(),
                    detail: Some(ImageDetail::Auto),
                },
                cache_control: None,
            }]),
            name: None,
        });
        let json = serde_json::to_string(&msg).expect("serialization should not fail");
        assert!(json.contains("\"detail\":\"auto\""));
        let parsed: Message = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(msg, parsed);
    }

    #[test]
    fn search_request_round_trip() {
        use crate::types::search::SearchRequest;
        let req = SearchRequest {
            model: "brave/web-search".into(),
            query: "What is Rust?".into(),
            ..Default::default()
        };
        let json = serde_json::to_string(&req).expect("serialization should not fail");
        let parsed: SearchRequest = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed.model, "brave/web-search");
        assert_eq!(parsed.query, "What is Rust?");
    }

    #[test]
    fn search_request_rejects_unknown_fields() {
        use crate::types::search::SearchRequest;
        let json = r#"{"model":"test","query":"q","unknown_field":true}"#;
        assert!(
            serde_json::from_str::<SearchRequest>(json).is_err(),
            "SearchRequest with deny_unknown_fields should reject unknown keys"
        );
    }

    #[test]
    fn search_request_with_optional_fields() {
        use crate::types::search::SearchRequest;
        let req = SearchRequest {
            model: "tavily/search".into(),
            query: "Rust language".into(),
            max_results: Some(5),
            search_domain_filter: Some(vec!["rust-lang.org".into()]),
            country: Some("US".into()),
            extra_body: None,
        };
        let json = serde_json::to_string(&req).expect("serialization should not fail");
        assert!(json.contains("max_results"));
        assert!(json.contains("rust-lang.org"));
        let parsed: SearchRequest = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed.max_results, Some(5));
        assert_eq!(parsed.country, Some("US".into()));
    }

    #[test]
    fn search_response_deserialize() {
        use crate::types::search::SearchResponse;
        let json = r#"{
            "results": [
                {"title": "Rust", "url": "https://www.rust-lang.org", "snippet": "A language empowering everyone."}
            ],
            "model": "brave/web-search"
        }"#;
        let resp: SearchResponse = serde_json::from_str(json).expect("deserialization should not fail");
        assert_eq!(resp.results.len(), 1);
        assert_eq!(resp.model, "brave/web-search");
        assert_eq!(resp.results[0].title, "Rust");
    }

    #[test]
    fn ocr_request_url_variant() {
        use crate::types::ocr::{OcrDocument, OcrRequest};
        let req = OcrRequest {
            model: "mistral/mistral-ocr-latest".into(),
            document: OcrDocument::Url {
                url: "https://example.com/doc.pdf".into(),
            },
            pages: None,
            include_image_base64: None,
            extra_body: None,
        };
        let json = serde_json::to_string(&req).expect("serialization should not fail");
        let parsed: OcrRequest = serde_json::from_str(&json).expect("deserialization should not fail");
        assert_eq!(parsed.model, "mistral/mistral-ocr-latest");
    }

    #[test]
    fn ocr_document_url_serializes_with_tag() {
        use crate::types::ocr::OcrDocument;
        let doc = OcrDocument::Url {
            url: "https://example.com".into(),
        };
        let json = serde_json::to_string(&doc).expect("serialization should not fail");
        assert!(
            json.contains("document_url"),
            "expected 'document_url' tag in serialized output, got: {json}"
        );
    }

    #[test]
    fn ocr_document_base64_serializes_with_tag() {
        use crate::types::ocr::OcrDocument;
        let doc = OcrDocument::Base64 {
            data: "dGVzdA==".into(),
            media_type: "application/pdf".into(),
        };
        let json = serde_json::to_string(&doc).expect("serialization should not fail");
        assert!(
            json.contains("\"type\":\"base64\""),
            "expected 'base64' tag in serialized output, got: {json}"
        );
        let parsed: OcrDocument = serde_json::from_str(&json).expect("deserialization should not fail");
        if let OcrDocument::Base64 { data, media_type } = parsed {
            assert_eq!(data, "dGVzdA==");
            assert_eq!(media_type, "application/pdf");
        } else {
            panic!("expected OcrDocument::Base64 variant");
        }
    }

    #[test]
    fn ocr_request_rejects_unknown_fields() {
        use crate::types::ocr::OcrRequest;
        let json = r#"{"model":"m","document":{"type":"document_url","url":"u"},"bogus":1}"#;
        assert!(
            serde_json::from_str::<OcrRequest>(json).is_err(),
            "OcrRequest with deny_unknown_fields should reject unknown keys"
        );
    }

    #[test]
    fn ocr_response_deserialize() {
        use crate::types::ocr::OcrResponse;
        let json = r##"{
            "pages": [{"index": 0, "markdown": "# Title"}],
            "model": "mistral/mistral-ocr-latest"
        }"##;
        let resp: OcrResponse = serde_json::from_str(json).expect("deserialization should not fail");
        assert_eq!(resp.pages.len(), 1);
        assert_eq!(resp.pages[0].index, 0);
        assert!(resp.pages[0].markdown.contains("Title"));
        assert_eq!(resp.model, "mistral/mistral-ocr-latest");
    }
}

#[cfg(test)]
mod provider_tests {
    use std::collections::HashMap;

    use crate::provider::{
        AuthConfig, AuthType, ConfigDrivenProvider, OpenAiProvider, Provider, ProviderConfig, detect_provider,
    };

    #[test]
    fn openai_matches() {
        let p = OpenAiProvider;
        assert!(p.matches_model("gpt-4"));
        assert!(p.matches_model("gpt-4o-mini"));
        assert!(p.matches_model("o1-preview"));
        assert!(p.matches_model("o3-mini"));
        assert!(p.matches_model("text-embedding-3-small"));
        assert!(!p.matches_model("claude-3-opus"));
        assert!(!p.matches_model("groq/llama3"));
    }

    #[test]
    fn detect_openai() {
        let p = detect_provider("gpt-4").expect("provider should be detected");
        assert_eq!(p.name(), "openai");
        assert_eq!(p.base_url(), "https://api.openai.com/v1");
    }

    #[test]
    fn detect_groq() {
        let p = detect_provider("groq/llama3-70b").expect("provider should be detected");
        assert_eq!(p.name(), "groq");
        assert_eq!(p.base_url(), "https://api.groq.com/openai/v1");
    }

    #[test]
    fn detect_mistral_prefix() {
        let p = detect_provider("mistral/mistral-large-latest").expect("provider should be detected");
        assert_eq!(p.name(), "mistral");
        assert_eq!(p.base_url(), "https://api.mistral.ai/v1");
    }

    #[test]
    #[serial_test::serial(env)]
    fn detect_ollama() {
        let p = detect_provider("ollama/llama3").expect("provider should be detected");
        assert_eq!(p.name(), "ollama");
        assert_eq!(p.base_url(), "http://localhost:11434");
        assert_eq!(
            p.chat_completions_path(),
            "/api/chat",
            "the native provider, not the registry entry"
        );
        assert_eq!(p.embeddings_path(), "/api/embed");
        assert_eq!(p.models_path(), "/api/tags");
    }

    #[test]
    fn a_provider_prefix_is_a_registry_name_or_alias_or_a_builtin() {
        use crate::provider::has_provider_prefix;
        for model in [
            "openai/m",
            "openai/",
            "anthropic/m",
            "azure/m",
            "gemini/m",
            "google_ai/m",
            "vertex_ai/m",
            "bedrock/m",
            "cohere/m",
            "mistral/m",
            "voyage/m",
            "github_copilot/m",
            "ollama/m",
            "ollama_chat/m",
            "lm_studio/m",
            "groq/m",
            "snowflake/m",
            "custom/m",
            "openrouter/anthropic/claude",
        ] {
            assert!(has_provider_prefix(model), "{model} names a provider");
        }
        for model in [
            "m",
            "gpt-4o",
            "claude-3-5-sonnet",
            "llama3.1:8b",
            "hf.co/user/model",
            "library/llama3",
            "/m",
            "Openai/m",
            "unregistered-vendor/m",
        ] {
            assert!(!has_provider_prefix(model), "{model} is bare");
        }
    }

    #[test]
    fn detect_unknown_returns_none() {
        assert!(detect_provider("some-random-model").is_none());
    }

    fn make_provider(auth_type: AuthType) -> ConfigDrivenProvider {
        let cfg: &'static ProviderConfig = Box::leak(Box::new(ProviderConfig {
            name: "test-provider".into(),
            display_name: None,
            base_url: Some("https://api.example.com/v1".into()),
            auth: Some(AuthConfig {
                auth_type,
                env_var: Some("TEST_API_KEY".into()),
            }),
            endpoints: None,
            model_prefixes: None,
            param_mappings: None,
        }));
        ConfigDrivenProvider::new(cfg)
    }

    #[test]
    fn config_driven_bearer_auth() {
        let provider = make_provider(AuthType::Bearer);
        let header = provider.auth_header("my-secret-key");
        assert!(header.is_some());
        let (name, value) = header.expect("auth header should be present");
        assert_eq!(name, "Authorization");
        assert_eq!(value, "Bearer my-secret-key");
    }

    #[test]
    fn config_driven_api_key_auth() {
        let provider = make_provider(AuthType::ApiKey);
        let header = provider.auth_header("my-secret-key");
        assert!(header.is_some());
        let (name, value) = header.expect("auth header should be present");
        assert_eq!(name, "x-api-key");
        assert_eq!(value, "my-secret-key");
    }

    #[test]
    fn config_driven_no_auth() {
        let provider = make_provider(AuthType::None);
        let header = provider.auth_header("my-secret-key");
        assert!(header.is_none(), "AuthType::None should return no auth header");
    }

    #[test]
    fn detect_deepseek() {
        let p = detect_provider("deepseek/deepseek-chat").expect("provider should be detected");
        assert_eq!(p.name(), "deepseek");
    }

    #[test]
    fn detect_cerebras() {
        let p = detect_provider("cerebras/llama-3.1-70b").expect("provider should be detected");
        assert_eq!(p.name(), "cerebras");
    }

    #[test]
    fn detect_openrouter() {
        let p = detect_provider("openrouter/auto").expect("provider should be detected");
        assert_eq!(p.name(), "openrouter");
    }

    #[test]
    fn config_driven_unknown_auth_defaults_to_bearer() {
        let provider = make_provider(AuthType::Unknown);
        let header = provider.auth_header("my-secret-key");
        assert!(header.is_some());
        let (name, value) = header.expect("auth header should be present");
        assert_eq!(name, "Authorization");
        assert!(value.contains("Bearer"));
    }

    #[test]
    fn provider_base_url_contract() {
        let provider = OpenAiProvider;
        assert_eq!(provider.base_url(), "https://api.openai.com/v1");
    }

    #[test]
    fn provider_strip_model_prefix_groq() {
        let p = detect_provider("groq/llama3-70b").expect("provider should be detected");
        let stripped = p.strip_model_prefix("groq/llama3-70b");
        assert_eq!(stripped, "llama3-70b");
    }

    #[test]
    fn provider_strip_model_prefix_openai() {
        let p = OpenAiProvider;
        let stripped = p.strip_model_prefix("gpt-4");
        assert_eq!(stripped, "gpt-4");
    }

    #[test]
    fn detect_anthropic_by_claude_prefix() {
        let p = detect_provider("claude-3-5-sonnet-20241022").expect("provider should be detected");
        assert_eq!(p.name(), "anthropic");
        assert_eq!(p.base_url(), "https://api.anthropic.com/v1");
    }

    #[test]
    fn detect_anthropic_by_slash_prefix() {
        let p = detect_provider("anthropic/claude-3-5-sonnet-20241022").expect("provider should be detected");
        assert_eq!(p.name(), "anthropic");
    }

    #[test]
    fn anthropic_auth_header_uses_x_api_key() {
        let p = detect_provider("claude-3-5-sonnet-20241022").expect("provider should be detected");
        let header = p.auth_header("sk-ant-test");
        assert!(header.is_some());
        let (name, value) = header.expect("auth header should be present");
        assert_eq!(name, "x-api-key");
        assert_eq!(value, "sk-ant-test");
    }

    #[test]
    fn anthropic_extra_headers_contain_version() {
        use crate::provider::anthropic::AnthropicProvider;
        let p = AnthropicProvider::default();
        let extras = p.extra_headers();
        assert_eq!(extras.len(), 1);
        assert_eq!(extras[0].0, "anthropic-version");
        assert_eq!(extras[0].1, "2023-06-01");
    }

    #[test]
    fn anthropic_strips_prefix() {
        let p = detect_provider("anthropic/claude-3-5-sonnet-20241022").expect("provider should be detected");
        assert_eq!(
            p.strip_model_prefix("anthropic/claude-3-5-sonnet-20241022"),
            "claude-3-5-sonnet-20241022"
        );
    }

    #[test]
    fn anthropic_bare_model_not_stripped() {
        use crate::provider::anthropic::AnthropicProvider;
        let p = AnthropicProvider::default();
        assert_eq!(
            p.strip_model_prefix("claude-3-5-sonnet-20241022"),
            "claude-3-5-sonnet-20241022"
        );
    }

    #[test]
    fn detect_azure_by_prefix() {
        let p = detect_provider("azure/gpt-4").expect("provider should be detected");
        assert_eq!(p.name(), "azure");
    }

    #[test]
    fn azure_auth_header_uses_api_key() {
        let p = detect_provider("azure/gpt-4").expect("provider should be detected");
        let header = p.auth_header("my-azure-key");
        assert!(header.is_some());
        let (name, value) = header.expect("auth header should be present");
        assert_eq!(name, "api-key");
        assert_eq!(value, "my-azure-key");
    }

    #[test]
    fn azure_strips_prefix() {
        let p = detect_provider("azure/gpt-4").expect("provider should be detected");
        assert_eq!(p.strip_model_prefix("azure/gpt-4"), "gpt-4");
    }

    #[test]
    fn azure_extra_headers_are_empty() {
        use crate::provider::azure::AzureProvider;
        let p = AzureProvider::new();
        assert!(p.extra_headers().is_empty());
    }

    #[test]
    fn detect_vertex_ai_by_prefix() {
        let p = detect_provider("vertex_ai/gemini-2.0-flash").expect("provider should be detected");
        assert_eq!(p.name(), "vertex_ai");
    }

    #[test]
    fn vertex_ai_auth_header_uses_bearer() {
        let p = detect_provider("vertex_ai/gemini-2.0-flash").expect("provider should be detected");
        let header = p.auth_header("ya29.my-access-token");
        assert!(header.is_some(), "Expected an auth header");
        let (name, value) = header.expect("auth header should be present");
        assert_eq!(name, "Authorization");
        assert_eq!(value, "Bearer ya29.my-access-token");
    }

    #[test]
    fn vertex_ai_strips_prefix() {
        let p = detect_provider("vertex_ai/gemini-2.0-flash").expect("provider should be detected");
        assert_eq!(p.strip_model_prefix("vertex_ai/gemini-2.0-flash"), "gemini-2.0-flash");
    }

    #[test]
    fn vertex_ai_bare_model_not_stripped() {
        use crate::provider::vertex::VertexAiProvider;
        let p = VertexAiProvider::new("test-project", "us-central1");
        assert_eq!(p.strip_model_prefix("gemini-2.0-flash"), "gemini-2.0-flash");
    }

    #[test]
    fn vertex_ai_does_not_match_gemini_unprefixed() {
        let p = detect_provider("gemini-2.0-flash");
        if let Some(p) = p {
            assert_ne!(p.name(), "vertex_ai");
        }
    }

    #[test]
    fn vertex_ai_extra_headers_are_empty() {
        use crate::provider::vertex::VertexAiProvider;
        let p = VertexAiProvider::new("test-project", "us-central1");
        assert!(p.extra_headers().is_empty());
    }

    #[test]
    fn detect_bedrock_by_prefix() {
        let p =
            detect_provider("bedrock/anthropic.claude-3-sonnet-20240229-v1:0").expect("provider should be detected");
        assert_eq!(p.name(), "bedrock");
    }

    #[test]
    fn bedrock_matches_only_prefixed_models() {
        use crate::provider::bedrock::BedrockProvider;
        let p = BedrockProvider::from_env();
        assert!(p.matches_model("bedrock/anthropic.claude-3-sonnet-20240229-v1:0"));
        assert!(p.matches_model("bedrock/amazon.nova-pro-v1:0"));
        assert!(!p.matches_model("anthropic.claude-3-sonnet-20240229-v1:0"));
        assert!(!p.matches_model("amazon.nova-pro-v1:0"));
    }

    #[test]
    fn bedrock_strips_prefix() {
        let p =
            detect_provider("bedrock/anthropic.claude-3-sonnet-20240229-v1:0").expect("provider should be detected");
        assert_eq!(
            p.strip_model_prefix("bedrock/anthropic.claude-3-sonnet-20240229-v1:0"),
            "anthropic.claude-3-sonnet-20240229-v1:0"
        );
    }

    #[test]
    fn bedrock_bare_model_not_stripped() {
        use crate::provider::bedrock::BedrockProvider;
        let p = BedrockProvider::from_env();
        assert_eq!(
            p.strip_model_prefix("anthropic.claude-3-sonnet-20240229-v1:0"),
            "anthropic.claude-3-sonnet-20240229-v1:0"
        );
    }

    #[test]
    fn bedrock_auth_header_returns_none() {
        let p =
            detect_provider("bedrock/anthropic.claude-3-sonnet-20240229-v1:0").expect("provider should be detected");
        let header = p.auth_header("ignored-for-sigv4");
        assert!(header.is_none(), "BedrockProvider must return None for auth_header");
    }

    #[test]
    fn bedrock_extra_headers_are_empty() {
        use crate::provider::bedrock::BedrockProvider;
        let p = BedrockProvider::from_env();
        assert!(p.extra_headers().is_empty(), "Bedrock has no static extra headers");
    }

    #[test]
    fn bedrock_base_url_includes_region() {
        use crate::provider::bedrock::BedrockProvider;
        let p = BedrockProvider::new("eu-west-1");
        assert_eq!(p.base_url(), "https://bedrock-runtime.eu-west-1.amazonaws.com");
    }

    #[test]
    fn bedrock_default_region_is_us_east_1() {
        use crate::provider::bedrock::BedrockProvider;
        let p = BedrockProvider::new("us-east-1");
        assert!(p.base_url().contains("us-east-1"));
    }

    #[test]
    #[serial_test::serial(bedrock_env)]
    #[cfg(not(feature = "bedrock"))]
    fn bedrock_signing_headers_without_feature_or_credentials_returns_empty() {
        use crate::provider::bedrock::BedrockProvider;
        // ~keep SAFETY: env vars are process-global. The bearer path is feature-independent,
        // so an ambient AWS_BEARER_TOKEN_BEDROCK would rightly produce a header here.
        unsafe { std::env::remove_var("AWS_BEARER_TOKEN_BEDROCK") };
        let p = BedrockProvider::new("us-east-1");
        let headers = p
            .signing_headers("POST", "http://localhost/chat/completions", b"{}")
            .expect("signing_headers is infallible without the bedrock feature");
        assert!(headers.is_empty());
    }

    fn make_provider_with_mappings(mappings: HashMap<String, String>) -> ConfigDrivenProvider {
        let cfg: &'static ProviderConfig = Box::leak(Box::new(ProviderConfig {
            name: "test-mapped".into(),
            display_name: None,
            base_url: Some("https://api.example.com/v1".into()),
            auth: Some(AuthConfig {
                auth_type: AuthType::Bearer,
                env_var: Some("TEST_API_KEY".into()),
            }),
            endpoints: None,
            model_prefixes: None,
            param_mappings: Some(mappings),
        }));
        ConfigDrivenProvider::new(cfg)
    }

    #[test]
    fn param_mappings_renames_field() {
        let mut mappings = HashMap::new();
        mappings.insert("max_completion_tokens".into(), "max_tokens".into());

        let provider = make_provider_with_mappings(mappings);
        let mut body = serde_json::json!({
            "model": "test/model",
            "messages": [],
            "max_completion_tokens": 512
        });

        provider
            .transform_request(&mut body)
            .expect("transform_request should not fail");

        assert_eq!(body["max_tokens"], 512);
        assert!(body.get("max_completion_tokens").is_none());
    }

    #[test]
    fn param_mappings_skips_absent_field() {
        let mut mappings = HashMap::new();
        mappings.insert("max_completion_tokens".into(), "max_tokens".into());

        let provider = make_provider_with_mappings(mappings);
        let mut body = serde_json::json!({
            "model": "test/model",
            "messages": []
        });

        provider
            .transform_request(&mut body)
            .expect("transform_request should not fail");

        assert!(body.get("max_tokens").is_none());
        assert!(body.get("max_completion_tokens").is_none());
    }

    #[test]
    fn param_mappings_none_is_noop() {
        let provider = make_provider(AuthType::Bearer);
        let mut body = serde_json::json!({
            "model": "test/model",
            "messages": [],
            "max_completion_tokens": 512
        });

        provider
            .transform_request(&mut body)
            .expect("transform_request should not fail");

        assert_eq!(body["max_completion_tokens"], 512);
    }

    #[test]
    fn param_mappings_multiple_fields() {
        let mut mappings = HashMap::new();
        mappings.insert("max_completion_tokens".into(), "max_tokens".into());
        mappings.insert("frequency_penalty".into(), "repetition_penalty".into());

        let provider = make_provider_with_mappings(mappings);
        let mut body = serde_json::json!({
            "model": "test/model",
            "messages": [],
            "max_completion_tokens": 512,
            "frequency_penalty": 0.5
        });

        provider
            .transform_request(&mut body)
            .expect("transform_request should not fail");

        assert_eq!(body["max_tokens"], 512);
        assert_eq!(body["repetition_penalty"], 0.5);
        assert!(body.get("max_completion_tokens").is_none());
        assert!(body.get("frequency_penalty").is_none());
    }

    #[test]
    fn real_provider_apertis_has_param_mappings() {
        let p = detect_provider("apertis/some-model").expect("provider should be detected");
        let mut body = serde_json::json!({
            "model": "some-model",
            "messages": [{"role": "user", "content": "hi"}],
            "max_completion_tokens": 256
        });

        p.transform_request(&mut body)
            .expect("transform_request should not fail");

        assert_eq!(body["max_tokens"], 256);
        assert!(body.get("max_completion_tokens").is_none());
    }

    #[test]
    fn detect_inception_resolves_base_url() {
        let p = detect_provider("inception/mercury-2").expect("provider should be detected");
        assert_eq!(p.base_url(), "https://api.inceptionlabs.ai/v1");
        assert_eq!(p.env_var(), Some("INCEPTION_API_KEY"));
    }

    #[test]
    fn detect_modelscope_resolves_base_url() {
        let p = detect_provider("modelscope/Qwen/Qwen3-235B-A22B").expect("provider should be detected");
        assert_eq!(p.base_url(), "https://api-inference.modelscope.cn/v1");
        assert_eq!(p.env_var(), Some("MODELSCOPE_API_KEY"));
    }

    #[test]
    fn detect_tencent_resolves_base_url() {
        let p = detect_provider("tencent/deepseek-v4-pro").expect("provider should be detected");
        assert_eq!(p.base_url(), "https://tokenhub-intl.tencentcloudmaas.com/v1");
        assert_eq!(p.env_var(), Some("TENCENT_API_KEY"));
    }

    #[test]
    fn detect_opencode_zen() {
        let p = detect_provider("opencode/gpt-5.5").expect("provider should be detected");
        assert_eq!(p.name(), "opencode");
        assert_eq!(p.base_url(), "https://opencode.ai/zen/v1");
        assert_eq!(p.env_var(), Some("OPENCODE_API_KEY"));
        let header = p.auth_header("k");
        assert!(header.is_some());
        let (name, value) = header.expect("auth header should be present");
        assert_eq!(name, "Authorization");
        assert!(value.contains("Bearer"));
    }

    #[test]
    fn detect_opencode_go() {
        let p = detect_provider("opencode-go/kimi-k2.6").expect("provider should be detected");
        assert_eq!(p.name(), "opencode-go");
        assert_eq!(p.base_url(), "https://opencode.ai/zen/go/v1");
        assert_eq!(p.env_var(), Some("OPENCODE_API_KEY"));
    }

    #[test]
    fn detect_litellm_sourced_providers() {
        let cases = [
            (
                "cognition/swe-1.6",
                "cognition",
                "https://api.cognition.ai/v1",
                "COGNITION_API_KEY",
            ),
            (
                "cortecs/some-model",
                "cortecs",
                "https://api.cortecs.ai/v1",
                "CORTECS_API_KEY",
            ),
            (
                "prism/some-model",
                "prism",
                "https://api.prisminference.com/v1",
                "PRISM_API_KEY",
            ),
            ("reka/reka-flash", "reka", "https://api.reka.ai/v1", "REKA_API_KEY"),
            (
                "sail/some-model",
                "sail",
                "https://api.sailresearch.com/v1",
                "SAIL_API_KEY",
            ),
            (
                "nadir/some-model",
                "nadir",
                "https://api.getnadir.com/v1",
                "NADIR_API_KEY",
            ),
            ("scx-ai/some-model", "scx-ai", "https://api.scx.ai/v1", "SCX_API_KEY"),
            (
                "edenai/openai/gpt-4o",
                "edenai",
                "https://api.edenai.run/v3",
                "EDENAI_API_KEY",
            ),
            (
                "qwen_ai_platform/qwen-max",
                "qwen_ai_platform",
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                "QWEN_AI_PLATFORM_API_KEY",
            ),
        ];
        for (model, name, base_url, env_var) in cases {
            let p = detect_provider(model).unwrap_or_else(|| panic!("{model} should be detected"));
            assert_eq!(p.name(), name, "{model}");
            assert_eq!(p.base_url(), base_url, "{model}");
            assert_eq!(p.env_var(), Some(env_var), "{model}");
            let (header, value) = p.auth_header("k").expect("auth header should be present");
            assert_eq!(header, "Authorization", "{model}");
            assert_eq!(value, "Bearer k", "{model}");
        }
    }

    /// Eden AI model ids are themselves `provider/model`, so only the leading `edenai/` is stripped.
    #[test]
    fn edenai_strips_only_its_own_prefix() {
        let p = detect_provider("edenai/openai/gpt-4o").expect("provider should be detected");
        assert_eq!(p.strip_model_prefix("edenai/openai/gpt-4o"), "openai/gpt-4o");
    }

    #[test]
    fn scx_ai_maps_max_completion_tokens_to_max_tokens() {
        let p = detect_provider("scx-ai/some-model").expect("provider should be detected");
        let mut body = serde_json::json!({"model": "some-model", "max_completion_tokens": 64});
        p.transform_request(&mut body)
            .expect("transform_request should not fail");
        assert_eq!(body["max_tokens"], 64);
        assert!(body.get("max_completion_tokens").is_none());
    }

    #[test]
    fn deepseek_maps_max_completion_tokens_to_max_tokens() {
        let p = detect_provider("deepseek/deepseek-chat").expect("provider should be detected");
        let mut body = serde_json::json!({
            "model": "deepseek-chat",
            "messages": [{"role": "user", "content": "hi"}],
            "max_completion_tokens": 256
        });
        p.transform_request(&mut body)
            .expect("transform_request should not fail");
        assert_eq!(body["max_tokens"], 256);
        assert!(body.get("max_completion_tokens").is_none());
    }

    #[test]
    fn gmi_chat_requests_go_to_the_documented_host() {
        let model = "gmi/deepseek-ai/DeepSeek-V4-Pro";
        let p = detect_provider(model).expect("provider should be detected");
        assert_eq!(
            p.build_url("/chat/completions", model),
            "https://api.gmi-serving.com/v1/chat/completions"
        );
        assert_eq!(p.env_var(), Some("GMI_API_KEY"));
        assert_eq!(p.strip_model_prefix(model), "deepseek-ai/DeepSeek-V4-Pro");
    }

    #[test]
    fn dashscope_family_rerank_uses_the_compatible_api_route() {
        for (model, url) in [
            (
                "dashscope/qwen3-rerank",
                "https://dashscope-intl.aliyuncs.com/compatible-api/v1/reranks",
            ),
            (
                "qwen_ai_platform/qwen3-rerank",
                "https://dashscope.aliyuncs.com/compatible-api/v1/reranks",
            ),
        ] {
            let p = detect_provider(model).expect("provider should be detected");
            assert_eq!(p.build_url(p.rerank_path(), model), url, "{model}");
            assert!(
                p.build_url(p.chat_completions_path(), model)
                    .ends_with("/compatible-mode/v1/chat/completions")
            );
        }
    }

    #[test]
    fn registry_aliases_route_and_strip_like_the_provider_name() {
        for (model, provider, upstream) in [
            ("qwencloud/qwen-max", "dashscope", "qwen-max"),
            ("lm_studio/local-model", "lmstudio", "local-model"),
            ("ollama_chat/llama3", "ollama", "llama3"),
        ] {
            let p = detect_provider(model).expect("alias should route");
            assert_eq!(p.name(), provider, "{model}");
            assert_eq!(p.strip_model_prefix(model), upstream, "{model}");
        }
    }
}

#[cfg(test)]
mod error_tests {
    use crate::error::{LiterLlmError, UpstreamError};

    #[test]
    fn error_from_401() {
        let err = LiterLlmError::from_status(
            401,
            r#"{"error":{"message":"Invalid API key","type":"invalid_request_error"}}"#,
            None,
            false,
        );
        assert!(matches!(err, LiterLlmError::Authentication { .. }));
    }

    #[test]
    fn google_invalid_api_key_with_http_400_is_authentication() {
        let err = LiterLlmError::from_status(
            400,
            r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"API_KEY_INVALID","domain":"googleapis.com"}]}}"#,
            None,
            true,
        );

        assert!(matches!(
            &err,
            LiterLlmError::Authentication { message, status: 400, ..}
                if message == "API key not valid. Please pass a valid API key."
        ));
        assert_eq!(err.status_code(), 400);
        assert_eq!(err.error_type(), "Authentication");
    }

    #[test]
    fn invalid_api_key_reason_without_the_google_rule_is_bad_request() {
        let err = LiterLlmError::from_status(
            400,
            r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"API_KEY_INVALID","domain":"googleapis.com"}]}}"#,
            None,
            false,
        );

        assert!(matches!(err, LiterLlmError::BadRequest { status: 400, .. }));
    }

    #[test]
    fn other_google_http_400_remains_bad_request() {
        let err = LiterLlmError::from_status(
            400,
            r#"{"error":{"code":400,"message":"Invalid argument","status":"INVALID_ARGUMENT","details":[{"reason":"INVALID_ARGUMENT"}]}}"#,
            None,
            true,
        );

        assert!(matches!(err, LiterLlmError::BadRequest { status: 400, .. }));
    }

    #[test]
    fn numeric_error_code_detects_context_window_through_the_message() {
        let err = LiterLlmError::from_status(
            400,
            r#"{"error":{"code":400,"message":"The input token count exceeds the maximum number of tokens allowed","status":"INVALID_ARGUMENT"}}"#,
            None,
            false,
        );
        assert!(matches!(
            &err,
            LiterLlmError::ContextWindowExceeded { message, ..}
                if message == "The input token count exceeds the maximum number of tokens allowed"
        ));
    }

    #[test]
    fn numeric_error_code_keeps_content_policy_detection() {
        let err = LiterLlmError::from_status(
            400,
            r#"{"error":{"code":400,"message":"blocked by content_filter","status":"INVALID_ARGUMENT"}}"#,
            None,
            false,
        );
        assert!(matches!(&err, LiterLlmError::ContentPolicy { message, ..} if message == "blocked by content_filter"));
    }

    #[test]
    fn numeric_error_code_rate_limit_keeps_the_message() {
        let err = LiterLlmError::from_status(
            429,
            r#"{"error":{"code":429,"message":"Resource exhausted","status":"RESOURCE_EXHAUSTED"}}"#,
            None,
            false,
        );
        assert!(matches!(&err, LiterLlmError::RateLimited { message, .. } if message == "Resource exhausted"));
    }

    #[test]
    fn string_insufficient_quota_code_still_selects_quota_exceeded() {
        let err = LiterLlmError::from_status(
            429,
            r#"{"error":{"code":"insufficient_quota","message":"quota exhausted"}}"#,
            None,
            false,
        );
        assert!(matches!(err, LiterLlmError::ProviderQuotaExceeded { status: 429, .. }));
    }

    #[test]
    fn string_context_length_exceeded_code_selects_context_window() {
        // The message holds no context-window fragment, so only the code can decide.
        let err = LiterLlmError::from_status(
            400,
            r#"{"error":{"code":"context_length_exceeded","message":"request rejected"}}"#,
            None,
            false,
        );
        assert!(matches!(&err, LiterLlmError::ContextWindowExceeded { message, ..} if message == "request rejected"));
    }

    #[test]
    fn string_content_filter_code_selects_content_policy() {
        // The message holds no policy fragment, so only the code can decide.
        let err = LiterLlmError::from_status(
            400,
            r#"{"error":{"code":"content_filter","message":"request rejected"}}"#,
            None,
            false,
        );
        assert!(matches!(&err, LiterLlmError::ContentPolicy { message, ..} if message == "request rejected"));
    }

    #[test]
    fn string_content_policy_violation_code_selects_content_policy() {
        // The message holds no policy fragment, so only the code can decide.
        let err = LiterLlmError::from_status(
            400,
            r#"{"error":{"code":"content_policy_violation","message":"request rejected"}}"#,
            None,
            false,
        );
        assert!(matches!(&err, LiterLlmError::ContentPolicy { message, ..} if message == "request rejected"));
    }

    #[test]
    fn insufficient_quota_code_without_a_string_message_is_quota_exceeded() {
        // The code is the authoritative signal; the body is kept as the message.
        let body = r#"{"error":{"code":"insufficient_quota","message":42}}"#;
        let err = LiterLlmError::from_status(429, body, None, false);
        assert!(matches!(&err, LiterLlmError::ProviderQuotaExceeded { status: 429, message, ..} if message == body));
        let err = LiterLlmError::from_status(429, r#"{"error":{"code":"insufficient_quota"}}"#, None, false);
        assert!(matches!(err, LiterLlmError::ProviderQuotaExceeded { status: 429, .. }));
    }

    #[test]
    fn invalid_key_reason_outside_a_400_keeps_the_status_kind() {
        let err = LiterLlmError::from_status(
            500,
            r#"{"error":{"code":500,"message":"backend error","details":[{"reason":"API_KEY_INVALID"}]}}"#,
            None,
            true,
        );
        assert!(matches!(err, LiterLlmError::ServerError { status: 500, .. }));
    }

    #[test]
    fn error_from_429() {
        let err = LiterLlmError::from_status(
            429,
            r#"{"error":{"message":"Rate limited","type":"rate_limit_error"}}"#,
            None,
            false,
        );
        assert!(matches!(err, LiterLlmError::RateLimited { .. }));
    }

    #[test]
    fn insufficient_quota_is_not_transient_rate_limit() {
        let err = LiterLlmError::from_status(
            429,
            r#"{"error":{"message":"quota exhausted","code":"insufficient_quota"}}"#,
            Some(std::time::Duration::from_secs(7)),
            false,
        );
        assert!(matches!(err, LiterLlmError::ProviderQuotaExceeded { status: 429, .. }));
        assert_eq!(err.status_code(), 429);
        assert!(!err.is_transient());
    }

    #[test]
    fn anthropic_overload_preserves_529_status() {
        let err = LiterLlmError::from_status(529, "overloaded", Some(std::time::Duration::from_secs(2)), false);
        assert!(matches!(
            err,
            LiterLlmError::ServiceUnavailable {
                status: 529,
                retry_after: Some(_),
                ..
            }
        ));
        assert_eq!(err.status_code(), 529);
    }

    #[test]
    fn provider_context_overflow_messages_are_classified() {
        for message in [
            "prompt is too long: 250000 tokens > 200000 maximum",
            "input token count exceeds the maximum allowed tokens",
        ] {
            let body = format!(r#"{{"error":{{"message":"{message}"}}}}"#);
            assert!(matches!(
                LiterLlmError::from_status(400, &body, None, false),
                LiterLlmError::ContextWindowExceeded { .. }
            ));
        }
    }

    const LLAMA_CPP_CONTEXT_ERROR: &str = r#"{"code":400,"message":"request (6420 tokens) exceeds the available context size (256 tokens), try increasing it","type":"exceed_context_size_error","n_prompt_tokens":6420,"n_ctx":256}"#;

    /// Revert line: remove `exceeds the available context size` and `exceed_context_size_error`
    /// from the message phrases in `LiterLlmError::from_status`, and both bodies become `BadRequest`.
    #[test]
    fn llama_cpp_context_overflow_is_classified() {
        let object_body = format!(r#"{{"error":{LLAMA_CPP_CONTEXT_ERROR}}}"#);
        // LM Studio wraps the llama.cpp error object in a string.
        let string_body = serde_json::json!({
            "error": format!("Engine protocol predict request returned 400: {LLAMA_CPP_CONTEXT_ERROR}")
        })
        .to_string();
        for body in [object_body, string_body] {
            assert!(
                matches!(
                    LiterLlmError::from_status(400, &body, None, false),
                    LiterLlmError::ContextWindowExceeded { .. }
                ),
                "body {body}"
            );
        }
    }

    #[test]
    fn llama_cpp_context_overflow_type_alone_is_classified() {
        let body = r#"{"error":"server answered: exceed_context_size_error"}"#;
        assert!(matches!(
            LiterLlmError::from_status(400, body, None, false),
            LiterLlmError::ContextWindowExceeded { .. }
        ));
    }

    /// Revert line: remove the `error_type` test from `LiterLlmError::from_status`, and an error
    /// object with this type and a message of its own stays `BadRequest`.
    #[test]
    fn context_overflow_error_type_is_matched_on_the_error_object() {
        let body = r#"{"error":{"type":"exceed_context_size_error","message":"x"}}"#;
        assert!(matches!(
            LiterLlmError::from_status(400, body, None, false),
            LiterLlmError::ContextWindowExceeded { .. }
        ));
    }

    #[test]
    fn bad_request_with_an_unrelated_error_type_stays_a_bad_request() {
        let body = r#"{"error":{"type":"invalid_request_error","message":"x"}}"#;
        assert!(matches!(
            LiterLlmError::from_status(400, body, None, false),
            LiterLlmError::BadRequest { status: 400, .. }
        ));
    }

    #[test]
    fn ordinary_bad_requests_stay_bad_requests() {
        for message in [
            "request body is not valid JSON",
            "the available models are listed at /v1/models",
            "temperature exceeds the allowed range",
            "context is required",
        ] {
            let body = format!(r#"{{"error":{{"message":"{message}"}}}}"#);
            assert!(
                matches!(
                    LiterLlmError::from_status(400, &body, None, false),
                    LiterLlmError::BadRequest { status: 400, .. }
                ),
                "message {message}"
            );
        }
    }

    #[test]
    fn service_unavailable_exposes_retry_after() {
        let err = LiterLlmError::from_status(503, "unavailable", Some(std::time::Duration::from_secs(3)), false);
        assert_eq!(err.retry_after(), Some(std::time::Duration::from_secs(3)));
    }

    /// The parsed `Retry-After` delay must be readable through an accessor.
    ///
    /// It reached the Rust core correctly but had no getter, so every generated
    /// binding could only see the status code — a rate-limited caller in Python,
    /// Node, PHP or WASM had to invent its own backoff.
    #[test]
    fn rate_limited_error_exposes_retry_after() {
        let err = LiterLlmError::from_status(429, "slow down", Some(std::time::Duration::from_secs(30)), false);

        assert_eq!(err.retry_after(), Some(std::time::Duration::from_secs(30)));
    }

    /// A 429 without the header, and every non-rate-limit error, must report
    /// `None` rather than a fabricated delay.
    #[test]
    fn retry_after_is_none_when_the_server_did_not_advertise_one() {
        assert_eq!(
            LiterLlmError::from_status(429, "slow down", None, false).retry_after(),
            None
        );
        assert_eq!(LiterLlmError::from_status(500, "boom", None, false).retry_after(), None);
    }

    #[test]
    fn error_from_context_window() {
        let err = LiterLlmError::from_status(
            400,
            r#"{"error":{"message":"maximum context length exceeded","type":"invalid_request_error"}}"#,
            None,
            false,
        );
        assert!(matches!(err, LiterLlmError::ContextWindowExceeded { .. }));
    }

    #[test]
    fn error_from_plain_text() {
        let err = LiterLlmError::from_status(500, "Internal Server Error", None, false);
        assert!(matches!(err, LiterLlmError::ServerError { .. }));
    }

    #[test]
    fn error_from_503() {
        let err = LiterLlmError::from_status(503, "Service Unavailable", None, false);
        assert!(matches!(err, LiterLlmError::ServiceUnavailable { .. }));
    }

    #[test]
    fn error_from_403_forbidden() {
        let err = LiterLlmError::from_status(403, "Forbidden", None, false);
        assert!(matches!(err, LiterLlmError::Authentication { .. }));
    }

    #[test]
    fn error_from_502_bad_gateway() {
        let err = LiterLlmError::from_status(502, "Bad Gateway", None, false);
        assert!(matches!(err, LiterLlmError::ServiceUnavailable { .. }));
    }

    #[test]
    fn outbound_forbidden_is_not_transient() {
        let error = LiterLlmError::OutboundForbidden {
            url: "http://169.254.169.254/".into(),
            reason: "private address".into(),
        };
        assert!(
            !error.is_transient(),
            "policy failures must not trigger retry or fallback"
        );
    }

    #[test]
    fn error_from_504_gateway_timeout() {
        let err = LiterLlmError::from_status(504, "Gateway Timeout", None, false);
        assert!(matches!(err, LiterLlmError::ServiceUnavailable { .. }));
    }

    #[test]
    fn error_from_content_policy_filter() {
        let err = LiterLlmError::from_status(
            400,
            r#"{"error":{"message":"Request violates content_filter policy","type":"invalid_request_error"}}"#,
            None,
            false,
        );
        assert!(matches!(err, LiterLlmError::ContentPolicy { .. }));
    }

    #[test]
    fn error_from_content_policy_explicit() {
        let err = LiterLlmError::from_status(
            400,
            r#"{"error":{"message":"content_policy violation detected","type":"invalid_request_error"}}"#,
            None,
            false,
        );
        assert!(matches!(err, LiterLlmError::ContentPolicy { .. }));
    }

    #[test]
    fn error_message_preservation() {
        let msg = "Custom error message from provider";
        let err = LiterLlmError::from_status(
            500,
            &format!(r#"{{"error":{{"message":"{}","type":"server_error"}}}}"#, msg),
            None,
            false,
        );
        if let LiterLlmError::ServerError { message, .. } = err {
            assert_eq!(message, msg);
        } else {
            panic!("expected ServerError");
        }
    }

    #[test]
    fn error_codes_are_unique_domain_codes_covering_every_variant() {
        let source = include_str!("error.rs");
        let enum_start = source.find("pub enum LiterLlmError {").expect("enum present");
        let enum_body = &source[enum_start..];
        let enum_body = &enum_body[..enum_body.find("\n}\n").expect("enum end")];

        let codes: Vec<u32> = enum_body
            .lines()
            .filter_map(|l| l.trim().strip_prefix("#[cfg_attr(alef, alef(error_code = "))
            .map(|rest| rest.trim_end_matches([')', ']']).parse().expect("numeric error code"))
            .collect();
        let variants = enum_body.lines().filter(|l| l.starts_with("    #[error(")).count();

        assert_eq!(codes.len(), variants, "every variant needs an alef error_code");
        assert!(codes.iter().all(|c| *c >= 100), "codes 0-4 are reserved by alef");
        let unique: std::collections::BTreeSet<_> = codes.iter().collect();
        assert_eq!(unique.len(), codes.len(), "error codes must be unique");
    }

    #[test]
    fn error_code_matches_the_alef_domain_codes() {
        assert_eq!(LiterLlmError::Timeout.error_code(), 108);
        assert_eq!(LiterLlmError::Network { message: String::new() }.error_code(), 109);
        assert_eq!(LiterLlmError::Serialization { message: "bad".into() }.error_code(), 113);
        assert_eq!(
            LiterLlmError::InternalError { message: String::new() }.error_code(),
            116
        );
        assert_eq!(
            LiterLlmError::ProviderQuotaExceeded {
                message: String::new(),
                status: 429,
                upstream: None
            }
            .error_code(),
            120
        );
    }

    #[test]
    fn error_clone_preserves_display_status_and_upstream_detail() {
        let err = LiterLlmError::RateLimited {
            message: "slow down".into(),
            retry_after: Some(std::time::Duration::from_secs(3)),
            upstream: Some(Box::new(UpstreamError {
                provider: Some("openai".into()),
                status: 429,
                code: Some("rate_limit_exceeded".into()),
                ..UpstreamError::default()
            })),
        };
        let clone = err.clone();
        assert_eq!(clone.to_string(), err.to_string());
        assert_eq!(clone.status_code(), err.status_code());
        assert_eq!(clone.error_code(), err.error_code());
        assert_eq!(clone.retry_after(), Some(std::time::Duration::from_secs(3)));
        assert_eq!(
            clone.upstream().and_then(|u| u.code.as_deref()),
            Some("rate_limit_exceeded")
        );
    }

    #[test]
    fn serialization_error_keeps_the_serde_message() {
        let serde_error = serde_json::from_str::<serde_json::Value>("{").expect_err("invalid json");
        let err = LiterLlmError::serialization(&serde_error);
        assert!(matches!(err, LiterLlmError::Serialization { .. }));
        assert_eq!(err.to_string(), format!("serialization error: {serde_error}"));
        assert_eq!(err.error_code(), 113);
    }

    #[cfg(feature = "native-http")]
    #[tokio::test]
    async fn reqwest_timeout_maps_to_timeout_variant() {
        // ~keep The listener queues connections but never responds, so the request times out.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/", listener.local_addr().expect("addr"));
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(50))
            .build()
            .expect("client");
        let err = client.get(&url).send().await.expect_err("request must time out");
        assert!(matches!(LiterLlmError::from(err), LiterLlmError::Timeout));
    }

    // macOS drops the SYN to a bound, non-listening socket, so this test runs on Linux only.
    #[cfg(all(feature = "native-http", target_os = "linux"))]
    #[tokio::test]
    async fn reqwest_connect_failure_stays_network() {
        let socket = tokio::net::TcpSocket::new_v4().expect("create socket");
        socket.set_reuseaddr(false).expect("disable address reuse");
        socket
            .bind("127.0.0.1:0".parse().expect("loopback address"))
            .expect("bind the refusing port");
        let url = format!("http://{}/", socket.local_addr().expect("refusing port address"));
        let client = reqwest::Client::new();
        let err = client.get(&url).send().await.expect_err("connection refused");
        assert!(err.is_connect(), "the request fails at connect: {err:?}");
        assert!(matches!(LiterLlmError::from(err), LiterLlmError::Network { .. }));
        drop(socket);
    }

    #[cfg(feature = "native-http")]
    #[tokio::test]
    async fn reqwest_transport_failure_stays_network() {
        let port = super::ClosingPort::new();
        let client = reqwest::Client::new();
        let err = client.get(port.url()).send().await.expect_err("connection closed");
        assert!(matches!(LiterLlmError::from(err), LiterLlmError::Network { .. }));
    }

    #[test]
    fn upstream_code_keeps_a_numeric_provider_code() {
        let detail = crate::error::UpstreamError::from_reply(
            Some("google_ai"),
            429,
            r#"{"error":{"code":429,"message":"quota"}}"#,
            Vec::new(),
            &[],
        );
        assert_eq!(detail.code.as_deref(), Some("429"));
    }

    #[test]
    fn upstream_code_keeps_a_scalar_error_identifier() {
        let detail = crate::error::UpstreamError::from_reply(
            Some("github_copilot"),
            400,
            r#"{"error":"access_denied"}"#,
            Vec::new(),
            &[],
        );
        assert_eq!(detail.code.as_deref(), Some("access_denied"));
    }

    #[test]
    fn upstream_detail_redacts_a_json_escaped_credential() {
        let detail = crate::error::UpstreamError::from_reply(
            Some("openai"),
            401,
            r#"{"error":{"code":"\u0073k-live-123","message":"denied"}}"#,
            Vec::new(),
            &["sk-live-123"],
        );
        assert_eq!(detail.code.as_deref(), Some("[REDACTED]"));
        assert!(!detail.body.contains("sk-live-123"), "{}", detail.body);
        assert!(!detail.body.contains("\\u0073k-live-123"), "{}", detail.body);
    }
}

#[cfg(test)]
mod retry_tests {
    use crate::http::retry::{parse_retry_after, should_retry};

    #[test]
    fn retry_on_429() {
        assert!(should_retry(429, 0, 3, None).is_some());
        assert!(should_retry(429, 1, 3, None).is_some());
        assert!(should_retry(429, 2, 3, None).is_some());
        assert!(should_retry(429, 3, 3, None).is_none());
    }

    #[test]
    fn retry_on_500() {
        assert!(should_retry(500, 0, 3, None).is_some());
        assert!(should_retry(503, 0, 3, None).is_some());
    }

    #[test]
    fn no_retry_on_400() {
        assert!(should_retry(400, 0, 3, None).is_none());
        assert!(should_retry(401, 0, 3, None).is_none());
        assert!(should_retry(404, 0, 3, None).is_none());
    }

    #[test]
    fn no_retry_when_disabled() {
        assert!(should_retry(429, 0, 0, None).is_none());
    }

    #[test]
    fn exponential_backoff() {
        use std::time::Duration;
        let d0 = should_retry(429, 0, 3, None).expect("should_retry should return Some for retryable status");
        let d1 = should_retry(429, 1, 3, None).expect("should_retry should return Some for retryable status");
        let d2 = should_retry(429, 2, 3, None).expect("should_retry should return Some for retryable status");
        assert!(d0 >= Duration::from_millis(500) && d0 <= Duration::from_secs(1));
        assert!(d1 >= Duration::from_secs(1) && d1 <= Duration::from_secs(2));
        assert!(d2 >= Duration::from_secs(2) && d2 <= Duration::from_secs(4));
    }

    #[test]
    fn retry_after_header_respected_on_429() {
        use std::time::Duration;
        let server_delay = Duration::from_secs(42);
        let delay = should_retry(429, 0, 3, Some(server_delay)).expect("should retry on 429 with Retry-After");
        assert_eq!(delay, server_delay);
    }

    #[test]
    fn retry_after_header_ignored_on_500() {
        use std::time::Duration;
        let server_delay = Duration::from_secs(42);
        let delay = should_retry(500, 0, 3, Some(server_delay)).expect("should retry on 500");
        assert!(delay >= Duration::from_millis(500) && delay <= Duration::from_secs(1));
    }

    #[test]
    fn parse_retry_after_header() {
        use std::time::Duration;
        assert_eq!(parse_retry_after("30"), Some(Duration::from_secs(30)));
        assert_eq!(parse_retry_after("  5  "), Some(Duration::from_secs(5)));
        assert_eq!(parse_retry_after("not-a-number"), None);
    }

    #[test]
    fn retry_on_504() {
        use std::time::Duration;
        let d0 = should_retry(504, 0, 3, None).expect("should_retry should return Some for retryable status");
        assert!(d0 >= Duration::from_millis(500) && d0 <= Duration::from_secs(1));
        let d1 = should_retry(504, 1, 3, None).expect("should_retry should return Some for retryable status");
        assert!(d1 >= Duration::from_secs(1) && d1 <= Duration::from_secs(2));
        let d2 = should_retry(504, 2, 3, None).expect("should_retry should return Some for retryable status");
        assert!(d2 >= Duration::from_secs(2) && d2 <= Duration::from_secs(4));
    }

    #[test]
    fn retry_on_502() {
        assert!(should_retry(502, 0, 3, None).is_some());
        assert!(should_retry(502, 1, 3, None).is_some());
    }

    #[test]
    fn server_retry_after_capped_at_60s() {
        use std::time::Duration;
        let server_delay = Duration::from_secs(120);
        let delay = should_retry(429, 0, 3, Some(server_delay)).expect("should retry on 429 with Retry-After");
        assert_eq!(delay, Duration::from_secs(60));
    }

    #[test]
    fn server_retry_after_under_cap() {
        use std::time::Duration;
        let server_delay = Duration::from_secs(30);
        let delay = should_retry(429, 0, 3, Some(server_delay)).expect("should retry on 429 with Retry-After");
        assert_eq!(delay, Duration::from_secs(30));
    }

    #[test]
    fn exponential_backoff_caps_at_30s() {
        use std::time::Duration;
        let delay = should_retry(500, 5, 10, None).expect("should_retry should return Some for retryable status");
        assert!(delay >= Duration::from_secs(15) && delay <= Duration::from_secs(30));
    }
}

#[cfg(all(test, any(feature = "native-http", feature = "wasm-http")))]
mod sse_tests {
    use crate::http::streaming::parse_sse_line;

    #[test]
    fn parse_valid_chunk() {
        let line = r#"data: {"id":"chatcmpl-123","object":"chat.completion.chunk","created":1700000000,"model":"gpt-4","choices":[{"index":0,"delta":{"content":"Hi"},"finish_reason":null}]}"#;
        let result = parse_sse_line(line)
            .expect("parse_sse_line should not fail")
            .expect("should yield a chunk");
        assert_eq!(result.choices[0].delta.content.as_deref(), Some("Hi"));
    }

    #[test]
    fn parse_done_returns_none() {
        assert!(parse_sse_line("data: [DONE]").is_none());
    }

    #[test]
    fn parse_non_data_returns_none() {
        assert!(parse_sse_line("event: ping").is_none());
        assert!(parse_sse_line(": comment").is_none());
    }

    #[test]
    fn parse_invalid_json() {
        let result = parse_sse_line("data: {invalid}").expect("parse_sse_line should not fail");
        assert!(result.is_err());
    }

    #[test]
    fn parse_data_without_space() {
        let line = r#"data:{"id":"chatcmpl-123","object":"chat.completion.chunk","created":1700000000,"model":"gpt-4","choices":[{"index":0,"delta":{"content":"Hi"},"finish_reason":null}]}"#;
        let result = parse_sse_line(line)
            .expect("parse_sse_line should not fail")
            .expect("should yield a chunk");
        assert_eq!(result.choices[0].delta.content.as_deref(), Some("Hi"));
    }

    #[test]
    fn parse_done_without_space() {
        assert!(parse_sse_line("data:[DONE]").is_none());
    }
}

#[cfg(test)]
mod config_tests {
    use crate::client::ClientConfigBuilder;

    #[test]
    fn base_url_sanitization() {
        let builder = ClientConfigBuilder::new("key").base_url("https://api.example.com/");
        let config = builder.build();
        assert_eq!(
            config.base_url.expect("base_url should be present"),
            "https://api.example.com"
        );

        let builder = ClientConfigBuilder::new("key").base_url("https://api.example.com///");
        let config = builder.build();
        assert_eq!(
            config.base_url.expect("base_url should be present"),
            "https://api.example.com"
        );

        let builder = ClientConfigBuilder::new("key").base_url("https://api.example.com");
        let config = builder.build();
        assert_eq!(
            config.base_url.expect("base_url should be present"),
            "https://api.example.com"
        );
    }
}

#[cfg(test)]
mod capability_tests {
    use crate::provider::{all_providers, capabilities};

    /// Every provider must return a capabilities struct with all seven boolean
    /// flags accessible.  The fact that registry parsing succeeded (all_providers
    /// returns Ok) confirms the streaming_format field also parsed correctly
    /// (any unknown value would cause a serde error that fails the registry load).
    #[test]
    fn schema_all_providers_have_capabilities_and_streaming_format() {
        let providers = all_providers().expect("registry should load");
        for cfg in providers {
            let caps = capabilities(&cfg.name);
            let _: bool = caps.vision;
            let _: bool = caps.reasoning;
            let _: bool = caps.structured_output;
            let _: bool = caps.function_calling;
            let _: bool = caps.audio_in;
            let _: bool = caps.audio_out;
            let _: bool = caps.video_in;
        }
        assert!(!providers.is_empty(), "registry should have at least one provider");
    }

    /// The total number of providers in the embedded registry must equal 174.
    #[test]
    fn schema_provider_count_is_174() {
        let providers = all_providers().expect("registry should load");
        assert_eq!(
            providers.len(),
            174,
            "expected 174 providers in providers.json, found {}",
            providers.len()
        );
    }

    /// OpenAI must have function_calling = true.
    #[test]
    fn capabilities_openai_function_calling() {
        assert!(
            capabilities("openai").function_calling,
            "openai must advertise function_calling support"
        );
    }

    /// OpenAI must have vision = true (gpt-4o supports image input).
    #[test]
    fn capabilities_openai_vision() {
        assert!(capabilities("openai").vision, "openai must advertise vision support");
    }

    /// Anthropic must have reasoning = true (extended thinking tokens).
    #[test]
    fn capabilities_anthropic_reasoning() {
        assert!(
            capabilities("anthropic").reasoning,
            "anthropic must advertise reasoning support"
        );
    }

    /// Bedrock must have vision = true.
    #[test]
    fn capabilities_bedrock_has_vision() {
        assert!(
            capabilities("bedrock").vision,
            "bedrock must advertise vision support (supported by Claude/Nova models)"
        );
    }

    /// Bedrock entry must exist in the registry.
    #[test]
    fn schema_bedrock_entry_parsed_cleanly() {
        let providers = all_providers().expect("registry should load");
        let bedrock = providers.iter().find(|p| p.name == "bedrock");
        assert!(bedrock.is_some(), "bedrock must be present in registry");
    }

    /// An unknown provider name must return the default (all-false) capabilities.
    #[test]
    fn capabilities_unknown_provider_returns_default() {
        let caps = capabilities("this-provider-does-not-exist");
        assert!(!caps.vision);
        assert!(!caps.reasoning);
        assert!(!caps.structured_output);
        assert!(!caps.function_calling);
        assert!(!caps.audio_in);
        assert!(!caps.audio_out);
        assert!(!caps.video_in);
    }

    /// Providers with only false flags (e.g. vector DBs) return a valid struct.
    #[test]
    fn capabilities_all_false_provider_is_valid() {
        let caps = capabilities("milvus");
        let _ = caps.vision;
        let _ = caps.function_calling;
    }
}

#[cfg(test)]
mod builder_tests {

    use crate::client::builder::{ClientBuilder, NoApiKey, NoProvider, WithApiKey, WithProvider};

    /// Type-state transitions: the builder returns the correct types at each step.
    #[test]
    fn builder_type_state_transitions() {
        let _b: ClientBuilder<NoApiKey, NoProvider> = ClientBuilder::new();
        let _b: ClientBuilder<WithApiKey, NoProvider> = ClientBuilder::new().api_key("sk-test");
        let _b: ClientBuilder<NoApiKey, WithProvider> = ClientBuilder::new().provider("openai");
        let _b: ClientBuilder<WithApiKey, WithProvider> = ClientBuilder::new().api_key("sk-test").provider("openai");
    }

    /// Optional knobs are available at any state and preserve the type state.
    #[test]
    fn builder_optional_knobs_preserve_state() {
        use std::time::Duration;
        let builder = ClientBuilder::new()
            .api_key("sk-test")
            .provider("openai")
            .timeout(Duration::from_secs(30))
            .max_retries(5)
            .load_env(false)
            .base_url("https://api.openai.com/v1");
        let _: ClientBuilder<WithApiKey, WithProvider> = builder;
    }

    /// The default constructor produces a correctly typed builder.
    #[test]
    fn builder_default_produces_no_key_no_provider() {
        let _: ClientBuilder<NoApiKey, NoProvider> = ClientBuilder::default();
    }

    /// build() succeeds with a valid key and provider.
    #[cfg(any(feature = "native-http", feature = "wasm-http"))]
    #[test]
    fn builder_build_succeeds_with_key_and_provider() {
        let result = ClientBuilder::new()
            .api_key("sk-test-key")
            .provider("openai")
            .load_env(false)
            .build();
        assert!(result.is_ok(), "build() should succeed with key + provider");
    }

    /// api_key then provider and provider then api_key both produce WithApiKey+WithProvider.
    #[test]
    fn builder_order_independence() {
        let _: ClientBuilder<WithApiKey, WithProvider> = ClientBuilder::new().api_key("k").provider("openai");
        let _: ClientBuilder<WithApiKey, WithProvider> = ClientBuilder::new().provider("openai").api_key("k");
    }
}

#[cfg(test)]
mod content_part_root_reexport_tests {
    /// Importing `liter_llm::ContentPart` must expose the `ImageUrl` variant.
    ///
    /// This test would fail to *compile* (E0599) if the realtime variant
    /// were still shadowing the types variant at the crate root.
    #[test]
    fn crate_root_content_part_has_image_url_variant() {
        use crate::types::{ContentPart, ImageUrl};

        let part = ContentPart::ImageUrl {
            image_url: ImageUrl {
                url: "https://example.com/image.png".into(),
                detail: None,
            },
            cache_control: None,
        };
        assert!(matches!(part, ContentPart::ImageUrl { .. }));
    }

    /// The realtime variant has its own name and is exported at the crate root, so it
    /// never shadows `types::ContentPart`.
    #[test]
    fn realtime_content_part_is_exported_under_its_own_name() {
        use crate::RealtimeContentPart;

        let part = RealtimeContentPart::text("hello");
        assert!(matches!(part, RealtimeContentPart::Text { .. }));
        assert!(matches!(
            crate::realtime::RealtimeContentPart::text("hi"),
            RealtimeContentPart::Text { .. }
        ));
    }
}

mod removed_surface_tests {
    /// Features deleted in 3.0 must not come back into the manifest unnoticed.
    #[test]
    fn removed_cargo_features_are_absent() {
        let manifest = include_str!("../Cargo.toml");
        for feature in ["http3", "lite", "vertex-adc"] {
            let declaration = format!("{feature} =");
            assert!(
                !manifest.lines().any(|line| line.trim_start().starts_with(&declaration)),
                "`{feature}` was removed in 3.0"
            );
        }
    }

    /// The HTTP/3 knob was a documented no-op; its field and builder must stay gone.
    #[test]
    fn transport_config_has_no_http3_switch() {
        let source = include_str!("http/transport.rs");
        assert!(!source.contains("enable_http3"));
        assert!(!source.contains("with_http3"));
    }

    /// The provider accessor was never part of the documented catalog.
    #[test]
    fn provider_module_has_no_complex_provider_names_accessor() {
        let source = include_str!("provider/mod.rs");
        assert!(!source.contains("pub fn complex_provider_names"));
    }
}

mod client_trait_tests {
    /// The client traits carry `Send + Sync` on native targets through `MaybeSendSync`.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn client_traits_and_boxed_items_are_send() {
        use crate::client::{BatchClient, BoxFuture, BoxStream, FileClient, LlmClient, ResponseClient};

        fn assert_send_sync<T: ?Sized + Send + Sync>() {}
        fn assert_send<T: Send>(_: T) {}

        assert_send_sync::<dyn LlmClient>();
        assert_send_sync::<dyn FileClient>();
        assert_send_sync::<dyn BatchClient>();
        assert_send_sync::<dyn ResponseClient>();

        let future: BoxFuture<'static, ()> = Box::pin(async {});
        assert_send(future);
        let stream: BoxStream<'static, ()> = Box::pin(futures_util::stream::empty());
        assert_send(stream);
    }
}

mod retired_function_call_tests {
    use crate::types::{AssistantMessage, FinishReason, Message, StreamDelta};

    /// `function_call` is retired: an assistant reply that still carries it parses,
    /// and the key is dropped like any other field the type no longer declares.
    #[test]
    fn assistant_message_ignores_a_retired_function_call() {
        let json = r#"{"role":"assistant","content":"hi","function_call":{"name":"f","arguments":"{}"}}"#;
        let message: Message = serde_json::from_str(json).expect("the retired field is ignored");
        let Message::Assistant(AssistantMessage { content, .. }) = message else {
            panic!("expected an assistant message");
        };
        assert_eq!(content.and_then(|c| c.into_text()).as_deref(), Some("hi"));
        let serialized = serde_json::to_value(Message::Assistant(AssistantMessage::default())).expect("serialize");
        assert!(serialized.get("function_call").is_none());
    }

    #[test]
    fn stream_delta_ignores_a_retired_function_call() {
        let json = r#"{"content":"hi","function_call":{"name":"f","arguments":"{}"}}"#;
        let delta: StreamDelta = serde_json::from_str(json).expect("the retired field is ignored");
        assert_eq!(delta.content.as_deref(), Some("hi"));
        assert!(
            serde_json::to_value(&delta)
                .expect("serialize")
                .get("function_call")
                .is_none()
        );
    }

    /// The retired finish reason falls through to `Other` instead of failing the reply.
    #[test]
    fn retired_function_call_finish_reason_falls_through() {
        let reason: FinishReason = serde_json::from_str("\"function_call\"").expect("unknown values still parse");
        assert_eq!(reason, FinishReason::Other);
    }
}
