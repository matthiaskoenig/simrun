"""A python task type as a process of the unit ABI `simrun.unit/1`.

`python -m simrun.unit_serve <type>` answers the messages of the protocol on its
standard input with the functions of the task type (`plan`, `setup`,
`compute_unit`, `merge`, and `TaskType.units` for `count_units`), one JSON message
per line on its standard output, its log on standard error: the implementation
`python` of a python plugin, which the harness runs as its carrier `serve`, so the
import of the plugin is paid once per process instead of once per unit. The
protocol is described in `docs/unit-abi.md`.

What the functions of a plugin print, and what the programs they start write to
their standard output, goes to the standard error, the log: the standard output
of the process carries the protocol alone.
"""

import argparse
import json
import logging
import os
import sys
import traceback
from pathlib import Path
from typing import IO, Any

from pydantic import BaseModel, ValidationError

from simrun.plugins import TaskPaths, TaskType, load_task_types, resolve

logger = logging.getLogger(__name__)

ABI = "simrun.unit/1"
OPS = ("plan", "count_units", "setup", "unit", "merge")


def _ops(task_type: TaskType) -> list[str]:
    counts = task_type.count_units or task_type.units_setting
    refs = {
        "plan": task_type.plan,
        "count_units": counts,
        "setup": task_type.setup,
        "unit": task_type.compute_unit,
        "merge": task_type.merge,
    }
    return [op for op in OPS if refs[op] is not None]


def _paths(paths: dict[str, Any]) -> TaskPaths:
    """The locations of a task from the paths of a message."""
    task_dir = Path(paths["task"])
    run_dir = task_dir.parent.parent
    return TaskPaths(
        store=run_dir.parent.parent,
        run_dir=run_dir,
        task_dir=task_dir,
        out=Path(paths["out"]),
        inputs={port: Path(p) for port, p in paths.get("inputs", {}).items()},
        scratch=Path(paths["scratch"]),
    )


def _error(kind: str, message: str) -> dict[str, Any]:
    return {"error": {"kind": kind, "message": message}}


def answer(task_type: TaskType, request: dict[str, Any]) -> dict[str, Any]:
    """The response to a request.

    Args:
        task_type: The task type.
        request: The message of the host.

    Returns:
        `{"ok": ...}` or `{"error": {"kind", "message"}}`.
    """
    op = request.get("op")
    if op == "describe":
        return {"ok": {"abi": ABI, "name": task_type.name, "ops": _ops(task_type)}}
    if op not in _ops(task_type):
        return _error("unsupported", f"the operation {op} is not provided")
    try:
        settings: BaseModel = task_type.settings.model_validate(request["settings"])
    except (KeyError, ValidationError) as error:
        return _error("settings", str(error))
    try:
        if op == "plan":
            assert task_type.plan is not None
            planned = resolve(task_type.plan)(settings)
            # what was given and what the plan set, as the client sends them: the
            # defaults stay with the plugin of the snapshot
            return {"ok": planned.model_dump(mode="json", exclude_unset=True)}
        if op == "count_units":
            return {"ok": int(task_type.units(settings))}
        paths = _paths(request["paths"])
        if op == "setup":
            assert task_type.setup is not None
            resolve(task_type.setup)(settings, paths)
        elif op == "unit":
            assert task_type.compute_unit is not None
            resolve(task_type.compute_unit)(settings, int(request["index"]), paths)
        else:
            assert task_type.merge is not None
            resolve(task_type.merge)(settings, paths)
    except Exception as error:
        logger.error("%s failed:\n%s", op, traceback.format_exc())
        return _error("failed", f"{type(error).__name__}: {error}")
    return {"ok": None}


def serve(task_type: TaskType, stdin: IO[str], stdout: IO[str]) -> None:
    """Answer the messages of `stdin` on `stdout` until the end of `stdin`.

    Args:
        task_type: The task type.
        stdin: The messages of the host, one per line.
        stdout: The responses, one per line.
    """
    for line in stdin:
        if not line.strip():
            continue
        try:
            request = json.loads(line)
        except json.JSONDecodeError as error:
            response = _error("failed", f"malformed request: {error}")
        else:
            response = (
                answer(task_type, request)
                if isinstance(request, dict)
                else _error("failed", "a request is a JSON object")
            )
        stdout.write(json.dumps(response) + "\n")
        stdout.flush()


def protocol_stdout() -> IO[str]:
    """The standard output of the protocol, with the descriptor 1 the standard error.

    The descriptor of the standard output is duplicated for the protocol, then
    replaced by the standard error, and `sys.stdout` is the standard error: a print
    of a plugin, a library writing to the descriptor 1 and a child process write
    into the log, never between the messages.

    Returns:
        The stream of the protocol.
    """
    sys.stdout.flush()
    protocol = os.fdopen(os.dup(1), "w", encoding="utf-8")
    os.dup2(2, 1)
    sys.stdout = sys.stderr
    return protocol


def main(argv: list[str] | None = None) -> None:
    """Serve the task type of the command line.

    Args:
        argv: The arguments, those of the command line without.
    """
    parser = argparse.ArgumentParser(
        prog="python -m simrun.unit_serve",
        description="A python task type as a process of the unit ABI simrun.unit/1",
    )
    parser.add_argument("type", help="the name of the task type")
    args = parser.parse_args(argv)
    logging.basicConfig(
        level=logging.INFO, format="%(asctime)s %(levelname)s %(name)s: %(message)s"
    )
    types = load_task_types()
    if args.type not in types:
        parser.error(f"unknown task type {args.type!r}")
    serve(types[args.type], sys.stdin, protocol_stdout())


if __name__ == "__main__":
    main()
