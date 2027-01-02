<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://cdn.jsdelivr.net/gh/xberg-io/assets@v1/banner/readme-banner-dark.svg">
    <img alt="Xberg" width="420" src="https://cdn.jsdelivr.net/gh/xberg-io/assets@v1/banner/readme-banner-light.svg">
  </picture>
</p>

# {{ name }}

{% include 'partials/badges.html' %}
{% include 'partials/banner.html' %}
{% include 'partials/discord.html' %}

{{ description }}

{% include 'partials/models_dev.md' %}

## What This Package Provides

- **One provider surface** — chat, streaming, embeddings, images, audio, search, OCR, tools, and structured output across the provider registry.
- **Provider/model routing** — call models with the `provider/model` convention and keep provider-specific request code out of application paths.
- **Production controls** — retries, fallback, rate limits, cache layers, budgets, health checks, OpenTelemetry spans, and redacted secrets.
- **Same core as every binding** — Rust, Python, Node.js, Go, Java, PHP, Ruby, .NET, Elixir, WASM, Kotlin Android, Swift, Dart, Zig, and C FFI use the same Rust implementation.
  {% if language == "typescript" %}
- **Node-first TypeScript API** — NAPI-RS package with typed requests/responses and async iterables for streaming.
  {% elif language == "python" %}
- **Python package** — native async/await, streaming, and typed request/response objects.
  {% elif language == "rust" %}
- **Rust crate** — canonical async client with Tower middleware and Tokio integration.
  {% elif language == "go" %}
- **Go module** — context-aware API over the shared native client.
  {% elif language == "java" %}
- **Java package** — type-safe FFM binding for JVM services.
  {% elif language == "php" %}
- **PHP package** — PHP 8.3+ API for unified provider calls.
  {% elif language == "ruby" %}
- **Ruby package** — native extension with idiomatic Ruby request and response objects.
  {% elif language == "csharp" %}
- **.NET package** — async/await API with nullable-aware generated types.
  {% elif language == "elixir" %}
- **BEAM package** — Rustler NIF binding for OTP services.
  {% elif language == "wasm" %}
- **WASM package** — browser and edge-compatible client for provider calls from WebAssembly runtimes.
  {% elif language == "kotlin_android" %}
- **Android AAR** — coroutine-friendly package for Android clients.
  {% elif language == "swift" %}
- **SwiftPM package** — Swift Concurrency API with Codable request/response types.
  {% elif language == "dart" %}
- **Dart package** — Future/Stream API for Dart and Flutter clients.
  {% elif language == "zig" %}
- **Zig package** — allocator-aware API with explicit error sets.
  {% endif %}

## Installation

{% include 'partials/installation.md' %}

## Coding-agent plugin

Install the [liter-llm plugin](https://github.com/xberg-io/liter-llm/blob/main/plugin/README.md)
for product skills and runtime integrations, or install [public skills](https://github.com/xberg-io/liter-llm/tree/main/skills)
independently:

```sh
npx skills add xberg-io/liter-llm
```

Select the skills and target agents interactively. Install the product CLI separately for
executable operations; the skill installer adds instructions only.

## Quick Start

{% include 'partials/quick_start.md' %}

{% if language == "typescript" %}
{% include 'partials/napi_implementation.md' %}

{% endif %}

## Features

{% include 'partials/features.md' %}

{% if features.provider_routing %}

## Provider Routing

Route to 382 providers using the `provider/model` prefix convention:

```text
openai/gpt-4o
anthropic/claude-3-5-sonnet-20241022
groq/llama-3.1-70b-versatile
mistral/mistral-large-latest
```

See the [provider registry](https://github.com/xberg-io/liter-llm/blob/main/schemas/providers.json) for the full list.

{% endif %}

{% include 'partials/proxy_server.md' %}

## Documentation

- **[Documentation](https://docs.liter-llm.xberg.io)** -- Full docs and API reference
- **[GitHub Repository](https://github.com/xberg-io/liter-llm)** -- Source, issues, and discussions
- **[Provider Registry](https://github.com/xberg-io/liter-llm/blob/main/schemas/providers.json)** -- 382 supported providers

## Part of Xberg.io

- [Xberg](https://github.com/xberg-io/xberg) — document intelligence: text, tables, metadata from 101 formats with optional OCR.
- [Xberg Enterprise](https://pro.xberg.io) — managed extraction API with SDKs, dashboards, and observability.
- [crawlberg](https://github.com/xberg-io/crawlberg) — web crawling and scraping with HTML→Markdown and headless-Chrome fallback.
- [html-to-markdown](https://github.com/xberg-io/html-to-markdown) — fast, lossless HTML→Markdown engine.
- [liter-llm](https://github.com/xberg-io/liter-llm) — universal LLM API client with native bindings for 14 languages and 382 providers.
- [tree-sitter-language-pack](https://github.com/xberg-io/tree-sitter-language-pack) — tree-sitter grammars and code-intelligence primitives.
- [alef](https://github.com/xberg-io/alef) — the polyglot binding generator that produces every per-language binding across the 5 polyglot repos.
- [Sponsor Xberg.io](https://github.com/sponsors/xberg-io) — fund maintenance, benchmarks, and releases across the ecosystem.
- [Discord](https://discord.gg/xt9WY3GnKR) — community, roadmap, announcements.

## Contributing

Contributions are welcome! See [CONTRIBUTING.md](https://github.com/xberg-io/liter-llm/blob/main/CONTRIBUTING.md) for guidelines.

Join our [Discord community](https://discord.gg/xt9WY3GnKR) for questions and discussion.

## License

MIT -- see [LICENSE](https://github.com/xberg-io/liter-llm/blob/main/LICENSE) for details.
