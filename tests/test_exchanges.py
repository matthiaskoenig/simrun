"""The recorded exchanges of the python service are current.

`scripts/exchanges.py` records what the python service answers to the scripted
scenarios of the HTTP API; `cargo test` replays them against the Rust service
(`crates/simrun-service/tests/contract.rs`). A change of an answer of the python
service fails here until the recordings are written again, so the Rust service is
compared with the answers of today.
"""

import importlib.util
import sys
from pathlib import Path
from types import ModuleType

ROOT = Path(__file__).resolve().parent.parent


def _script() -> ModuleType:
    spec = importlib.util.spec_from_file_location(
        "exchanges", ROOT / "scripts" / "exchanges.py"
    )
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules["exchanges"] = module
    spec.loader.exec_module(module)
    return module


def test_the_recordings_are_current():
    script = _script()
    stale = [str(p.relative_to(ROOT)) for p in script.stale(script.outputs())]
    assert not stale, f"out of date: {stale}; run `uv run python scripts/exchanges.py`"
