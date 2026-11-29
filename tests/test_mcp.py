"""The MCP server, the python one and the Rust one (`mcp`).

The python server runs in this process with the client of the service; the Rust
one, `simrun-mcp-server`, as a process on stdio with the environment of the
service, which runs on a socket.
"""

import os
import sys
from collections.abc import Callable
from contextlib import AbstractAsyncContextManager
from pathlib import Path
from typing import Any

import pytest
import yaml
from fastmcp import Client as McpClient
from fastmcp.client.transports import StdioTransport

from simrun import worker
from simrun.mcp import build_server
from simrun.testing import FakeBackend

pytestmark = pytest.mark.anyio


@pytest.fixture(params=["python", "rust"])
def mcp(
    request: pytest.FixtureRequest, make_client
) -> Callable[[Any], AbstractAsyncContextManager[McpClient]]:
    """`mcp(service)`: a client of the MCP server of the implementation."""
    if request.param == "python":
        return lambda service: McpClient(build_server(make_client(service)))
    bin_dir = worker.harness_bin()
    server = None if bin_dir is None else bin_dir / "simrun-mcp-server"
    if server is None or not server.is_file():
        pytest.skip("the Rust MCP server is not built: SIMRUN_HARNESS_BIN")

    def connect(service: Any) -> McpClient:
        env = {
            **os.environ,
            "SIMRUN_URL": service.base,
            "SIMRUN_TOKEN": "t-mk",
            "SIMRUN_STORE": str(service.settings.store),
            "SIMRUN_PYTHON": sys.executable,
        }
        return McpClient(StdioTransport(str(server), [], env=env))

    return connect


@pytest.fixture
def service(service_factory):
    with service_factory(served=True) as svc:
        yield svc


@pytest.fixture
def anyio_backend() -> str:
    return "asyncio"


TOOLS = {
    "submit_workflow",
    "wait_for_run",
    "run_status",
    "run_progress",
    "list_runs",
    "compare_runs",
    "cancel_run",
    "run_logs",
    "run_outputs",
    "estimate_workflow",
}


async def call(mcp: McpClient, name: str, **arguments: Any) -> dict[str, Any]:
    result = await mcp.call_tool(name, arguments)
    assert result.structured_content is not None
    return result.structured_content


def _workflow(path: Path) -> Path:
    path.write_text(
        yaml.safe_dump(
            {
                "name": "demo",
                "tasks": [
                    {"id": "squares", "type": "demo.squares", "settings": {"n": 4}}
                ],
            }
        )
    )
    return path


async def test_mcp_tools_listed(service, mcp) -> None:
    async with mcp(service) as mcp:
        assert {t.name for t in await mcp.list_tools()} == TOOLS


async def test_mcp_submit_and_wait(
    service_factory, mcp, repo: Path, tmp_path: Path
) -> None:
    backend = FakeBackend(finish_after=0.3)
    with service_factory(backend, served=True, poll_s=0.05) as service:
        async with mcp(service) as mcp:
            wf = _workflow(tmp_path / "wf.yaml")
            submitted = await call(
                mcp,
                "submit_workflow",
                workflow_path=str(wf),
                sources={"model": str(repo)},
            )
            run_id = submitted["run"]["id"]
            assert submitted["store"] == str(service.settings.store.resolve())
            waited = await call(mcp, "wait_for_run", run_id=run_id, timeout_s=30)
            assert waited["run"]["state"] == "succeeded"
            status = await call(mcp, "run_status", run_id=run_id)
            snapshot = status["run"]["sources"][0]["snapshot"]
            assert not Path(snapshot).is_absolute()
            assert (Path(status["store"]) / snapshot / "model.txt").is_file()
            listed = await call(mcp, "list_runs", state="succeeded")
            assert [r["id"] for r in listed["runs"]] == [run_id]
            mine = await call(mcp, "list_runs", owner="mk")
            assert [r["id"] for r in mine["runs"]] == [run_id]
            assert (await call(mcp, "list_runs", owner="alice"))["runs"] == []
            assert (
                "squares"
                in (await call(mcp, "run_progress", run_id=run_id))["progress"]
            )
            assert (await call(mcp, "run_outputs", run_id=run_id, task_id="squares"))[
                "files"
            ] == []
            table = await call(mcp, "compare_runs", run_ids=[run_id])
            assert table["table"]["rows"][0]["run"] == run_id
            estimate = await call(
                mcp,
                "estimate_workflow",
                workflow_path=str(wf),
                sources={"model": str(repo)},
            )
            assert "squares" in estimate["tasks"]


async def test_mcp_logs_are_tailed(service, mcp) -> None:
    run_id = service.submit()["id"]
    service.backend.add_log(f"simrun-{run_id}", "squares", "squares-w0(0)", "a\nb\n")
    async with mcp(service) as mcp:
        logs = await call(
            mcp, "run_logs", run_id=run_id, task_id="squares", tail_lines=1
        )
        assert logs["logs"].endswith("<==\nb\n")
        everything = await call(mcp, "run_logs", run_id=run_id, task_id="squares")
        assert everything["logs"].endswith("<==\na\nb\n")


async def test_mcp_error_is_returned(service, mcp) -> None:
    async with mcp(service) as mcp:
        result = await call(mcp, "cancel_run", run_id="nope")
        assert result["status"] == 404
        assert "nope" in result["error"]
        missing = await call(mcp, "submit_workflow", workflow_path="/no/such.yaml")
        assert "error" in missing


async def test_mcp_invalid_state_is_returned(service, mcp) -> None:
    async with mcp(service) as mcp:
        result = await call(mcp, "list_runs", state="bogus")
        assert result["status"] == 400
        assert "bogus" in result["error"]


def _exchange(argv: list[str], env: dict[str, str], requests: list[Any]) -> list[Any]:
    """The answers of a server on stdio to requests, in the order of the requests."""
    import json
    import subprocess

    server = subprocess.Popen(
        argv,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        env=env,
    )
    assert server.stdin is not None and server.stdout is not None
    answers: dict[Any, Any] = {}
    try:
        for request in requests:
            server.stdin.write(json.dumps(request) + "\n")
            server.stdin.flush()
            if "id" not in request:
                continue
            while request["id"] not in answers:
                answer = json.loads(server.stdout.readline())
                answers[answer["id"]] = answer
    finally:
        server.stdin.close()
        server.wait(60)
    return [answers[r["id"]] for r in requests if "id" in r]


def _normalized(answer: Any) -> Any:
    """An answer without what differs by design: the version of the server and the
    text of a refusal of invalid arguments (pydantic's against the core's)."""
    import json

    result = answer.get("result", {})
    if "serverInfo" in result:
        result["serverInfo"].pop("version")
    if result.get("isError"):
        result["content"] = "refused"
    elif "content" in result:
        result["content"] = [json.loads(c["text"]) for c in result["content"]]
    return answer


def test_both_servers_answer_alike(service, tmp_path: Path) -> None:
    bin_dir = worker.harness_bin()
    server = None if bin_dir is None else bin_dir / "simrun-mcp-server"
    if server is None or not server.is_file():
        pytest.skip("the Rust MCP server is not built: SIMRUN_HARNESS_BIN")
    run_id = service.submit()["id"]
    service.backend.add_log(f"simrun-{run_id}", "squares", "squares-w0(0)", "a\nb\n")
    calls = [
        ("run_status", {"run_id": run_id}),
        ("run_progress", {"run_id": run_id}),
        ("list_runs", {}),
        ("list_runs", {"state": "bogus"}),
        ("list_runs", {"state": 3}),
        ("compare_runs", {"run_ids": [run_id]}),
        ("run_logs", {"run_id": run_id, "task_id": "squares", "tail_lines": 1}),
        ("run_outputs", {"run_id": run_id, "task_id": "squares"}),
        ("cancel_run", {"run_id": "nope"}),
        ("wait_for_run", {"run_id": run_id, "timeout_s": 0.1}),
        ("submit_workflow", {"workflow_path": "/no/such.yaml"}),
        ("run_status", {}),
        ("nope", {}),
    ]
    requests: list[Any] = [
        {
            "jsonrpc": "2.0",
            "id": 0,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"},
            },
        },
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 1, "method": "tools/list"},
        {"jsonrpc": "2.0", "id": 2, "method": "ping"},
        {"jsonrpc": "2.0", "id": 3, "method": "nope/x"},
        *(
            {
                "jsonrpc": "2.0",
                "id": 10 + i,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments},
            }
            for i, (name, arguments) in enumerate(calls)
        ),
    ]
    env = {
        **os.environ,
        "SIMRUN_URL": service.base,
        "SIMRUN_TOKEN": "t-mk",
        "SIMRUN_STORE": str(service.settings.store),
        "SIMRUN_PYTHON": sys.executable,
    }
    python = [sys.executable, "-c", "from simrun.mcp import main; main()"]
    expected = [_normalized(a) for a in _exchange(python, env, requests)]
    answers = [_normalized(a) for a in _exchange([str(server)], env, requests)]
    for request, want, got in zip(
        [r for r in requests if "id" in r], expected, answers, strict=True
    ):
        assert got == want, request
