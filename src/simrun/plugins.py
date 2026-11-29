"""The plugin interface: task types, their resource hints and their discovery.

A python package provides task types as entry points of the group
`simrun.task_types` (`ENTRY_POINT_GROUP`), each a `TaskType`. The binaries of simrun
find them through `python -m simrun.manifest` (their manifests) and run their
functions through `python -m simrun.unit_serve <type>` (the unit ABI).
"""

from collections.abc import Callable, Mapping
from dataclasses import dataclass
from importlib import import_module
from importlib.metadata import entry_points
from pathlib import Path
from typing import Any

from pydantic import BaseModel

# the entry point group of the task types of the python plugins
ENTRY_POINT_GROUP = "simrun.task_types"
# the scratch directory of a pod without `SIMRUN_SCRATCH`
DEFAULT_SCRATCH = "/scratch"


class UnitsError(ValueError):
    """The units of a task cannot be counted from its settings."""


@dataclass(frozen=True)
class ResourceHint:
    """Default resources of a task type.

    Attributes:
        memory_base_gb: Base memory of a task in GiB.
        memory_per_worker_gb: Memory per worker in GiB.
        scratch_gb: Local scratch in GiB.
        gpus: Number of GPUs.
    """

    memory_base_gb: float = 2.0
    memory_per_worker_gb: float = 6.0
    scratch_gb: float = 0.0
    gpus: int = 0


@dataclass(frozen=True)
class TaskPaths:
    """The locations a task works in.

    Attributes:
        store: Root of the run store.
        run_dir: Directory of the run.
        task_dir: Directory of the task.
        out: Output directory of the task, `task_dir / "out"`.
        inputs: Input port to the directory of the output it reads.
        scratch: Local scratch directory.
    """

    store: Path
    run_dir: Path
    task_dir: Path
    out: Path
    inputs: dict[str, Path]
    scratch: Path


@dataclass(frozen=True)
class TaskType:
    """A type of task, registered as an entry point of `ENTRY_POINT_GROUP`.

    The callables are `"module:function"` strings, so a worker process resolves
    them by import, see `resolve`. Signatures: `count_units(settings) -> int`
    (or `units_setting`, the name of the setting which is the number of units),
    `setup(settings, paths) -> None` (once per process),
    `compute_unit(settings, index, paths) -> None`, `merge(settings, paths) -> None`
    and `plan(settings) -> settings`, which the client calls before a submission
    when the type is installed locally (`simrun.client.plan_tasks`).

    A unit may be computed more than once: by a worker which is evicted before it
    completes the unit, or by a restarted incarnation of a worker whose earlier one
    still runs. So `compute_unit` writes outputs which depend on the settings and the
    index only (deterministic), each written atomically (a temporary file in the same
    directory, then renamed), so a reader never sees a partial unit.

    Attributes:
        name: Name of the type, as used in a workflow.
        settings: Pydantic model of the settings.
        inputs: Names of the input ports.
        outputs: Names of the output ports.
        hint: Default resources.
        checkpoints: Whether the task resumes from checkpoints.
        command: Argv template of unsplit tasks with `{settings}`, `{out}` and
            `{input}`: a part with `{input}` is repeated once per input port of the
            task, sorted by port, with `<port>=<path>` (`<scratch>/<port>` for a
            staged port), and dropped without inputs.
            It runs through `simrun-exec` (see `simrun.worker.exec_main`).
        uses_cores: Whether the command of an unsplit task uses the cores of its pod
            (a pool of processes); else the pod is sized for one process.
        count_units: Reference to the function counting the units of work.
        units_setting: Name of the setting which is the number of units, instead of
            `count_units`: a client without python (the web app, which plans in
            WebAssembly) counts the units of the task by it as well.
        setup: Reference to the function preparing a process.
        compute_unit: Reference to the function computing one unit.
        merge: Reference to the function merging the units.
        plan: Reference to the function which completes the settings of a task
            before it is submitted, e.g. with values derived from its model.
        image: Image of the task, None for the environment image of the run.
        cost_setting: Name of the setting which changes the cost of a task, e.g. the
            subset of the data of a fit; the resources are learned per value of it
            (`simrun.resources.resource_key`).
        description: What a task of the type does in a few words, the subtitle of
            the type in the palette of the Editor.
        native: The entry of the implementation of the type compiled into the Rust
            harness (`simrun-exec`, the implementation `native` of its manifest),
            which the Rust harness prefers to the python functions; None without.
    """

    name: str
    settings: type[BaseModel]
    inputs: tuple[str, ...] = ()
    outputs: tuple[str, ...] = ("out",)
    hint: ResourceHint = ResourceHint()
    checkpoints: bool = False
    command: str | None = None
    uses_cores: bool = False
    count_units: str | None = None
    units_setting: str | None = None
    setup: str | None = None
    compute_unit: str | None = None
    merge: str | None = None
    plan: str | None = None
    image: str | None = None
    cost_setting: str | None = None
    description: str = ""
    native: str | None = None

    @property
    def splittable(self) -> bool:
        """Whether the task can be split into pieces."""
        counts = self.count_units is not None or self.units_setting is not None
        return counts and None not in (self.compute_unit, self.merge)

    def units(self, settings: BaseModel) -> int:
        """The number of units of a task.

        Args:
            settings: The settings of the task, validated by the settings model.

        Returns:
            The value of `units_setting`, else what `count_units` counts.

        Raises:
            UnitsError: The type counts no units, or its setting of the units is
                no integer.
        """
        if self.units_setting is not None:
            value = getattr(settings, self.units_setting, None)
            if not isinstance(value, int) or isinstance(value, bool):
                raise UnitsError(
                    f"the units of {self.name} are counted by the setting "
                    f"{self.units_setting!r}, which is {value!r}"
                )
            return value
        if self.count_units is None:
            raise UnitsError(f"{self.name} counts no units")
        return resolve(self.count_units)(settings)


def resolve(ref: str) -> Callable[..., Any]:
    """Import the function a `"module:function"` string names.

    Args:
        ref: Reference of the form `module:function`.

    Returns:
        The function.
    """
    module, _, name = ref.partition(":")
    return getattr(import_module(module), name)


def load_task_types() -> dict[str, TaskType]:
    """Load the task types of all entry points.

    Returns:
        The task types by name.

    Raises:
        ValueError: A name is registered twice.
    """
    types: dict[str, TaskType] = {}
    for entry in entry_points(group=ENTRY_POINT_GROUP):
        task_type = entry.load()
        if task_type.name in types:
            raise ValueError(f"duplicate task type {task_type.name!r}")
        types[task_type.name] = task_type
    return types


def _pairs(value: str) -> list[tuple[str, str]]:
    """Parse comma separated `a=b` pairs."""
    pairs = []
    for item in filter(None, (part.strip() for part in value.split(","))):
        key, sep, target = item.partition("=")
        if not sep or not key or not target:
            raise ValueError(f"not a pair a=b: {item!r}")
        pairs.append((key, target))
    return pairs


def paths_from_env(env: Mapping[str, str]) -> TaskPaths:
    """The locations of a task from the environment the harness gives its command.

    For the command of an unsplit task (`TaskType.command`), which the harness
    (`simrun-exec`) runs with the variables `SIMRUN_*` of its task: the task
    directory is `<store>/runs/<run>/tasks/<task>` (`SIMRUN_TASK_DIR`), the inputs
    are `port=path` pairs (`SIMRUN_INPUTS`, a relative path is relative to the store)
    and the scratch directory is `SIMRUN_SCRATCH` (default `/scratch`).

    Args:
        env: The environment, e.g. `os.environ`.

    Returns:
        The locations.

    Raises:
        ValueError: `SIMRUN_TASK_DIR` is not set or a pair is malformed.
    """
    if not env.get("SIMRUN_TASK_DIR"):
        raise ValueError("SIMRUN_TASK_DIR is not set")
    task_dir = Path(env["SIMRUN_TASK_DIR"])
    run_dir = task_dir.parent.parent
    store = run_dir.parent.parent
    inputs = {port: store / path for port, path in _pairs(env.get("SIMRUN_INPUTS", ""))}
    return TaskPaths(
        store=store,
        run_dir=run_dir,
        task_dir=task_dir,
        out=task_dir / "out",
        inputs=inputs,
        scratch=Path(env.get("SIMRUN_SCRATCH") or DEFAULT_SCRATCH),
    )
