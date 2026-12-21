use serial_test::serial;

use super::*;

#[test]
fn stop_string_becomes_a_list() {
    let mut body = json!({"model": "m", "messages": [], "stop": "END"});
    OllamaProvider::default().transform_request(&mut body).unwrap();
    assert_eq!(body["options"]["stop"], json!(["END"]));
}

#[test]
fn max_completion_tokens_beats_max_tokens() {
    let mut body = json!({"model": "m", "messages": [], "max_tokens": 5, "max_completion_tokens": 9});
    OllamaProvider::default().transform_request(&mut body).unwrap();
    assert_eq!(body["options"]["num_predict"], 9);
}

#[test]
fn extra_body_think_stays_top_level() {
    let mut body = json!({"model": "m", "messages": [], "extra_body": {"think": false, "num_ctx": 8}});
    OllamaProvider::default().transform_request(&mut body).unwrap();
    assert_eq!(body["think"], false);
    assert_eq!(body["options"], json!({"num_ctx": 8}));
    assert!(body.get("extra_body").is_none());
}

#[test]
fn image_url_is_refused() {
    let mut body = json!({"model": "m", "messages": [{"role": "user", "content": [
        {"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}]}]});
    let error = OllamaProvider::default().transform_request(&mut body).unwrap_err();
    assert!(error.to_string().contains("data URL"), "{error}");
}

#[test]
fn invalid_tool_arguments_are_refused() {
    let mut body = json!({"model": "m", "messages": [{"role": "assistant", "content": "", "tool_calls": [
        {"id": "c", "type": "function", "function": {"name": "f", "arguments": "{oops"}}]}]});
    assert!(OllamaProvider::default().transform_request(&mut body).is_err());
}

#[test]
fn json_schema_format_is_passed_as_the_schema() {
    let mut body = json!({"model": "m", "messages": [], "response_format":
        {"type": "json_schema", "json_schema": {"name": "n", "schema": {"type": "object"}}}});
    OllamaProvider::default().transform_request(&mut body).unwrap();
    assert_eq!(body["format"], json!({"type": "object"}));
}

#[test]
fn plain_error_reply_is_an_error() {
    let mut body = json!({"error": "boom"});
    assert!(OllamaProvider::default().transform_response(&mut body).is_err());
}

#[test]
fn reply_without_counts_has_no_usage() {
    let mut body = json!({"model": "m", "message": {"role": "assistant", "content": "x"}, "done": true});
    OllamaProvider::default().transform_response(&mut body).unwrap();
    assert!(body.get("usage").is_none());
    assert_eq!(body["choices"][0]["finish_reason"], "stop");
}

#[test]
fn base_url_loses_a_trailing_slash() {
    let provider = OllamaProvider::with_base_url("http://h:1/".into());
    assert_eq!(provider.build_url("/api/chat", "m"), "http://h:1/api/chat");
}

#[test]
fn base_url_loses_one_trailing_v1() {
    for base_url in ["http://h:1/v1", "http://h:1/v1/"] {
        let provider = OllamaProvider::with_base_url(base_url.into());
        assert_eq!(
            provider.build_url("/api/chat", "m"),
            "http://h:1/api/chat",
            "{base_url}"
        );
    }
    let provider = OllamaProvider::with_base_url("http://h:1/v1/v1".into());
    assert_eq!(provider.build_url("/api/chat", "m"), "http://h:1/v1/api/chat");
    let provider = OllamaProvider::with_base_url("http://h:1/v10".into());
    assert_eq!(provider.build_url("/api/chat", "m"), "http://h:1/v10/api/chat");
    for base_url in ["http://h:1/dev1", "http://h:1/dev1/"] {
        let provider = OllamaProvider::with_base_url(base_url.into());
        assert_eq!(
            provider.build_url("/api/chat", "m"),
            "http://h:1/dev1/api/chat",
            "{base_url}: only a whole `/v1` segment comes off"
        );
    }
}

#[test]
fn embed_extra_body_follows_the_chat_rule() {
    let cases = [
        (
            "top level keys",
            json!({"truncate": false, "keep_alive": "5m"}),
            json!({"model": "m", "input": "a", "truncate": false, "keep_alive": "5m"}),
        ),
        (
            "a bare setting goes to options",
            json!({"num_ctx": 8192}),
            json!({"model": "m", "input": "a", "options": {"num_ctx": 8192}}),
        ),
        (
            "explicit options win on a conflict",
            json!({"num_ctx": 1, "num_thread": 2, "options": {"num_ctx": 8192}}),
            json!({"model": "m", "input": "a", "options": {"num_ctx": 8192, "num_thread": 2}}),
        ),
        (
            "null members are not sent",
            json!({"keep_alive": null, "num_ctx": null, "options": {"top_k": null}}),
            json!({"model": "m", "input": "a"}),
        ),
        (
            "a non-object stays for the client to drop",
            json!("x"),
            json!({"model": "m", "input": "a", "extra_body": "x"}),
        ),
    ];
    for (name, extra, expected) in cases {
        let mut body = json!({"model": "m", "input": "a", "extra_body": extra});
        OllamaProvider::default().transform_request(&mut body).unwrap();
        assert_eq!(body, expected, "{name}");
    }
}

#[test]
fn multimodal_embed_input_is_refused() {
    let mut body = json!({"model": "m", "input": [{"type": "text", "text": "a"}]});
    assert!(OllamaProvider::default().transform_request(&mut body).is_err());
}

#[test]
fn embed_input_of_another_shape_is_refused() {
    for input in [json!(7), json!({"text": "a"}), json!(null)] {
        let mut body = json!({"model": "m", "input": input});
        let error = OllamaProvider::default().transform_request(&mut body).unwrap_err();
        assert!(error.to_string().contains("string or a list of strings"), "{error}");
    }
    let mut body = json!({"model": "m"});
    let error = OllamaProvider::default().transform_request(&mut body).unwrap_err();
    assert!(error.to_string().contains("string or a list of strings"), "{error}");
}

#[test]
fn unknown_content_part_type_is_refused() {
    for part in [
        json!({"type": "input_audio", "input_audio": {"data": "AA==", "format": "wav"}}),
        json!({"text": "no type"}),
    ] {
        let mut body = json!({"model": "m", "messages": [{"role": "user", "content": [part]}]});
        let error = OllamaProvider::default().transform_request(&mut body).unwrap_err();
        assert!(error.to_string().contains("content type"), "{error}");
    }
    let mut body = json!({"model": "m", "messages": [{"role": "user", "content": [
        {"type": "input_audio", "input_audio": {"data": "AA==", "format": "wav"}}]}]});
    let error = OllamaProvider::default().transform_request(&mut body).unwrap_err();
    assert!(error.to_string().contains("input_audio"), "{error}");
}

#[test]
fn content_that_is_neither_text_nor_parts_is_refused() {
    for content in [json!(7), json!({"text": "a"}), json!(true)] {
        let mut body = json!({"model": "m", "messages": [{"role": "user", "content": content}]});
        let error = OllamaProvider::default().transform_request(&mut body).unwrap_err();
        assert!(error.to_string().contains("string or a list of parts"), "{error}");
    }
}

#[test]
fn developer_role_becomes_system() {
    let mut body = json!({"model": "m", "messages": [
        {"role": "developer", "content": "Be brief"}, {"role": "user", "content": "Hi"}]});
    OllamaProvider::default().transform_request(&mut body).unwrap();
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(body["messages"][0]["content"], "Be brief");
    assert_eq!(body["messages"][1]["role"], "user");
}

#[test]
fn extra_body_that_is_not_an_object_is_sent_as_extra_body() {
    for extra in [json!([1, 2]), json!("x"), json!(3)] {
        let mut body = json!({"model": "m", "messages": [], "extra_body": extra.clone()});
        OllamaProvider::default().transform_request(&mut body).unwrap();
        assert_eq!(body["extra_body"], extra);
        assert!(body.get("options").is_none(), "{body}");
    }
}

#[test]
fn stream_request_drops_logprobs() {
    let mut body = json!({"model": "m", "messages": [], "stream": true, "logprobs": true, "top_logprobs": 2});
    OllamaProvider::default().transform_request(&mut body).unwrap();
    assert_eq!(body["stream"], true);
    assert!(body.get("logprobs").is_none(), "{body}");
    assert!(body.get("top_logprobs").is_none(), "{body}");

    let mut body = json!({"model": "m", "messages": [], "stream": false, "logprobs": true, "top_logprobs": 2});
    OllamaProvider::default().transform_request(&mut body).unwrap();
    assert_eq!(body["logprobs"], true);
    assert_eq!(body["top_logprobs"], 2);
}

#[test]
#[serial(env)]
fn detect_provider_reads_ollama_api_base() {
    // ~keep SAFETY: tests in this group are serialised via #[serial(env)]; no concurrent env access.
    unsafe {
        std::env::set_var("OLLAMA_API_BASE", "http://ollama.internal:11434/v1/");
        std::env::remove_var("OLLAMA_HOST");
    }
    let provider = crate::provider::detect_provider("ollama/llama3").expect("ollama provider");
    // ~keep SAFETY: tests in this group are serialised via #[serial(env)]; no concurrent env access.
    unsafe { std::env::remove_var("OLLAMA_API_BASE") };
    assert_eq!(provider.base_url(), "http://ollama.internal:11434");
}

#[test]
#[serial(env)]
fn detect_provider_reads_ollama_host_and_adds_scheme() {
    // ~keep SAFETY: tests in this group are serialised via #[serial(env)]; no concurrent env access.
    unsafe {
        std::env::remove_var("OLLAMA_API_BASE");
        std::env::set_var("OLLAMA_HOST", "192.168.1.50:11434");
    }
    let provider = crate::provider::detect_provider("ollama/llama3").expect("ollama provider");
    // ~keep SAFETY: tests in this group are serialised via #[serial(env)]; no concurrent env access.
    unsafe { std::env::remove_var("OLLAMA_HOST") };
    assert_eq!(provider.base_url(), "http://192.168.1.50:11434");
}

#[test]
#[serial(env)]
fn detect_provider_reads_ollama_host_without_port_and_defaults_to_11434() {
    // ~keep SAFETY: tests in this group are serialised via #[serial(env)]; no concurrent env access.
    unsafe {
        std::env::remove_var("OLLAMA_API_BASE");
        std::env::set_var("OLLAMA_HOST", "0.0.0.0");
    }
    let provider = crate::provider::detect_provider("ollama/llama3").expect("ollama provider");
    // ~keep SAFETY: tests in this group are serialised via #[serial(env)]; no concurrent env access.
    unsafe { std::env::remove_var("OLLAMA_HOST") };
    assert_eq!(provider.base_url(), "http://0.0.0.0:11434");
}

#[test]
#[serial(env)]
fn detect_provider_keeps_explicit_scheme_default_port() {
    // ~keep SAFETY: tests in this group are serialised via #[serial(env)]; no concurrent env access.
    unsafe {
        std::env::remove_var("OLLAMA_API_BASE");
        std::env::set_var("OLLAMA_HOST", "https://ollama.example.com");
    }
    let provider = crate::provider::detect_provider("ollama/llama3").expect("ollama provider");
    // ~keep SAFETY: tests in this group are serialised via #[serial(env)]; no concurrent env access.
    unsafe { std::env::remove_var("OLLAMA_HOST") };
    assert_eq!(provider.base_url(), "https://ollama.example.com");
}

#[test]
#[serial(env)]
fn detect_provider_prefers_ollama_api_base_over_ollama_host() {
    // ~keep SAFETY: tests in this group are serialised via #[serial(env)]; no concurrent env access.
    unsafe {
        std::env::set_var("OLLAMA_API_BASE", "https://api-base.example:11434");
        std::env::set_var("OLLAMA_HOST", "http://host.example:11434");
    }
    let provider = crate::provider::detect_provider("ollama_chat/llama3").expect("ollama provider");
    // ~keep SAFETY: tests in this group are serialised via #[serial(env)]; no concurrent env access.
    unsafe {
        std::env::remove_var("OLLAMA_API_BASE");
        std::env::remove_var("OLLAMA_HOST");
    }
    assert_eq!(provider.base_url(), "https://api-base.example:11434");
}

#[test]
#[serial(env)]
fn detect_provider_ignores_blank_env_vars_and_falls_back_to_default() {
    // ~keep SAFETY: tests in this group are serialised via #[serial(env)]; no concurrent env access.
    unsafe {
        std::env::set_var("OLLAMA_API_BASE", "   ");
        std::env::set_var("OLLAMA_HOST", "");
    }
    let provider = crate::provider::detect_provider("ollama/llama3").expect("ollama provider");
    // ~keep SAFETY: tests in this group are serialised via #[serial(env)]; no concurrent env access.
    unsafe {
        std::env::remove_var("OLLAMA_API_BASE");
        std::env::remove_var("OLLAMA_HOST");
    }
    assert_eq!(provider.base_url(), DEFAULT_BASE_URL);
}

#[test]
fn normalize_env_base_url_brackets_bare_ipv6() {
    for (given, expected) in [
        ("::1", "http://[::1]:11434"),
        ("2001:db8::1", "http://[2001:db8::1]:11434"),
        ("[::1]", "http://[::1]:11434"),
        ("[::1]:8080", "http://[::1]:8080"),
        (":8080", "http://localhost:8080"),
    ] {
        assert_eq!(normalize_env_base_url(given), expected, "{given}");
    }
}
