import json
import re
import tomllib
from pathlib import Path

import simrun

ROOT = Path(__file__).parents[1]
# the files naming the image of the service and the wheel of simrun it carries;
# bump-my-version updates them with the version (`.bumpversion.toml`)
DEPLOYMENT = [
    "deploy/cluster/simrun.yaml",
    "deploy/service/Dockerfile",
    "docs/deployment.md",
]


def test_the_deployment_names_the_version_of_simrun():
    for name in DEPLOYMENT:
        text = (ROOT / name).read_text()
        found = set(re.findall(r"simrun-service:(\d+\.\d+\.\d+)", text))
        found |= set(re.findall(r"simrun-(\d+\.\d+\.\d+)-py3-none-", text))
        assert found == {simrun.__version__}, name


def test_bump_my_version_updates_the_deployment():
    config = (ROOT / ".bumpversion.toml").read_text()
    for name in DEPLOYMENT:
        assert f'filename = "./{name}"' in config, name


def test_the_wheel_the_crates_and_the_package_have_one_version():
    """The wheel simrun is its binaries and its python package, of one version."""
    version = simrun.__version__
    project = tomllib.loads((ROOT / "pyproject.toml").read_text())["project"]
    assert project["version"] == version
    crate = tomllib.loads((ROOT / "crates/simrun/Cargo.toml").read_text())
    assert crate["package"]["version"] == version
    # the service names the simrun of the images of the environments
    service = (ROOT / "crates/simrun-service/src/lib.rs").read_text()
    assert f'pub const SIMRUN_VERSION: &str = "{version}";' in service
    packages = tomllib.loads((ROOT / "Cargo.lock").read_text())["package"]
    (locked,) = [p["version"] for p in packages if p["name"] == "simrun"]
    assert locked == version
    packages = tomllib.loads((ROOT / "uv.lock").read_text())["package"]
    (locked,) = [p["version"] for p in packages if p["name"] == "simrun"]
    assert locked == version


def test_the_npm_package_has_the_version_of_simrun():
    """simrun-core on npm is released with simrun, at its version."""
    version = simrun.__version__
    package = json.loads(
        (ROOT / "frontend/packages/simrun-core/package.json").read_text()
    )
    assert package["name"] == "simrun-core"
    assert package["version"] == version
    lock = json.loads((ROOT / "frontend/package-lock.json").read_text())
    assert lock["packages"]["packages/simrun-core"]["version"] == version
    assert lock["packages"]["node_modules/simrun-core"] == {
        "resolved": "packages/simrun-core",
        "link": True,
    }
    config = (ROOT / ".bumpversion.toml").read_text()
    for name in (
        "frontend/packages/simrun-core/package.json",
        "frontend/package-lock.json",
    ):
        assert f'filename = "./{name}"' in config, name
