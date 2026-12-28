"""The provider URL check must fail on a bad host, and cover what the adapters build."""

import json
import re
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


# ~keep Comments, then raw strings, strings and char literals, so that `//` in a URL is not read as a comment.
RUST_TOKEN = re.compile(
    r"""(?P<comment>//[^\n]*|/\*.*?\*/)"""
    r"""|(?P<literal>b?r(?P<hashes>\#*)".*?"(?P=hashes)|b?"(?:\\.|[^"\\])*"|'(?:\\[^']+|[^'\\])')""",
    re.DOTALL,
)
TEST_ONLY = re.compile(r"#\[cfg\((?:test|all\(\s*test\b[^\]]*\))\)\]")


def item_end(code: str, start: int) -> int:
    """Return the index after the item that begins at `start`: its `;` or its closing brace."""
    nesting = braces = 0
    for index in range(start, len(code)):
        char = code[index]
        nesting += (char in "([") - (char in ")]")
        braces += (char == "{") - (char == "}")
        if (char == "}" and braces == 0) or (char == ";" and braces == 0 and nesting == 0):
            return index + 1
    return len(code)


def production_literals(path: Path) -> tuple[list[str], list[Path]]:
    """Return the string literals of `path` outside tests and comments, and the test-only modules it declares."""
    source = path.read_text(encoding="utf-8")
    literals = [match for match in RUST_TOKEN.finditer(source) if match["literal"]]
    code = RUST_TOKEN.sub(lambda match: " " * len(match[0]), source)
    skipped = [(match.start(), item_end(code, match.end())) for match in TEST_ONLY.finditer(code)]
    nested = path.parent if path.name in ("mod.rs", "lib.rs") else path.with_suffix("")
    modules = []
    for start, end in skipped:
        renamed = re.search(r'#\[path\s*=\s*"([^"]+)"\]', source[start:end])
        modules.extend(
            path.parent / renamed[1] if renamed else nested / f"{name}.rs"
            for name in re.findall(r"\bmod\s+(\w+)\s*;", code[start:end])
        )
    kept = [m["literal"] for m in literals if not any(start <= m.start() < end for start, end in skipped)]
    return kept, modules


def adapter_literals(root: Path) -> list[str]:
    """Return every string literal of the code under `root` that a release build compiles."""
    parsed = {path: production_literals(path) for path in root.rglob("*.rs")}
    test_only = [module for _, modules in parsed.values() for module in modules]
    return [
        literal
        for path, (literals, _) in parsed.items()
        if not any(path == module or module.with_suffix("") in path.parents for module in test_only)
        for literal in literals
    ]


def missing_hosts(hosts: list[str], root: Path) -> list[str]:
    """Return the hosts that no production string literal under `root` names."""
    text = "\n".join(adapter_literals(root))
    return [host for host in hosts if not re.search(rf"(?<![\w.-]){re.escape(host)}(?![\w.-])", text)]


def test_every_adapter_host_still_appears_in_the_adapters() -> None:
    """A host the adapters no longer build leaves the list."""
    templated = ("us-east-1", "eusc-de-east-1", "us-central1", "aiplatform.us.", "aiplatform.eu.")
    literal = [url for url in check.ADAPTER_URLS.values() if not any(part in url for part in templated)]

    assert len(literal) > 10
    assert missing_hosts([urlsplit(url).hostname for url in literal], SOURCES) == []


def test_a_host_named_only_by_a_comment_or_a_test_is_missing(tmp_path: Path) -> None:
    """A changed adapter host fails although comments and tests still name the old one."""
    (tmp_path / "lib.rs").write_text(
        """
// https://comment.example
/* https://block.example */
const URL: &str = "https://kept.example/v1";
const MOVED: &str = "https://api.moved.example.net/v1";
#[cfg(test)]
mod checks;
#[cfg(test)]
#[path = "elsewhere.rs"]
mod renamed;
#[cfg(all(test, feature = "x"))]
mod inline {
    const OLD: &str = "https://inline.example/{}";
}
const AFTER: &str = "https://after.example";
""",
        encoding="utf-8",
    )
    (tmp_path / "checks.rs").write_text('const OLD: &str = "https://file.example";', encoding="utf-8")
    (tmp_path / "elsewhere.rs").write_text('const OLD: &str = "https://path.example";', encoding="utf-8")
    names = ("kept", "after", "comment", "block", "inline", "file", "path", "api.moved")
    hosts = [f"{name}.example" for name in names]

    assert missing_hosts(hosts, tmp_path) == hosts[2:]
