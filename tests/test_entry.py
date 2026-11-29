"""The console scripts `simrun` and `simrun-mcp` run the Rust implementations.

With the binaries (the wheel `simrun-bin`, or `SIMRUN_HARNESS_BIN`) the command
line and the MCP server are the Rust ones, without them and with `SIMRUN_CLI=python`
the python ones; `python -m simrun` is the python command line.
"""

import json
import os
import re
import subprocess
import sys
from pathlib import Path

import pytest

import simrun
from simrun import entry, worker

RUST_BIN = worker.harness_bin()
BUILT = RUST_BIN is not None and (RUST_BIN / entry.RUST_CLI).is_file()
needs_binaries = pytest.mark.skipif(
    not BUILT, reason="the Rust command line is not built: SIMRUN_HARNESS_BIN"
)


def _script(function: str, *args: str, **env: str) -> subprocess.CompletedProcess[str]:
    """Run a console script as its wrapper does, with the variables `env`."""
    code = f"import sys; sys.argv[0] = 'simrun'; from simrun.entry import {function}; {function}()"
    environment = {k: v for k, v in os.environ.items() if k != entry.CLI_ENV} | env
    done = subprocess.run(
        [sys.executable, "-c", code, *args],
        env=environment,
        capture_output=True,
        text=True,
        timeout=120,
        check=False,
    )
    # the styles of a console which colours without a terminal (FORCE_COLOR)
    done.stdout = re.sub(r"\x1b\[[0-9;]*m", "", done.stdout)
    return done


@needs_binaries
def test_simrun_is_the_rust_command_line(service_factory) -> None:
    with service_factory(served=True) as service:
        env = {"SIMRUN_URL": service.base, "SIMRUN_TOKEN": "t-mk"}
        listed = _script("cli", "list", "--json", **env)
        assert listed.returncode == 0, listed.stderr
        assert json.loads(listed.stdout) == []
    rust = _script("cli", "--help")
    assert rust.returncode == 0
    assert "Usage: simrun <COMMAND>" in rust.stdout and "Commands:\n" in rust.stdout
    python = _script("cli", "--help", SIMRUN_CLI="python")
    assert python.returncode == 0
    assert "Usage: simrun [OPTIONS] COMMAND" in python.stdout


def test_simrun_without_the_binaries_is_the_python_one(tmp_path: Path) -> None:
    env = {"SIMRUN_HARNESS_BIN": ""}
    if worker.installed_bin() is not None:
        pytest.skip("the wheel simrun-bin of the environment has the binaries")
    result = _script("cli", "--help", **env)
    assert result.returncode == 0
    assert "Usage: simrun [OPTIONS] COMMAND" in result.stdout


def test_a_rust_command_line_asked_for_without_its_binary_is_refused(
    tmp_path: Path,
) -> None:
    result = _script("cli", "--help", SIMRUN_HARNESS_BIN=str(tmp_path))
    assert result.returncode == 1
    assert f"there is no Rust {entry.RUST_CLI}" in result.stderr
    assert "SIMRUN_CLI=python runs the python one" in result.stderr
    other = _script("cli", "--help", SIMRUN_CLI="other")
    assert other.returncode == 1
    assert "SIMRUN_CLI is neither python nor rust: 'other'" in other.stderr


def _initialize(function: str, **env: str) -> dict:
    request = {
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"},
        },
    }
    code = f"from simrun.entry import {function}; {function}()"
    environment = {k: v for k, v in os.environ.items() if k != entry.CLI_ENV} | env
    server = subprocess.Popen(
        [sys.executable, "-c", code],
        env=environment | {"SIMRUN_URL": "http://127.0.0.1:9", "SIMRUN_TOKEN": "t"},
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    )
    assert server.stdin is not None and server.stdout is not None
    try:
        server.stdin.write(json.dumps(request) + "\n")
        server.stdin.flush()
        return json.loads(server.stdout.readline())["result"]
    finally:
        server.stdin.close()
        server.wait(60)


@needs_binaries
def test_simrun_mcp_is_the_rust_server() -> None:
    # the Rust server names the version of simrun, FastMCP its own
    rust = _initialize("mcp")
    assert rust["serverInfo"] == {"name": "simrun", "version": simrun.__version__}
    python = _initialize("mcp", SIMRUN_CLI="python")
    assert python["serverInfo"]["name"] == "simrun"
    assert python["serverInfo"]["version"] != simrun.__version__


def test_the_installation_of_a_rust_command(tmp_path: Path) -> None:
    result = subprocess.run(
        [sys.executable, "-m", "simrun.entry", "environment"],
        capture_output=True,
        text=True,
        check=True,
    )
    answer = json.loads(result.stdout)
    assert answer["environment"] == entry.environment()
    web = entry.web_dir()
    assert answer["web"] == (None if web is None else str(web))
