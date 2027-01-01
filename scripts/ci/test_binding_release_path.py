"""The native libraries publish.yaml builds for Dart and Elixir are the ones the published packages load."""

import re
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
DART_LIBRARIES = {
    "linux-x64": "libliter_llm_dart.so",
    "linux-arm64": "libliter_llm_dart.so",
    "macos-arm64": "libliter_llm_dart.dylib",
    "windows-x64": "liter_llm_dart.dll",
}


def jobs() -> dict:
    return yaml.safe_load((ROOT / ".github/workflows/publish.yaml").read_text())["jobs"]


def matrix(job: str) -> list[dict]:
    return jobs()[job]["strategy"]["matrix"]["include"]


def test_dart_builds_one_library_per_rid_under_the_name_the_resolver_opens() -> None:
    assert {leg["rid"]: leg["lib_name"] for leg in matrix("build-dart-native")} == DART_LIBRARIES
    resolver = (ROOT / "packages/dart/lib/src/library_resolver_io.dart").read_text()
    for rid, library in DART_LIBRARIES.items():
        assert f"'{rid}'" in resolver
        assert f"'{library}'" in resolver


def test_dart_package_bundles_every_library_in_its_rid_directory_and_loads_it() -> None:
    steps = jobs()["assemble-dart-package"]["steps"]
    run = "\n".join(step.get("run", "") for step in steps)
    copied = dict(re.findall(r"^bundle (\S+) (\S+)$", run, re.MULTILINE))
    assert copied == DART_LIBRARIES
    assert 'dest="packages/dart/lib/src/native/$1"' in run
    assert "await RustLib.init();" in run


def test_elixir_builds_and_checksums_exactly_the_declared_nif_targets() -> None:
    native = (ROOT / "packages/elixir/lib/liter_llm/native.ex").read_text()
    declared = re.search(r"targets: \[(.*?)\]", native, re.DOTALL)
    assert declared
    targets = set(re.findall(r'"([^"]+)"', declared.group(1)))
    assert {leg["target"] for leg in matrix("build-elixir-nifs")} == targets
    checksums = [
        step["with"]["targets"]
        for job in jobs().values()
        for step in job.get("steps", [])
        if "generate-elixir-checksums" in step.get("uses", "")
    ]
    assert [set(value.split(",")) for value in checksums] == [targets]
