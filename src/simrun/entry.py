"""What a command knows of its installation, light to import.

The environment a local service records (`environment`: the python, the version of
simrun and a hash of the task types) and the built web app (`web_dir`). The Rust
command line asks for both with `python -m simrun.entry environment`, which prints
`{"environment": ..., "web": ...}`, unless the variable `SIMRUN_INSTALLATION`
already has them.
"""

import hashlib
import json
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
