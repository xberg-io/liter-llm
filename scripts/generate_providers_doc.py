#!/usr/bin/env python3
"""
Providers documentation generator for Liter-LLM.

Reads schemas/providers.json and generates the tracked Astro docs page at
docs-site/src/content/docs/providers.md with a searchable table of all
supported LLM providers and their capabilities.

Supports --validate mode for CI (exits non-zero if docs are stale)
and --dry-run mode for preview.
"""

import argparse
import json
import logging
import sys
from pathlib import Path
from typing import Any

logging.basicConfig(level=logging.INFO, format="%(levelname)s: %(message)s")
logger = logging.getLogger(__name__)

PROJECT_ROOT = Path(__file__).resolve().parent.parent
SCHEMA_PATH = PROJECT_ROOT / "schemas" / "providers.json"
OUTPUT_PATH = PROJECT_ROOT / "docs-site" / "src" / "content" / "docs" / "providers.md"
OUTPUT_REL = OUTPUT_PATH.relative_to(PROJECT_ROOT)

ENDPOINT_COLUMNS = ["chat", "embedding", "image", "audio", "moderation"]

CHECK = ":white_check_mark:"
DASH = "--"
REQUIRED = "required"

# Entries the router serves with a dedicated adapter although the registry gives them no route:
# they have no `base_url` or are listed in `complex_providers`.
# Mirrors `detect_builtin_provider` in crates/liter-llm/src/provider/mod.rs. ~keep
ADAPTER_PREFIXES = frozenset({"anthropic", "azure", "bedrock", "github_copilot", "vertex_ai"})


def load_registry(schema_path: Path) -> dict[str, Any]:
    """Load the registry from the JSON schema."""
    with schema_path.open() as f:
        data: dict[str, Any] = json.load(f)
    return data


def provider_prefix(provider: dict[str, Any]) -> str:
    """Derive the routing prefix for a provider."""
    name = provider["name"]
    return f"`{name}/`"


def endpoint_cell(provider: dict[str, Any], endpoint: str) -> str:
    """Return a checkmark or dash for a given endpoint."""
    endpoints = provider.get("endpoints", [])
    return CHECK if endpoint in endpoints else DASH


def unrouted_providers(registry: dict[str, Any]) -> set[str]:
    """Return the names of the entries that are refused unless the caller sets `base_url`.

    The router reads the first `/` segment of a model as the provider, and routes a registry
    entry only when it has a `base_url` and is not a complex provider.
    """
    by_prefix: dict[str, dict[str, Any]] = {}
    for provider in registry["providers"]:
        for alias in provider.get("aliases", []):
            by_prefix.setdefault(alias, provider)
    by_prefix.update({provider["name"]: provider for provider in registry["providers"]})
    complex_providers = set(registry["complex_providers"])

    unrouted = set()
    for provider in registry["providers"]:
        prefix = provider["name"].split("/")[0]
        if prefix in ADAPTER_PREFIXES:
            continue
        owner = by_prefix[prefix]
        if not owner.get("base_url") or owner["name"] in complex_providers:
            unrouted.add(provider["name"])
    return unrouted


def providers_header(count: int, unrouted_count: int) -> list[str]:
    """Build the page metadata and introduction."""
    return [
        "---",
        f'description: "Complete list of {count} supported LLM providers"',
        'title: "Supported Providers"',
        "---",
        "",
        (
            f"Liter-llm supports **{count} providers** out of the box. "
            "Route requests to any provider using the `provider/model` prefix convention "
            "-- for example, `openai/gpt-4o` routes to OpenAI and `anthropic/claude-3-opus` "
            "routes to Anthropic."
        ),
        "",
        (
            "**[models.dev](https://models.dev) is the source of truth for model data.** The model catalog (models, "
            "pricing, token limits, modalities and capabilities) is generated from it, synced daily and never edited "
            "by hand. A release embeds the catalog it was built with; [catalog refresh](/guides/catalog-refresh/) "
            "can update a running process. Provider routes are reviewed by hand in "
            "[schemas/providers.json](https://github.com/xberg-io/liter-llm/blob/main/schemas/providers.json), which "
            "must serve every models.dev provider or list [why not](#modelsdev-providers)."
        ),
        "",
        (
            f"**{unrouted_count} providers** are marked `{REQUIRED}` in the `base_url` column. They have no "
            "built-in route: a request fails until you set `base_url`, and you pass the key in `api_key`."
        ),
        "",
    ]


def providers_table(providers: list[dict[str, Any]], unrouted: set[str]) -> list[str]:
    """Build the provider capability table."""
    lines = [
        "| Provider | Prefix | `base_url` | Chat | Embeddings | Image | Audio | Moderation |",
        "| --- | --- | :---: | :---: | :---: | :---: | :---: | :---: |",
    ]
    for provider in providers:
        cells = [endpoint_cell(provider, endpoint) for endpoint in ENDPOINT_COLUMNS]
        base_url = REQUIRED if provider["name"] in unrouted else DASH
        row = [provider["display_name"], provider_prefix(provider), base_url, *cells]
        lines.append(f"| {' | '.join(row)} |")
    return [*lines, "", f"*{len(providers)} providers total.*", ""]


def usage_section() -> list[str]:
    """Build the routing examples."""
    return [
        "## Usage",
        "",
        "Use any provider by prefixing the model name with the provider's routing prefix:",
        "",
        "```python",
        "from liter_llm import LiterLLM",
        "",
        "client = LiterLLM()",
        "",
        "# OpenAI",
        'response = await client.chat("openai/gpt-4o", messages=[',
        '    {"role": "user", "content": "Hello!"}',
        "])",
        "",
        "# Anthropic",
        'response = await client.chat("anthropic/claude-3-opus", messages=[',
        '    {"role": "user", "content": "Hello!"}',
        "])",
        "",
        "# Groq",
        'response = await client.chat("groq/llama3-70b", messages=[',
        '    {"role": "user", "content": "Hello!"}',
        "])",
        "```",
        "",
    ]


def custom_provider_section() -> list[str]:
    """Build the custom-provider example."""
    return [
        "## Custom Providers",
        "",
        "Any OpenAI-compatible API can be used as a custom provider by setting the base URL and API key directly:",
        "",
        "```python",
        'response = await client.chat("custom/my-model",',
        '    base_url="https://my-api.example.com/v1",',
        '    api_key="my-key",',
        "    messages=[",
        '        {"role": "user", "content": "Hello!"}',
        "    ]",
        ")",
        "```",
        "",
    ]


def a2agent_section() -> list[str]:
    """Build the verified A2Agent custom-provider configuration."""
    return [
        "### A2Agent: verified custom-provider configuration",
        "",
        "[A2Agent](https://a2agent.me/) can be configured through the existing runtime custom-provider registry with the OpenAI-compatible API base URL `https://api.a2agent.me/v1` and a user-supplied API key.",
        "",
        "A contributor verified the Rust SDK at [commit `013b71d`](https://github.com/xberg-io/liter-llm/pull/498/commits/013b71d82a0550c2b25e0772ab35ca508d9e24d0) on **2026-11-17** using **`deepseek-v4-flash`**: model listing, ordinary and streaming Chat Completions text, a tool call with a tool-result continuation, and authentication-error classification for an invalid key (HTTP 401). Other models and protocols, including Responses and Anthropic Messages, were not tested; this records compatibility testing, not endorsement.",
        "",
        'The text and tool requests used `extra_body` set to `{"thinking":{"type":"disabled"}}`.',
        "",
        "Register the tested model using existing settings, reading the key from your environment:",
        "",
        "```rust",
        "use liter_llm::{",
        "    AuthHeaderFormat, ClientConfigBuilder, CustomProviderConfig, DefaultClient,",
        "    register_custom_provider,",
        "};",
        "",
        "register_custom_provider(CustomProviderConfig {",
        '    name: "a2agent".into(),',
        '    base_url: "https://api.a2agent.me/v1".into(),',
        "    auth_header: AuthHeaderFormat::Bearer,",
        '    model_prefixes: vec!["deepseek-v4-flash".into()],',
        "})?;",
        "",
        'let config = ClientConfigBuilder::new(std::env::var("A2AGENT_API_KEY")?)',
        "    .load_env(false)",
        "    .build();",
        'let client = DefaultClient::new(config, Some("deepseek-v4-flash"))?;',
        "```",
        "",
        "Use `deepseek-v4-flash` as the request model. Registration is process-wide; see [custom providers](/usage/configuration/#custom-providers) for routing and unregistering.",
        "",
    ]


def models_dev_section(unsupported: dict[str, str]) -> list[str]:
    """Build the models.dev coverage notes and the list of providers without a route."""
    lines = [
        "## models.dev providers",
        "",
        (
            "Every provider in the [models.dev](https://models.dev) catalog is either served by an entry above, "
            "under its models.dev id or the entry's own prefix, or listed below with the reason. A test fails "
            "when a catalog sync adds a provider that is neither."
        ),
        "",
        (
            "A client created with a provider hint keeps a model whose prefix names a provider added from "
            "models.dev, or a models.dev spelling of another one, such as `moonshotai/kimi-k2` on a client "
            "hinted at `openrouter`. It also keeps a model that the catalog lists under the hinted provider."
        ),
        "",
        "| models.dev id | Why there is no built-in route |",
        "| --- | --- |",
    ]
    lines.extend(f"| `{name}` | {reason} |" for name, reason in sorted(unsupported.items()))
    return [*lines, ""]


def provider_registry_section() -> list[str]:
    """Build the registry source link."""
    return [
        "## Provider Registry",
        "",
        (
            "The full provider registry with base URLs, auth configuration, and model "
            "mappings is available at [schemas/providers.json]"
            "(https://github.com/xberg-io/liter-llm/blob/main/schemas/providers.json)."
        ),
        "",
    ]


def generate_markdown(registry: dict[str, Any]) -> str:
    """Generate the full providers.md content."""
    providers = registry["providers"]
    unrouted = unrouted_providers(registry)
    sorted_providers = sorted(providers, key=lambda provider: provider["display_name"].lower())
    lines = [
        *providers_header(len(sorted_providers), len(unrouted)),
        *providers_table(sorted_providers, unrouted),
        *usage_section(),
        *custom_provider_section(),
        *a2agent_section(),
        *models_dev_section(registry["unsupported_catalog_providers"]),
        *provider_registry_section(),
    ]

    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description="Generate providers documentation from schemas/providers.json")
    parser.add_argument(
        "--validate",
        action="store_true",
        help=f"Check if {OUTPUT_REL} matches generated output (for CI)",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print generated output to stdout without writing",
    )
    args = parser.parse_args()

    if not SCHEMA_PATH.exists():
        logger.error("Schema not found: %s", SCHEMA_PATH)
        return 1

    registry = load_registry(SCHEMA_PATH)
    providers = registry["providers"]
    logger.info("Loaded %d providers from %s", len(providers), SCHEMA_PATH.name)

    content = generate_markdown(registry)

    if args.dry_run:
        print(content)
        return 0

    if args.validate:
        if not OUTPUT_PATH.exists():
            logger.error("Output file does not exist: %s", OUTPUT_PATH)
            return 1
        existing = OUTPUT_PATH.read_text()
        if existing == content:
            logger.info("%s is up-to-date", OUTPUT_REL)
            return 0
        logger.error(
            "%s is out of date. Run 'uv run --no-sync python scripts/generate_providers_doc.py' to regenerate.",
            OUTPUT_REL,
        )
        return 1

    OUTPUT_PATH.parent.mkdir(parents=True, exist_ok=True)
    OUTPUT_PATH.write_text(content)
    logger.info("Generated %s (%d providers)", OUTPUT_PATH.relative_to(PROJECT_ROOT), len(providers))
    return 0


if __name__ == "__main__":
    sys.exit(main())
