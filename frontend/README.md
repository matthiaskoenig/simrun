# Web app

The web app of simrun: Vue 3, Vue Flow and Tailwind, served by the service and talking only to its API. Its three views:

- **Editor**: the task types of the installed plugins as a palette, a canvas of the tasks and their inputs, the settings of a task as a form of its JSON Schema, its resources (learned memory, the estimate of duration and placement, split mode, reservation), the sources, save and run, through `simrun edit` on the machine with the code.
- **Executions**: the runs of people and agents with filters and groups, the canvas of a run with the live state of every task, progress and metrics from `progress.jsonl`, the pods of a split task with their servers, the outputs and the logs, a strip of the servers with the cores and memory used per run; live updates by server-sent events.
- **Compare**: the runs of a group side by side.

The service serves the build (`dist/`) at `/ui/` when its setting `web` names it; the service image has it at `/opt/simrun/web`. The Editor validates and estimates in the browser with the WebAssembly module of `crates/simrun-wasm`, and runs workflows in the browser with the browser backend: both are the npm package `simrun-core` in `packages/simrun-core`, a workspace of this project which the app uses from its sources (`docs/development.md`, "The package simrun-core"). The module is built by `npm run wasm` with the Rust toolchain and the `wasm-bindgen` of `Cargo.lock`. Node 24, the versions of `package-lock.json`:

```bash
npm ci                 # the dependencies of the lock
npm run wasm           # the module into packages/simrun-core/src/pkg (gitignored); dev, build, test and typecheck run it first
npm run dev            # the dev server at http://localhost:5173/ui/, the API proxied to SIMRUN_URL or http://localhost:8000
npm test               # the tests of the app and of the package (Vitest, jsdom)
npm run typecheck      # vue-tsc of the app and of the configuration, tsc of the package
npm run build          # the app into dist/
npm run types          # packages/simrun-core/src/schema.d.ts from src/api/openapi.json, after `uv run python scripts/openapi.py` in the root
npm run package        # the tarball of the package simrun-core (npm pack), checked by packages/simrun-core/scripts/check-package.mjs
```

The dev server runs against the service of the local test system (`docs/testing.md`, "A local test system"), the Editor with `uv run simrun edit` on a copy of `examples/squares.yaml` there; `docs/web-app.md` describes the views and the development.

Every colour is a token of `src/theme.css` (light and dark, `docs/web-app.md`, "Development"); `src/theme.test.ts` refuses a colour written anywhere else.

`mockup/` is the approved mockup, a single page with data in memory: open `mockup/workflow-studio.html` in a browser. The web app is built from it: the Executions and the Editor (`docs/web-app.md`, "The Editor"); Compare is not built yet.
