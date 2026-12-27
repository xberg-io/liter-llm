#!/usr/bin/env python3
"""Fail when a URL that a request or an API key can be sent to has no address or no valid certificate.

Reads every endpoint in `schemas/providers.json` and the hosts the Rust adapters build themselves.
For each host it resolves the name and completes a TLS handshake that verifies the certificate
against that name. It sends no HTTP request and reads no credential.
"""

from __future__ import annotations

import json
import socket
import ssl
import sys
import time
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parents[2]
REGISTRY = ROOT / "schemas" / "providers.json"
TIMEOUT_SECONDS = 20
ATTEMPTS = 3
RETRY_DELAY_SECONDS = 5
# ~keep Fewer registry targets than this means the registry was read wrong, not that all is well.
MINIMUM_REGISTRY_TARGETS = 300
LOOPBACK_HOSTS = frozenset({"localhost", "127.0.0.1", "::1"})
REGIONAL_URL_KEYS = ("openai_base_url", "anthropic_base_url")

# ~keep Endpoints built in crates/liter-llm/src, with one region standing in for each templated host.
ADAPTER_URLS = {
    "openai": "https://api.openai.com/v1",
    "anthropic": "https://api.anthropic.com/v1",
    "cohere": "https://api.cohere.com/v2",
    "mistral": "https://api.mistral.ai/v1",
    "voyage": "https://api.voyageai.com/v1",
    "google-ai": "https://generativelanguage.googleapis.com/v1beta",
    "github-copilot-api": "https://api.githubcopilot.com",
    "github-device-code": "https://github.com/login/device/code",
    "github-copilot-token": "https://api.github.com/copilot_internal/v2/token",
    "google-oauth": "https://oauth2.googleapis.com/token",
    "azure-login": "https://login.microsoftonline.com",
    "azure-login-us": "https://login.microsoftonline.us",
    "vertex-global": "https://aiplatform.googleapis.com",
    "vertex-us": "https://aiplatform.us.rep.googleapis.com",
    "vertex-eu": "https://aiplatform.eu.rep.googleapis.com",
    "vertex-region": "https://us-central1-aiplatform.googleapis.com",
    "bedrock-runtime": "https://bedrock-runtime.us-east-1.amazonaws.com",
    "bedrock-runtime-eusc": "https://bedrock-runtime.eusc-de-east-1.amazonaws.eu",
    "bedrock": "https://bedrock.us-east-1.amazonaws.com",
    "bedrock-agent-runtime": "https://bedrock-agent-runtime.us-east-1.amazonaws.com",
    "aws-sts": "https://sts.us-east-1.amazonaws.com",
    "aws-sso": "https://portal.sso.us-east-1.amazonaws.com",
}

# ~keep Hosts that fail for a known reason, kept until a maintainer decides about the entry.
# ~keep `dns` accepts a name with no address; if it resolves again, its certificate must be valid.
# ~keep `tls` still requires an address and skips the handshake.
# ~keep Every entry states why, and an entry whose host left the registry fails the run.
EXCEPTIONS: dict[str, tuple[str, str]] = {
    "api.clarifai.com": ("dns", "No DNS record; no shutdown notice from Clarifai found."),
    "api.cognition.ai": ("dns", "No DNS record; Cognition documents only the Devin agent API."),
    "api.galadriel.com": ("dns", "No DNS record; no shutdown notice from Galadriel found."),
    "serving.app.predibase.com": ("dns", "No DNS record; Predibase was acquired by Rubrik."),
    "api.llamagate.dev": ("tls", "TCP connections time out; no shutdown notice from LlamaGate found."),
    "api.giga.chat": ("tls", "Certificate chains to the Russian Trusted Root CA, outside system stores."),
}

Resolver = Callable[[str, int], object]
Handshake = Callable[[str, int], None]


def registry_targets(registry: dict) -> list[tuple[str, str]]:
    """Return `(label, url)` for every endpoint the registry names."""
    targets: list[tuple[str, str]] = []
    for entry in registry["providers"]:
        name = entry["name"]
        if entry.get("base_url"):
            targets.append((name, entry["base_url"]))
        for endpoint, url in (entry.get("endpoint_urls") or {}).items():
            targets.append((f"{name} {endpoint}", url))
        for region in entry.get("regional_endpoints") or []:
            targets.extend((f"{name} {region['region']}", region[key]) for key in REGIONAL_URL_KEYS if key in region)
    return targets


def resolve(host: str, port: int) -> object:
    """Look up the A and AAAA records of `host`."""
    return socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)


def handshake(host: str, port: int) -> None:
    """Complete a TLS handshake that verifies the certificate for `host`."""
    context = ssl.create_default_context()
    with (
        socket.create_connection((host, port), timeout=TIMEOUT_SECONDS) as raw,
        context.wrap_socket(raw, server_hostname=host),
    ):
        pass


def check_url(
    url: str,
    exceptions: dict[str, tuple[str, str]],
    resolver: Resolver = resolve,
    connect: Handshake = handshake,
    delay: float = RETRY_DELAY_SECONDS,
) -> str | None:
    """Return why `url` is unfit to receive a key, or None when it passes."""
    parts = urlsplit(url)
    host = parts.hostname
    if host in LOOPBACK_HOSTS:
        return None
    if parts.scheme not in ("https", "wss"):
        return f"{url}: not https"
    if not host or "{" in host:
        return f"{url}: no literal host"
    waived = exceptions.get(host, ("", ""))[0]
    port = parts.port or 443
    problem = None
    for attempt in range(ATTEMPTS):
        try:
            resolver(host, port)
            if waived != "tls":
                connect(host, port)
            return None
        except socket.gaierror as error:
            if waived == "dns":
                return None
            problem = f"{url}: {type(error).__name__}: {error}"
        except OSError as error:
            problem = f"{url}: {type(error).__name__}: {error}"
        if attempt + 1 < ATTEMPTS:
            time.sleep(delay)
    return problem


def stale_exceptions(targets: list[tuple[str, str]], exceptions: dict[str, tuple[str, str]]) -> list[str]:
    """Return one failure for each exception whose host no target uses."""
    hosts = {urlsplit(url).hostname for _, url in targets}
    return [f"exception for {host}: no URL uses this host" for host in exceptions if host not in hosts]


def main(registry_path: Path = REGISTRY) -> int:
    """Check every target and print each failure. Return the exit status."""
    registry = registry_targets(json.loads(registry_path.read_text(encoding="utf-8")))
    if len(registry) < MINIMUM_REGISTRY_TARGETS:
        print(f"::error::read only {len(registry)} URLs from {registry_path}", file=sys.stderr)
        return 1
    targets = registry + list(ADAPTER_URLS.items())
    urls = sorted({url for _, url in targets})
    with ThreadPoolExecutor(max_workers=16) as pool:
        results = dict(zip(urls, pool.map(lambda url: check_url(url, EXCEPTIONS), urls), strict=True))
    failures = [f"{label}: {results[url]}" for label, url in targets if results[url]]
    failures.extend(stale_exceptions(targets, EXCEPTIONS))
    for failure in failures:
        print(f"::error::{failure}", file=sys.stderr)
    print(f"checked {len(targets)} endpoints ({len(urls)} distinct URLs): {len(failures)} failed")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
