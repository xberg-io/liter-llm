"""The provider URL check must fail on a bad host, and cover what the adapters build."""

import json
import socket
import ssl
from pathlib import Path
from urllib.parse import urlsplit

import check_provider_urls as check
import pytest

SOURCES = check.ROOT / "crates" / "liter-llm" / "src"


def passes(_host: str, _port: int) -> None:
    """Stand in for a resolver or a handshake that succeeds."""


def test_a_host_without_an_address_fails() -> None:
    """`.invalid` never resolves (RFC 2606), so this uses the real resolver."""
    problem = check.check_url("https://no-such-host.invalid/v1", {}, delay=0)

    assert problem is not None
    assert "no-such-host.invalid" in problem


def test_an_untrusted_certificate_fails() -> None:
    """A handshake that rejects the certificate fails the URL."""

    def reject(_host: str, _port: int) -> None:
        raise ssl.SSLCertVerificationError("hostname mismatch")

    problem = check.check_url("https://wrong.example/v1", {}, passes, reject, delay=0)

    assert problem is not None
    assert "hostname mismatch" in problem


def test_an_exception_waives_only_what_it_names() -> None:
    """A `dns` exception does not excuse a bad certificate, and a `tls` one not a missing name."""

    def missing(_host: str, _port: int) -> None:
        raise socket.gaierror("no address")

    def reject(_host: str, _port: int) -> None:
        raise ssl.SSLCertVerificationError("expired")

    dns = {"x.example": ("dns", "why")}
    tls = {"x.example": ("tls", "why")}

    assert check.check_url("https://x.example", dns, missing, passes, delay=0) is None
    assert check.check_url("https://x.example", dns, passes, reject, delay=0) is not None
    assert check.check_url("https://x.example", tls, passes, reject, delay=0) is None
    assert check.check_url("https://x.example", tls, missing, passes, delay=0) is not None


def test_plain_http_fails_unless_it_is_loopback() -> None:
    """A key sent over http is readable on the way."""
    assert check.check_url("http://api.example/v1", {}, passes, passes) is not None
    assert check.check_url("http://localhost:11434", {}, passes, passes) is None


def test_the_run_fails_for_a_registry_with_one_bad_host(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """The exit status and the output name the bad entry among enough good ones."""
    good = [{"name": f"good{n}", "base_url": f"https://good{n}.example/v1"} for n in range(300)]
    bad = {"name": "bad", "base_url": "https://bad.invalid/v1"}
    registry = tmp_path / "providers.json"
    registry.write_text(json.dumps({"providers": [*good, bad]}), encoding="utf-8")

    def only_good(url: str, _exceptions: dict) -> str | None:
        return f"{url}: no address" if urlsplit(url).hostname == "bad.invalid" else None

    monkeypatch.setattr(check, "check_url", only_good)
    monkeypatch.setattr(check, "EXCEPTIONS", {})

    assert check.main(registry) == 1


def test_the_run_fails_for_a_registry_that_reads_almost_empty(tmp_path: Path) -> None:
    """A check of nothing must not pass."""
    registry = tmp_path / "providers.json"
    registry.write_text(json.dumps({"providers": []}), encoding="utf-8")

    assert check.main(registry) == 1


def test_every_endpoint_kind_in_the_registry_is_read() -> None:
    """Base, per-endpoint and regional URLs all become targets."""
    registry = {
        "providers": [
            {
                "name": "p",
                "base_url": "https://a.example/v1",
                "endpoint_urls": {"rerank": "https://b.example/rerank"},
                "regional_endpoints": [
                    {"region": "r", "openai_base_url": "https://c.example", "anthropic_base_url": "https://d.example"}
                ],
            }
        ]
    }

    urls = [url for _, url in check.registry_targets(registry)]

    assert urls == ["https://a.example/v1", "https://b.example/rerank", "https://c.example", "https://d.example"]


def test_every_exception_states_a_reason_and_matches_a_registry_host() -> None:
    """An exception cannot outlive the entry it was written for."""
    registry = check.registry_targets(json.loads(check.REGISTRY.read_text(encoding="utf-8")))

    assert check.stale_exceptions(registry, check.EXCEPTIONS) == []
    assert all(waived in ("dns", "tls") and reason.strip() for waived, reason in check.EXCEPTIONS.values())
    assert check.stale_exceptions(registry, {"gone.invalid": ("dns", "old")}) != []


def test_every_adapter_host_still_appears_in_the_adapters() -> None:
    """A host the adapters no longer build leaves the list."""
    source = "".join(path.read_text(encoding="utf-8") for path in SOURCES.rglob("*.rs"))
    templated = ("us-east-1", "eusc-de-east-1", "us-central1", "aiplatform.us.", "aiplatform.eu.")
    literal = [url for url in check.ADAPTER_URLS.values() if not any(part in url for part in templated)]

    assert len(literal) > 10
    assert [url for url in literal if urlsplit(url).hostname not in source] == []
