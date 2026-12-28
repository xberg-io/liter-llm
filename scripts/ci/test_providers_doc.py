"""The providers page must mark exactly the entries the router refuses without a `base_url`."""

import importlib.util
import json
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("generate_providers_doc", ROOT / "scripts" / "generate_providers_doc.py")
assert SPEC is not None
assert SPEC.loader is not None
doc = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(doc)
ROUTER = ROOT / "crates" / "liter-llm" / "src" / "provider" / "mod.rs"


def registry() -> dict:
    return json.loads(doc.SCHEMA_PATH.read_text(encoding="utf-8"))


def router_list(name: str) -> set[str]:
    """Read a string list from the router's tests, which call the router with each name."""
    match = re.search(rf"const {name}: &\[&str\] = &\[(.*?)\];", ROUTER.read_text(encoding="utf-8"), re.DOTALL)
    assert match, f"{name} is gone from {ROUTER}"
    return set(re.findall(r'"([^"]+)"', match.group(1)))


def test_the_marked_entries_are_the_ones_the_router_tests_refuse() -> None:
    """A nested name such as `azure_ai/agents` is refused by its first segment."""
    refused = router_list("UNROUTED") | router_list("GATEWAYS")
    names = {provider["name"] for provider in registry()["providers"]}
    expected = refused | {name for name in names if name.split("/")[0] in refused}

    assert len(refused) > 40
    assert doc.unrouted_providers(registry()) == expected


def test_a_missing_base_url_or_a_complex_entry_is_marked_unless_an_adapter_serves_it() -> None:
    """The mark follows the registry data, by name, alias and first segment."""
    data = {
        "providers": [
            {"name": "routed", "base_url": "https://routed.example/v1"},
            {"name": "bare", "aliases": ["other_bare"]},
            {"name": "fancy", "base_url": "https://fancy.example/v1"},
            {"name": "fancy/agents"},
            {"name": "bedrock"},
        ],
        "complex_providers": ["fancy", "bedrock"],
    }

    assert doc.unrouted_providers(data) == {"bare", "fancy", "fancy/agents"}


def test_the_table_row_carries_the_mark() -> None:
    """Only the entry without a route reads `required`."""
    providers = [{"name": "a", "display_name": "A"}, {"name": "b", "display_name": "B"}]

    rows = doc.providers_table(providers, {"b"})

    assert rows[2].startswith("| A | `a/` | -- |")
    assert rows[3].startswith("| B | `b/` | required |")
