"""The build backend of simrun: maturin, which refuses to build on Windows.

simrun is the wheel of its binaries, built for linux and macOS; there is no wheel
for Windows, so pip and uv would build the sdist there and fail somewhere in the
Rust build. This backend fails first, with a message which says why
(`pyproject.toml`, `build-backend`).
"""

import sys

if sys.platform == "win32":
    raise SystemExit(
        "simrun does not support Windows: it runs on linux and macOS. On Windows, "
        "install it in WSL 2 (https://matthiaskoenig.github.io/simrun/installation/)."
    )

from maturin import *  # noqa: E402, F403
