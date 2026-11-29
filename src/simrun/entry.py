"""The console scripts and what a command knows of its installation, light to import.

`cli` and `mcp`, the console scripts, run the Rust command line `simrun-cli` and the
Rust MCP server `simrun-mcp-server` of the wheel `simrun-bin` (or of the directory
`SIMRUN_HARNESS_BIN`) when they are installed, and the python ones otherwise or with
`SIMRUN_CLI=python`; `python -m simrun` is always the python command line. A Rust
command gets the python of this process (`SIMRUN_PYTHON`, for the plans of the python
plugins) and `installation()` (`SIMRUN_INSTALLATION`): the environment a local
service records (`environment`: the python, the version of simrun and a hash of the
task types) and the built web app (`web_dir`). A Rust command started otherwise asks
for both with `python -m simrun.entry environment`.
"""

import hashlib
import json
import os
import sys
import tomllib
from importlib.metadata import entry_points
from pathlib import Path
from typing import Any

import simrun

ENTRY_POINT_GROUP = "simrun.task_types"
# the built web app in the wheel, copied by the release
PACKAGE_WEB = Path(simrun.__file__).parent / "web"
# the root of the checkout simrun is imported from, with `frontend/`
CHECKOUT = Path(simrun.__file__).parents[2]
# the variable with what `installation` answers, set for a Rust command
INSTALLATION_ENV = "SIMRUN_INSTALLATION"
# the variable which picks the command line and the MCP server, `python` or `rust`
CLI_ENV = "SIMRUN_CLI"
# the Rust binaries of the console scripts
RUST_CLI = "simrun-cli"
RUST_MCP = "simrun-mcp-server"


def environment() -> dict[str, str]:
    """The environment of this process as a local service records it.

    Returns:
        `python` (the interpreter), `version` (of simrun) and `types`, a hash of the
        entry points of the task types with the names and versions of their
        distributions, so a new, removed or upgraded plugin changes it.
    """
    found = sorted(
        f"{ep.name}={ep.value} {ep.dist.name if ep.dist else ''} "
        f"{ep.dist.version if ep.dist else ''}"
        for ep in entry_points(group=ENTRY_POINT_GROUP)
    )
    digest = hashlib.sha256("\n".join(found).encode()).hexdigest()[:16]
    return {"python": sys.executable, "version": simrun.__version__, "types": digest}


def web_dir() -> Path | None:
    """The built web app: the one in the package, else the one of a checkout.

    Returns:
        `simrun/web` of the installed package if it has an `index.html`, else
        `frontend/dist` of the checkout of simrun it is imported from (a
        `pyproject.toml` of the project simrun beside `frontend/`), else None.
    """
    if (PACKAGE_WEB / "index.html").is_file():
        return PACKAGE_WEB
    checkout = CHECKOUT / "frontend" / "dist"
    if (checkout / "index.html").is_file() and _is_simrun(CHECKOUT / "pyproject.toml"):
        return checkout
    return None


def _is_simrun(pyproject: Path) -> bool:
    """Whether a `pyproject.toml` is the one of simrun."""
    try:
        data = tomllib.loads(pyproject.read_text())
    except OSError, tomllib.TOMLDecodeError, UnicodeDecodeError:
        return False
    project = data.get("project")
    return isinstance(project, dict) and project.get("name") == "simrun"


def installation() -> dict[str, Any]:
    """The environment and the built web app, as the Rust command line reads them."""
    web = web_dir()
    return {"environment": environment(), "web": None if web is None else str(web)}


def rust_binary(name: str) -> Path | None:
    """The Rust binary of a console script, unless `SIMRUN_CLI=python`.

    The Rust one is the default when it is installed (the wheel `simrun-bin`, or the
    directory `SIMRUN_HARNESS_BIN`, see `simrun.worker.harness_bin`); without the
    binaries, and with `SIMRUN_CLI=python`, the console script runs the python one.

    Args:
        name: The binary, `simrun-cli` or `simrun-mcp-server`.

    Returns:
        The binary, None for the python implementation.

    Raises:
        SystemExit: The variable is neither `python` nor `rust`, or the binary is
            missing although `SIMRUN_CLI=rust` or `SIMRUN_HARNESS_BIN` asks for it.
    """
    which = os.environ.get(CLI_ENV) or ""
    if which == "python":
        return None
    if which not in ("", "rust"):
        raise SystemExit(f"{CLI_ENV} is neither python nor rust: {which!r}")
    from simrun import worker  # the lookup of the binaries, not needed before

    directory = worker.harness_bin()
    binary = directory / name if directory is not None else None
    if binary is None or not os.access(binary, os.X_OK):
        if not which and not os.environ.get(worker.HARNESS_BIN_ENV):
            return None  # no binaries: the python implementation
        raise SystemExit(
            f"there is no Rust {name} ({CLI_ENV}={which}, {worker.HARNESS_BIN_ENV}="
            f"{os.environ.get(worker.HARNESS_BIN_ENV)}, the wheel "
            f"{worker.BIN_DISTRIBUTION}: {worker.installed_bin()}); {CLI_ENV}=python "
            "runs the python one"
        )
    return binary


def _hand_over(binary: Path) -> None:
    """Replace this process with a Rust binary with the arguments of the command.

    The binary gets the python of this process and its installation, so it needs
    no python to find them; it does not return.
    """
    os.environ["SIMRUN_PYTHON"] = sys.executable
    os.environ[INSTALLATION_ENV] = json.dumps(installation())
    sys.stdout.flush()
    sys.stderr.flush()
    os.execv(binary, [str(binary), *sys.argv[1:]])


def cli() -> None:
    """The console script `simrun`: the Rust command line, else the python one."""
    binary = rust_binary(RUST_CLI)
    if binary is not None:
        _hand_over(binary)
    from simrun.cli import app

    app(prog_name="simrun")


def mcp() -> None:
    """The console script `simrun-mcp`: the Rust MCP server, else the python one."""
    binary = rust_binary(RUST_MCP)
    if binary is not None:
        _hand_over(binary)
    from simrun.mcp import main as serve

    serve()


def main(argv: list[str] | None = None) -> None:
    """`python -m simrun.entry environment`: print `installation()` as JSON.

    Args:
        argv: The arguments, those of the command line without.
    """
    args = sys.argv[1:] if argv is None else argv
    if args != ["environment"]:
        sys.exit("usage: python -m simrun.entry environment")
    print(json.dumps(installation()))


if __name__ == "__main__":
    main()
