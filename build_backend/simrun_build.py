"""The build backend of simrun: maturin, which refuses to build on Windows.

simrun is the wheel of its binaries, built for linux and macOS; there is no wheel
for Windows, so pip and uv would build the sdist there and fail somewhere in the
Rust build. This backend fails first, with a message which says why
(`pyproject.toml`, `build-backend`).

The data of the wheel, the built web app in `build/wheel-data` (gitignored, the
job `wheels` copies it there), is optional: a build without it, e.g. `uv sync` of
a checkout, gets an empty directory, which maturin requires to exist.
"""

import sys
from pathlib import Path

if sys.platform == "win32":
    raise SystemExit(
        "simrun does not support Windows: it runs on linux and macOS. On Windows, "
        "install it in WSL 2 (https://matthiaskoenig.github.io/simrun/installation/)."
    )

Path("build/wheel-data").mkdir(parents=True, exist_ok=True)

from maturin import *  # noqa: E402, F403
