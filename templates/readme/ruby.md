# liter-llm — Ruby

{% include 'partials/badges.html' %}
{% include 'partials/banner.html' %}
{% include 'partials/discord.html' %}

{{ description }}

{% include 'partials/models_dev.md' %}

## What This Package Provides

- **Ruby-native client** — chat, streaming, tools, structured output, and provider routing through Ruby objects.
- **Provider/model routing** — call `provider/model` names without provider-specific client branches.
- **Production controls** — retries, fallback, rate limits, cache layers, budgets, health checks, OpenTelemetry spans, and redacted secrets.
- **Same Rust core as every binding** — behavior matches the Rust, Python, Node.js, Go, Java, .NET, PHP, Elixir, Swift, Dart, Zig, WASM, and C FFI packages.

## Installation

Add to your Gemfile:

```ruby
gem 'liter-llm'
```

Then execute:

```bash
bundle install
```

## Quick Start

{% include 'partials/quick_start.md' %}

## Features

{% include 'partials/features.md' %}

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

## License

{{ license }} License - see [LICENSE](../../LICENSE) for details.
