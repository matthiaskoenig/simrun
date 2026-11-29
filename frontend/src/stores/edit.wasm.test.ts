import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { effectScope } from "vue";
import type { EditSession, SourceProvenance, Workflow } from "../api/client";
import { auth } from "../auth";
import { estimateGolden, loadTheModule } from "../../packages/simrun-core/test/wasm";
import { CONTEXT_MAX_AGE_MS, VALIDATE_DEBOUNCE_MS, useEdit } from "./edit";

// the Editor with the core of the browser: the module of `npm run wasm` and the
// answers of the service on the fake backend (the goldens of the parity tests)
const golden = (name: string) => estimateGolden.cases.find((c) => c.name === name)!;
const hundred = golden("cluster n 100");
const context = estimateGolden.contexts[hundred.context]!;

const workflow = (n: unknown = 100, task: Record<string, unknown> = {}): Workflow => ({
  name: "w",
  split: "fastest",
  tasks: [{ id: "squares", type: "demo.squares", settings: { n }, ...task } as Workflow["tasks"][number]],
});

const sources: SourceProvenance[] = [];

const session = (fields: Partial<EditSession> = {}): EditSession => ({
  id: "abc",
  owner: "mk",
  host: "laptop",
  path: "/home/mk/w.yaml",
  workflow: workflow(),
  file_sha256: "h1",
  sources,
  tree: [],
  created: "2026-11-07T13:00:00Z",
  seen: "2026-11-07T13:00:00Z",
  closed: false,
  connected: true,
  ...fields,
});

const sse = (data: unknown): string => `event: edit\ndata: ${JSON.stringify(data)}\n\n`;
const reply = (data: unknown, status = 200): Response => new Response(JSON.stringify(data), { status });

type Handler = (path: string, init?: RequestInit) => Response | undefined;

/** The service: the stream of the session, the manifests and the context of the goldens, `handler` before them. */
function mockService(handler: Handler = () => undefined, manifests: unknown[] = estimateGolden.manifests) {
  const mock = vi.fn<typeof fetch>().mockImplementation(async (input, init) => {
    const path = String(input);
    const answer = handler(path, init);
    if (answer) return answer;
    if (path.endsWith("/events")) {
      return new Response(new ReadableStream({ start: (c) => c.enqueue(new TextEncoder().encode(sse(session()))) }));
    }
    if (path === "/task-types") return reply([]);
    if (path === "/task-types/manifests") return reply(manifests);
    if (path === "/estimate/context") return reply(context);
    if (path === "/validate") return reply({ ok: true, errors: [] });
    return reply({ detail: `unexpected ${path}` }, 500);
  });
  vi.stubGlobal("fetch", mock);
  return mock;
}

const calls = (mock: ReturnType<typeof mockService>, path: string) => mock.mock.calls.filter(([p]) => String(p) === path);

async function open() {
  const controller = new AbortController();
  const edit = effectScope().run(() => useEdit())!;
  edit.openSession("abc", controller.signal);
  await vi.advanceTimersByTimeAsync(0);
  return { edit, controller };
}

describe("useEdit with the core of the browser", () => {
  beforeAll(loadTheModule);
  beforeEach(() => {
    vi.useFakeTimers();
    auth.token.value = "secret";
  });
  afterEach(() => {
    vi.useRealTimers();
    auth.logout();
    localStorage.clear();
  });

  it("validates every change at once, with the messages of the service, without a request", async () => {
    const mock = mockService();
    const { edit, controller } = await open();
    expect(edit.valid.value).toBe(true);
    edit.change(workflow("x", { split: "slow" }));
    // no timer and no request: the answer is there when change returns
    expect(edit.valid.value).toBe(false);
    expect(edit.errors.value).toEqual(["tasks.0.split: Input should be 'fastest' or 'single-server'"]);
    edit.change(workflow("x"));
    expect(edit.taskErrors.value).toEqual({
      squares: ["n: Input should be a valid integer, unable to parse string as an integer"],
    });
    edit.change({ ...workflow(), tasks: [...workflow().tasks, { id: "b", type: "nope" }] });
    expect(edit.taskErrors.value).toEqual({ b: ["unknown task type 'nope'"] });
    await vi.advanceTimersByTimeAsync(VALIDATE_DEBOUNCE_MS * 2);
    expect(calls(mock, "/validate")).toHaveLength(0);
    controller.abort();
  });

  it("estimates as /estimate with the context of the sources, asked again when it is old", async () => {
    const mock = mockService();
    const { edit, controller } = await open();
    expect(calls(mock, "/estimate/context")).toHaveLength(1);
    expect(JSON.parse(String(calls(mock, "/estimate/context")[0]![1]?.body))).toEqual({ sources });
    expect(edit.estimate.value).toEqual(hundred.answer);
    edit.change(workflow(5000));
    expect(edit.estimate.value).toEqual(golden("cluster n 5000").answer);
    expect(calls(mock, "/estimate/context")).toHaveLength(1);
    expect(calls(mock, "/estimate")).toHaveLength(0);
    await vi.advanceTimersByTimeAsync(CONTEXT_MAX_AGE_MS);
    edit.change(workflow(100));
    await vi.advanceTimersByTimeAsync(0);
    expect(calls(mock, "/estimate/context")).toHaveLength(2);
    expect(edit.estimate.value).toEqual(hundred.answer);
    controller.abort();
  });

  it("tells why a valid workflow has no estimate", async () => {
    mockService();
    const { edit, controller } = await open();
    edit.change(workflow(360, { resources: { memory_per_worker_gb: 2000 } }));
    expect(edit.valid.value).toBe(true);
    expect(edit.estimate.value).toEqual({});
    expect(edit.estimateError.value).toBe(golden("cluster override {'memory_per_worker_gb': 2000.0}").answer.detail);
    edit.change({ ...workflow(), reserve: "srv-04" });
    expect(edit.estimateError.value).toBe("node 'srv-04' is reserved by run run-1");
    edit.change(workflow());
    expect(edit.estimateError.value).toBeNull();
    controller.abort();
  });

  it("has the service estimate a type which counts its units with python", async () => {
    const squares = estimateGolden.manifests.find((m) => (m as { name: string }).name === "demo.squares") as Record<string, unknown>;
    const python = { ...squares, name: "demo.python", implementations: [{ kind: "python", count_units: "m:count", unit: "m:unit", merge: "m:merge" }] };
    const planned = { python: { resources: {}, plan: {}, seconds: 2 } };
    const mock = mockService((path) => (path === "/estimate" ? reply(planned) : undefined), [...estimateGolden.manifests, python]);
    const { edit, controller } = await open();
    edit.change({ name: "w", split: "fastest", tasks: [{ id: "python", type: "demo.python", settings: { n: 3 } }] });
    expect(edit.valid.value).toBe(true);
    await vi.advanceTimersByTimeAsync(VALIDATE_DEBOUNCE_MS);
    expect(calls(mock, "/estimate")).toHaveLength(1);
    expect(edit.estimate.value).toEqual(planned);
    controller.abort();
  });

  it("asks the service at a run, whose answer replaces the one of the browser", async () => {
    const mock = mockService((path) =>
      path === "/validate" ? reply({ ok: false, errors: ["task 'squares': refused by the service"] }) : undefined,
    );
    vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const { edit, controller } = await open();
    expect(edit.valid.value).toBe(true);
    await expect(edit.run({})).rejects.toThrow("the workflow is not valid: task 'squares': refused by the service");
    expect(calls(mock, "/validate")).toHaveLength(1);
    expect(calls(mock, "/edits/abc/run")).toHaveLength(0);
    expect(edit.taskErrors.value).toEqual({ squares: ["refused by the service"] });
    expect(edit.valid.value).toBe(false);
    controller.abort();
  });

  it("asks the service at a save, which saves a draft with errors as well", async () => {
    const mock = mockService((path) => (path === "/edits/abc/save" ? reply(session({ file_sha256: "h2" })) : undefined));
    const { edit, controller } = await open();
    edit.change(workflow("x"));
    await edit.save();
    expect(calls(mock, "/validate")).toHaveLength(1);
    expect(calls(mock, "/edits/abc/save")).toHaveLength(1);
    expect(edit.base.value).toBe("h2");
    controller.abort();
  });

  it("downloads the YAML written in the browser", async () => {
    const mock = mockService();
    const { edit, controller } = await open();
    const click = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => {});
    const { createObjectURL, revokeObjectURL } = URL;
    let blob: Blob | null = null;
    URL.createObjectURL = vi.fn((b: Blob) => ((blob = b), "blob:x"));
    URL.revokeObjectURL = vi.fn();
    try {
      await edit.download();
      expect(await blob!.text()).toBe("name: w\ntasks:\n  - id: squares\n    type: demo.squares\n    settings:\n      n: 100\n");
      expect(calls(mock, "/workflows/yaml")).toHaveLength(0);
    } finally {
      click.mockRestore();
      Object.assign(URL, { createObjectURL, revokeObjectURL });
    }
    controller.abort();
  });

  it("validates with the service when the core does not load", async () => {
    const mock = mockService((path) => (path === "/task-types/manifests" ? reply({ detail: "not found" }, 404) : undefined));
    vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const { edit, controller } = await open();
    expect(edit.valid.value).toBeNull();
    await vi.advanceTimersByTimeAsync(VALIDATE_DEBOUNCE_MS);
    expect(calls(mock, "/validate")).toHaveLength(1);
    expect(edit.valid.value).toBe(true);
    controller.abort();
  });
});
