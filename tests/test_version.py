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
        found |= set(re.findall(r"simrun-(\d+\.\d+\.\d+)-py3-none-any\.whl", text))
        found |= set(re.findall(r"simrun_bin-(\d+\.\d+\.\d+)-py3-none-", text))
        assert found == {simrun.__version__}, name


def test_bump_my_version_updates_the_deployment():
    config = (ROOT / ".bumpversion.toml").read_text()
    for name in DEPLOYMENT:
        assert f'filename = "./{name}"' in config, name


def test_simrun_bin_has_the_version_of_simrun():
    """The wheel of the Rust binaries is released with simrun, at its version."""
    version = simrun.__version__
    project = tomllib.loads((ROOT / "pyproject.toml").read_text())["project"]
    # built for linux only, see the marker
    assert f"simrun-bin=={version}; sys_platform == 'linux'" in project["dependencies"]
    bin_project = tomllib.loads((ROOT / "crates/simrun-bin/pyproject.toml").read_text())
    assert bin_project["project"]["version"] == version
    crate = tomllib.loads((ROOT / "crates/simrun-bin/Cargo.toml").read_text())
    assert crate["package"]["version"] == version
    # the Rust service names the simrun of the images of the environments
    service = (ROOT / "crates/simrun-service/src/lib.rs").read_text()
    assert f'pub const SIMRUN_VERSION: &str = "{version}";' in service
    for lock in ("Cargo.lock", "uv.lock"):
        packages = tomllib.loads((ROOT / lock).read_text())["package"]
        (locked,) = [p["version"] for p in packages if p["name"] == "simrun-bin"]
        assert locked == version, lock
