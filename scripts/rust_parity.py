"""Write the goldens of the parity tests of the Rust implementation.

The Rust core (`crates/simrun-core`) behaves as the python implementation: the
same refusals with the same messages and the same plans. This script runs the
python implementation on the corpus of the parity tests and writes what it
answers into `crates/simrun-core/tests/data/`, which `cargo test` reads and
compares with the answers of the Rust implementation (`tests/parity.rs`), and
the files the Rust core embeds: the JSON Schema of a workflow and the manifests
of the built-in task types. `tests/test_rust_parity.py` fails when a file is out
of date.

The corpus is the YAML of the examples, of the smoke workflows and of the
documentation, the cases of `tests/test_workflow.py` and `tests/test_planner.py`,
mutations of them (every field with a palette of values) and a seeded sweep of
random plans. The goldens of the task types of sbmlsim, and their manifests,
need sbmlsim installed; without it they are left as they are:

```bash
uv run python scripts/rust_parity.py                  # write
uv run python scripts/rust_parity.py --check          # compare, exit 1 on a difference
PYTHONPATH=src ../sbmlsim/.venv/bin/python scripts/rust_parity.py   # with sbmlsim
```
"""

import argparse
import datetime
import io
import json
import logging
import random
import re
import sys
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import yaml
from pydantic import BaseModel, ValidationError

from simrun.demo import SQUARES
from simrun.manifest import manifest_of
from simrun.planner import Node, PlanError, plan_task
from simrun.plugins import TaskType, load_task_types
from simrun.plugins_builtin import COMMAND
from simrun.resources import ResolvedResources
from simrun.service.app import TaskTypeView, _errors, validate_workflow
from simrun.workflow import Priority, SplitMode, TaskSpec, Workflow, WorkflowError

ROOT = Path(__file__).resolve().parent.parent
CORE = ROOT / "crates" / "simrun-core"
DATA = CORE / "tests" / "data"
PARITY = DATA / "parity"
SBMLSIM_MANIFESTS = DATA / "manifests" / "sbmlsim"

BUILTIN = {COMMAND.name: COMMAND, SQUARES.name: SQUARES}

# the values every field is tried with
PALETTE: list[Any] = [
    None,
    True,
    False,
    0,
    1,
    -1,
    2.0,
    2.5,
    1e20,
    "x",
    "3",
    " 3 ",
    "3.0",
    "2.5",
    "1_000",
    "true",
    "yes",
    "",
    [],
    [1],
    ["a"],
    [1.5, 2.5],
    [1, 2, 3],
    {},
    {"a": 1},
]


def typed(value: Any) -> Any:
    """A python value in the typed encoding of the parity tests.

    Integers, floats, timestamps and mappings are tagged, so that what JSON
    loses (an integer against a float, a key which is no string) is compared.
    """
    if value is None or isinstance(value, bool | str):
        return value
    if isinstance(value, int):
        return {"int": str(value)}
    if isinstance(value, float):
        return {"float": repr(value)}
    if isinstance(value, datetime.date):
        return {"timestamp": None}
    if isinstance(value, list):
        return [typed(item) for item in value]
    if isinstance(value, dict):
        return {"map": [[typed(k), typed(v)] for k, v in value.items()]}
    raise TypeError(f"no typed encoding of {type(value).__name__}")


def _sbmlsim_types() -> dict[str, TaskType] | None:
    """The task types of sbmlsim, None when sbmlsim is not installed."""
    try:
        types = load_task_types()
    except ImportError:
        return None
    found = {n: t for n, t in types.items() if n.startswith("sbmlsim.")}
    return found or None


def sbmlsim_manifest(task_type: TaskType) -> dict[str, Any]:
    """The manifest of a task type of sbmlsim as sbmlsim will ship it.

    The manifest of the python type with the implementation `command` of the
    command line of sbmlsim (`python -m sbmlsim.run plan|unit|merge`), whose
    plan sets the units of a splittable kind (`units`).
    """
    manifest = manifest_of(task_type)
    kind = task_type.name.removeprefix("sbmlsim.")
    run = ["python", "-m", "sbmlsim.run"]
    plan = [*run, "plan", kind, "{settings}"]
    inputs = "--input={input}"
    if task_type.splittable:
        command = {
            "kind": "command",
            "plan": plan,
            "count_units": {"setting": "units"},
            "unit": [
                *run,
                "unit",
                kind,
                "{settings}",
                "{index}",
                "--out",
                "{out}/out",
                inputs,
            ],
            "merge": [
                *run,
                "merge",
                kind,
                "{settings}",
                "--out",
                "{out}/out",
                "--summary",
                "{out}/summary.json",
                inputs,
            ],
        }
        manifest["implementations"].insert(0, command)
    else:
        command = manifest["implementations"][0]
        manifest["implementations"][0] = {"kind": "command", "plan": plan} | {
            k: v for k, v in command.items() if k != "kind"
        }
    return manifest


# YAML


YAML_SNIPPETS = [
    *(
        f"a: {scalar}"
        for scalar in (
            "1",
            "-1",
            "+1",
            "0",
            "00",
            "017",
            "09",
            "0o17",
            "0x_1F",
            "0b101",
            "1_000",
            "1:30",
            "-1:30",
            "1.5",
            "1.",
            ".5",
            "+.5",
            "1e3",
            "1.0e+3",
            "1.0e3",
            "1_0.5",
            "._5",
            "1:30.5",
            ".inf",
            "-.Inf",
            ".NaN",
            "yes",
            "No",
            "ON",
            "off",
            "y",
            "n",
            "true",
            "False",
            "~",
            "null",
            "Null",
            "",
            "2026-01-02",
            "2026-1-2 10:20:30",
            "2026-01-02T10:20:30.5Z",
            "'5'",
            '"5"',
            "!!str 5",
            "!!int '5'",
            "!!float '5'",
            "! 5",
            "x y z",
            "'it''s'",
            '"a\\tb\\n"',
            "|\n  line\n  two\n",
            ">\n  folded\n  text\n",
            "|-\n  keep\n",
            "[1, 'a', {b: c}]",
            "{x: 1, y: [2, 3]}",
            "é",
            "<<",
            "=",
            "!foo x",
        )
    ),
    "a: 1\na: 2\n",
    "1: a\n1.0: b\ntrue: c\n",
    "? [1]\n: x\n",
    "base: &b {x: 1, y: 2}\nc:\n  y: 3\n  <<: *b\n",
    "a: &a {x: 1}\nb: &b {x: 2, z: 3}\nc:\n  <<: [*a, *b]\n  w: 4\n",
    "a: &x [1, 2]\nb: *x\n",
    "- a\n- b\n",
    "",
    "# only a comment\n",
    "a: 1\n---\nb: 2\n",
    "a: [1\n",
    "a:\n\tb: 1\n",
    "a: b: c\n",
    "name: w\ntasks:\n- id: a\n  type: demo.squares\n  settings: {n: 3}\n",
]


def _yaml_blocks() -> Iterator[tuple[str, str]]:
    """The YAML of the examples, of the smoke workflows and of the documentation."""
    for path in sorted(
        [*ROOT.glob("examples/*.yaml"), *ROOT.glob("tests/smoke/*.yaml")]
    ):
        yield str(path.relative_to(ROOT)), path.read_text()
    for path in sorted((ROOT / "docs").glob("*.md")):
        blocks = re.findall(r"```ya?ml\n(.*?)```", path.read_text(), flags=re.S)
        for i, block in enumerate(blocks):
            yield f"{path.relative_to(ROOT)}#{i}", block


def yaml_cases() -> list[dict[str, Any]]:
    """Texts and what `yaml.safe_load` reads of them."""
    sources = [
        *_yaml_blocks(),
        *((f"snippet {i}", s) for i, s in enumerate(YAML_SNIPPETS)),
    ]
    cases = []
    for name, text in sources:
        try:
            data = yaml.safe_load(text)
        except yaml.YAMLError:
            cases.append({"name": name, "text": text, "error": True})
            continue
        try:
            cases.append(
                {"name": name, "text": text, "error": False, "data": typed(data)}
            )
        except TypeError:
            continue
    return cases


# workflows


def _validate(data: Any, types: dict[str, TaskType]) -> dict[str, Any]:
    """The answer of `/validate` of the service to a body."""
    try:
        workflow = Workflow.model_validate(data)
    except ValidationError as error:
        return {"ok": False, "errors": _errors(error)}
    except TypeError:
        # a key which is no string, which a JSON body cannot have
        return {"crash": True}
    errors = validate_workflow(workflow, types)
    return {"ok": not errors, "errors": errors}


def _load(data: Any) -> dict[str, Any]:
    """What `load_workflow` makes of a document: the order of its tasks or its refusal."""
    if not isinstance(data, dict):
        return {"refusal": "not a mapping"}
    try:
        workflow = Workflow(**data)
    except WorkflowError as error:
        return {"refusal": "structure", "message": str(error)}
    except ValidationError as error:
        return {"refusal": "fields", "errors": _errors(error)}
    except TypeError:
        return {"refusal": "keywords"}
    return {"order": [t.id for t in workflow.order()]}


def _workflow_case(
    name: str, data: Any, types: dict[str, TaskType], registry: str
) -> dict[str, Any]:
    return {
        "name": name,
        "types": registry,
        "data": typed(data),
        "validate": _validate(data, types),
        "load": _load(data),
    }


SMALL = {
    "name": "w",
    "split": "single-server",
    "tasks": [
        {
            "id": "squares",
            "type": "demo.squares",
            "settings": {"n": 10, "sleep_s": 0.5},
        },
        {
            "id": "cmd",
            "type": "command",
            "settings": {
                "image": "i",
                "args": ["sum", "{input}"],
                "cores": 2,
                "memory_gb": 4,
            },
            "inputs": {"squares": "squares.squares"},
            "resources": {"memory_per_worker_gb": 1.5},
        },
    ],
}


def _mutations(base: dict[str, Any]) -> Iterator[tuple[str, dict[str, Any]]]:
    """A workflow with one field changed or removed, for every field and value."""

    def changed(path: str, change: Callable[[dict[str, Any]], None]) -> dict[str, Any]:
        data = json.loads(json.dumps(base))
        change(data)
        return data

    for key in ("name", "tasks", "split", "reserve"):
        yield f"del {key}", changed(key, lambda d, k=key: d.pop(k, None))
        for i, value in enumerate([*PALETTE, "fastest", "single-server", "slow"]):
            yield (
                f"{key}={i}",
                changed(key, lambda d, k=key, v=value: d.__setitem__(k, v)),
            )
    yield "extra key", changed("x", lambda d: d.__setitem__("zz", 1))
    task_values: dict[str, list[Any]] = {
        "id": ["Fit", "a b", "fit-1", "-a", "a_b", "a"],
        "type": ["nope"],
        "settings": [{"n": "x"}, {"zz": 1}, {1: 2}],
        "inputs": [
            {"x": "bx"},
            {"x": "squares."},
            {"x": "nope.out"},
            {"x": "squares.out"},
            {"x": "cmd.out"},
            {"x": 1},
        ],
        "split": ["fastest", "single-server", "slow"],
        "resources": [{"gpus": "x"}, {"workers": 1.5}, {"memory_per_worker_gb": "2"}],
        "stage": [["x"], ["squares"], "squares"],
    }
    for t in range(2):
        for key, extra in task_values.items():
            yield (
                f"del tasks.{t}.{key}",
                changed(key, lambda d, t=t, k=key: d["tasks"][t].pop(k, None)),
            )
            for i, value in enumerate([*PALETTE, *extra]):
                yield (
                    f"tasks.{t}.{key}={i}",
                    changed(
                        key,
                        lambda d, t=t, k=key, v=value: d["tasks"][t].__setitem__(k, v),
                    ),
                )
    yield "duplicate", changed("t", lambda d: d["tasks"].append(dict(d["tasks"][0])))
    yield (
        "cycle",
        changed(
            "t",
            lambda d: d["tasks"][0].__setitem__("inputs", {"x": "cmd.out"}),
        ),
    )


TEST_WORKFLOWS: list[Any] = [
    {
        "name": "w",
        "tasks": [
            {"id": "report", "type": "r", "inputs": {"in": "fit.result"}},
            {"id": "fit", "type": "f", "inputs": {"in": "model.package"}},
            {"id": "model", "type": "m"},
        ],
    },
    {
        "name": "w",
        "tasks": [
            {"id": "a", "type": "x", "inputs": {"i": "b.x"}},
            {"id": "b", "type": "x", "inputs": {"i": "a.y"}},
        ],
    },
    {"name": "w", "tasks": [{"id": "a", "type": "x", "inputs": {"i": "missing.out"}}]},
    {
        "name": "w",
        "split": "single-server",
        "reserve": "node1",
        "tasks": [
            {"id": "a", "type": "x", "settings": {"n": 1}, "stage": ["in"]},
            {"id": "b", "type": "y", "inputs": {"i": "a.out"}, "split": "fastest"},
        ],
    },
    {"name": "w", "tasks": [{"id": "Fit", "type": "x"}]},
    {"name": "x", "tasks": []},
    {"tasks": 5},
    {"name": 5, "tasks": [5]},
    [],
    "w",
    None,
    {1: 2, "name": "w", "tasks": []},
]


def workflow_cases(
    builtin: dict[str, TaskType], sbmlsim: dict[str, TaskType] | None
) -> dict[str, list[dict[str, Any]]]:
    """The workflow goldens, by the registry they need."""
    cases: dict[str, list[dict[str, Any]]] = {"builtin": []}
    for i, data in enumerate(TEST_WORKFLOWS):
        cases["builtin"].append(_workflow_case(f"test {i}", data, builtin, "builtin"))
    for name, data in _mutations(SMALL):
        cases["builtin"].append(_workflow_case(name, data, builtin, "builtin"))
    all_types = builtin | (sbmlsim or {})
    documents = [*_yaml_blocks()]
    if sbmlsim is not None:
        cases["sbmlsim"] = []
    for name, text in documents:
        try:
            data = yaml.safe_load(text)
        except yaml.YAMLError:
            continue
        if not isinstance(data, dict) or "tasks" not in data:
            continue
        needs = any(
            isinstance(t, dict) and str(t.get("type", "")).startswith("sbmlsim.")
            for t in data.get("tasks") or []
        )
        if needs and sbmlsim is None:
            continue
        registry = "sbmlsim" if needs else "builtin"
        cases[registry].append(
            _workflow_case(name, data, all_types if needs else builtin, registry)
        )
    return cases


# settings


def _representative(schema: dict[str, Any], defs: dict[str, Any]) -> Any:
    """A valid value of a schema, for a required field."""
    if "$ref" in schema:
        return _representative(defs[schema["$ref"].split("/")[-1]], defs)
    if "enum" in schema:
        return schema["enum"][0]
    if "anyOf" in schema:
        return _representative(schema["anyOf"][0], defs)
    return {
        "string": "m:P",
        "integer": 1,
        "number": 1.5,
        "boolean": True,
        "array": [],
        "object": {},
    }.get(schema.get("type", "string"), "x")


def _has_validators(model: type[BaseModel]) -> bool:
    """Whether a validator of the model or of a nested model checks more than its schema."""
    return (
        re.search(
            r"'function-(before|after|wrap|plain)'",
            repr(model.__pydantic_core_schema__),
        )
        is not None
    )


def settings_cases(task_type: TaskType) -> dict[str, Any]:
    """Settings of a type and the errors `validate_workflow` reports for them.

    A case changes one setting of the minimal valid settings to every value of
    the palette, removes a required one or adds an unknown one, also within a
    nested model. Its `dump` is what the settings model dumps when the settings
    are valid, as the changes to the dump of the minimal settings, unless a
    validator of the model checks more than its schema; an error of such a
    validator (`Value error, ...`) is no error of the schema and is left out.
    """
    schema = task_type.settings.model_json_schema()
    defs = schema.get("$defs", {})
    required = schema.get("required", [])
    base = {
        name: _representative(schema["properties"][name], defs) for name in required
    }
    dumps = not _has_validators(task_type.settings)
    try:
        base_dump = task_type.settings.model_validate(base).model_dump(mode="json")
    except ValidationError:
        # a validator refuses the minimal settings, e.g. the version of a release
        dumps, base_dump = False, {}
    variants: list[tuple[str, dict[str, Any]]] = [("base", base)]
    for name, prop in schema["properties"].items():
        if name in required:
            variants.append(
                (f"del {name}", {k: v for k, v in base.items() if k != name})
            )
        for i, value in enumerate(PALETTE):
            variants.append((f"{name}={i}", base | {name: value}))
        nested = prop.get("$ref") or next(
            (m["$ref"] for m in prop.get("anyOf", []) if "$ref" in m), None
        )
        if nested is not None:
            for sub in defs[nested.split("/")[-1]]["properties"]:
                for i, value in enumerate(PALETTE[:12]):
                    variants.append((f"{name}.{sub}={i}", base | {name: {sub: value}}))
            variants.append((f"{name}.zz", base | {name: {"zz": 1}}))
    variants.append(("zz", base | {"zz": 1}))
    cases = []
    types = {task_type.name: task_type}
    for name, settings in variants:
        workflow = Workflow(
            name="w", tasks=[TaskSpec(id="t", type=task_type.name, settings=settings)]
        )
        errors = validate_workflow(workflow, types)
        custom = [
            e for e in errors if ": Value error, " in e or e.endswith(": Value error")
        ]
        case: dict[str, Any] = {
            "name": name,
            "settings": typed(settings),
            "errors": [e for e in errors if e not in custom],
        }
        if custom:
            case["custom"] = True
        elif dumps and not errors:
            dump = task_type.settings.model_validate(settings).model_dump(mode="json")
            case["changes"] = typed(
                {k: v for k, v in dump.items() if base_dump.get(k) != v}
            )
        cases.append(case)
    return {
        "type": task_type.name,
        "base_dump": typed(base_dump) if dumps else None,
        "cases": cases,
    }


# planner


class _S(BaseModel):
    pass


def _type_of(spec: dict[str, Any]) -> TaskType:
    if spec["name"] == COMMAND.name:
        return COMMAND
    return TaskType(
        name=spec["name"],
        settings=_S,
        command=None if spec["splittable"] else "run {settings}",
        uses_cores=spec["uses_cores"],
        count_units="m:count" if spec["splittable"] else None,
        compute_unit="m:unit" if spec["splittable"] else None,
        merge="m:merge" if spec["splittable"] else None,
    )


def _plan_case(name: str, case: dict[str, Any]) -> dict[str, Any]:
    task = TaskSpec(
        id="t", type=case["type"]["name"], settings=case.get("settings", {})
    )
    resources = ResolvedResources(**case["resources"])
    nodes = [Node(**n) for n in case["nodes"]]
    stream = io.StringIO()
    handler = logging.StreamHandler(stream)
    handler.setFormatter(logging.Formatter("%(message)s"))
    logger = logging.getLogger("simrun.planner")
    logger.addHandler(handler)
    try:
        plan = plan_task(
            task,
            _type_of(case["type"]),
            resources,
            nodes,
            SplitMode(case["mode"]),
            Priority(case["priority"]),
            case["units"],
            case["pod_start_s"],
        )
        result: dict[str, Any] = {"plan": typed(_plan_dict(plan))}
    except PlanError as error:
        result = {"error": str(error)}
    except ZeroDivisionError:
        result = {"crash": True}
    finally:
        logger.removeHandler(handler)
    warnings = [line for line in stream.getvalue().splitlines() if line]
    return {"name": name, **case, "warnings": warnings, **result}


def _plan_dict(plan: Any) -> dict[str, Any]:
    import dataclasses

    return dataclasses.asdict(plan)


def _resources(
    per_worker: float, gpus: int = 0, seconds: float | None = None, base: float = 2.0
) -> dict[str, Any]:
    return {
        "memory_base_gb": base,
        "memory_per_worker_gb": per_worker,
        "scratch_gb": 0.0,
        "gpus": gpus,
        "seconds_per_unit": seconds,
        "samples": 0,
        "source": "default",
    }


def _node(
    name: str, cores: int, memory: float, gpus: int = 0, reserved: str | None = None
) -> dict[str, Any]:
    return {
        "name": name,
        "cores": cores,
        "memory_gb": memory,
        "gpus": gpus,
        "reserved_by": reserved,
    }


NODES = [_node("srv-01", 104, 1000.0)] + [
    _node(f"srv-{i:02d}", 40, 188.0) for i in range(2, 13)
]
SPLIT = {"name": "t", "splittable": True, "uses_cores": False}
SINGLE = {"name": "t", "splittable": False, "uses_cores": False}
CORES = {"name": "t", "splittable": False, "uses_cores": True}
CMD = {"name": "command", "splittable": False, "uses_cores": False}


def _planner_test_cases() -> Iterator[tuple[str, dict[str, Any]]]:
    """The cases of `tests/test_planner.py`, with floats where the service has floats."""

    def case(
        type_: dict[str, Any],
        resources: dict[str, Any],
        nodes: list[dict[str, Any]] = NODES,
        mode: str = "fastest",
        priority: str = "owner",
        units: int | None = 400,
        pod_start_s: float = 10.0,
        settings: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        return {
            "type": type_,
            "settings": settings or {},
            "resources": resources,
            "nodes": nodes,
            "mode": mode,
            "priority": priority,
            "units": units,
            "pod_start_s": pod_start_s,
        }

    yield "fastest", case(SPLIT, _resources(5.1))
    yield "single server", case(SPLIT, _resources(5.1), mode="single-server")
    yield "agent", case(SPLIT, _resources(5.1), priority="agent")
    reserved = [_node("srv-01", 104, 1000.0)] + [
        _node(f"srv-{i:02d}", 40, 188.0, reserved="x") for i in range(2, 13)
    ]
    yield "reserved", case(SPLIT, _resources(5.1), nodes=reserved, units=None)
    for per_worker in (2000.0, 200.0, 130.0, 800.0):
        yield f"shape {per_worker}", case(SPLIT, _resources(per_worker), units=None)
    gpu_nodes = [_node("a", 40, 188.0), _node("g", 16, 128.0, gpus=2)]
    yield "gpus", case(SPLIT, _resources(5.1, gpus=1), nodes=gpu_nodes, units=None)
    yield "no gpu", case(SPLIT, _resources(5.1, gpus=3), nodes=gpu_nodes, units=None)
    yield (
        "slots",
        case(
            SPLIT, _resources(5.1), nodes=[_node("a", 40, 188.0), _node("b", 40, 188.0)]
        ),
    )
    command = {"image": "i", "args": ["x"], "cores": 4, "memory_gb": 10.5, "gpus": 1}
    yield (
        "command",
        case(
            CMD,
            _resources(5.1),
            nodes=[_node("g", 16, 12.0, gpus=1)],
            units=None,
            settings=command,
            priority="standard",
        ),
    )
    for kw in ({"cores": 500}, {"memory_gb": 2000}, {"gpus": 1}, {}):
        settings = {"image": "i", "args": ["x"], "cores": 4, "memory_gb": 10} | kw
        yield (
            f"command {kw}",
            case(
                CMD, _resources(5.1), units=None, settings=settings, priority="standard"
            ),
        )
    yield "unsplit", case(SINGLE, _resources(5.1), units=None)
    yield "uses cores", case(CORES, _resources(5.1), units=None)
    for seconds in (0.1, 0.5, 1.0, 2.0, 3.0, 10.0):
        yield f"learned {seconds}", case(SPLIT, _resources(5.1, seconds=seconds))
    for start in (2.0, 20.0):
        yield (
            f"pod start {start}",
            case(SPLIT, _resources(5.1, seconds=1.0), pod_start_s=start),
        )
    for units in (40, 36, 1, 3, 0):
        yield f"units {units}", case(SPLIT, _resources(5.1), units=units)
    yield (
        "single learned",
        case(SPLIT, _resources(5.1, seconds=10.0), mode="single-server"),
    )
    yield "single 3", case(SPLIT, _resources(5.1), mode="single-server", units=3)
    agents = [_node(f"agent-{i}", 19, 5.0) for i in range(3)]
    yield "rounding", case(SPLIT, _resources(0.2, base=0.5), nodes=agents, units=None)


def _random_cases(n: int) -> Iterator[tuple[str, dict[str, Any]]]:
    """A seeded sweep of plans over random nodes, resources and units."""
    rng = random.Random(2026)
    shapes = [
        (104, 1000.0, 0),
        (40, 188.0, 0),
        (19, 5.0, 0),
        (16, 128.0, 2),
        (8, 31.5, 0),
        (64, 500.0, 0),
        (2, 4.0, 0),
        (12, 62.7, 1),
    ]
    for i in range(n):
        nodes = []
        for j in range(rng.randint(1, 6)):
            cores, memory, gpus = rng.choice(shapes)
            reserved = "r" if rng.random() < 0.15 else None
            nodes.append(_node(f"n{j}", cores, memory, gpus, reserved))
        per_worker = rng.choice(
            [
                0.1,
                0.2,
                0.3,
                0.5,
                1.0,
                5.1,
                6.0,
                30.0,
                130.0,
                round(rng.uniform(0.05, 300), 2),
            ]
        )
        resources = _resources(
            per_worker,
            gpus=rng.choice([0, 0, 0, 1]),
            seconds=rng.choice([None, None, 0.01, 0.1, 1.0, 2.5, 10.0, 100.0]),
            base=rng.choice([0.5, 1.0, 2.0, 0.1]),
        )
        kind = rng.choice([SPLIT, SPLIT, SINGLE, CORES, CMD])
        settings = {}
        if kind is CMD:
            settings = {
                "image": "i",
                "args": ["x"],
                "cores": rng.choice([1, 2, 8, 40, 200]),
                "memory_gb": rng.choice([0.5, 1, 4.2, 10, 187.9, 1000]),
                "gpus": rng.choice([0, 0, 1]),
                "scratch_gb": rng.choice([0, 5.5]),
            }
        yield (
            f"random {i}",
            {
                "type": kind,
                "settings": settings,
                "resources": resources,
                "nodes": nodes,
                "mode": rng.choice(["fastest", "fastest", "single-server"]),
                "priority": rng.choice(["owner", "standard", "agent"]),
                "units": rng.choice([None, rng.randint(1, 2000), rng.randint(1, 40)])
                if kind is SPLIT
                else None,
                "pod_start_s": rng.choice([10.0, 2.0, 20.0, 0.5]),
            },
        )


def planner_cases() -> list[dict[str, Any]]:
    """The planner goldens."""
    return [
        _plan_case(name, case)
        for name, case in [*_planner_test_cases(), *_random_cases(300)]
    ]


# writing


def outputs(sbmlsim: dict[str, TaskType] | None) -> dict[Path, str]:
    """Every file of the goldens and the embedded data, by its path."""
    files: dict[Path, str] = {}

    def put(path: Path, data: Any, indent: int | None = None) -> None:
        if indent is None and isinstance(data, list):
            # a case per line: compact and a readable diff
            lines = (json.dumps(item, ensure_ascii=False) for item in data)
            files[path] = "[\n" + ",\n".join(lines) + "\n]\n"
            return
        if (
            indent is None
            and isinstance(data, dict)
            and isinstance(data.get("cases"), list)
        ):
            head = json.dumps(
                {k: v for k, v in data.items() if k != "cases"}, ensure_ascii=False
            )
            lines = (json.dumps(item, ensure_ascii=False) for item in data["cases"])
            files[path] = head[:-1] + ', "cases": [\n' + ",\n".join(lines) + "\n]}\n"
            return
        files[path] = json.dumps(data, indent=indent, ensure_ascii=False) + "\n"

    put(
        CORE / "schemas" / "workflow.schema.json",
        Workflow.model_json_schema(),
        indent=2,
    )
    for task_type in BUILTIN.values():
        put(
            CORE / "manifests" / f"{task_type.name}.json",
            manifest_of(task_type),
            indent=2,
        )
    put(PARITY / "yaml.json", yaml_cases())
    for registry, cases in workflow_cases(BUILTIN, sbmlsim).items():
        put(PARITY / f"workflows-{registry}.json", cases)
    types = BUILTIN | (sbmlsim or {})
    for task_type in types.values():
        put(PARITY / "settings" / f"{task_type.name}.json", settings_cases(task_type))
    put(PARITY / "planner.json", planner_cases())
    views = {
        name: TaskTypeView.of(t).model_dump(mode="json") for name, t in BUILTIN.items()
    }
    put(PARITY / "views-builtin.json", views)
    if sbmlsim is not None:
        for name, task_type in sbmlsim.items():
            put(
                SBMLSIM_MANIFESTS / f"{name}.json",
                sbmlsim_manifest(task_type),
                indent=2,
            )
        views = {
            name: TaskTypeView.of(t).model_dump(mode="json")
            for name, t in sbmlsim.items()
        }
        put(PARITY / "views-sbmlsim.json", views)
    return files


def stale(files: dict[Path, str]) -> list[Path]:
    """The files whose content differs from what is written."""
    return [p for p, text in files.items() if not p.exists() or p.read_text() != text]


def main() -> None:
    """Write the goldens, or compare them with `--check`."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--check", action="store_true", help="compare, do not write")
    args = parser.parse_args()
    sbmlsim = _sbmlsim_types()
    files = outputs(sbmlsim)
    if args.check:
        differ = stale(files)
        for path in differ:
            print(f"out of date: {path.relative_to(ROOT)}")
        sys.exit(1 if differ else 0)
    for path, text in files.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
    print(f"wrote {len(files)} files{'' if sbmlsim else ', without sbmlsim'}")


if __name__ == "__main__":
    main()
