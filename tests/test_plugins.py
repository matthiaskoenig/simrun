import dataclasses
import json
from pathlib import Path

import pytest

from simrun.demo import SQUARES, SquaresSettings, merge
from simrun.plugins import (
    TaskPaths,
    UnitsError,
    load_task_types,
    paths_from_env,
    resolve,
)
from simrun.plugins_builtin import COMMAND


def test_entry_points_load() -> None:
    types = load_task_types()
    assert "command" in types
    assert "demo.squares" in types


def test_squares_splittable() -> None:
    assert SQUARES.splittable
    assert not COMMAND.splittable


def test_resolve() -> None:
    assert resolve("simrun.demo:merge") is merge


def test_the_units_of_a_type() -> None:
    assert SQUARES.units(SquaresSettings(n=5)) == 5
    counted = dataclasses.replace(
        SQUARES, units_setting=None, count_units="builtins:len"
    )
    assert counted.splittable
    assert counted.units([1, 2]) == 2  # ty: ignore[invalid-argument-type]
    for value in (None, True):
        settings = SquaresSettings.model_construct(n=value)
        with pytest.raises(UnitsError, match="setting 'n'"):
            SQUARES.units(settings)
    with pytest.raises(UnitsError, match="counts no units"):
        COMMAND.units(SquaresSettings(n=1))
    assert not dataclasses.replace(SQUARES, units_setting=None).splittable


def test_squares_end_to_end_in_process(tmp_path: Path) -> None:
    task_dir = tmp_path / "task"
    paths = TaskPaths(
        store=tmp_path,
        run_dir=tmp_path,
        task_dir=task_dir,
        out=task_dir / "out",
        inputs={},
        scratch=tmp_path / "scratch",
    )
    settings = SquaresSettings(n=5)
    assert SQUARES.setup is not None
    assert SQUARES.compute_unit is not None
    assert SQUARES.merge is not None
    n = SQUARES.units(settings)
    resolve(SQUARES.setup)(settings, paths)
    for i in range(n):
        resolve(SQUARES.compute_unit)(settings, i, paths)
    resolve(SQUARES.merge)(settings, paths)
    summary = json.loads((paths.out / "summary.json").read_text())
    assert summary == {"sum": 30, "n": 5}
    assert json.loads((paths.out / "squares" / "3.json").read_text()) == {
        "i": 3,
        "square": 9,
    }


def test_fail_at(tmp_path: Path) -> None:
    paths = TaskPaths(tmp_path, tmp_path, tmp_path, tmp_path / "out", {}, tmp_path)
    with pytest.raises(RuntimeError):
        resolve("simrun.demo:compute_unit")(SquaresSettings(n=3, fail_at=1), 1, paths)


def test_duplicate_name_raises(monkeypatch: pytest.MonkeyPatch) -> None:
    from importlib.metadata import EntryPoint

    eps = [
        EntryPoint("a", "simrun.plugins_builtin:COMMAND", "simrun.task_types"),
        EntryPoint("b", "simrun.plugins_builtin:COMMAND", "simrun.task_types"),
    ]
    monkeypatch.setattr("simrun.plugins.entry_points", lambda group: eps)
    with pytest.raises(ValueError):
        load_task_types()


def test_the_paths_of_a_command_from_its_environment(tmp_path: Path) -> None:
    task_dir = tmp_path / "runs" / "r1" / "tasks" / "report"
    paths = paths_from_env(
        {
            "SIMRUN_TASK_DIR": str(task_dir),
            "SIMRUN_INPUTS": "cubes=runs/r1/tasks/cubes/out/sums, b=/abs",
            "SIMRUN_SCRATCH": "/tmp/s",
        }
    )
    assert paths.store == tmp_path
    assert paths.out == task_dir / "out"
    assert paths.inputs == {
        "cubes": tmp_path / "runs/r1/tasks/cubes/out/sums",
        "b": Path("/abs"),
    }
    assert paths.scratch == Path("/tmp/s")
    assert paths_from_env({"SIMRUN_TASK_DIR": str(task_dir)}).scratch == Path(
        "/scratch"
    )
    with pytest.raises(ValueError, match="SIMRUN_TASK_DIR"):
        paths_from_env({})
    with pytest.raises(ValueError, match="not a pair"):
        paths_from_env({"SIMRUN_TASK_DIR": "/t", "SIMRUN_INPUTS": "x"})
