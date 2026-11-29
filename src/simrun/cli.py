"""The command line of simrun: submit, follow and compare runs.

Every command prints the detail of a refusal of the service to stderr and exits 1;
`--json` prints machine-readable JSON instead of tables.
"""

import json
import os
import signal
import sys
import threading
import time
from collections.abc import Callable, Sequence
from functools import wraps
from pathlib import Path
from typing import Annotated, Any, NoReturn

import click
import httpx
import typer
import uvicorn
from pydantic import BaseModel
from rich import box
from rich.console import Console
from rich.live import Live
from rich.table import Column, Table

from simrun import worker
from simrun.client import Client, ClientError
from simrun.edit import run_edit
from simrun.local import (
    EXIT_RUNNING,
    LOCAL_DIR,
    SERVICE_FILE,
    LocalService,
    ServiceRunning,
    rust_service,
    rust_service_argv,
    serve_local,
    stop_local,
    web_dir,
)
from simrun.service.app import RunSummary, TaskProgress
from simrun.service.logs import DEFAULT_TAIL_LINES
from simrun.store import RunRecord, RunState, TaskState
from simrun.workflow import SplitMode

app = typer.Typer(help="Submit and follow simulation workflows.", no_args_is_help=True)
console = Console()

AS_JSON = Annotated[bool, typer.Option("--json", help="Print JSON.")]
WORKFLOW = Annotated[Path, typer.Argument(help="The workflow YAML file.")]
SOURCE = Annotated[
    list[str] | None,
    typer.Option("--source", help="A source as NAME=PATH, the model first."),
]
GROUP = Annotated[str | None, typer.Option(help="Group of the run, e.g. a study.")]
SINGLE_SERVER = Annotated[
    bool, typer.Option("--single-server", help="Place the pieces on one server.")
]
LOCAL = Annotated[
    bool,
    typer.Option(
        "--local",
        help=f"Use the local service of the current directory ({LOCAL_DIR}/), "
        "started if none runs, instead of SIMRUN_URL.",
    ),
]
RESERVE = Annotated[str | None, typer.Option(help="A node to reserve for the run.")]
SNAPSHOT = Annotated[
    bool,
    typer.Option(
        "--snapshot",
        help="With --local: copy and install the sources as on the cluster, "
        "instead of recording their provenance only.",
    ),
]

EXIT_FAILED = 1
EXIT_TIMEOUT = 2


def make_client() -> Client:
    """The client of the environment (`SIMRUN_URL`, `SIMRUN_TOKEN`, `SIMRUN_STORE`)."""
    return Client.from_env()


def _client(local: bool, snapshot: bool = False, docker: bool = False) -> Client:
    """The client of the local service with `local`, else of the environment.

    Raises:
        typer.Exit: With 1 for `snapshot` or `docker` without `local`.
    """
    if snapshot and not local:
        _fail("--snapshot needs --local")
    if docker and not local:
        _fail("--docker needs --local")
    if local:
        return Client.local(Path.cwd(), snapshot=snapshot, warn=_warn)
    return make_client()


def _warn(message: str) -> None:
    typer.echo(message, err=True)


def _fail(message: str) -> NoReturn:
    typer.echo(message, err=True)
    raise typer.Exit(EXIT_FAILED)


def _guarded[**P, R](function: Callable[P, R]) -> Callable[P, R]:
    @wraps(function)
    def run(*args: P.args, **kwargs: P.kwargs) -> R:
        try:
            return function(*args, **kwargs)
        except typer.Exit, click.exceptions.ClickException:
            raise
        except ClientError as error:
            _fail(error.detail)
        except (ValueError, RuntimeError, OSError) as error:
            _fail(str(error))
        except httpx.TransportError as error:
            _fail(f"the service is not reachable: {error}")

    return run


def _json(data: Any) -> None:
    def plain(value: Any) -> Any:
        if isinstance(value, BaseModel):
            return value.model_dump(mode="json")
        if isinstance(value, dict):
            return {k: plain(v) for k, v in value.items()}
        if isinstance(value, list):
            return [plain(v) for v in value]
        return value

    typer.echo(json.dumps(plain(data), indent=2))


def _sources(items: Sequence[str] | None) -> dict[str, Path]:
    sources: dict[str, Path] = {}
    for item in items or []:
        name, sep, path = item.partition("=")
        if not sep or not name or not path:
            _fail(f"--source must be NAME=PATH, got {item!r}")
        if name in sources:
            _fail(f"duplicate source {name!r}")
        sources[name] = Path(path).expanduser()
    return sources


def _table(*columns: str | Column, **options: Any) -> Table:
    """A table of the command line which keeps every value whole on 80 columns.

    A rule under the header instead of a frame and two spaces between the columns;
    a value too long for its column wraps instead of being cut.

    Args:
        columns: The columns, a name for a column which wraps.
        options: Further options of the `Table`, e.g. its title.
    """
    return Table(
        *(Column(c, overflow="fold") if isinstance(c, str) else c for c in columns),
        box=box.SIMPLE_HEAD,
        show_edge=False,
        pad_edge=False,
        padding=(0, 1, 0, 0),
        **options,
    )


def _whole(name: str) -> Column:
    """A column whose values never wrap, e.g. an id or a state."""
    return Column(name, no_wrap=True, overflow="ignore")


def _number(name: str) -> Column:
    """A column of numbers: right-aligned, never wrapped."""
    return Column(name, justify="right", no_wrap=True)


def _runs_table(runs: Sequence[RunSummary]) -> Table:
    """A row per run; the group only when a run has one.

    The id of a run begins with the time of its creation, so the time has no column
    of its own, and the submitter of a run of an agent is the agent (`agent` of the
    record).
    """
    grouped = any(r.group for r in runs)
    columns: list[str | Column] = [_whole("run"), _whole("state")]
    if grouped:
        columns.append("group")
    columns += ["by", _whole("priority")]
    table = _table(*columns)
    for r in runs:
        row = [r.id, r.state.value]
        if grouped:
            row.append(r.group or "")
        row += [r.submitted_by, r.priority.value]
        table.add_row(*row)
    return table


def _exit_for(summary: RunSummary) -> None:
    """Exit 0 for a succeeded run, 1 for a failed or cancelled one, else 2."""
    if summary.state == RunState.SUCCEEDED:
        return
    ended = summary.state in (RunState.FAILED, RunState.CANCELLED)
    raise typer.Exit(EXIT_FAILED if ended else EXIT_TIMEOUT)


class _RunView:
    """The state of the tasks of a run as the waiting shows it."""

    def __init__(self) -> None:
        self.started = time.monotonic()
        self.run: RunRecord | None = None
        self.progress: dict[str, TaskProgress] = {}
        self._since: dict[str, float] = {}
        self._until: dict[str, float] = {}

    def update(self, data: dict[str, Any]) -> None:
        """Take the latest run and progress, and time the tasks."""
        self.run = data.get("run", self.run)
        self.progress = data.get("progress", self.progress)
        now = time.monotonic()
        if self.run is None:
            return
        for task, state in self.run.tasks.items():
            if state not in (TaskState.WAITING, TaskState.QUEUED):
                self._since.setdefault(task, now)
            if state in (TaskState.DONE, TaskState.FAILED, TaskState.SKIPPED):
                self._until.setdefault(task, now)

    def units(self, task: str) -> str:
        """Units done/total of a task, empty for a task without a ledger."""
        counts = self.progress[task].counts if task in self.progress else None
        return f"{counts.done}/{counts.total}" if counts and counts.total else ""

    def elapsed(self, task: str) -> str:
        """Seconds since the task left the queue, empty before."""
        if task not in self._since:
            return ""
        end = self._until.get(task, time.monotonic())
        return f"{end - self._since[task]:.0f} s"

    def table(self) -> Table:
        """A row per task: id, state, units, elapsed."""
        table = _table(
            "task", "state", _number("units"), _number("elapsed"), title=self.title()
        )
        for task, state in (self.run.tasks if self.run else {}).items():
            table.add_row(task, state.value, self.units(task), self.elapsed(task))
        return table

    def title(self) -> str:
        """The run and its state."""
        return f"{self.run.id}: {self.run.state.value}" if self.run else "waiting"

    def lines(self) -> dict[str, str]:
        """One line per task, and the run, for a log."""
        if self.run is None:
            return {}
        lines = {"": f"{self.run.id}: {self.run.state.value}"}
        for task, state in self.run.tasks.items():
            parts = [task, state.value, self.units(task)]
            lines[task] = " ".join(p for p in parts if p)
        return lines


def _follow(
    client: Client, run_id: str, timeout: float | None, as_json: bool
) -> RunSummary:
    """Follow a run to its end, showing it; the summary of the run at the end."""
    view = _RunView()
    if not as_json and console.is_terminal:
        # rendered anew at every refresh, so the elapsed time ticks between events
        with Live(
            console=console, get_renderable=view.table, refresh_per_second=4
        ) as live:
            client.wait_live(run_id, view.update, timeout)
            live.refresh()
    else:
        printed: dict[str, str] = {}

        def log(data: dict[str, Any]) -> None:
            view.update(data)
            if as_json:
                return
            for key, line in view.lines().items():
                if printed.get(key) != line:
                    printed[key] = line
                    console.print(line)

        client.wait_live(run_id, log, timeout)
    if view.run is None:
        return client.wait(run_id, 0)
    return RunSummary.of(view.run)


@app.command()
@_guarded
def submit(
    workflow: WORKFLOW,
    source: SOURCE = None,
    group: GROUP = None,
    single_server: SINGLE_SERVER = False,
    reserve: RESERVE = None,
    local: LOCAL = False,
    docker: Annotated[
        bool,
        typer.Option(
            "--docker",
            help="With --local: run a command task in its image with docker "
            "instead of directly.",
        ),
    ] = False,
    snapshot: SNAPSHOT = False,
    wait_: Annotated[
        bool | None,
        typer.Option(
            "--wait/--no-wait",
            help="Follow the run to its end: exit 0 if it succeeded, 1 if not, 2 "
            "on --timeout. The default with --local, else --no-wait.",
        ),
    ] = None,
    timeout: Annotated[
        float | None, typer.Option(help="With --wait: seconds to wait.")
    ] = None,
    as_json: AS_JSON = False,
) -> None:
    """Snapshot the sources and submit a workflow."""
    split = SplitMode.SINGLE_SERVER if single_server else None
    follow = local if wait_ is None else wait_
    if timeout is not None and not follow:
        _fail("--timeout needs --wait")
    client = _client(local, snapshot, docker)
    summary = client.submit(
        workflow,
        _sources(source),
        group,
        split,
        reserve,
        "docker" if docker else None,
    )
    if not follow:
        if as_json:
            _json(summary)
        else:
            console.print(
                f"submitted [bold]{summary.id}[/bold] ({summary.state.value})"
            )
        return
    if not as_json:
        console.print(f"submitted [bold]{summary.id}[/bold]")
    final = _follow(client, summary.id, timeout, as_json)
    if as_json:
        typer.echo(final.model_dump_json())  # one line, the last
    elif final.message:
        console.print(final.message)
    _exit_for(final)


@app.command()
@_guarded
def wait(
    run: Annotated[str, typer.Argument(help="The run id.")],
    timeout: Annotated[float | None, typer.Option(help="Seconds to wait.")] = None,
    local: LOCAL = False,
    as_json: AS_JSON = False,
) -> None:
    """Wait for a run to end; exit 0 if it succeeded, 1 if not, 2 on timeout."""
    summary = _client(local).wait(run, timeout)
    if as_json:
        _json(summary)
    else:
        console.print(f"{summary.id}: {summary.state.value}")
        if summary.message:
            console.print(summary.message)
    _exit_for(summary)


@app.command()
@_guarded
def outputs(
    run: Annotated[str, typer.Argument(help="The run id.")],
    task: Annotated[str, typer.Argument(help="The task id.")],
    to: Annotated[
        Path | None, typer.Option(help="Extract the files into this directory.")
    ] = None,
    local: LOCAL = False,
    as_json: AS_JSON = False,
) -> None:
    """List the output files of a task, or extract them with --to."""
    client = _client(local)
    if to is not None:
        written = client.output_archive(run, task, to)
        if as_json:
            _json([str(p) for p in written])
        else:
            console.print(f"{len(written)} files into {to}")
        return
    prefix = f"runs/{run}/tasks/{task}/out/"
    files = [(f.path.removeprefix(prefix), f.bytes) for f in client.outputs(run, task)]
    if as_json:
        _json([{"path": path, "bytes": size} for path, size in files])
        return
    table = _table("path", _number("bytes"))
    for path, size in files:
        table.add_row(path, str(size))
    console.print(table)


@app.command()
@_guarded
def status(
    run: Annotated[str, typer.Argument(help="The run id.")],
    local: LOCAL = False,
    as_json: AS_JSON = False,
) -> None:
    """Show the state of a run and its tasks."""
    client = _client(local)
    record = client.status(run)
    progress = client.progress(run)
    if as_json:
        _json({"run": record, "progress": progress})
        return
    console.print(_runs_table([RunSummary.of(record)]))
    if record.message:
        console.print(record.message)
    table = _table("task", "state", _number("done"), _number("total"))
    for task_id, state in record.tasks.items():
        counts = progress[task_id].counts if task_id in progress else None
        done = "" if counts is None else str(counts.done)
        total = "" if counts is None else str(counts.total)
        table.add_row(task_id, state.value, done, total)
    console.print(table)


@app.command("list")
@_guarded
def list_(
    group: GROUP = None,
    agent: Annotated[str | None, typer.Option(help="Only runs of this agent.")] = None,
    state: Annotated[RunState | None, typer.Option(help="Only this state.")] = None,
    owner: Annotated[
        str | None, typer.Option(help="Only runs of this owner and their agents.")
    ] = None,
    local: LOCAL = False,
    as_json: AS_JSON = False,
) -> None:
    """List runs."""
    runs = _client(local).list_runs(group, agent, state, owner)
    if as_json:
        _json(runs)
    else:
        console.print(_runs_table(runs))


@app.command()
@_guarded
def compare(
    runs: Annotated[list[str], typer.Argument(help="The run ids.")],
    local: LOCAL = False,
    as_json: AS_JSON = False,
) -> None:
    """Compare the provenance and the summaries of runs."""
    result = _client(local).compare(runs)
    if as_json:
        _json(result)
        return
    # a column without a value in any run, e.g. `agent` for people, is left out
    columns = [
        c for c in result.columns if any(row.get(c) is not None for row in result.rows)
    ]
    table = _table(*(_whole(c) if c in ("run", "state") else c for c in columns))
    for row in result.rows:
        table.add_row(*("" if row.get(c) is None else str(row[c]) for c in columns))
    console.print(table)


@app.command()
@_guarded
def cancel(
    run: Annotated[str, typer.Argument(help="The run id.")],
    local: LOCAL = False,
    as_json: AS_JSON = False,
) -> None:
    """Cancel a run."""
    summary = _client(local).cancel(run)
    if as_json:
        _json(summary)
    else:
        console.print(f"{summary.id}: {summary.state.value}")


@app.command()
@_guarded
def logs(
    run: Annotated[str, typer.Argument(help="The run id.")],
    task: Annotated[str, typer.Argument(help="The task id.")],
    tail: Annotated[
        int, typer.Option(help="The last lines of every pod, 0 for all of them.")
    ] = DEFAULT_TAIL_LINES,
    local: LOCAL = False,
) -> None:
    """Print the logs of the pods of a task."""
    sys.stdout.write(_client(local).logs(run, task, tail))


@app.command()
@_guarded
def estimate(
    workflow: WORKFLOW,
    source: SOURCE = None,
    single_server: SINGLE_SERVER = False,
    reserve: RESERVE = None,
    local: LOCAL = False,
    as_json: AS_JSON = False,
) -> None:
    """Show the plan and the expected duration of every task of a submission."""
    split = SplitMode.SINGLE_SERVER if single_server else None
    plans = _client(local).estimate(workflow, _sources(source), None, split, reserve)
    if as_json:
        _json(plans)
        return
    table = _table(
        "task",
        _number("pods"),
        _number("cores"),
        _number("memory GiB"),
        _number("units"),
        _number("seconds"),
        "resources",
    )
    for task_id, e in plans.items():
        table.add_row(
            task_id,
            str(e.plan.pods),
            str(e.plan.shape.cores),
            f"{e.plan.shape.memory_gb:g}",
            "" if e.plan.units is None else str(e.plan.units),
            "" if e.seconds is None else f"{e.seconds:.0f}",
            e.resources.source,
        )
    console.print(table)


@app.command()
@_guarded
def cleanup(
    older_than: Annotated[float, typer.Option(help="Days since the run ended.")] = 30,
    group: GROUP = None,
    failed: Annotated[bool, typer.Option(help="Only failed runs.")] = False,
    dry_run: Annotated[bool, typer.Option(help="Remove nothing.")] = False,
    local: LOCAL = False,
    as_json: AS_JSON = False,
) -> None:
    """Remove ended runs and the snapshots nothing refers to."""
    result = _client(local).cleanup(older_than, group, failed, dry_run)
    if as_json:
        _json(result)
        return
    verb = "would remove" if result.dry_run else "removed"
    console.print(
        f"{verb} {len(result.runs)} runs, {len(result.snapshots)} snapshots, "
        f"{result.bytes_freed / 2**30:.2f} GiB"
    )
    for run in result.runs:
        console.print(f"  {run}")


@app.command()
@_guarded
def edit(
    workflow: WORKFLOW,
    source: SOURCE = None,
    group: GROUP = None,
    local: LOCAL = False,
    snapshot: SNAPSHOT = False,
) -> None:
    """Serve the Editor of the web app for a workflow file until stopped.

    Saves of the browser are written into the file, a run snapshots the sources
    again. A missing file is a new workflow. Ctrl-C closes the session and exits,
    a second Ctrl-C exits without waiting for the close. With --local the session
    is on the local service of the current directory.
    """
    client = _client(local, snapshot)
    stop = threading.Event()

    def first_signal(*_: object) -> None:
        # the loop ends and closes the session; a second Ctrl-C interrupts at once
        stop.set()
        signal.signal(signal.SIGINT, signal.default_int_handler)
        signal.signal(signal.SIGTERM, signal.SIG_DFL)

    for number in (signal.SIGINT, signal.SIGTERM):
        signal.signal(number, first_signal)
    try:
        run_edit(client, workflow, _sources(source), group, should_stop=stop.is_set)
    except KeyboardInterrupt:
        console.print("Stopped, the session shows not connected within 30 s")


@app.command()
@_guarded
def usage(local: LOCAL = False, as_json: AS_JSON = False) -> None:
    """Show the bytes of the store per group and run."""
    result = _client(local).usage()
    if as_json:
        _json(result)
        return
    table = _table("group", _number("GiB"))
    for group, size in sorted(result.groups.items(), key=lambda kv: -kv[1]):
        table.add_row(group or "(none)", f"{size / 2**30:.2f}")
    console.print(table)
    runs = _table(_whole("run"), _number("GiB"))
    for run, size in sorted(result.runs.items(), key=lambda kv: -kv[1])[:20]:
        runs.add_row(run, f"{size / 2**30:.2f}")
    console.print(runs)


@app.command()
@_guarded
def serve(
    local: Annotated[
        bool,
        typer.Option(
            "--local",
            help="Run the local service of the current directory, its store in "
            f"{LOCAL_DIR}/, on 127.0.0.1.",
        ),
    ] = False,
    port: Annotated[
        int | None,
        typer.Option(help="The port; a free one for --local, else 8000."),
    ] = None,
    host: Annotated[
        str, typer.Option(help="The address of the configured service.")
    ] = "127.0.0.1",
    idle_exit: Annotated[
        float | None,
        typer.Option(
            "--idle-exit",
            metavar="SECONDS",
            help="With --local: exit after this long without a request and without "
            "a live run.",
        ),
    ] = None,
    stop: Annotated[
        bool,
        typer.Option(
            "--stop",
            help="With --local: stop the service of the current directory, which "
            "cancels its runs, and wait for its end.",
        ),
    ] = False,
) -> None:
    """Run the service until stopped.

    With --local the service of the current directory with the local backend: the
    tasks run as processes on this machine, Ctrl-C cancels the runs; exit 3 when
    the service of the directory runs already. --stop stops it instead. Without,
    the service of the settings named by SIMRUN_CONFIG, as
    `uvicorn --factory simrun.service.app:serve` runs it.
    """
    if not local:
        if idle_exit is not None:
            _fail("--idle-exit needs --local")
        if stop:
            _fail("--stop needs --local")
        uvicorn.run(
            "simrun.service.app:serve",
            factory=True,
            host=host,
            port=8000 if port is None else port,
            timeout_graceful_shutdown=5,
        )
        return
    if host != "127.0.0.1":
        _fail("the local service listens on 127.0.0.1 only")
    if stop:

        def stopping(service: LocalService) -> None:
            typer.echo(
                f"stopping the local service (pid {service.pid}); its runs are "
                f"cancelled and get up to {worker.GRACE_S:.0f} s to end"
            )

        if stop_local(Path.cwd(), stopping=stopping) is None:
            typer.echo(f"no local service runs in {Path.cwd()}")
        else:
            typer.echo("stopped")
        return

    try:
        binary = rust_service()
    except RuntimeError as error:
        _fail(str(error))
    if binary is not None:
        # the process becomes the Rust service: the same pid, signals and output
        sys.stdout.flush()
        sys.stderr.flush()
        argv = rust_service_argv(binary, Path.cwd(), port or 0, idle_exit)
        os.execv(binary, argv)

    def ready(service: LocalService) -> None:
        typer.echo(f"simrun at {service.url}/ui/ (token in {LOCAL_DIR}/{SERVICE_FILE})")
        if web_dir() is None:
            typer.echo("the web app is not built in this installation", err=True)

    try:
        serve_local(Path.cwd(), port or 0, idle_exit, ready, _warn)
    except ServiceRunning as error:
        typer.echo(str(error), err=True)
        raise typer.Exit(EXIT_RUNNING) from None
