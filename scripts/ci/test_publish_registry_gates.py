"""Guard the publish workflow's registry gates against silent partial releases.

v2.8.0 was finalized while two NuGet runtime packages were still missing: the
nuget gate checked only the meta-package, so "already published" was true even
with a broken binding on two platforms. The Kotlin AAR publish also ran on
every re-run with no gate and without expected-version, so a recovery always
became a duplicate publish attempt that could not detect a stale artifact.
"""

import json
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
PUBLISH_WORKFLOW = ROOT / ".github" / "workflows" / "publish.yaml"


def _workflow() -> dict:
    return yaml.safe_load(PUBLISH_WORKFLOW.read_text())


def _registry_checks() -> dict[str, dict]:
    checks = _workflow()["jobs"]["check-registries"]["with"]["registries"]
    return {check["name"]: check for check in json.loads(checks)}


def test_the_nuget_gate_covers_every_runtime_package() -> None:
    """A meta-package that exists says nothing about the runtimes it forwards to."""
    nuget = _registry_checks()["nuget"]
    assert nuget["package"] == "XbergIo.LiterLlm"
    extra_packages = dict(line.split("=", 1) for line in nuget["extra-packages"].splitlines())
    assert extra_packages == {
        "linux-arm64": "XbergIo.LiterLlm.runtime.linux-arm64",
        "linux-x64": "XbergIo.LiterLlm.runtime.linux-x64",
        "osx-arm64": "XbergIo.LiterLlm.runtime.osx-arm64",
        "osx-x64": "XbergIo.LiterLlm.runtime.osx-x64",
        "win-arm64": "XbergIo.LiterLlm.runtime.win-arm64",
        "win-x64": "XbergIo.LiterLlm.runtime.win-x64",
    }


def test_the_kotlin_aar_has_its_own_registry_check() -> None:
    """The Kotlin artifact is not the Java one, so the maven check cannot stand in for it."""
    assert _registry_checks()["kotlin"] == {
        "name": "kotlin",
        "registry": "maven",
        "package": "io.xberg.literllm:liter-llm-android",
    }


def test_registry_results_expose_the_kotlin_check() -> None:
    """A check the parse step drops is a gate nothing can read."""
    job = _workflow()["jobs"]["registry-results"]
    assert job["outputs"]["kotlin"] == "${{ steps.parse.outputs.kotlin }}"
    parse = next(step for step in job["steps"] if step.get("id") == "parse")
    assert "'kotlin'" in parse["run"]


def test_the_kotlin_build_and_publish_skip_a_published_version() -> None:
    """Both sides of the pair must gate, or a re-run rebuilds natives to publish nothing."""
    jobs = _workflow()["jobs"]
    for name in ("build-kotlin-android-natives", "publish-kotlin-android-maven"):
        assert "needs.registry-results.outputs.kotlin != 'true'" in jobs[name]["if"], name


def test_the_kotlin_publish_passes_the_expected_version() -> None:
    """Without expected-version the action cannot tell a stale build from a duplicate."""
    steps = _workflow()["jobs"]["publish-kotlin-android-maven"]["steps"]
    publish = next(
        step for step in steps if str(step.get("uses", "")).startswith("xberg-io/actions/publish-maven-gradle@")
    )
    assert publish["with"]["expected-version"] == "${{ needs.prepare.outputs.version }}"
