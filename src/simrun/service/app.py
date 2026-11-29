"""The API of the service: people and agents submit, follow and compare runs.

Every route of the API needs a bearer token of the tokens file
(`simrun.service.auth`); only the files of the web app at `/ui/` (setting `web`)
answer without one. The identity of the token decides the priority of its runs. A
submission is validated, its resources resolved and its tasks planned on the nodes
of the backend, and the record (`submitting`) and the settings of every task
written; `POST /runs` returns then, and the environment, the image and the workflow
follow in the background (`simrun.service.submission`). The controller
(`simrun.service.controller`) runs the submissions and follows the workflows in a
background task.

Run it with `uvicorn --factory simrun.service.app:serve --timeout-graceful-shutdown 5`,
which reads the `ServiceSettings` from the YAML file named by `SIMRUN_CONFIG`; the
timeout ends the open event streams when the service stops.
"""

import asyncio
import dataclasses
import json
import logging
import os
import shutil
import tarfile
import tempfile
import time
from collections.abc import AsyncGenerator, Callable, Iterable, Iterator
from contextlib import asynccontextmanager, suppress
from datetime import UTC, datetime, timedelta
from pathlib import Path, PurePosixPath
from typing import Annotated, Any, Literal

import yaml
from fastapi import Body, Depends, FastAPI, HTTPException, Query, Request
from fastapi.responses import (
    FileResponse,
    PlainTextResponse,
    Response,
    StreamingResponse,
)
from fastapi.security import HTTPAuthorizationCredentials, HTTPBearer
from fastapi.staticfiles import StaticFiles
from pydantic import (
    AliasChoices,
    BaseModel,
    Field,
    TypeAdapter,
    ValidationError,
)
from starlette.datastructures import UploadFile
from starlette.formparsers import MultiPartException, MultiPartParser
from starlette.types import Scope

from simrun.argo import workflow_name
from simrun.config import ClusterConfig
from simrun.ledger import Ledger, LedgerCounts
from simrun.manifest import manifest_of
from simrun.planner import Node, PlanError, TaskPlan, plan_task
from simrun.plugins import TaskType, UnitsError, load_task_types, resolve
from simrun.plugins_builtin import COMMAND
from simrun.resources import (
    Observation,
    ResolvedResources,
    ResourceStore,
    resource_key,
)
from simrun.service.auth import Identity, authenticate, load_tokens, priority_of
from simrun.service.backend import Backend, BackendKind, Placement
from simrun.service.compare import CompareTable, compare_runs
from simrun.service.controller import (
    FINAL_TASK_STATES,
    TERMINAL_RUN_STATES,
    Controller,
    attempt_of,
    is_oom,
)
from simrun.service.edits import (
    EDIT_WAIT_S,
    EditRequest,
    EditResult,
    EditSession,
    EditState,
    EditStore,
    OpenEdit,
    RunBody,
    SaveBody,
)
from simrun.service.index import IndexedRunStore, RunIndex
from simrun.service.logs import DEFAULT_TAIL_LINES, read_kept, render
from simrun.service.run_import import (
    ImportRefused,
    extract,
    open_archive,
    read_archive,
)
from simrun.service.submission import Submitter, has_model_project
from simrun.snapshot import (
    LATEST_LINK,
    FileEntry,
    MissingContent,
    Scan,
    SnapshotError,
    SourceProvenance,
    check_files,
    check_name,
    check_scan,
    manifest_path,
    missing,
    upload,
)
from simrun.store import RECORD_FILE, RunRecord, RunState, RunSummary, TaskState
from simrun.worker import (
    MERGED_MARKER,
    PROGRESS_FILE,
    PROVENANCE_FILE,
    SETTINGS_FILE,
    UNITS_DIR,
    WORKERS_DIR,
    WorkerReport,
)
from simrun.workflow import Priority, SplitMode, Workflow, workflow_yaml

logger = logging.getLogger(__name__)

CONFIG_ENV = "SIMRUN_CONFIG"
WAIT_POLL_S = 0.2
WAIT_MAX_S = 300.0
# the longest long poll of the command of an edit session
EDIT_POLL_MAX_S = 30.0
NOT_CONNECTED = "the machine of the session is not connected"
# a snapshot younger than this is kept by a cleanup: a client may be submitting it
SNAPSHOT_GRACE_S = 3600.0
# the largest file list of `POST /snapshots/{name}/missing`, read into memory
FILE_LIST_MAX_BYTES = 64 * 1024**2
FILE_LIST = TypeAdapter(list[FileEntry])
# the bodies of the routes of the snapshots, which they read themselves
FILE_LIST_BODY: dict[str, Any] = {
    "requestBody": {
        "required": True,
        "content": {
            "application/json": {
                "schema": {"type": "array", "items": FileEntry.model_json_schema()}
            }
        },
    }
}
SNAPSHOT_UPLOAD_BODY: dict[str, Any] = {
    "requestBody": {
        "required": True,
        "content": {
            "multipart/form-data": {
                "schema": {
                    "type": "object",
                    "required": ["scan", "files"],
                    "properties": {
                        "scan": {
                            "type": "string",
                            "format": "binary",
                            "description": "the Scan of the tree as JSON",
                        },
                        "files": {
                            "type": "string",
                            "format": "binary",
                            "description": "a tar of the files the store lacks",
                        },
                    },
                }
            }
        },
    }
}
# the body of `POST /runs/import`, which the route reads itself
RUN_ARCHIVE_BODY: dict[str, Any] = {
    "requestBody": {
        "required": True,
        "content": {
            "application/x-tar": {
                "schema": {
                    "type": "string",
                    "format": "binary",
                    "description": "an uncompressed tar of the run: run.json and "
                    "tasks/<task>/ with the layout of the store",
                }
            }
        },
    }
}
# the answer of `GET /task-types/{name}/modules/{file}`
MODULE_RESPONSES: dict[int | str, dict[str, Any]] = {
    200: {
        "description": "the WebAssembly module",
        "content": {
            "application/wasm": {"schema": {"type": "string", "format": "binary"}}
        },
    }
}
TAR_MEDIA_TYPE = "application/x-tar"
# an ended run is moved to `runs/<prefix><id>-<pid>` under the lock, then removed
TRASH_PREFIX = ".trash-"
# a run is imported in `runs/<prefix><random>/`, renamed into place when complete
IMPORT_PREFIX = ".import-"
PROGRESS_TAIL_BYTES = 8192
# the largest chunk of a file in a streamed tar
TAR_CHUNK = 1024 * 1024
# the most a task which is not over counts towards the progress of its run
UNFINISHED_TASK_MAX = 0.99


def _bounded(request: Request, limit: int) -> AsyncGenerator[bytes]:
    """The body of a request, refused with 413 once it is above `limit` bytes."""
    length = request.headers.get("content-length", "")
    if length.isdigit() and int(length) > limit:
        raise HTTPException(413, f"the body is larger than {limit} bytes")

    async def chunks() -> AsyncGenerator[bytes]:
        size = 0
        async for chunk in request.stream():
            size += len(chunk)
            if size > limit:
                raise HTTPException(413, f"the body is larger than {limit} bytes")
            yield chunk

    return chunks()


async def _read_upload(request: Request, limit: int) -> Any:
    """The multipart form of an upload, its files spooled to disk.

    The spooled files are closed when the body ends early or is too large
    (`MultiPartParser` closes them on every error); the caller closes the form.

    Raises:
        HTTPException: 413 for a body above `limit` bytes, 422 for a body which is
            not multipart.
    """
    if not request.headers.get("content-type", "").startswith("multipart/form-data"):
        raise HTTPException(422, "the body is not multipart/form-data")
    parser = MultiPartParser(
        request.headers, _bounded(request, limit), max_files=2, max_fields=2
    )
    try:
        return await parser.parse()
    except MultiPartException as error:
        raise HTTPException(422, error.message) from error


def _tar_stream(files: Iterable[tuple[Path, str]]) -> Iterator[bytes]:
    """A tar of files by their names in it, in chunks of at most `TAR_CHUNK` bytes.

    A file which cannot be opened is left out; one which shrinks while it is read
    is padded with zeros to the size of its header, one which grows is cut there.
    """
    size = 0
    for path, name in files:
        try:
            file = path.open("rb")
        except OSError:
            continue
        with file:
            stat = os.fstat(file.fileno())
            info = tarfile.TarInfo(name)
            info.size = stat.st_size
            info.mtime = int(stat.st_mtime)
            info.mode = stat.st_mode & 0o7777
            header = info.tobuf(tarfile.PAX_FORMAT, "utf-8", "surrogateescape")
            yield header
            remaining = info.size
            while remaining:
                chunk = file.read(min(TAR_CHUNK, remaining))
                if not chunk:
                    break
                remaining -= len(chunk)
                yield chunk
            padding = remaining + (-info.size % tarfile.BLOCKSIZE)
            if padding:
                yield bytes(padding)
        size += len(header) + info.size + (-info.size % tarfile.BLOCKSIZE)
    # the end of the archive, two zero blocks, then the rest of the last record
    end = 2 * tarfile.BLOCKSIZE
    yield bytes(end + (-(size + end) % tarfile.RECORDSIZE))


def _web_dir() -> Path | None:
    """The built web app of the installation, see `simrun.local.web_dir`."""
    from simrun.local import web_dir  # simrun.local imports this module

    return web_dir()


class ServiceSettings(BaseModel):
    """The settings of the service.

    Attributes:
        store: Root of the run store.
        db: SQLite file of the resource observations and the index of the runs, on
            a local volume.
        tokens: YAML file of the tokens, see `simrun.service.auth.load_tokens`.
        owner: The person who owns the cluster; their runs have the top priority.
        cluster: The cluster.
        poll_s: Seconds between two reconciliations of the controller when no
            change of the backend woke it before.
        events_poll_s: Seconds between two checks of an event stream.
        events_max_s: Seconds after which an event stream ends and the client
            reconnects.
        default_image: Image of a run whose model has no `pyproject.toml`.
        simrun_wheel: The simrun wheel the images of the environments install.
        simrun_bin_wheel: The wheel `simrun-bin` of the same simrun, the Rust binaries
            of the harness (`simrun-worker`, `simrun-merge`, `simrun-exec`), which
            the images of the environments install with `simrun_wheel`.
        harness_image: The image of the registry with the two wheels in
            `/opt/simrun/` (the image of the service, `deploy/service/Dockerfile`),
            which a build of an image of an environment copies them from: its build
            context is a ConfigMap of at most 1 MB, which the wheels exceed.
        python: Python version of the images.
        build_constraints: The pinned versions of the build backends of the
            environments, the file of simrun (`simrun.environment.BUILD_CONSTRAINTS`)
            by default.
        backend: `module:callable` returning the backend, for `serve`.
        web: Directory of the built web app, served at `/ui/` without a token; the
            app itself talks to the API with the token of the user. The one of the
            installation by default (`simrun.local.web_dir`), None serves none.
        max_upload_bytes: The largest body of an upload of a snapshot; a larger
            one is refused with 413.
    """

    store: Path
    db: Path
    tokens: Path
    owner: str
    cluster: ClusterConfig
    poll_s: float = 5.0
    events_poll_s: float = 0.5
    events_max_s: float = 300.0
    default_image: str | None = None
    simrun_wheel: Path | None = None
    simrun_bin_wheel: Path | None = None
    harness_image: str | None = None
    python: str = "3.14"
    build_constraints: Path | None = None
    backend: str | None = None
    web: Path | None = Field(default_factory=_web_dir)
    max_upload_bytes: int = 2 * 1024**3


class SubmitRequest(BaseModel):
    """A submission of a workflow.

    Attributes:
        workflow: The workflow.
        sources: The snapshots of the sources, the model first.
        group: Group of the run, e.g. a study.
        split: Split mode of every task, else the one of the task or the workflow.
        reserve: A node reserved for the run, else the one of the workflow.
        local_commands: How the local backend runs the `command` tasks: `direct`
            their args, `docker` in their images; None the choice of the backend.
            The Argo backend ignores it.
    """

    workflow: Workflow
    sources: list[SourceProvenance] = Field(default_factory=list)
    group: str | None = None
    split: SplitMode | None = None
    reserve: str | None = None
    local_commands: Literal["direct", "docker"] | None = None


class ValidationResult(BaseModel):
    """The result of a validation: the errors of a workflow, none when valid."""

    ok: bool
    errors: list[str]


class TaskEstimate(BaseModel):
    """The resources, the plan and the expected duration of a task.

    Attributes:
        resources: The resolved resources.
        plan: The plan of the pods.
        seconds: The expected seconds of a split task: the median time of a unit in
            one process of past runs times the rounds of its units over the
            processes of its pods, None without past runs.
    """

    resources: ResolvedResources
    plan: TaskPlan
    seconds: float | None


class EstimateContextRequest(BaseModel):
    """The sources an estimate in the browser is made for.

    Attributes:
        sources: The snapshots of the sources, the model first, as a submission
            of the workflow names them.
    """

    sources: list[SourceProvenance] = Field(default_factory=list)


class NodeView(BaseModel):
    """A node as the planner plans with it, see `simrun.planner.Node`."""

    name: str
    cores: int
    memory_gb: float
    gpus: int
    reserved_by: str | None
    allocatable_cores: float
    allocatable_memory_gb: float


class KeyObservations(BaseModel):
    """The observations of a key of the model of an estimate.

    Attributes:
        task_type: The task type of the key.
        variant: The variant of the key, see `simrun.resources.resource_key`.
        observations: The last `simrun.resources.WINDOW` observations, oldest first.
    """

    task_type: str
    variant: str
    observations: list[Observation]


class EstimateContext(BaseModel):
    """What `/estimate` plans with besides the workflow, for the planner of the web app.

    The web app estimates a workflow in the browser (`simrun-core` in WebAssembly)
    with the manifests of `/task-types/manifests` and this context, with the
    answers of `/estimate`; the service stays the authority at a submission.

    Attributes:
        priority: The priority of the caller.
        nodes: The nodes of the cluster with their reservations.
        pod_start_s: The seconds a pod takes to start, see `ClusterConfig`.
        extra_workers: Whether the backend runs extra workers of a split task;
            without, every task is planned on one server.
        model: The name of the model, the first source, empty without.
        observations: The learned resources of every key of the model.
    """

    priority: Priority
    nodes: list[NodeView]
    pod_start_s: float
    extra_workers: bool
    model: str
    observations: list[KeyObservations]


class TaskProgress(BaseModel):
    """The progress of a task: its ledger and the first and last lines of its progress file.

    The first line is the first unit done, whose time is when the task began to
    deliver units.
    """

    counts: LedgerCounts | None
    # a default: a client validates the answers of a service not yet redeployed
    first: dict[str, Any] | None = None
    last: dict[str, Any] | None


class RunItem(RunSummary):
    """A run of the list of runs: its summary with its owner and workflow name.

    Attributes:
        owner: The owner of the run, of an agent the person it acts for.
        workflow: The name of the workflow.
        progress: The progress of an active run (submitting, queued, running) from
            0 to 1, from the states of its tasks and their ledgers (`run_progress`);
            None for a run which ended.
    """

    owner: str
    workflow: str
    progress: float | None = None


class PodUsage(BaseModel):
    """A pod of a run on a server.

    Attributes:
        run_id: The run of the pod, None when the pod belongs to no known run.
        task_id: The task of the pod.
        pod: The name of the pod.
        phase: The phase of the pod.
        cores: The cores it requests.
        memory_gb: The GiB of memory it requests.
    """

    run_id: str | None
    task_id: str
    pod: str
    phase: str
    cores: float
    memory_gb: float


class ServerUsage(BaseModel):
    """A server of the cluster with the pods of runs on it.

    Attributes:
        name: The name of the server.
        cores: The cores the scheduler gives the pods of the runs: the allocatable
            ones less the requests of other pods, e.g. of DaemonSets.
        memory_gb: The GiB of memory the scheduler gives the pods of the runs.
        gpus: The GPUs of the server.
        reserved_by: The run which reserved the server, None if free.
        pods: The pods of runs on the server, with their requests, which count
            against `cores` and `memory_gb`.
    """

    name: str
    cores: float
    memory_gb: float
    gpus: int
    reserved_by: str | None
    pods: list[PodUsage]


class WorkerView(BaseModel):
    """A worker of a task, from its reports, its pod and its claims.

    Attributes:
        worker: The worker id.
        node: The server of the attempt shown: of the live pod while it runs,
            None while that pod is not bound, else of the last report.
        state: `running` while a pod of an attempt without a report lives (a
            retry after an eviction, a preemption, a lost node or a kill for
            memory, as a worker reports also when it is stopped), else from the
            last report: `failed` when it was killed for memory or failed (a unit
            or its command failed), else `done`.
        attempts: The attempts of the worker: one more than the highest attempt
            of its reports and of its live pod.
        processes: The processes of its pool, None before a report.
        units_done: The distinct units its `unit_done` lines in the progress
            file of the task name, live and over all its attempts.
        units_claimed: The units it holds claimed now.
        peak_memory_gb: The peak memory of the last report.
        memory_limit_gb: The memory limit of the last report.
        oom_killed: Whether the attempt of the last report was killed for memory.
    """

    worker: str
    node: str | None
    state: Literal["running", "done", "failed"]
    attempts: int
    processes: int | None
    units_done: int
    units_claimed: int
    peak_memory_gb: float | None
    memory_limit_gb: float | None
    oom_killed: bool


class OutputFile(BaseModel):
    """A file of the output of a task, its path relative to the store."""

    path: str
    bytes: int


class HintView(BaseModel):
    """The default resources of a task type."""

    memory_base_gb: float
    memory_per_worker_gb: float
    scratch_gb: float
    gpus: int


class TaskTypeView(BaseModel):
    """A task type with the JSON Schema of its settings, for the editor."""

    name: str
    settings_schema: dict[str, Any]
    inputs: list[str]
    outputs: list[str]
    splittable: bool
    uses_cores: bool
    has_plan: bool
    cost_setting: str | None
    hint: HintView
    description: str

    @classmethod
    def of(cls, task_type: TaskType) -> TaskTypeView:
        """The view of a task type."""
        return cls(
            name=task_type.name,
            settings_schema=task_type.settings.model_json_schema(),
            inputs=list(task_type.inputs),
            outputs=list(task_type.outputs),
            splittable=task_type.splittable,
            uses_cores=task_type.uses_cores,
            has_plan=task_type.plan is not None,
            cost_setting=task_type.cost_setting,
            hint=HintView(**dataclasses.asdict(task_type.hint)),
            description=task_type.description,
        )


class BackendView(BaseModel):
    """A backend which runs the runs of the service.

    Attributes:
        name: Its name, e.g. `local` or `argo`.
        kind: `local` for this machine, `cluster` for the servers of a cluster; the
            web app offers it beside the browser.
    """

    name: str
    kind: BackendKind


class CleanupRequest(BaseModel):
    """Which ended runs a cleanup removes.

    Attributes:
        older_than_days: Runs which ended at least this many days ago.
        group: Only the runs of this group.
        failed_only: Only failed runs.
        dry_run: List what would be removed, remove nothing.
    """

    older_than_days: float = Field(ge=0)
    group: str | None = None
    failed_only: bool = False
    dry_run: bool = False


class CleanupResult(BaseModel):
    """What a cleanup or a deletion removed, paths relative to the store."""

    runs: list[str]
    snapshots: list[str]
    bytes_freed: int
    dry_run: bool


class Usage(BaseModel):
    """Bytes of the run store per run and per group (`""` without a group)."""

    runs: dict[str, int]
    groups: dict[str, int]


class CompareRequest(BaseModel):
    """The runs to compare."""

    runs: list[str]


def unknown_settings(model: type[BaseModel], settings: dict[str, Any]) -> list[str]:
    """The keys of settings which are no field of their model, sorted.

    A field counts by its name and its aliases; a model which allows extra keys
    (`extra="allow"`) has none unknown.
    """
    if model.model_config.get("extra") == "allow":
        return []
    known: set[str] = set()
    for name, field in model.model_fields.items():
        known.add(name)
        if field.alias is not None:
            known.add(field.alias)
        alias = field.validation_alias
        if isinstance(alias, str):
            known.add(alias)
        elif isinstance(alias, AliasChoices):
            known.update(a for a in alias.choices if isinstance(a, str))
    return sorted(set(settings) - known)


def validate_workflow(workflow: Workflow, types: dict[str, TaskType]) -> list[str]:
    """The errors of a workflow beyond its structure: types, settings and ports.

    A setting which is no field of the settings model of its type is an error, so a
    misspelled one is not silently dropped. An invalid setting is one error per
    field, `task '<id>': <loc>: <msg>`, the location dotted.

    Args:
        workflow: The workflow.
        types: The task types by name.

    Returns:
        The errors, empty when the workflow is valid.
    """
    errors: list[str] = []
    for task in workflow.tasks:
        task_type = types.get(task.type)
        if task_type is None:
            errors.append(f"task {task.id!r}: unknown task type {task.type!r}")
            continue
        errors.extend(
            f"task {task.id!r}: unknown setting {key!r}"
            for key in unknown_settings(task_type.settings, task.settings)
        )
        try:
            task_type.settings.model_validate(task.settings)
        except ValidationError as error:
            # one message per field, `<loc>: <msg>`, which the Editor puts under the field
            errors.extend(f"task {task.id!r}: {message}" for message in _errors(error))
        for port in task.stage:
            if port not in task.inputs:
                errors.append(f"task {task.id!r} stages {port!r}, which is no input")
            elif task_type.name == COMMAND.name:
                # a command runs without the harness, which would stage it
                errors.append(f"task {task.id!r}: a command cannot stage {port!r}")
        for port, ref in task.inputs.items():
            source, _, output = ref.partition(".")
            source_type = types.get(workflow.task(source).type)
            if source_type is not None and output not in source_type.outputs:
                errors.append(
                    f"input {port!r} of task {task.id!r}: task {source!r} has no "
                    f"output {output!r}"
                )
    return errors


def _errors(error: ValidationError) -> list[str]:
    return [
        f"{'.'.join(map(str, d['loc']))}: {d['msg']}" if d["loc"] else d["msg"]
        for d in error.errors()
    ]


def _files(root: Path) -> Iterable[os.stat_result]:
    """The stat of every file below `root`, or of `root` itself, links not followed."""
    if root.is_symlink() or root.is_file():
        yield root.lstat()
        return
    for dirpath, _, filenames in os.walk(root):
        for name in filenames:
            with suppress(FileNotFoundError):
                yield (Path(dirpath) / name).lstat()


def freed_bytes(paths: Iterable[Path]) -> int:
    """The bytes removing `paths` frees: files of which no hard link stays."""
    seen: dict[tuple[int, int], list[int]] = {}
    for path in paths:
        for st in _files(path):
            entry = seen.setdefault(
                (st.st_dev, st.st_ino), [st.st_size, st.st_nlink, 0]
            )
            entry[2] += 1
    return sum(size for size, links, count in seen.values() if count >= links)


def disk_usage(path: Path) -> int:
    """The bytes of the files below `path`, every hard linked file once."""
    sizes = {(st.st_dev, st.st_ino): st.st_size for st in _files(path)}
    return sum(sizes.values())


def _task_of(dag_task: str) -> str:
    """The task id of a DAG task: `<task>-w0`, `<task>-extra`, `<task>-merge`."""
    for suffix in ("-w0", "-extra", "-merge"):
        if dag_task.endswith(suffix):
            return dag_task.removesuffix(suffix)
    return dag_task


def _gb(value: int | None) -> float | None:
    """Bytes as GiB, None stays None."""
    return None if value is None else value / 1024**3


def _newer(pod: Placement, than: Placement) -> bool:
    """Whether a pod is of a later attempt; a pod of no known attempt is newest."""
    if pod.attempt is None or than.attempt is None:
        return than.attempt is not None
    return pod.attempt > than.attempt


def run_progress(
    tasks: dict[str, TaskState], counts: dict[str, LedgerCounts | None]
) -> float:
    """The progress of a run from 0 to 1, as the web app counts it.

    The mean over its tasks: a task which is over (done or skipped) counts whole, a
    task with a ledger the share of its units done, at most `UNFINISHED_TASK_MAX`
    (its merge and outputs are still to come), any other task nothing; so the
    progress is 1 only once every task is over.

    Args:
        tasks: The states of the tasks.
        counts: The ledger counts by task, None or missing without a ledger.

    Returns:
        The progress, 0 for a run without tasks.
    """
    if not tasks:
        return 0.0
    total = 0.0
    for task_id, state in tasks.items():
        found = counts.get(task_id)
        if state in (TaskState.DONE, TaskState.SKIPPED):
            total += 1.0
        elif found is not None and found.total > 0:
            total += min(found.done / found.total, UNFINISHED_TASK_MAX)
    return total / len(tasks)


def _pending(record: RunRecord) -> bool:
    """Whether a run still has to release its node or cancel its workflow."""
    return record.pending_release is not None or record.pending_cancel


def _units_by_worker(path: Path) -> dict[str, set[int]]:
    """The distinct units of the `unit_done` lines of a progress file, per worker.

    A worker appends a line per unit it completes, as it completes it, so the
    count is live; a unit done twice (a lost claim, a retried attempt) counts
    once. Other lines, and lines which are no JSON (a line being written),
    are skipped.
    """
    units: dict[str, set[int]] = {}
    try:
        with path.open("rb") as handle:
            for line in handle:
                try:
                    value = json.loads(line)
                except ValueError:
                    continue
                if (
                    isinstance(value, dict)
                    and value.get("event") == "unit_done"
                    and isinstance(value.get("worker"), str)
                    and isinstance(value.get("unit"), int)
                ):
                    units.setdefault(value["worker"], set()).add(value["unit"])
    except FileNotFoundError:
        pass
    return units


def _json_object(line: bytes) -> dict[str, Any] | None:
    """A line of a JSON lines file as an object, None for anything else."""
    try:
        value = json.loads(line)
    except ValueError:
        return None
    return value if isinstance(value, dict) else None


def _first_line(path: Path) -> dict[str, Any] | None:
    """The first line of a JSON lines file, None without one."""
    try:
        with path.open("rb") as handle:
            line = handle.readline(PROGRESS_TAIL_BYTES)
    except FileNotFoundError:
        return None
    return _json_object(line) if line.strip() else None


def _last_line(path: Path) -> dict[str, Any] | None:
    """The last line of a JSON lines file, None without one."""
    try:
        with path.open("rb") as handle:
            handle.seek(0, os.SEEK_END)
            handle.seek(max(0, handle.tell() - PROGRESS_TAIL_BYTES))
            lines = handle.read().splitlines()
    except FileNotFoundError:
        return None
    for line in reversed(lines):
        if line.strip():
            return _json_object(line)
    return None


class _Service:
    """The work behind the routes."""

    def __init__(
        self,
        settings: ServiceSettings,
        backend: Backend,
        types: dict[str, TaskType],
    ) -> None:
        self.settings = settings
        self.backend = backend
        self.types = types
        # the index is rebuilt from the records, the store is the source of truth
        self.store = IndexedRunStore(settings.store, RunIndex(settings.db))
        self.store.rebuild()
        self.resources = ResourceStore(settings.db)
        self.controller = Controller(self.store, self.resources, backend, types)
        self.submitter = Submitter(
            self.store,
            backend,
            types,
            self.controller,
            settings.cluster,
            settings.python,
            settings.simrun_wheel,
            settings.build_constraints,
            settings.simrun_bin_wheel,
            settings.harness_image,
        )
        self.controller.resume = self.submitter.run
        self.tokens = load_tokens(settings.tokens)
        self.edits = EditStore(settings.store)

    # submission

    def _nodes(self, reserve: str | None) -> list[Node]:
        nodes = self.backend.nodes()
        if reserve is None:
            return nodes
        node = self._free_node(nodes, reserve)
        return [dataclasses.replace(node, reserved_by=None)]

    @staticmethod
    def _free_node(nodes: list[Node], name: str) -> Node:
        node = next((n for n in nodes if n.name == name), None)
        if node is None:
            raise HTTPException(422, f"unknown node {name!r} to reserve")
        if node.reserved_by is not None:
            raise HTTPException(
                409, f"node {name!r} is reserved by run {node.reserved_by}"
            )
        return node

    def plan(
        self, request: SubmitRequest, priority: Priority
    ) -> dict[str, tuple[ResolvedResources, TaskPlan]]:
        """Resolve the resources and plan every task, in the order of the workflow.

        Raises:
            HTTPException: 422 for an invalid workflow or a task which fits no node,
                409 for a reserved node which is taken.
        """
        workflow = request.workflow
        errors = validate_workflow(workflow, self.types)
        if errors:
            raise HTTPException(422, "; ".join(errors))
        self._check_sources(request.sources)
        nodes = self._nodes(request.reserve or workflow.reserve)
        model = request.sources[0].name if request.sources else ""
        planned: dict[str, tuple[ResolvedResources, TaskPlan]] = {}
        for task in workflow.order():
            task_type = self.types[task.type]
            units = None
            if task_type.splittable:
                settings = task_type.settings.model_validate(task.settings)
                try:
                    units = task_type.units(settings)
                except UnitsError as error:
                    raise HTTPException(422, f"task {task.id!r}: {error}") from error
            key = resource_key(task_type, task.settings, model)
            resources = self.resources.resolve(key, task_type.hint, task.resources)
            mode = request.split or task.split or workflow.split
            if not self.backend.extra_workers:
                mode = SplitMode.SINGLE_SERVER
            try:
                plan = plan_task(
                    task,
                    task_type,
                    resources,
                    nodes,
                    mode,
                    priority,
                    units,
                    self.settings.cluster.pod_start_s,
                )
            except PlanError as error:
                raise HTTPException(422, f"task {task.id!r}: {error}") from error
            planned[task.id] = (resources, plan)
        return planned

    def _check_sources(self, sources: list[SourceProvenance]) -> None:
        """Check that the snapshots are below the store and exist in it.

        A source recorded without a snapshot (`snapshot` empty, the local mode
        records a working tree without copying it) is allowed only where the tasks
        run with the environment of the service, a backend which runs no images.

        Raises:
            HTTPException: 422 for a path outside the store, a snapshot which the
                store of the service does not have (e.g. one a client wrote with a
                `SIMRUN_STORE` other than the store of the service), or a source
                without a snapshot on a backend whose pods need the code.
        """
        for source in sources:
            if not source.snapshot:
                if self.backend.runs_images:
                    raise HTTPException(
                        422,
                        f"source {source.name!r} has no snapshot; the pods of the "
                        "cluster need the code of the working tree",
                    )
                continue
            for rel in (source.snapshot, source.patch):
                if rel is None:
                    continue
                path = PurePosixPath(rel)
                if path.is_absolute() or ".." in path.parts:
                    raise HTTPException(
                        422,
                        f"source {source.name!r}: {rel!r} is not relative to the store",
                    )
            if not (self.settings.store / source.snapshot).is_dir():
                raise HTTPException(
                    422,
                    f"source {source.name!r}: the snapshot {source.snapshot!r} is not "
                    "in the store of the service; is SIMRUN_STORE the mount of its "
                    "store?",
                )

    def _needs_run_image(self, workflow: Workflow) -> bool:
        return any(
            self.types[t.type].image is None and t.type != COMMAND.name
            for t in workflow.tasks
        )

    def _image(self, request: SubmitRequest) -> str | None:
        """The image of a run without its own environment, the default image.

        A run whose model has a `pyproject.toml` gets the image of its environment
        in the background (None until then). A backend which runs no images needs
        none.

        Raises:
            HTTPException: 422 when the run needs an image and the service has no
                default image.
        """
        if not self.backend.runs_images or has_model_project(
            self.settings.store, request.sources
        ):
            return None
        if self.settings.default_image is None and self._needs_run_image(
            request.workflow
        ):
            raise HTTPException(
                422,
                "the run needs an image: its model has no pyproject.toml and the "
                "service has no default_image",
            )
        return self.settings.default_image

    def submit(self, request: SubmitRequest, identity: Identity) -> RunRecord:
        """Plan a run and write it `submitting`; the rest follows in the background.

        The environment, the image and the workflow are resolved, built and
        submitted by the `Submitter` in the pool of the controller.
        """
        priority = priority_of(identity, self.settings.owner)
        planned = self.plan(request, priority)
        image = self._image(request)
        workflow = request.workflow
        run_id = self.store.new_run_id()
        record = RunRecord(
            id=run_id,
            submitted_by=identity.name,
            owner=identity.owner,
            agent=identity.name if identity.kind == "agent" else None,
            priority=priority,
            group=request.group,
            workflow=workflow,
            sources=request.sources,
            image=image,
            reserve=request.reserve or workflow.reserve,
            state=RunState.SUBMITTING,
            tasks=dict.fromkeys((t.id for t in workflow.tasks), TaskState.WAITING),
            plans={k: dataclasses.asdict(plan) for k, (_, plan) in planned.items()},
            # named before the submission, so a workflow a failed or an interrupted
            # submission created is found and cancelled
            backend_name=workflow_name(run_id),
            created=datetime.now(UTC),
            finished=None,
            message=None,
            local_commands=request.local_commands,
        )
        self._write(record)
        self.controller.start_submission(record.id, self.submitter.run)
        logger.info("run %s accepted from %s", record.id, identity.name)
        return record

    def import_run(self, archive: Path, work: Path, identity: Identity) -> RunRecord:
        """Take a run computed elsewhere into the store (`POST /runs/import`).

        The archive is checked (`simrun.service.run_import`), its members are written
        into `work/run` with the record, whose identity is the caller's as a
        submission would set it and which nothing follows (no workflow, nothing
        pending); the directory is renamed to the one of the run under the lock of
        the records and the run indexed after its record.

        Args:
            archive: The tar of the run.
            work: A new directory below `runs/` of the store, removed by the caller.
            identity: The caller.

        Returns:
            The record as written.

        Raises:
            HTTPException: 422 for an archive which is not a run which ended, 409
                for a run the store has.
        """
        try:
            with open_archive(archive) as tar:
                found, members = read_archive(tar)
                if self.store.run_dir(found.id).exists():
                    raise HTTPException(409, f"run {found.id} exists")
                target = work / "run"
                extract(tar, members, target)
        except ImportRefused as error:
            raise HTTPException(422, str(error)) from error
        record = found.model_copy(
            update={
                "submitted_by": identity.name,
                "owner": identity.owner,
                "agent": identity.name if identity.kind == "agent" else None,
                "priority": priority_of(identity, self.settings.owner),
                "backend_name": None,
                "merge_pending": {},
                "pending_release": None,
                "pending_cancel": False,
                "pending_logs": False,
            }
        )
        (target / RECORD_FILE).write_text(record.model_dump_json(indent=2))
        run_dir = self.store.run_dir(record.id)
        with self.controller.lock:
            if run_dir.exists():
                raise HTTPException(409, f"run {record.id} exists")
            os.rename(target, run_dir)
            self.store.write(record)
        logger.info("run %s imported from %s", record.id, identity.name)
        return record

    def _write(self, record: RunRecord) -> None:
        """Write the record, the settings and the provenance of every task.

        The settings are written as submitted, not as the model of the service
        validates them: the worker validates them with the plugin of the snapshot,
        whose defaults may differ from the ones of the service. The provenance is
        the list of the sources of the run, which a task reads through
        `SIMRUN_PROVENANCE`.
        """
        with self.controller.lock:
            self.store.write(record)
        run_dir = self.store.run_dir(record.id)
        provenance = json.dumps(
            [source.model_dump(mode="json") for source in record.sources], indent=2
        )
        for task in record.workflow.tasks:
            task_dir = run_dir / "tasks" / task.id
            task_dir.mkdir(parents=True, exist_ok=True)
            (task_dir / SETTINGS_FILE).write_text(json.dumps(task.settings, indent=2))
            (task_dir / PROVENANCE_FILE).write_text(provenance)

    # queries

    def read(self, run_id: str) -> RunRecord:
        """The record of a run; 404 when unknown."""
        try:
            return self.store.read(run_id)
        except KeyError:
            raise HTTPException(404, f"unknown run {run_id!r}") from None

    def task_dir(self, record: RunRecord, task_id: str) -> Path:
        """The directory of a task of a run; 404 when the run has no such task."""
        if task_id not in record.tasks:
            raise HTTPException(404, f"run {record.id} has no task {task_id!r}")
        return self.store.run_dir(record.id) / "tasks" / task_id

    def counts(self, record: RunRecord, task_id: str) -> LedgerCounts | None:
        """The ledger counts of a task, None for a task without a ledger.

        A ledger which vanishes while it is read (a run cleaned up, the store
        unreachable for a moment) counts as none, so one run does not break the
        list of runs or a stream.
        """
        task_dir = self.task_dir(record, task_id)
        units = record.plans.get(task_id, {}).get("units")
        if units is None or not (task_dir / UNITS_DIR).is_dir():
            return None
        try:
            return Ledger(task_dir / UNITS_DIR, units).counts()
        except OSError as e:
            logger.warning("the ledger of %s/%s: %s", record.id, task_id, e)
            return None

    def progress(self, record: RunRecord) -> dict[str, TaskProgress]:
        """The ledger counts and the first and the last progress line of every task."""
        result: dict[str, TaskProgress] = {}
        for task_id in record.tasks:
            path = self.task_dir(record, task_id) / PROGRESS_FILE
            result[task_id] = TaskProgress(
                counts=self.counts(record, task_id),
                first=_first_line(path),
                last=_last_line(path),
            )
        return result

    def output_file(self, record: RunRecord, task_id: str, path: str) -> Path:
        """A file of the output of a task; 404 when it is none inside the output.

        Args:
            record: The record of the run.
            task_id: The task.
            path: The path relative to the output directory.

        Returns:
            The resolved path of a regular file inside the output directory, not
            the marker of a merge.
        """
        out = self.task_dir(record, task_id) / "out"
        try:
            root = out.resolve(strict=True)
            file = (out / path).resolve(strict=True)
        except OSError, ValueError:
            raise HTTPException(404, f"no output file {path!r}") from None
        if (
            not file.is_relative_to(root)
            or not file.is_file()
            or file.name == MERGED_MARKER
        ):
            raise HTTPException(404, f"no output file {path!r}")
        return file

    def output_archive(self, record: RunRecord, task_id: str) -> Iterator[bytes]:
        """The output of a task as a tar, streamed: nothing is written first.

        The files inside the output directory, named relative to it; a link which
        leads out of it and the marker of a merge are left out. The task is checked
        at the call (404), the files are read while the tar is sent.
        """
        out = self.task_dir(record, task_id) / "out"

        def files() -> Iterator[tuple[Path, str]]:
            if not out.is_dir():
                return
            root = out.resolve()
            for path in sorted(out.rglob("*")):
                try:
                    real = path.resolve(strict=True)
                except OSError:
                    continue
                if (
                    real.is_relative_to(root)
                    and real.is_file()
                    and path.name != MERGED_MARKER
                ):
                    yield real, path.relative_to(out).as_posix()

        return _tar_stream(files())

    def outputs(self, record: RunRecord, task_id: str) -> list[OutputFile]:
        """The files of the output of a task, relative to the store."""
        out = self.task_dir(record, task_id) / "out"
        files = (
            [p for p in out.rglob("*") if p.is_file() and p.name != MERGED_MARKER]
            if out.is_dir()
            else []
        )
        return [
            OutputFile(
                path=p.relative_to(self.settings.store).as_posix(),
                bytes=p.stat().st_size,
            )
            for p in sorted(files)
        ]

    def run_items(
        self,
        group: str | None,
        owner: str | None,
        agent: str | None,
        state: RunState | None,
        limit: int,
    ) -> list[RunItem]:
        """The most recent runs matching the filters, the newest first.

        An active run carries its progress, from its record and its ledgers.
        """
        runs = self.store.index.runs(group, owner, agent, state)
        runs.sort(key=lambda r: (r.summary.created, r.summary.id), reverse=True)
        return [
            RunItem(
                **r.summary.model_dump(),
                owner=r.owner,
                workflow=r.workflow,
                progress=self._run_progress(r.summary),
            )
            for r in runs[:limit]
        ]

    def _run_progress(self, summary: RunSummary) -> float | None:
        """The progress of an active run, None for one which ended or is gone."""
        if summary.state in TERMINAL_RUN_STATES:
            return None
        try:
            record = self.store.read(summary.id)
        except KeyError:
            return None
        counts = {t: self.counts(record, t) for t in record.tasks}
        return run_progress(record.tasks, counts)

    def servers(self) -> list[ServerUsage]:
        """Every node with the pods of the runs on it."""
        run_ids = {
            workflow_name(r.summary.id): r.summary.id for r in self.store.index.runs()
        }
        pods: dict[str, list[PodUsage]] = {}
        for p in self.backend.placements():
            if p.node is None:
                continue
            pods.setdefault(p.node, []).append(
                PodUsage(
                    run_id=run_ids.get(p.workflow),
                    task_id=_task_of(p.dag_task),
                    pod=p.pod,
                    phase=p.phase,
                    cores=p.cores,
                    memory_gb=p.memory_gb,
                )
            )
        return [
            ServerUsage(
                name=n.name,
                # what the scheduler counts the requests of the pods against, not
                # the capacity of one worker pod the planner plans with
                cores=n.allocatable_cores,
                memory_gb=n.allocatable_memory_gb,
                gpus=n.gpus,
                reserved_by=n.reserved_by,
                pods=pods.get(n.name, []),
            )
            for n in self.backend.nodes()
        ]

    def live_pods(self, record: RunRecord) -> list[Placement]:
        """The pods of the workers of a run which have not terminated.

        None before the workflow of the run was submitted and none once the run
        ended: the backend is not asked then.
        """
        if record.backend_name is None or record.state in TERMINAL_RUN_STATES:
            return []
        return [
            p
            for p in self.backend.placements()
            if p.workflow == record.backend_name and p.worker is not None
        ]

    def task_workers(self, record: RunRecord) -> dict[str, list[WorkerView]]:
        """The workers of every task of a run, from one listing of the pods."""
        pods = self.live_pods(record)
        return {t: self.workers(record, t, pods) for t in record.tasks}

    def run_state(self, record: RunRecord) -> tuple[dict[str, str], bool]:
        """A tick of the stream of a run: its events and whether they are final.

        Args:
            record: The record of the run.

        Returns:
            The JSON text of the events `run`, `progress` and `workers`, and
            whether the run is terminal with the states of its tasks final.
        """
        final = record.state in TERMINAL_RUN_STATES and all(
            state in FINAL_TASK_STATES for state in record.tasks.values()
        )
        return {
            "run": record.model_dump_json(),
            "progress": _PROGRESS.dump_json(self.progress(record)).decode(),
            "workers": _WORKERS.dump_json(self.task_workers(record)).decode(),
        }, final

    def workers(
        self,
        record: RunRecord,
        task_id: str,
        pods: list[Placement] | None = None,
    ) -> list[WorkerView]:
        """The workers of a task, sorted by id; 404 for an unknown task.

        Args:
            record: The record of the run.
            task_id: The task.
            pods: The live pods of the run (`live_pods`), listed when None.

        Returns:
            A view per worker of its reports or its pod.
        """
        task_dir = self.task_dir(record, task_id)
        reports: dict[str, dict[int, WorkerReport]] = {}
        for path in sorted((task_dir / WORKERS_DIR).glob("*.json")):
            try:
                report = WorkerReport.from_json(path.read_text())
            except (OSError, ValueError, TypeError) as error:
                logger.warning("report %s of run %s: %s", path.name, record.id, error)
                continue
            reports.setdefault(report.worker, {})[attempt_of(path.name)] = report
        live: dict[str, Placement] = {}
        for p in self.live_pods(record) if pods is None else pods:
            if p.worker is None or _task_of(p.dag_task) != task_id:
                continue
            # of two pods of a worker, the one of the later attempt
            seen = live.get(p.worker)
            if seen is None or _newer(p, seen):
                live[p.worker] = p
        units = record.plans.get(task_id, {}).get("units")
        claims: dict[str, list[int]] = {}
        if units is not None and (task_dir / UNITS_DIR).is_dir():
            claims = Ledger(task_dir / UNITS_DIR, units).claims()
        done = _units_by_worker(task_dir / PROGRESS_FILE)
        views = []
        for worker in sorted(reports.keys() | live.keys()):
            attempts = reports.get(worker, {})
            reported = max(attempts, default=-1)
            last = attempts.get(reported)
            oom = last is not None and is_oom(last, reported, record.oom_kills)
            pod = live.get(worker)
            # a worker reports in `finally`, also when it was evicted: a pod of an
            # attempt without a report is a retry which waits or runs, and a pod of
            # no known attempt counts as newer than every report
            state: Literal["running", "done", "failed"]
            if pod is not None and pod.attempt not in attempts:
                state = "running"
                node = pod.node  # None while unbound, never an earlier node
                current = reported + 1 if pod.attempt is None else pod.attempt
            else:
                state = (
                    "failed" if oom or (last is not None and last.failed) else "done"
                )
                node = last.node if last is not None and last.node else None
                current = reported
            views.append(
                WorkerView(
                    worker=worker,
                    node=node,
                    state=state,
                    attempts=max(current, reported) + 1,
                    processes=last.processes if last else None,
                    units_done=len(done.get(worker, ())),
                    units_claimed=len(claims.get(worker, [])),
                    peak_memory_gb=_gb(last.peak_memory_bytes if last else None),
                    memory_limit_gb=_gb(last.memory_limit_bytes if last else None),
                    oom_killed=oom,
                )
            )
        return views

    # removal

    def delete(self, run_id: str) -> CleanupResult:
        """Remove an ended run; 409 for a run which has not ended."""
        trash = self._trash(run_id, check=True)
        if trash is None:
            raise HTTPException(404, f"unknown run {run_id!r}")
        freed = freed_bytes([trash])
        shutil.rmtree(trash)
        logger.info("run %s deleted", run_id)
        return CleanupResult(
            runs=[run_id], snapshots=[], bytes_freed=freed, dry_run=False
        )

    def _trash(self, run_id: str, check: bool = False) -> Path | None:
        """Move an ended run out of the runs, to remove it without the lock.

        Returns:
            The directory it was moved to, None when the run is gone or has not
            ended and `check` is false.

        Raises:
            HTTPException: 409 when `check` is set and the run has not ended.
        """
        with self.controller.lock:
            try:
                record = self.store.read(run_id)
            except KeyError:
                return None
            if record.state not in TERMINAL_RUN_STATES:
                if check:
                    raise HTTPException(
                        409, f"run {run_id} is {record.state}, not ended"
                    )
                return None
            if _pending(record):
                if check:
                    raise HTTPException(
                        409,
                        f"run {run_id} still has to release its node or cancel its "
                        "workflow",
                    )
                return None
            trash = self.store.root / "runs" / f"{TRASH_PREFIX}{run_id}-{os.getpid()}"
            os.rename(self.store.run_dir(run_id), trash)
            self.store.forget(run_id)
        return trash

    def _unreferenced_snapshots(
        self, referenced: set[str], cutoff: datetime
    ) -> list[Path]:
        """The snapshots older than `cutoff` which no kept run references.

        The target of `latest` and snapshots younger than `SNAPSHOT_GRACE_S` stay,
        since a client may be submitting them.
        """
        root = self.settings.store / "snapshots"
        if not root.is_dir():
            return []
        young = datetime.now(UTC).timestamp() - SNAPSHOT_GRACE_S
        found: list[Path] = []
        for parent in sorted(p for p in root.iterdir() if p.is_dir()):
            latest = parent / LATEST_LINK
            target = os.readlink(latest) if latest.is_symlink() else None
            for entry in sorted(parent.iterdir()):
                if (
                    entry.name in (LATEST_LINK, target)
                    or entry.name.startswith(".")
                    or entry.is_symlink()
                    or not entry.is_dir()
                ):
                    continue
                st = entry.stat()
                if (
                    entry.relative_to(self.settings.store).as_posix() in referenced
                    or st.st_mtime >= cutoff.timestamp()
                    or st.st_ctime >= young
                ):
                    continue
                found.append(entry)
        return found

    def cleanup(self, request: CleanupRequest) -> CleanupResult:
        """Remove ended runs and the snapshots no remaining run references."""
        cutoff = datetime.now(UTC) - timedelta(days=request.older_than_days)
        runs = self.store.index.runs()
        chosen = [
            r.summary.id
            for r in runs
            if r.summary.state in TERMINAL_RUN_STATES
            and (r.summary.finished or r.summary.created) <= cutoff
            and (request.group is None or r.summary.group == request.group)
            and (not request.failed_only or r.summary.state == RunState.FAILED)
            and not r.pending
        ]
        referenced = {
            s for r in runs if r.summary.id not in chosen for s in r.snapshots
        }
        snapshots = self._unreferenced_snapshots(referenced, cutoff)
        patches = [
            p
            for s in snapshots
            for p in (s.with_name(f"{s.name}.patch"), manifest_path(s))
            if p.is_file()
        ]
        if request.dry_run:
            runs = [self.store.run_dir(run_id) for run_id in chosen]
        else:
            # an ended run does not change, so moving it under the lock suffices
            moved = {run_id: self._trash(run_id) for run_id in chosen}
            chosen = [run_id for run_id, path in moved.items() if path is not None]
            runs = [path for path in moved.values() if path is not None]
            runs += [  # left by an interrupted removal
                p
                for p in (self.store.root / "runs").glob(f"{TRASH_PREFIX}*")
                if p not in runs
            ]
        paths = runs + snapshots + patches
        freed = freed_bytes(paths)
        if not request.dry_run:
            for path in paths:
                if path.is_dir():
                    shutil.rmtree(path)
                else:
                    path.unlink(missing_ok=True)
            logger.info(
                "cleanup removed %d runs and %d snapshots", len(chosen), len(snapshots)
            )
        return CleanupResult(
            runs=sorted(chosen),
            snapshots=[
                s.relative_to(self.settings.store).as_posix() for s in snapshots
            ],
            bytes_freed=freed,
            dry_run=request.dry_run,
        )

    def usage(self) -> Usage:
        """The bytes of every run and every group."""
        runs: dict[str, int] = {}
        groups: dict[str, int] = {}
        for run in self.store.index.runs():
            size = disk_usage(self.store.run_dir(run.summary.id))
            runs[run.summary.id] = size
            group = run.summary.group or ""
            groups[group] = groups.get(group, 0) + size
        return Usage(runs=runs, groups=groups)


EVENTS_MAX_RUNS = 200
KEEP_ALIVE_S = 15.0
_RUN_ITEMS = TypeAdapter(list[RunItem])
_SERVERS = TypeAdapter(list[ServerUsage])
_PROGRESS = TypeAdapter(dict[str, TaskProgress])
_WORKERS = TypeAdapter(dict[str, list[WorkerView]])


def _sse(event: str, data: str) -> str:
    """One server-sent event; `data` is a single line of JSON."""
    return f"event: {event}\ndata: {data}\n\n"


async def _stream(
    request: Request,
    settings: ServiceSettings,
    compute: Callable[[], tuple[dict[str, str], bool]],
) -> AsyncGenerator[str]:
    """Send the events `compute` returns at the start and whenever they change.

    Args:
        request: The request, whose disconnect ends the stream.
        settings: The settings, `events_poll_s` and `events_max_s`.
        compute: Returns the JSON text of every event by name and whether the
            stream is complete after them; it runs in a thread.

    Yields:
        The events changed since the last check, and a keep-alive comment after
        `KEEP_ALIVE_S` seconds without one. The stream ends when it is complete,
        after `events_max_s` seconds or on a disconnect.
    """
    started = last_sent = time.monotonic()
    sent: dict[str, str] = {}
    while True:
        try:
            payloads, complete = await asyncio.to_thread(compute)
        except HTTPException as error:
            logger.debug("an event stream ends: %s", error.detail)
            return
        except Exception:
            logger.warning(
                "an event stream ends, its state cannot be read", exc_info=True
            )
            return
        for event, data in payloads.items():
            if sent.get(event) != data:
                sent[event] = data
                last_sent = time.monotonic()
                yield _sse(event, data)
        if complete or time.monotonic() - started >= settings.events_max_s:
            return
        if time.monotonic() - last_sent >= KEEP_ALIVE_S:
            last_sent = time.monotonic()
            yield ": keep-alive\n\n"
        await asyncio.sleep(settings.events_poll_s)
        if await request.is_disconnected():
            return


def _event_response(stream: AsyncGenerator[str]) -> StreamingResponse:
    """The response of an event stream: no caching, and no buffering by a proxy.

    Args:
        stream: The events, e.g. of `_stream`.

    Returns:
        A streaming response of `text/event-stream`.
    """
    return StreamingResponse(
        stream,
        media_type="text/event-stream",
        headers={"Cache-Control": "no-cache", "X-Accel-Buffering": "no"},
    )


async def _control(controller: Controller, poll_s: float) -> None:
    """Recover, then reconcile every `poll_s` seconds in a thread, off the event loop.

    A failure is logged and the loop continues; a recovery which failed is tried
    again at the next poll.
    """
    recovered = False
    while True:
        if not recovered:
            try:
                await asyncio.to_thread(controller.recover)
                recovered = True
            except Exception:
                logger.exception("the recovery of the controller failed")
        try:
            await asyncio.to_thread(controller.reconcile)
        except Exception:
            logger.exception("the reconciliation failed")
        await asyncio.to_thread(controller.wait_for_wake, poll_s)


def create_app(
    settings: ServiceSettings,
    backend: Backend,
    types: dict[str, TaskType] | None = None,
) -> FastAPI:
    """Create the app of the service.

    Args:
        settings: The settings.
        backend: The backend the workflows run on.
        types: The task types by name, the ones of the entry points by default.

    Returns:
        The app; its lifespan runs the controller every `settings.poll_s` seconds.
    """
    service = _Service(settings, backend, types or load_task_types())
    backend.subscribe(service.controller.wake)
    bearer = HTTPBearer(auto_error=False)

    def identity(
        credentials: Annotated[HTTPAuthorizationCredentials | None, Depends(bearer)],
    ) -> Identity:
        found = (
            None
            if credentials is None
            else authenticate(service.tokens, credentials.credentials)
        )
        if found is None:
            raise HTTPException(
                401, "a valid bearer token is required", {"WWW-Authenticate": "Bearer"}
            )
        return found

    @asynccontextmanager
    async def lifespan(_: FastAPI) -> AsyncGenerator[None]:
        task = asyncio.create_task(_control(service.controller, settings.poll_s))
        try:
            yield
        finally:
            task.cancel()
            service.controller.wake()  # frees the thread of the wait
            with suppress(asyncio.CancelledError):
                await task
            await asyncio.to_thread(service.controller.close)

    # no documentation routes: they would answer without a token
    app = FastAPI(
        title="simrun",
        lifespan=lifespan,
        dependencies=[Depends(identity)],
        docs_url=None,
        redoc_url=None,
        openapi_url=None,
    )
    app.state.settings = settings
    app.state.backend = backend
    app.state.controller = service.controller
    app.state.service = service
    Caller = Annotated[Identity, Depends(identity)]

    @app.post("/validate")
    def validate(body: Annotated[dict[str, Any], Body()]) -> ValidationResult:
        try:
            workflow = Workflow.model_validate(body)
        except ValidationError as error:
            return ValidationResult(ok=False, errors=_errors(error))
        errors = validate_workflow(workflow, service.types)
        return ValidationResult(ok=not errors, errors=errors)

    @app.get("/task-types")
    def task_types() -> list[TaskTypeView]:
        return [TaskTypeView.of(service.types[name]) for name in sorted(service.types)]

    @app.get("/task-types/manifests")
    def task_type_manifests() -> list[dict[str, Any]]:
        return [manifest_of(service.types[name]) for name in sorted(service.types)]

    @app.get(
        "/task-types/{name}/modules/{file:path}",
        response_class=Response,
        responses=MODULE_RESPONSES,
    )
    def task_type_module(name: str, file: str) -> Response:
        """The WebAssembly module of a `wasm` implementation of a task type.

        The python task types have none, so every request is a 404; the Rust
        service serves the modules its manifests name.
        """
        raise HTTPException(404, f"task type {name!r} has no module {file!r}")

    @app.get("/backends")
    def backends() -> list[BackendView]:
        """The backends which run the runs of the service."""
        return [BackendView(name=backend.name, kind=backend.kind)]

    @app.post("/workflows/yaml", response_class=PlainTextResponse)
    def workflow_to_yaml(workflow: Workflow) -> str:
        return workflow_yaml(workflow)

    def own_edit(session_id: str, caller: Identity, owned: bool = True) -> EditSession:
        """The session, 404 when unknown, 403 when `owned` and not the caller's."""
        try:
            session = service.edits.read(session_id)
        except KeyError:
            raise HTTPException(404, f"unknown edit session {session_id}") from None
        if owned and session.owner != caller.owner:
            raise HTTPException(403, "only the owner of the session may do this")
        return session

    def answer_or_session(
        session_id: str, request_id: str
    ) -> tuple[EditResult | None, EditSession]:
        """The answer to a request, none while there is none, and its session.

        The session is read first: the command posts a result before it closes, so
        a session read as closed and no result means no answer will come.
        """
        try:
            session = service.edits.read(session_id)
        except KeyError:
            raise HTTPException(404, "the edit session is gone") from None
        return service.edits.result(session_id, request_id), session

    async def ask(session_id: str, request_id: str) -> EditResult:
        """Wait for the answer of the command to a request, then drop the request.

        A 503 when the command does not answer within `EDIT_WAIT_S`, and as soon as
        the session is no longer connected (the command closed it or went away).
        """
        loop = asyncio.get_running_loop()
        deadline = loop.time() + EDIT_WAIT_S
        try:
            while True:
                result, session = await asyncio.to_thread(
                    answer_or_session, session_id, request_id
                )
                remaining = deadline - loop.time()
                if result is not None:
                    return result
                if not session.connected:
                    raise HTTPException(503, NOT_CONNECTED)
                if remaining <= 0:
                    raise HTTPException(
                        503, "the machine of the session did not answer"
                    )
                await asyncio.sleep(min(WAIT_POLL_S, remaining))
        finally:
            await asyncio.to_thread(service.edits.drop_request, session_id, request_id)

    def refused(result: EditResult) -> HTTPException:
        """The error of a refusal of the command.

        A conflict (409) and a refusal of the workflow (422) go to the browser as
        they are; any other status is the command's trouble with the service, a
        502 with its detail.
        """
        status = result.status if result.status in (409, 422) else 502
        return HTTPException(status, result.detail)

    @app.post("/edits", status_code=201)
    def open_edit(body: OpenEdit, caller: Caller) -> EditSession:
        return service.edits.open(caller, body)

    @app.get("/edits")
    def list_edits(caller: Caller) -> list[EditSession]:
        return service.edits.list(caller.owner)

    @app.get("/edits/{session_id}")
    def get_edit(session_id: str, caller: Caller) -> EditSession:
        return own_edit(session_id, caller, owned=False)

    @app.put("/edits/{session_id}/state")
    def put_edit_state(
        session_id: str, state: EditState, caller: Caller
    ) -> EditSession:
        own_edit(session_id, caller)
        return service.edits.update(session_id, state)

    @app.post("/edits/{session_id}/close")
    def close_edit(session_id: str, caller: Caller) -> EditSession:
        own_edit(session_id, caller)
        return service.edits.close(session_id)

    @app.get("/edits/{session_id}/requests")
    async def edit_requests(
        session_id: str,
        request: Request,
        caller: Caller,
        timeout: Annotated[float, Query(ge=0, le=EDIT_POLL_MAX_S)] = 20.0,
    ) -> list[EditRequest]:
        await asyncio.to_thread(own_edit, session_id, caller)
        await asyncio.to_thread(service.edits.seen, session_id)
        loop = asyncio.get_running_loop()
        deadline = loop.time() + timeout
        while True:
            found = await asyncio.to_thread(service.edits.requests, session_id)
            remaining = deadline - loop.time()
            if await request.is_disconnected():
                return found  # the command went away: no `seen`
            if found or remaining <= 0:
                await asyncio.to_thread(service.edits.seen, session_id)
                return found
            await asyncio.sleep(min(WAIT_POLL_S, remaining))

    @app.post("/edits/{session_id}/requests/{request_id}/result", status_code=204)
    def edit_result(
        session_id: str, request_id: str, result: EditResult, caller: Caller
    ) -> None:
        own_edit(session_id, caller)
        try:
            service.edits.answer(session_id, request_id, result)
        except KeyError:
            raise HTTPException(404, f"unknown request {request_id}") from None

    @app.post("/edits/{session_id}/save")
    async def save_edit(session_id: str, body: SaveBody, caller: Caller) -> EditSession:
        session = await asyncio.to_thread(own_edit, session_id, caller)
        if not session.connected:
            raise HTTPException(503, NOT_CONNECTED)
        request = await asyncio.to_thread(
            lambda: service.edits.add_request(
                session_id,
                "save",
                body.workflow,
                base=body.base,
                force=body.force,
            )
        )
        result = await ask(session_id, request.id)
        if not result.ok:
            raise refused(result)
        return await asyncio.to_thread(
            service.edits.saved,
            session_id,
            body.workflow,
            result.file_sha256,
        )

    @app.post("/edits/{session_id}/run")
    async def run_edit(session_id: str, body: RunBody, caller: Caller) -> RunSummary:
        session = await asyncio.to_thread(own_edit, session_id, caller)
        if not session.connected:
            raise HTTPException(503, NOT_CONNECTED)
        request = await asyncio.to_thread(
            lambda: service.edits.add_request(
                session_id,
                "run",
                body.workflow,
                group=body.group,
                split=body.split,
                reserve=body.reserve,
            )
        )
        result = await ask(session_id, request.id)
        if not result.ok:
            raise refused(result)
        if result.run is None:
            raise HTTPException(502, "the machine of the session sent no run")
        return result.run

    @app.get("/edits/{session_id}/events")
    def edit_events(
        session_id: str, request: Request, caller: Caller
    ) -> StreamingResponse:
        own_edit(session_id, caller, owned=False)

        def compute() -> tuple[dict[str, str], bool]:
            try:
                session = service.edits.read(session_id)
            except KeyError:
                raise HTTPException(404, "the edit session is gone") from None
            return {"edit": session.model_dump_json()}, False

        return _event_response(_stream(request, settings, compute))

    @app.post("/snapshots/{name}/missing", openapi_extra=FILE_LIST_BODY)
    async def snapshot_missing(name: str, request: Request) -> list[str]:
        """The paths of the files whose content the store lacks.

        The body is the list of the `FileEntry` of a scan. The files whose content
        the latest snapshot of `name` has are linked to it by the upload; the
        client sends the others. 422 for a name or a path which is not one of a
        tree, 413 for a list above `FILE_LIST_MAX_BYTES`.
        """
        try:
            check_name(name)
        except SnapshotError as error:
            raise HTTPException(422, str(error)) from error
        body = bytearray()
        async for chunk in _bounded(request, FILE_LIST_MAX_BYTES):
            body += chunk
        try:
            files = FILE_LIST.validate_json(body)
            check_files(files)
        except (ValidationError, SnapshotError) as error:
            raise HTTPException(422, str(error)) from error
        return await asyncio.to_thread(missing, settings.store, name, files)

    @app.post("/snapshots/{name}", openapi_extra=SNAPSHOT_UPLOAD_BODY)
    async def snapshot_upload(name: str, request: Request) -> SourceProvenance:
        """Write a snapshot from a scan and a tar of the files the store lacks.

        The multipart body has `scan`, the `Scan` as JSON, and `files`, the tar.
        422 for a name, a path, a member or a hash which is not the one of a tree,
        409 for a file whose content neither the tar nor the store has (ask again
        which are missing), 413 for a body above `max_upload_bytes`.
        """
        try:
            check_name(name)
        except SnapshotError as error:
            raise HTTPException(422, str(error)) from error
        form = await _read_upload(request, settings.max_upload_bytes)
        try:
            scan_part, files_part = form.get("scan"), form.get("files")
            if not isinstance(files_part, UploadFile) or scan_part is None:
                raise HTTPException(422, "the body needs the parts scan and files")
            raw = (
                await scan_part.read()
                if isinstance(scan_part, UploadFile)
                else scan_part
            )
            try:
                scan = Scan.model_validate_json(raw)
                check_scan(scan)
                return await asyncio.to_thread(
                    upload, settings.store, name, scan, files_part.file
                )
            except (ValidationError, SnapshotError) as error:
                raise HTTPException(422, str(error)) from error
            except MissingContent as error:
                raise HTTPException(409, str(error)) from error
        finally:
            await form.close()

    @app.post("/estimate/context")
    def estimate_context(
        request: EstimateContextRequest, caller: Caller
    ) -> EstimateContext:
        service._check_sources(request.sources)
        model = request.sources[0].name if request.sources else ""
        observed = service.resources.observations_of_model(model)
        return EstimateContext(
            priority=priority_of(caller, settings.owner),
            nodes=[NodeView(**dataclasses.asdict(n)) for n in backend.nodes()],
            pod_start_s=settings.cluster.pod_start_s,
            extra_workers=backend.extra_workers,
            model=model,
            observations=[
                KeyObservations(
                    task_type=key.task_type, variant=key.variant, observations=rows
                )
                for key, rows in observed.items()
            ],
        )

    @app.post("/estimate")
    def estimate(request: SubmitRequest, caller: Caller) -> dict[str, TaskEstimate]:
        priority = priority_of(caller, settings.owner)
        result: dict[str, TaskEstimate] = {}
        for task_id, (resources, plan) in service.plan(request, priority).items():
            seconds = None
            if resources.seconds_per_unit is not None and plan.units is not None:
                slots = plan.pods * plan.shape.processes
                # a task without units has no rounds (its pod has no processes)
                rounds = -(-plan.units // slots) if slots else 0
                seconds = resources.seconds_per_unit * rounds
            result[task_id] = TaskEstimate(
                resources=resources, plan=plan, seconds=seconds
            )
        return result

    @app.post("/runs", status_code=201)
    def submit(request: SubmitRequest, caller: Caller) -> RunSummary:
        return RunSummary.of(service.submit(request, caller))

    @app.post("/runs/import", status_code=201, openapi_extra=RUN_ARCHIVE_BODY)
    async def import_run(request: Request, caller: Caller) -> RunSummary:
        """Take a run computed elsewhere, e.g. in the browser, into the store.

        The body is an uncompressed tar (`application/x-tar`) of `run.json` and the
        directories of the tasks, see `simrun.service.run_import`. The run gets the
        identity of the caller, has no workflow and is not followed by the
        controller. 413 for a body above `max_upload_bytes`, 422 for one which is
        not the archive of a run which ended, 409 for a run the store has.
        """
        chunks = _bounded(request, settings.max_upload_bytes)
        media_type = request.headers.get("content-type", "").split(";")[0]
        if media_type.strip().lower() != TAR_MEDIA_TYPE:
            raise HTTPException(422, f"the body is not {TAR_MEDIA_TYPE}")
        runs = settings.store / "runs"
        runs.mkdir(parents=True, exist_ok=True)
        work = Path(tempfile.mkdtemp(prefix=IMPORT_PREFIX, dir=runs))
        try:
            archive = work / "archive.tar"
            with archive.open("wb") as file:
                async for chunk in chunks:
                    file.write(chunk)
            record = await asyncio.to_thread(service.import_run, archive, work, caller)
        finally:
            await asyncio.to_thread(shutil.rmtree, work, True)
        return RunSummary.of(record)

    @app.get("/me")
    def me(caller: Caller) -> Identity:
        return caller

    @app.get("/servers")
    def servers() -> list[ServerUsage]:
        return service.servers()

    @app.get("/events")
    def events(
        request: Request,
        group: str | None = None,
        owner: str | None = None,
        agent: str | None = None,
        state: RunState | None = None,
    ) -> StreamingResponse:
        def compute() -> tuple[dict[str, str], bool]:
            runs = service.run_items(group, owner, agent, state, EVENTS_MAX_RUNS)
            return {
                "runs": _RUN_ITEMS.dump_json(runs).decode(),
                "servers": _SERVERS.dump_json(service.servers()).decode(),
            }, False

        return _event_response(_stream(request, settings, compute))

    @app.get("/runs/{run_id}/events")
    def run_events(run_id: str, request: Request) -> StreamingResponse:
        service.read(run_id)  # 404 before the stream starts

        def compute() -> tuple[dict[str, str], bool]:
            return service.run_state(service.read(run_id))

        return _event_response(_stream(request, settings, compute))

    @app.get("/runs/{run_id}/tasks/{task_id}/workers")
    def workers(run_id: str, task_id: str) -> list[WorkerView]:
        return service.workers(service.read(run_id), task_id)

    @app.get("/runs")
    def list_runs(
        group: str | None = None,
        owner: str | None = None,
        agent: str | None = None,
        state: RunState | None = None,
    ) -> list[RunSummary]:
        runs = service.store.index.runs(group, owner, agent, state)
        return [r.summary for r in runs]

    @app.get("/runs/{run_id}")
    def get_run(run_id: str) -> RunRecord:
        return service.read(run_id)

    @app.get("/runs/{run_id}/wait")
    async def wait(
        run_id: str,
        timeout: Annotated[float, Query(ge=0, le=WAIT_MAX_S)] = 60.0,
    ) -> RunSummary:
        loop = asyncio.get_running_loop()
        deadline = loop.time() + timeout
        while True:
            record = await asyncio.to_thread(service.read, run_id)
            remaining = deadline - loop.time()
            if record.state in TERMINAL_RUN_STATES or remaining <= 0:
                return RunSummary.of(record)
            await asyncio.sleep(min(WAIT_POLL_S, remaining))

    @app.get("/runs/{run_id}/progress")
    def progress(run_id: str) -> dict[str, TaskProgress]:
        return service.progress(service.read(run_id))

    @app.get("/runs/{run_id}/logs/{task_id}", response_class=PlainTextResponse)
    def logs(
        run_id: str,
        task_id: str,
        tail_lines: Annotated[int, Query(ge=0)] = DEFAULT_TAIL_LINES,
    ) -> str:
        """The logs of the pods of a task, the last `tail_lines` of each (0: all).

        The logs kept in the store once the task was final, else the ones of its
        live pods.
        """
        record = service.read(run_id)
        task_dir = service.task_dir(record, task_id)
        lines = tail_lines or None
        found = read_kept(task_dir, lines)
        if found is None:
            if record.backend_name is None:
                raise HTTPException(409, f"run {run_id} has no workflow")
            found = backend.logs(record.backend_name, task_id, lines)
        return render(found)

    @app.get("/runs/{run_id}/outputs/{task_id}")
    def outputs(run_id: str, task_id: str) -> list[OutputFile]:
        return service.outputs(service.read(run_id), task_id)

    @app.get("/runs/{run_id}/outputs/{task_id}/file")
    def output_file(run_id: str, task_id: str, path: str) -> FileResponse:
        """The bytes of an output file; 404 for a path outside the output directory."""
        file = service.output_file(service.read(run_id), task_id, path)
        return FileResponse(file, media_type="application/octet-stream")

    @app.get("/runs/{run_id}/outputs/{task_id}/archive")
    def output_archive(run_id: str, task_id: str) -> StreamingResponse:
        """The output directory of a task as a tar, without the marker of a merge."""
        chunks = service.output_archive(service.read(run_id), task_id)
        return StreamingResponse(
            chunks,
            media_type="application/x-tar",
            headers={
                "Content-Disposition": f'attachment; filename="{run_id}-{task_id}.tar"'
            },
        )

    @app.post("/runs/{run_id}/cancel")
    def cancel(run_id: str) -> RunSummary:
        try:
            return RunSummary.of(service.controller.cancel(run_id))
        except KeyError:
            raise HTTPException(404, f"unknown run {run_id!r}") from None
        except ValueError as error:
            raise HTTPException(409, str(error)) from error

    @app.delete("/runs/{run_id}")
    def delete(run_id: str) -> CleanupResult:
        return service.delete(run_id)

    @app.post("/cleanup")
    def cleanup(request: CleanupRequest) -> CleanupResult:
        return service.cleanup(request)

    @app.get("/usage")
    def usage() -> Usage:
        return service.usage()

    @app.post("/compare")
    def compare(request: CompareRequest) -> CompareTable:
        try:
            return compare_runs(service.store, request.runs)
        except KeyError as error:
            raise HTTPException(404, f"unknown run {error.args[0]!r}") from None

    if settings.web is not None:
        # the dependencies of the app apply to its routes only, not to a mount
        app.mount(
            "/ui", IsolatedStaticFiles(directory=settings.web, html=True), name="ui"
        )

    return app


# the headers which make the page of the web app cross-origin isolated: a unit
# which sleeps in a web worker of the browser backend waits with `Atomics.wait`
# on a `SharedArrayBuffer`, which only an isolated page has
ISOLATION_HEADERS = {
    "Cross-Origin-Opener-Policy": "same-origin",
    "Cross-Origin-Embedder-Policy": "require-corp",
}


class IsolatedStaticFiles(StaticFiles):
    """The files of the web app, served with the headers of cross-origin isolation."""

    async def get_response(self, path: str, scope: Scope) -> Response:
        """The response of a file, with `ISOLATION_HEADERS`.

        Args:
            path: The path of the file below the directory.
            scope: The ASGI scope of the request.

        Returns:
            The response of `StaticFiles`, with the headers.
        """
        response = await super().get_response(path, scope)
        response.headers.update(ISOLATION_HEADERS)
        return response


def openapi_document() -> dict[str, Any]:
    """The OpenAPI document of the service, the input of the types of the frontend.

    The app is created on a fake backend in a temporary directory; the routes do not
    depend on either, so the document is the same on every machine.
    """
    from simrun.testing import FakeBackend

    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        (root / "tokens.yaml").write_text("{}\n")
        settings = ServiceSettings(
            store=root / "store",
            db=root / "db" / "resources.sqlite",
            tokens=root / "tokens.yaml",
            owner="owner",
            cluster=ClusterConfig(registry="localhost:5000"),
            web=None,
        )
        app = create_app(settings, FakeBackend(), {"command": COMMAND})
        document = app.openapi()
    # the models only the event streams send have no response schema in the routes
    schemas = document.setdefault("components", {}).setdefault("schemas", {})
    for model in (RunItem,):
        schema = model.model_json_schema(ref_template="#/components/schemas/{model}")
        schemas.update(schema.pop("$defs", {}) | {model.__name__: schema})
    return json.loads(json.dumps(document))


def load_settings(path: Path) -> ServiceSettings:
    """Read the settings of the service from a YAML file."""
    return ServiceSettings.model_validate(yaml.safe_load(path.read_text()))


def serve() -> FastAPI:
    """The app of the settings in the YAML file named by `SIMRUN_CONFIG`.

    The backend is the `backend` of the settings, a `module:callable` called without
    arguments.

    Raises:
        RuntimeError: `SIMRUN_CONFIG` or the backend is not set.
    """
    path = os.environ.get(CONFIG_ENV)
    if not path:
        raise RuntimeError(f"{CONFIG_ENV} must name the YAML file of the settings")
    settings = load_settings(Path(path))
    if settings.backend is None:
        raise RuntimeError(f"{path}: no backend is configured")
    return create_app(settings, resolve(settings.backend)())
