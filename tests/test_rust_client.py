"""The clients of both command lines record the same runs.

A snapshot written by the Rust client into a store mounted here, or uploaded to the
service, has the name, the files, the modes, the manifest, the patch and the
provenance of the one of the python client, so runs and the links between
snapshots do not depend on the client; the uploads are sent again as the python
client sends them, and a type installed here plans the settings of its tasks
alike. Every test runs with the python and, when built, the Rust command line.
"""

import dataclasses
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest
import yaml

from simrun.demo import SQUARES
from simrun.snapshot import snapshot

PLUGIN = """
import dataclasses
import importlib

from simrun.demo import SQUARES


def plan(settings):
    try:  # a module at the root of the model, e.g. examples of a checkout of sbmlsim
        sleep_s = importlib.import_module("simrun_root_probe").SLEEP_S
    except ImportError:
        sleep_s = 0.25 * settings.n
    return settings.model_copy(update={"sleep_s": sleep_s})


PLANNED = dataclasses.replace(SQUARES, name="test.planned", plan=f"{__name__}:plan")
"""


def git(repo: Path, *args: str) -> None:
    subprocess.run(["git", "-C", str(repo), *args], check=True, capture_output=True)


@pytest.fixture
def tree(tmp_path: Path) -> Path:
    """A working tree with what a snapshot keeps and leaves out.

    Nested directories with their own modes, an executable, links (to a file, to a
    directory and dangling), an untracked file, an ignored one, a deleted and a
    changed tracked file, a name with a space and one beyond ASCII.
    """
    repo = tmp_path / "model"
    (repo / "src" / "deep" / "er").mkdir(parents=True)
    (repo / "model.txt").write_text("model\n")
    (repo / "src" / "a.py").write_text("A = 1\n")
    (repo / "src" / "deep" / "er" / "b.bin").write_bytes(bytes(range(256)) * 9)
    run = repo / "run.sh"
    run.write_text("#!/bin/sh\necho run\n")
    run.chmod(0o755)
    (repo / "gone.txt").write_text("deleted later\n")
    (repo / "with space.txt").write_text("space\n")
    (repo / "grüße.txt").write_text("unicode\n")
    (repo / ".gitignore").write_text("*.log\n")
    (repo / "link.txt").symlink_to("model.txt")
    (repo / "src-link").symlink_to("src")
    git(repo, "init", "-q", "-b", "main")
    git(repo, "-c", "user.email=a@b.c", "-c", "user.name=T", "add", "-A")
    git(repo, "-c", "user.email=a@b.c", "-c", "user.name=T", "commit", "-qm", "i")
    (repo / "model.txt").write_text("changed\n")
    (repo / "gone.txt").unlink()
    (repo / "untracked.txt").write_text("new\n")
    (repo / "dangling").symlink_to("nowhere")
    (repo / "skip.log").write_text("ignored\n")
    (repo / "src" / "deep").chmod(0o750)
    return repo


def _workflow(path: Path, task_type: str = "demo.squares") -> Path:
    task = {"id": "squares", "type": task_type, "settings": {"n": 4}}
    path.write_text(yaml.safe_dump({"name": "demo", "tasks": [task]}))
    return path


def _files(root: Path) -> dict[str, tuple[str, int, bytes | str]]:
    """The entries of a snapshot: type, mode and content or link target."""
    found: dict[str, tuple[str, int, bytes | str]] = {}
    for path in sorted(root.rglob("*")):
        rel = str(path.relative_to(root))
        st = path.lstat()
        if path.is_symlink():
            found[rel] = ("l", st.st_mode & 0o7777, os.readlink(path))
        elif path.is_dir():
            found[rel] = ("d", st.st_mode & 0o7777, "")
        else:
            found[rel] = ("f", st.st_mode & 0o7777, path.read_bytes())
    return found


def _source(run_cli, service, wf: Path, repo: Path, **kw) -> dict:
    result = run_cli(
        service, "submit", str(wf), "--source", f"model={repo}", "--json", **kw
    )
    assert result.exit_code == 0, result.output
    run_id = json.loads(result.output)["id"]
    (source,) = service.get(f"/runs/{run_id}").json()["sources"]
    return source


def test_a_snapshot_into_the_store_is_the_one_of_python(
    service_factory, run_cli, tree: Path, tmp_path: Path
) -> None:
    expected_store = tmp_path / "python-store"
    expected = snapshot(tree, expected_store, "model").model_dump(mode="json")
    with service_factory(served=True) as service:
        source = _source(run_cli, service, _workflow(tmp_path / "wf.yaml"), tree)
        store = service.settings.store
        assert {k: v for k, v in source.items() if k != "path"} == {
            k: v for k, v in expected.items() if k != "path"
        }
        assert _files(store / source["snapshot"]) == _files(
            expected_store / expected["snapshot"]
        )
        for suffix in (".files.json", ".patch"):
            name = source["snapshot"] + suffix
            assert (store / name).read_bytes() == (expected_store / name).read_bytes()
        assert (
            os.readlink(store / "snapshots/model/latest")
            == Path(source["snapshot"]).name
        )


def test_a_snapshot_links_to_the_latest_of_the_other_client(
    service_factory, run_cli, tree: Path, tmp_path: Path
) -> None:
    with service_factory(served=True) as service:
        store = service.settings.store
        first = snapshot(tree, store, "model")
        (tree / "untracked.txt").write_text("changed again\n")
        source = _source(run_cli, service, _workflow(tmp_path / "wf.yaml"), tree)
        assert source["snapshot"] != first.snapshot
        old, new = store / first.snapshot, store / source["snapshot"]
        # an unchanged file is the same file, a changed one a new one
        assert (old / "src/a.py").stat().st_ino == (new / "src/a.py").stat().st_ino
        assert (old / "untracked.txt").stat().st_ino != (
            new / "untracked.txt"
        ).stat().st_ino
        assert snapshot(tree, store, "model").snapshot == source["snapshot"]


def test_an_upload_is_the_snapshot_of_python(
    service_factory, run_cli, tree: Path, tmp_path: Path
) -> None:
    expected_store = tmp_path / "python-store"
    expected = snapshot(tree, expected_store, "model").model_dump(mode="json")
    with service_factory(served=True) as service:
        wf = _workflow(tmp_path / "wf.yaml")
        source = _source(run_cli, service, wf, tree, env={"SIMRUN_STORE": ""})
        store = service.settings.store
        assert source == expected | {"path": None}
        assert _files(store / source["snapshot"]) == _files(
            expected_store / expected["snapshot"]
        )


def test_an_upload_is_sent_again_when_the_store_lost_a_file(
    service_factory, run_cli, tree: Path, tmp_path: Path
) -> None:
    removed: list[str] = []
    store = tmp_path / "store"

    def answering(path: str) -> None:
        # the latest snapshot is gone between `missing` and the upload: a conflict,
        # sent again with the files the store then lacks
        if path.endswith("/missing") and removed == ["first"]:
            latest = (store / "snapshots/model/latest").resolve()
            subprocess.run(["chmod", "-R", "u+w", str(latest)], check=True)
            shutil.rmtree(latest)
            removed.append(str(latest))

    with service_factory(served=True, answering=answering) as service:
        wf = _workflow(tmp_path / "wf.yaml")
        upload = {"SIMRUN_STORE": ""}
        _source(run_cli, service, wf, tree, env=upload)
        removed.append("first")
        (tree / "extra.txt").write_text("x\n")
        source = _source(run_cli, service, wf, tree, env=upload)
        assert len(removed) == 2
        assert (store / source["snapshot"] / "src/a.py").read_text() == "A = 1\n"


@pytest.mark.parametrize("changes", [1, 2])
def test_an_upload_scans_again_once_after_a_file_changed(
    service_factory, run_cli, tree: Path, tmp_path: Path, changes: int
) -> None:
    changed: list[str] = []

    def answering(path: str) -> None:
        if path.endswith("/missing") and len(changed) < changes:
            (tree / "model.txt").write_text(f"saved {len(changed)}\n")
            changed.append(path)

    with service_factory(served=True, answering=answering) as service:
        wf = _workflow(tmp_path / "wf.yaml")
        result = run_cli(
            service,
            *("submit", str(wf), "--source", f"model={tree}", "--json"),
            env={"SIMRUN_STORE": ""},
        )
        assert len(changed) == changes
        if changes == 2:
            assert result.exit_code == 1
            assert "changed during the upload" in result.output
            return
        assert result.exit_code == 0, result.output
        run_id = json.loads(result.output)["id"]
        (source,) = service.get(f"/runs/{run_id}").json()["sources"]
        snapshot_dir = service.settings.store / source["snapshot"]
        assert (snapshot_dir / "model.txt").read_text() == "saved 0\n"


@pytest.fixture
def plugin(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    """The type `test.planned` with a plan, installed as a plugin of this python."""
    site = tmp_path / "plugins"
    dist = site / "simrun_test_plugin-0.dist-info"
    dist.mkdir(parents=True)
    (site / "simrun_test_plugin.py").write_text(PLUGIN)
    (dist / "METADATA").write_text(
        "Metadata-Version: 2.1\nName: simrun-test-plugin\nVersion: 0\n"
    )
    (dist / "entry_points.txt").write_text(
        "[simrun.task_types]\ntest.planned = simrun_test_plugin:PLANNED\n"
    )
    monkeypatch.syspath_prepend(str(site))
    monkeypatch.setenv("PYTHONPATH", os.pathsep.join([str(site), *sys.path]))
    planned = dataclasses.replace(SQUARES, name="test.planned")
    return {SQUARES.name: SQUARES, planned.name: planned}


@pytest.mark.parametrize("root", [False, True])
def test_a_type_installed_here_plans_its_tasks(
    service_factory, run_cli, plugin, repo: Path, tmp_path: Path, root: bool
) -> None:
    if root:
        (repo / "simrun_root_probe.py").write_text("SLEEP_S = 2.5\n")
    with service_factory(served=True, types=plugin) as service:
        wf = _workflow(tmp_path / "wf.yaml", "test.planned")
        result = run_cli(
            service, "submit", str(wf), "--source", f"model={repo}", "--json"
        )
        assert result.exit_code == 0, result.output
        run_id = json.loads(result.output)["id"]
        task_dir = service.run_dir(run_id) / "tasks/squares"
        settings = json.loads((task_dir / "settings.json").read_text())
        # what was given and what the plan set; the defaults stay with the snapshot
        assert settings == {"n": 4, "sleep_s": 2.5 if root else 1.0}


def test_settings_invalid_for_a_type_installed_here_are_refused_before_the_snapshots(
    service_factory, run_cli, plugin, repo: Path, tmp_path: Path
) -> None:
    task = {"id": "squares", "type": "test.planned", "settings": {"n": "x"}}
    wf = tmp_path / "wf.yaml"
    wf.write_text(yaml.safe_dump({"name": "demo", "tasks": [task]}))
    with service_factory(served=True, types=plugin) as service:
        result = run_cli(service, "submit", str(wf), "--source", f"model={repo}")
        assert result.exit_code == 1
        assert result.output.startswith(
            "task 'squares' of type 'test.planned': 1 validation error for"
        )
        assert not (service.settings.store / "snapshots").exists()
