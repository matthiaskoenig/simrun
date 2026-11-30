// The browser backend in node: demo.squares (the example module as the native
// entry of the page) on a store in memory, with workers in this thread.
import { beforeAll, describe, expect, it } from "vitest";
import type { Workflow } from "../types.js";
import { unitModuleBytes } from "../../test/files.mjs";
import { loadTheModule } from "../../test/wasm.js";
import { createCore, pythonJson } from "../core.js";
import { BrowserBackend, BrowserRefusal, type BackendEvent } from "./executor.js";
import { Services } from "./services.js";
import { MemoryStore, readText } from "./store.js";
import { inProcessWorker } from "./testing.js";

beforeAll(() => loadTheModule());

const squares = (settings: Record<string, unknown>, more: Workflow["tasks"] = []): Workflow =>
  ({ name: "squares", split: "fastest", tasks: [{ id: "squares", type: "demo.squares", settings }, ...more] }) as Workflow;
const echo = (settings: Record<string, unknown>): Workflow => ({ name: "echo", split: "fastest", tasks: [{ id: "squares", type: "test.echo", settings }] }) as Workflow;

// a type of a service whose wasm implementation is the example module, with the setting `echo`
const ECHO_TYPE = {
  format: "simrun.task-type/1",
  name: "test.echo",
  description: "squares which ask the echo service",
  settings: {
    properties: { n: { type: "integer" }, echo: { type: "boolean", default: false } },
    required: ["n"],
    type: "object",
  },
  outputs: ["squares"],
  splittable: true,
  implementations: [{ kind: "wasm", module: "squares.wasm", abi: "simrun.unit/1", ops: ["count_units", "setup", "unit", "merge"], requires: ["simrun.echo/1"] }],
};

// a type which reads the squares of another task, the same module
const READS_TYPE = { ...ECHO_TYPE, name: "test.reads", inputs: ["squares"], outputs: ["sums"] };

function backend(cores: number, store = new MemoryStore(), services = new Services(), sha256?: string) {
  const echoType = sha256 === undefined ? ECHO_TYPE : { ...ECHO_TYPE, implementations: [{ ...ECHO_TYPE.implementations[0], sha256 }] };
  return new BrowserBackend({
    store,
    storeSpec: { kind: "page" },
    core: () => createCore([echoType, READS_TYPE]),
    pythonJson,
    services,
    natives: { "demo.squares": async () => unitModuleBytes() },
    fetchModule: async (type, module) => {
      if (!type.startsWith("test.") || module !== "squares.wasm") throw new Error(`no module ${module} of ${type}`);
      return unitModuleBytes();
    },
    createWorker: inProcessWorker,
    node: { cores, memoryGb: 16 },
    identity: () => ({ kind: "person", name: "mk", owner: "mk" }),
  });
}

/** Waits until the run is over. */
function ended(b: BrowserBackend, id: string): Promise<void> {
  return new Promise((resolve) => {
    const check = (event?: BackendEvent) => {
      if (event !== undefined && event.type !== "run") return;
      const state = b.record(id)?.state;
      if (state === "succeeded" || state === "failed" || state === "cancelled") {
        stop();
        resolve();
      }
    };
    const stop = b.subscribe(check);
    check();
  });
}

async function outputs(store: MemoryStore, id: string): Promise<Record<string, string>> {
  const files: Record<string, string> = {};
  for (const f of await store.walk(`runs/${id}/tasks/squares/out`)) files[f.path] = (await readText(store, `runs/${id}/tasks/squares/out/${f.path}`)) ?? "";
  return files;
}

describe("the browser backend", () => {
  it("runs demo.squares with the outputs of the local service, whatever the number of workers", async () => {
    const results: Record<string, string>[] = [];
    const backends: BrowserBackend[] = [];
    for (const cores of [1, 2, 8]) {
      const store = new MemoryStore();
      const b = backend(cores, store);
      backends.push(b);
      const record = await b.submit(squares({ n: 12 }));
      await ended(b, record.id);
      const run = b.record(record.id)!;
      expect(run.state, run.message ?? "").toBe("succeeded");
      expect(run.tasks).toEqual({ squares: "done" });
      expect((run.plans.squares as { units: number }).units).toBe(12);
      expect((run.plans.squares as { shape: { processes: number } }).shape.processes).toBe(Math.min(cores, 12));
      const files = await outputs(store, record.id);
      expect(files["squares/3.json"]).toBe('{"i": 3, "square": 9}');
      expect(files["summary.json"]).toBe('{"sum": 506, "n": 12}');
      expect(files[".simrun-merged"]).toBe("");
      results.push(files);
      // the layout of the store of the local service
      const dir = `runs/${record.id}/tasks/squares`;
      expect(await readText(store, `${dir}/settings.json`)).toBe('{\n  "n": 12\n}');
      expect(await readText(store, `${dir}/provenance.json`)).toBe("[]");
      expect(await readText(store, `${dir}/units/size`)).toBe("12");
      expect((await store.list(`${dir}/units/done`)).length).toBe(12);
      const progress = ((await readText(store, `${dir}/progress.jsonl`)) ?? "").trim().split("\n");
      expect(progress).toHaveLength(12);
      expect(progress[0]).toMatch(/^\{"time": "\d{4}-\d\d-\d\dT[\d:.]+\+00:00", "worker": "squares-w0", "event": "unit_done", "unit": \d+\}$/);
      const report = JSON.parse((await readText(store, `${dir}/workers/squares-w0-0.json`)) ?? "{}");
      expect(report).toMatchObject({ worker: "squares-w0", node: "browser", processes: Math.min(cores, 12), failed: false });
      expect(report.units_done).toEqual([...Array(12).keys()]);
      // the browser measures no memory of a web worker: a report without a measurement, as python writes None
      expect(report.peak_memory_bytes).toBeNull();
      expect(report.memory_limit_bytes).toBeGreaterThan(0);
      expect(await readText(store, `${dir}/logs/index.json`)).toBe('[\n  {\n    "node": "browser",\n    "pod": "squares-w0-0",\n    "file": "squares-w0-0.log"\n  }\n]');
      expect(await b.logs(record.id, "squares")).toMatch(/^==> browser \(squares-w0-0\) <==\n.*INFO simrun\.browser: task squares: demo\.squares in the browser/);
      // the record as the store writes it
      const text = (await readText(store, `runs/${record.id}/run.json`)) ?? "";
      expect(text).toMatch(/^\{\n  "id": "\d{8}-\d{6}-[0-9a-f]{6}",\n  "submitted_by": "mk",\n  "owner": "mk",\n  "agent": null,\n  "priority": "owner",/);
      expect(text).toContain('"scratch_gb": 0.0');
      expect(text).toContain('"stage": []');
      // the backend which ran it, which an upload keeps
      expect(text).toMatch(/"local_commands": null,\n  "backend": "browser"\n\}$/);
      expect(run.backend).toBe("browser");
      expect(b.progress(record.id).squares?.counts).toEqual({ pending: 0, claimed: 0, done: 12, total: 12 });
      expect(b.workers(record.id).squares?.[0]).toMatchObject({ state: "done", units_done: 12, node: "browser", processes: Math.min(cores, 12), peak_memory_gb: null });
      // a page which reads the run from the store sees the same
      const reader = backend(cores, store);
      await reader.load();
      expect(reader.workers(record.id).squares?.[0]).toMatchObject({ state: "done", peak_memory_gb: null });
      // no web worker holds a core of the browser once the run is over
      expect(b.usage()).toEqual([]);
      expect(await b.outputs(record.id, "squares")).toContainEqual({ path: `runs/${record.id}/tasks/squares/out/summary.json`, bytes: 21 });
      expect((await b.outputs(record.id, "squares")).map((f) => f.path)).not.toContain(`runs/${record.id}/tasks/squares/out/.simrun-merged`);
    }
    expect(results[1]).toEqual(results[0]);
    expect(results[2]).toEqual(results[0]);
    for (const b of backends) b.close();
  });

  it("asks the services of the page", async () => {
    const services = new Services();
    const asked: unknown[] = [];
    services.register("simrun.echo/1", (requests) => {
      asked.push(...requests);
      return requests;
    });
    const store = new MemoryStore();
    const b = backend(2, store, services);
    const record = await b.submit(echo({ n: 3, echo: true }));
    await ended(b, record.id);
    expect(b.record(record.id)?.state, b.record(record.id)?.message ?? "").toBe("succeeded");
    expect(asked).toHaveLength(3);
    expect((await outputs(store, record.id))["summary.json"]).toBe('{"sum": 5, "n": 3}');
    const lines = ((await readText(store, `runs/${record.id}/tasks/squares/progress.jsonl`)) ?? "").trim().split("\n");
    expect(lines.filter((l) => l.includes('"event": "progress"'))).toHaveLength(3);
    expect(b.progress(record.id).squares?.last).toMatchObject({ event: expect.any(String) });
  });

  it("fails a run whose unit fails, the tasks after it skipped", async () => {
    const b = backend(2);
    const record = await b.submit(squares({ n: 4, fail_at: 2 }, [{ id: "after", type: "test.reads", settings: { n: 1 }, inputs: { squares: "squares.squares" } } as Workflow["tasks"][number]]));
    await ended(b, record.id);
    const run = b.record(record.id)!;
    expect(run.state).toBe("failed");
    expect(run.message).toBe("task squares failed: unit 2: unit 2 failed on request");
    expect(run.tasks).toEqual({ squares: "failed", after: "skipped" });
    expect(run.finished).not.toBeNull();
  });

  it("runs the tasks which are ready side by side, a task after the tasks it reads with their outputs", async () => {
    const store = new MemoryStore();
    const b = backend(4, store);
    let most = 0;
    let order: string[] = [];
    const held = new Map<string, number>();
    let mostCores = 0;
    b.subscribe(() => {
      const usage = b.usage();
      for (const use of usage) held.set(use.taskId, Math.max(held.get(use.taskId) ?? 0, use.workers));
      mostCores = Math.max(mostCores, usage.reduce((sum, use) => sum + use.workers, 0));
      const record = b.list()[0];
      if (record === undefined) return;
      const running = Object.entries(record.tasks).filter(([, state]) => state === "running").map(([id]) => id);
      most = Math.max(most, running.length);
      for (const id of running) if (!order.includes(id)) order = [...order, id];
    });
    const record = await b.submit(
      squares({ n: 3 }, [
        { id: "other", type: "demo.squares", settings: { n: 3 } },
        { id: "reads", type: "test.reads", settings: { n: 2 }, inputs: { squares: "squares.squares" } },
      ] as Workflow["tasks"]),
    );
    await ended(b, record.id);
    expect(b.record(record.id)?.state, b.record(record.id)?.message ?? "").toBe("succeeded");
    expect(most).toBe(2);
    expect(order.indexOf("reads")).toBe(2);
    // the web workers of every task while it ran, one core of the browser each, never more than its cores
    expect([...held.keys()].sort()).toEqual(["other", "reads", "squares"]);
    expect(held.get("reads")).toBe(2);
    expect(mostCores).toBeLessThanOrEqual(4);
    expect(b.usage()).toEqual([]);
    expect((await readText(store, `runs/${record.id}/tasks/reads/out/summary.json`)) ?? "").toBe('{"sum": 1, "n": 2}');
  });

  it("checks the sha256 of a module of a service", async () => {
    const b = backend(1, new MemoryStore(), new Services(), "00".repeat(32));
    const record = await b.submit(echo({ n: 1 }));
    await ended(b, record.id);
    expect(b.record(record.id)?.message).toMatch(/^the sha256 of squares\.wasm is [0-9a-f]{64}, not 0{64}$/);
    const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", unitModuleBytes()));
    const good = backend(1, new MemoryStore(), new Services(), [...digest].map((x) => x.toString(16).padStart(2, "0")).join(""));
    const ok = await good.submit(echo({ n: 1 }));
    await ended(good, ok.id);
    expect(good.record(ok.id)?.state).toBe("succeeded");
  });

  it("refuses a workflow which does not run in the browser", async () => {
    const b = backend(2);
    const refusal = await b.submit({ name: "w", split: "fastest", tasks: [{ id: "c", type: "command", settings: { image: "busybox", cores: 1, memory_gb: 1, args: ["true"] } }] } as Workflow).catch((e: unknown) => e);
    expect(refusal).toBeInstanceOf(BrowserRefusal);
    expect((refusal as BrowserRefusal).errors).toEqual(["task 'c': command has no implementation which runs in the browser"]);
  });

  it("cancels a run", async () => {
    const b = backend(2);
    const record = await b.submit(squares({ n: 400, sleep_s: 0.01 }));
    await new Promise((resolve) => setTimeout(resolve, 100));
    await b.cancel(record.id);
    await ended(b, record.id);
    expect(b.record(record.id)?.state).toBe("cancelled");
    expect(b.record(record.id)?.tasks).toEqual({ squares: "skipped" });
  });

  it("reads a record of simrun 0.6.1 and before, which names no backend, as a run of the browser", async () => {
    const store = new MemoryStore();
    const first = backend(1, store);
    const record = await first.submit(squares({ n: 2 }));
    await ended(first, record.id);
    const path = `runs/${record.id}/run.json`;
    const old = (await readText(store, path))!.replace(',\n  "backend": "browser"', "");
    expect(old).not.toContain('"backend"');
    await store.write(path, old);
    const reader = backend(1, store);
    await reader.load();
    expect(reader.record(record.id)?.backend).toBe("browser");
    expect(reader.record(record.id)?.state).toBe("succeeded");
    first.close();
    reader.close();
  });

  it("resumes a run whose page was closed with the units it has done", async () => {
    const store = new MemoryStore();
    const first = backend(2, store);
    const record = await first.submit(squares({ n: 6 }));
    await ended(first, record.id);
    // the run as a page leaves it when it is closed midway: running, units 0 to 2 done
    const dir = `runs/${record.id}/tasks/squares`;
    const text = (await readText(store, `runs/${record.id}/run.json`))!.replace('"state": "succeeded"', '"state": "running"').replace('"squares": "done"', '"squares": "running"');
    await store.write(`runs/${record.id}/run.json`, text);
    for (const unit of [3, 4, 5]) {
      await store.remove(`${dir}/units/done/${unit}`);
      await store.remove(`${dir}/out/squares/${unit}.json`);
    }
    await store.remove(`${dir}/out/summary.json`);
    const second = backend(2, store);
    await second.load();
    expect(await second.interrupted(record.id)).toBe(true);
    await second.resume(record.id);
    await ended(second, record.id);
    expect(second.record(record.id)?.state).toBe("succeeded");
    expect((await outputs(store, record.id))["summary.json"]).toBe('{"sum": 55, "n": 6}');
    const report = JSON.parse((await readText(store, `${dir}/workers/squares-w0-0.json`)) ?? "{}");
    expect(report.units_done).toEqual([0, 1, 2, 3, 4, 5]);
    const log = (await readText(store, `${dir}/logs/squares-w0-0.log`)) ?? "";
    expect(log).toContain("3 done before");
    // the lines of the first page are kept
    expect(log.match(/task squares: demo\.squares in the browser/g)).toHaveLength(2);
    expect(((await readText(store, `${dir}/progress.jsonl`)) ?? "").trim().split("\n")).toHaveLength(9);
  });
});
