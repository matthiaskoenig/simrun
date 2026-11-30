/**
 * The browser backend: a workflow of task types with a `wasm` (or a native
 * entry with a module of the page) implementation run in the page, its units
 * in web workers, one instance of the module per worker, as many workers as
 * the plan of the core gives the browser (its cores, `navigator.hardwareConcurrency`,
 * and a memory budget).
 *
 * A run is kept in the store of the browser (OPFS, `store.ts`) with the layout
 * and the files of the local service: `run.json` (the record), per task
 * `settings.json`, `provenance.json`, `out/` with `summary.json` and the
 * marker of its merge, `units/` (`size`, `done/<i>`), `workers/<worker>-0.json`
 * (the report), `logs/` (`index.json` and a log per worker) and
 * `progress.jsonl`. The page is the coordinator: the ledger of a split task is
 * in memory (`ledger.ts`), a worker writes the outputs of a unit and its mark
 * `units/done/<i>` before the unit counts as done, and the merge runs in the
 * first worker once every unit is done. The outputs do not depend on the
 * number of workers, as on the other backends. A run whose page was closed is
 * resumed from its done units.
 */
import type { Identity, RunRecord, RunState, TaskProgress, TaskState, WorkerView, Workflow } from "../types.js";
import type { BrowserTask, Core } from "../core.js";
import { BROWSER_BACKEND, logTime, newRunId, nowMicros, pydanticJson, pythonTime, Raw, rawEntries, rawFields, recordTime } from "./formats.js";
import { MemoryLedger, type LedgerCounts } from "./ledger.js";
import { MAX_INSTANCE_GB, type FromWorker, type StoreSpec, type ToWorker, type WorkerLike } from "./protocol.js";
import { readText, type Store } from "./store.js";
import type { Services } from "./services.js";
import { PlanRefusal, planTasks, type CallPlan } from "./plans.js";
import { limitMemory } from "./unit.js";

/** The node a browser plans its tasks on: its cores and a memory budget. */
export interface BrowserNode {
  cores: number;
  memoryGb: number;
}

/** What the backend needs of the page. */
export interface BackendOptions {
  store: Store;
  /** How a worker reaches the store. */
  storeSpec: StoreSpec;
  /** The core with the task types of the service. */
  core: () => Promise<Core>;
  /** `json.dumps` of python on JSON text (the core's `pythonJson`). */
  pythonJson: (text: string, indent?: number, field?: string) => string;
  services: Services;
  /** The modules of the native entries the browser runs, by entry. */
  natives: Record<string, () => Promise<Uint8Array>>;
  /** The bytes of the module of a `wasm` implementation of a task type. */
  fetchModule: (taskType: string, module: string) => Promise<Uint8Array>;
  createWorker: () => WorkerLike;
  node: BrowserNode;
  /** Who runs the runs of the page. */
  identity: () => Identity | null;
  /** Runs the plan of a module, `callPlan` of `plans.ts` by default (the tests replace it). */
  callPlan?: CallPlan;
}

/** A refusal of a workflow, the lines of its errors. */
export class BrowserRefusal extends Error {
  readonly errors: string[];
  constructor(errors: string[]) {
    super(errors.join("; "));
    this.errors = errors;
  }
}

/** A failure of a task, its message for the record. */
class TaskFailure extends Error {}
/** The run was cancelled. */
class Cancelled extends Error {}
/** A worker was ended while it was asked something: by a cancel, or by a failure of another worker. */
class Ended extends Error {}

const ACTIVE: ReadonlySet<RunState> = new Set<RunState>(["submitting", "queued", "running"]);
const FINAL_TASK: ReadonlySet<TaskState> = new Set<TaskState>(["done", "failed", "skipped"]);
const NODE_NAME = "browser";
const PROGRESS_FLUSH_MS = 500;
// a batch of units takes about this long, at most this many units
const BATCH_S = 0.05;
const MAX_BATCH = 64;
// a unit which broke its instance for its memory is tried again once, with the retry memory of the plan
const MEMORY_RETRIES = 1;

/** The record of a run as the backend keeps it: the record with its workflow and plans as written. */
interface Record_ {
  id: string;
  submitted_by: string;
  owner: string;
  agent: string | null;
  priority: string;
  group: string | null;
  workflow: Raw;
  sources: unknown[];
  image: string | null;
  reserve: string | null;
  state: RunState;
  tasks: Record<string, TaskState>;
  plans: Record<string, Raw>;
  backend_name: string | null;
  created: string;
  finished: string | null;
  message: string | null;
  built: string | null;
  oom_kills: Record<string, number[]>;
  merge_pending: Record<string, string>;
  pending_release: string | null;
  pending_cancel: boolean;
  pending_logs: boolean;
  local_commands: string | null;
  /** The backend which ran the run, `BROWSER_BACKEND`. */
  backend: string | null;
}

/** A run of the page: its record, the live state of its tasks, its workers. */
interface LiveRun {
  record: Record_;
  view: RunRecord;
  progress: Record<string, TaskProgress>;
  workers: Record<string, WorkerView[]>;
  /** The workers which run, to end them on a cancel. */
  live: Set<TaskWorker>;
  /** The cores (web workers) the tasks which run hold, by task. */
  held: Map<string, number>;
  cancelled: boolean;
  /** A task failed: the others end. */
  stopping: boolean;
  running: boolean;
  saving: Promise<void>;
}

/** The web workers a task of a run of the page holds, one core each. */
export interface CoreUse {
  runId: string;
  taskId: string;
  workers: number;
}

/** What the page shows of the runs: a change of the list, or of one run. */
export type BackendEvent = { type: "runs" } | { type: "run"; id: string };

const runDir = (id: string) => `runs/${id}`;
const taskDir = (id: string, task: string) => `runs/${id}/tasks/${task}`;

function view(record: Record_): RunRecord {
  return JSON.parse(pydanticJson(record)) as RunRecord;
}

/** A record of the store; one of simrun 0.6.1 and before names no backend, every run of the store ran in the browser. */
function parseRecord(text: string): Record_ {
  const fields = rawFields(text);
  const parsed = JSON.parse(text) as Record_;
  return {
    ...parsed,
    workflow: fields.workflow ?? new Raw(JSON.stringify(parsed.workflow)),
    plans: rawEntries(text, "plans"),
    backend: parsed.backend ?? BROWSER_BACKEND,
  };
}

/** What the page does for a worker: its asks, its progress, its log lines and its store. */
interface WorkerHandlers {
  ask: (service: string, requests: unknown[]) => Promise<string>;
  progress: (unit: number | null, text: string) => void;
  log: (stream: string, line: string) => void;
  store: Store;
}

/** A worker of a task with its pending replies. */
class TaskWorker {
  readonly worker: WorkerLike;
  private next = 0;
  private readonly waiting = new Map<number, (message: FromWorker) => void>();
  private ready: Promise<void>;
  broken: { message: string; memory: boolean } | null = null;
  private readonly handlers: WorkerHandlers;
  private notReady: (error: Error) => void = () => {};

  constructor(worker: WorkerLike, init: Extract<ToWorker, { type: "init" }>, handlers: WorkerHandlers) {
    this.worker = worker;
    this.handlers = handlers;
    let readyResolve: () => void = () => {};
    let readyReject: (error: Error) => void = () => {};
    this.ready = new Promise<void>((resolve, reject) => {
      readyResolve = resolve;
      readyReject = reject;
    });
    this.notReady = readyReject;
    worker.addEventListener("error", (event) => {
      // a script which failed to load has no message, an error of its code has one and its place
      const message = event.message ? `the worker failed: ${event.message}${event.filename ? ` (${event.filename}:${event.lineno})` : ""}` : "the worker could not be started";
      console.error("a worker of the browser backend failed: %o", event);
      this.broken = { message, memory: false };
      readyReject(new TaskFailure(message));
      for (const waiter of this.waiting.values()) waiter({ type: "broken", id: null, message, memory: false });
      this.waiting.clear();
    });
    worker.addEventListener("message", (event) => {
      const message = event.data as FromWorker;
      switch (message.type) {
        case "ready":
          readyResolve();
          return;
        case "broken":
          this.broken = { message: message.message, memory: message.memory };
          if (message.id === null) readyReject(new TaskFailure(message.message));
          else this.settle(message.id, message);
          return;
        case "result":
          this.settle(message.id, message);
          return;
        case "loaded":
          this.settle(message.id, message);
          return;
        case "ask":
          void handlers.ask(message.service, message.requests).then((request) => this.send({ type: "tell", id: message.id, request }));
          return;
        case "progress":
          handlers.progress(message.unit, message.text);
          return;
        case "log":
          handlers.log(message.stream, message.line);
          return;
        case "store":
          void this.serveStore(message);
          return;
      }
    });
    this.send(init);
  }

  private async serveStore(message: Extract<FromWorker, { type: "store" }>): Promise<void> {
    const store = this.handlers.store;
    try {
      let result: unknown = null;
      if (message.op === "read") result = await store.read(message.path);
      else if (message.op === "write") await store.write(message.path, message.data ?? new Uint8Array(0));
      else if (message.op === "remove") await store.remove(message.path);
      else if (message.op === "readAll") result = await store.readAll(message.path);
      else result = await store.walk(message.path);
      this.send({ type: "store-reply", id: message.id, result });
    } catch (error) {
      this.send({ type: "store-reply", id: message.id, error: String(error) });
    }
  }

  private settle(id: number, message: FromWorker): void {
    const waiter = this.waiting.get(id);
    this.waiting.delete(id);
    waiter?.(message);
  }

  private send(message: ToWorker): void {
    this.worker.postMessage(message);
  }

  /** Waits for the instance. */
  started(): Promise<void> {
    return this.ready;
  }

  /**
   * The answers of requests answered one after the other (a batch of units,
   * with their units and the marks the worker stores with their outputs), up
   * to the first which is no result; a broken instance throws `BrokenWorker`
   * with the answers before.
   */
  batch(requests: string[], units: (number | null)[], done: (string | null)[]): Promise<string[]> {
    const id = this.next++;
    return new Promise<string[]>((resolve, reject) => {
      this.waiting.set(id, (message) => {
        if (message.type === "result") resolve(message.texts);
        else if (message.type === "broken") reject(message.message === ENDED && message.id === null ? new Ended() : new BrokenWorker(message.message, message.memory, message.texts ?? []));
        else reject(new TaskFailure(`the worker answered ${message.type}`));
      });
      this.send({ type: "call", id, requests, units, done });
    });
  }

  /** The answer of one request, as text; a broken instance throws. */
  async call(request: string): Promise<string> {
    return (await this.batch([request], [null], [null]))[0] as string;
  }

  /** Loads the outputs of the task into the files of the instance, before a merge. */
  loadOutputs(): Promise<void> {
    const id = this.next++;
    return new Promise<void>((resolve, reject) => {
      this.waiting.set(id, (message) => (message.type === "loaded" ? resolve() : reject(new TaskFailure("the worker could not load the outputs"))));
      this.send({ type: "load", id });
    });
  }

  /** Ends the worker; what it was asked is answered with `Ended`. */
  end(): void {
    this.worker.terminate();
    this.notReady(new Ended());
    for (const waiter of this.waiting.values()) waiter({ type: "broken", id: null, message: ENDED, memory: false });
    this.waiting.clear();
  }
}

const ENDED = "the worker was ended";

class BrokenWorker extends Error {
  readonly memory: boolean;
  /** The answers of a batch before the instance broke. */
  readonly texts: string[];
  constructor(message: string, memory: boolean, texts: string[] = []) {
    super(message);
    this.memory = memory;
    this.texts = texts;
  }
}

/** The answer of an operation: its result, or a failure of the task. */
function result(text: string, what: string): unknown {
  const response = JSON.parse(text) as { ok?: unknown; error?: { kind: string; message: string } };
  if (response.error !== undefined) throw new TaskFailure(`${what}: ${response.error.message}`);
  return response.ok;
}

/** The backend of the page. */
export class BrowserBackend {
  private readonly options: BackendOptions;
  private readonly runs = new Map<string, LiveRun>();
  private readonly listeners = new Set<(event: BackendEvent) => void>();
  private readonly modules = new Map<string, Promise<Uint8Array>>();
  private readonly compiled = new Map<string, Promise<WebAssembly.Module>>();
  private loaded: Promise<void> | null = null;
  // the core of the last plan, which plans the tasks of its run
  private core: Core | null = null;
  // the web workers of the tasks which run, of every run of the page: a task plans with the other cores
  private busyCores = 0;
  private channel: BroadcastChannel | null;

  constructor(options: BackendOptions) {
    this.options = options;
    this.channel = typeof BroadcastChannel === "undefined" ? null : new BroadcastChannel("simrun-browser-runs");
    this.channel?.addEventListener("message", (event: MessageEvent) => void this.reload(String(event.data)));
  }

  /**
   * Stops following the other pages of the origin (the channel of the runs,
   * which keeps a process of node alive) and ends the workers of the runs
   * of this page; a run which ran is interrupted, as by a closed page.
   */
  close(): void {
    this.channel?.close();
    this.channel = null;
    for (const run of this.runs.values()) {
      for (const worker of run.live) worker.end();
      run.live.clear();
    }
  }

  /** The store of the runs. */
  get store(): Store {
    return this.options.store;
  }

  /** Calls `listener` on every change; the function returned stops it. */
  subscribe(listener: (event: BackendEvent) => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  private emit(event: BackendEvent): void {
    for (const listener of this.listeners) listener(event);
  }

  /** Reads the runs of the store once. */
  load(): Promise<void> {
    this.loaded ??= (async () => {
      for (const entry of await this.options.store.list("runs")) {
        if (entry.kind === "dir" && !this.runs.has(entry.name)) await this.reload(entry.name, false);
      }
      this.emit({ type: "runs" });
    })();
    return this.loaded;
  }

  /** Reads a run of the store again (another page changed it). */
  private async reload(id: string, emit = true): Promise<void> {
    const own = this.runs.get(id);
    if (own?.running) return;
    const text = await readText(this.options.store, `${runDir(id)}/run.json`);
    if (text === null) {
      if (this.runs.delete(id) && emit) this.emit({ type: "runs" });
      return;
    }
    let record: Record_;
    try {
      record = parseRecord(text);
    } catch {
      return;
    }
    const run: LiveRun = own ?? { record, view: view(record), progress: {}, workers: {}, live: new Set(), held: new Map(), cancelled: false, stopping: false, running: false, saving: Promise.resolve() };
    run.record = record;
    run.view = view(record);
    this.runs.set(id, run);
    await this.readProgress(run);
    if (emit) {
      this.emit({ type: "runs" });
      this.emit({ type: "run", id });
    }
  }

  /** The ledgers and the last progress lines of the tasks of a run which this page does not run, from the store. */
  private async readProgress(run: LiveRun): Promise<void> {
    const id = run.record.id;
    for (const task of Object.keys(run.record.tasks)) {
      const dir = taskDir(id, task);
      const size = await readText(this.options.store, `${dir}/units/size`);
      const lines = ((await readText(this.options.store, `${dir}/progress.jsonl`)) ?? "").split("\n").filter((l) => l !== "");
      const parse = (line: string | undefined) => (line === undefined ? null : (JSON.parse(line) as Record<string, unknown>));
      let counts: LedgerCounts | null = null;
      if (size !== null) {
        const total = Number(size);
        const done = (await this.options.store.list(`${dir}/units/done`)).length;
        counts = { pending: total - done, claimed: 0, done, total };
      }
      run.progress[task] = { counts, first: parse(lines[0]), last: parse(lines[lines.length - 1]) };
      const report = await readText(this.options.store, `${dir}/workers/${task}-w0-0.json`);
      if (report !== null) {
        const r = JSON.parse(report) as { worker: string; processes: number; units_done: number[]; peak_memory_bytes: number | null; memory_limit_bytes: number | null; failed: boolean };
        run.workers[task] = [
          {
            worker: r.worker,
            node: NODE_NAME,
            processes: r.processes,
            state: r.failed ? "failed" : "done",
            units_claimed: 0,
            units_done: r.units_done.length,
            attempts: 1,
            memory_limit_gb: r.memory_limit_bytes === null ? null : r.memory_limit_bytes / 2 ** 30,
            peak_memory_gb: r.peak_memory_bytes === null ? null : r.peak_memory_bytes / 2 ** 30,
            oom_killed: false,
          },
        ];
      }
    }
  }

  /** The records of the runs of the page, newest first. */
  list(): RunRecord[] {
    return [...this.runs.values()].map((r) => r.view).sort((a, b) => (a.created < b.created ? 1 : a.created > b.created ? -1 : 0));
  }

  /** The web workers of the tasks which run in the page, by run and task. */
  usage(): CoreUse[] {
    return [...this.runs.values()].flatMap((run) => [...run.held].map(([taskId, workers]) => ({ runId: run.record.id, taskId, workers })));
  }

  /** Whether the page has a run. */
  has(id: string): boolean {
    return this.runs.has(id);
  }

  /** The record of a run of the page. */
  record(id: string): RunRecord | null {
    return this.runs.get(id)?.view ?? null;
  }

  /** The progress of the tasks of a run. */
  progress(id: string): Record<string, TaskProgress> {
    return { ...(this.runs.get(id)?.progress ?? {}) };
  }

  /** The workers of the tasks of a run. */
  workers(id: string): Record<string, WorkerView[]> {
    return { ...(this.runs.get(id)?.workers ?? {}) };
  }

  /** Whether a run is active in the store but runs in no page: its page was closed. */
  async interrupted(id: string): Promise<boolean> {
    const run = this.runs.get(id);
    if (run === undefined || run.running || !ACTIVE.has(run.record.state)) return false;
    const locks = globalThis.navigator?.locks;
    if (locks === undefined) return true;
    const held = await locks.query();
    return !(held.held ?? []).some((lock) => lock.name === lockName(id));
  }

  /** The tasks of a workflow as the browser runs them, with the services and modules of this page. */
  async plan(workflow: Workflow) {
    const core = await this.options.core();
    this.core = core;
    return core.browserTasks({ workflow, services: this.options.services.names(), natives: Object.keys(this.options.natives) });
  }

  /** Starts a run of a workflow in the page; refuses a workflow which does not run in the browser. */
  async submit(given: Workflow, options: { group?: string | null } = {}): Promise<RunRecord> {
    await this.load();
    // the plans of the types first, as the client of the command line plans them
    const host = { services: this.options.services.names(), natives: this.options.natives, fetchModule: this.options.fetchModule };
    let workflow: Workflow;
    try {
      workflow = await planTasks(await this.options.core(), given, host, this.options.callPlan);
    } catch (error) {
      if (error instanceof PlanRefusal) throw new BrowserRefusal(error.errors);
      throw error;
    }
    const planned = await this.plan(workflow);
    if (!planned.ok) throw new BrowserRefusal(planned.errors);
    const identity = this.options.identity();
    const micros = nowMicros();
    const id = newRunId(micros);
    const created = recordTime(micros);
    const record: Record_ = {
      id,
      submitted_by: identity?.name ?? "browser",
      owner: identity?.owner ?? identity?.name ?? "browser",
      agent: identity?.kind === "agent" ? identity.name : null,
      priority: identity?.kind === "agent" ? "agent" : "owner",
      group: options.group ?? null,
      workflow: new Raw(planned.workflow ?? JSON.stringify(workflow)),
      sources: [],
      image: null,
      reserve: null,
      state: "running",
      tasks: Object.fromEntries(planned.tasks.map((t) => [t.id, "waiting" as TaskState])),
      plans: {},
      backend_name: null,
      created,
      finished: null,
      message: null,
      built: created,
      oom_kills: {},
      merge_pending: {},
      pending_release: null,
      pending_cancel: false,
      pending_logs: false,
      local_commands: null,
      backend: BROWSER_BACKEND,
    };
    const run: LiveRun = { record, view: view(record), progress: {}, workers: {}, live: new Set(), held: new Map(), cancelled: false, stopping: false, running: true, saving: Promise.resolve() };
    this.runs.set(id, run);
    const store = this.options.store;
    for (const task of planned.tasks) {
      await store.write(`${taskDir(id, task.id)}/settings.json`, this.options.pythonJson(task.settings, 2));
      await store.write(`${taskDir(id, task.id)}/provenance.json`, "[]");
    }
    await this.save(run);
    this.emit({ type: "runs" });
    void this.execute(run, planned.tasks);
    return run.view;
  }

  /** Continues a run whose page was closed, from the units it has done. */
  async resume(id: string): Promise<void> {
    const run = this.runs.get(id);
    if (run === undefined || run.running || !(await this.interrupted(id))) return;
    const planned = await this.plan(JSON.parse(run.record.workflow.text) as Workflow);
    if (!planned.ok) {
      await this.end(run, "failed", planned.errors.join("; "));
      return;
    }
    run.running = true;
    run.cancelled = false;
    void this.execute(run, planned.tasks);
  }

  /** Cancels a run of the page. */
  async cancel(id: string): Promise<void> {
    const run = this.runs.get(id);
    if (run === undefined || !ACTIVE.has(run.record.state)) return;
    if (!run.running) {
      await this.end(run, "cancelled", null);
      return;
    }
    run.cancelled = true;
    for (const worker of run.live) worker.end();
    run.live.clear();
  }

  /** Removes a run which is over from the store. */
  async remove(id: string): Promise<void> {
    const run = this.runs.get(id);
    if (run === undefined || run.running) return;
    await this.options.store.remove(runDir(id));
    this.runs.delete(id);
    this.channel?.postMessage(id);
    this.emit({ type: "runs" });
  }

  private save(run: LiveRun): Promise<void> {
    run.view = view(run.record);
    const text = pydanticJson(run.record);
    run.saving = run.saving.then(() => this.options.store.write(`${runDir(run.record.id)}/run.json`, text));
    const saved = run.saving.then(() => {
      this.channel?.postMessage(run.record.id);
    });
    this.emit({ type: "run", id: run.record.id });
    this.emit({ type: "runs" });
    return saved;
  }

  private async end(run: LiveRun, state: RunState, message: string | null): Promise<void> {
    run.record.state = state;
    run.record.message = message;
    run.record.finished = recordTime(nowMicros());
    for (const [task, taskState] of Object.entries(run.record.tasks)) {
      if (!FINAL_TASK.has(taskState)) run.record.tasks[task] = "skipped";
    }
    run.running = false;
    await this.save(run);
  }

  private async execute(run: LiveRun, tasks: BrowserTask[]): Promise<void> {
    const work = async () => {
      // the tasks run as soon as the tasks they read are done, those which
      // are ready at once side by side; the first failure stops the others
      const started = new Set(tasks.filter((t) => run.record.tasks[t.id] === "done").map((t) => t.id));
      const running = new Map<string, Promise<void>>();
      let failure: unknown = null;
      const ready = (task: BrowserTask) =>
        !started.has(task.id) && Object.values(task.inputs).every(([from]) => run.record.tasks[from] === "done");
      const start = (task: BrowserTask) => {
        started.add(task.id);
        run.record.tasks[task.id] = "running";
        const done = (async () => {
          await this.save(run);
          try {
            await this.runTask(run, task);
            run.record.tasks[task.id] = "done";
          } catch (error) {
            // a task ended by the failure of another is skipped, as the run ends
            if (!run.cancelled && !(error instanceof Cancelled) && failure === null) {
              run.record.tasks[task.id] = "failed";
              failure ??= error;
              run.stopping = true;
              for (const worker of run.live) worker.end();
            }
          }
          await this.save(run);
        })().finally(() => running.delete(task.id));
        running.set(task.id, done);
      };
      try {
        for (;;) {
          if (failure === null && !run.cancelled) for (const task of tasks.filter(ready)) start(task);
          if (running.size === 0) break;
          await Promise.race(running.values());
        }
        if (failure !== null) {
          await this.end(run, "failed", failure instanceof Error ? failure.message : String(failure));
        } else if (run.cancelled || tasks.some((t) => run.record.tasks[t.id] !== "done")) await this.end(run, "cancelled", null);
        else await this.end(run, "succeeded", null);
      } finally {
        for (const worker of run.live) worker.end();
        run.live.clear();
        run.stopping = false;
      }
    };
    const locks = globalThis.navigator?.locks;
    if (locks === undefined) await work();
    else await locks.request(lockName(run.record.id), work);
  }

  /** The module of the implementation of a task, compiled with its memory limited to `memoryBytes`. */
  private async module(task: BrowserTask, memoryBytes: number): Promise<WebAssembly.Module> {
    const implementation = task.implementation;
    if (implementation === null) throw new TaskFailure(`${task.type} has no implementation which runs in the browser`);
    const key = implementation.kind === "native" ? `native:${implementation.entry}` : `wasm:${task.type}:${implementation.module}`;
    let bytes = this.modules.get(key);
    if (bytes === undefined) {
      bytes =
        implementation.kind === "native"
          ? (this.options.natives[implementation.entry] ?? (() => Promise.reject(new TaskFailure(`no module of ${implementation.entry}`))))()
          : this.options.fetchModule(task.type, implementation.module).then(async (fetched) => {
              if (implementation.sha256 !== undefined) {
                const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", fetched as Uint8Array<ArrayBuffer>));
                const actual = [...digest].map((b) => b.toString(16).padStart(2, "0")).join("");
                if (actual !== implementation.sha256.toLowerCase()) {
                  throw new TaskFailure(`the sha256 of ${implementation.module} is ${actual}, not ${implementation.sha256}`);
                }
              }
              return fetched;
            });
      this.modules.set(key, bytes);
      bytes.catch(() => this.modules.delete(key));
    }
    // compiled once per memory limit: the workers of a task share the module
    const compiledKey = `${key}@${memoryBytes}`;
    let compiled = this.compiled.get(compiledKey);
    if (compiled === undefined) {
      compiled = bytes.then((b) => WebAssembly.compile(limitMemory(b, memoryBytes) as Uint8Array<ArrayBuffer>));
      this.compiled.set(compiledKey, compiled);
      compiled.catch(() => this.compiled.delete(compiledKey));
    }
    try {
      return await compiled;
    } catch (error) {
      if (error instanceof TaskFailure) throw error;
      throw new TaskFailure(`the module of ${task.type}: ${error instanceof Error ? error.message : String(error)}`);
    }
  }

  private async runTask(run: LiveRun, task: BrowserTask): Promise<void> {
    const id = run.record.id;
    const dir = taskDir(id, task.id);
    const store = this.options.store;
    const worker = `${task.id}-w0`;
    const pod = `${task.id}-w0-0`;
    const started = performance.now();
    const startedEpoch = nowMicros() / 1e6;
    // a task which a page resumes keeps the lines of its first page
    const lines = async (path: string) => ((await readText(store, path)) ?? "").split("\n").filter((line) => line !== "");
    const logLines: string[] = await lines(`${dir}/logs/${pod}.log`);
    const progressLines: string[] = await lines(`${dir}/progress.jsonl`);
    let progressDirty = false;
    const info = (line: string) => {
      logLines.push(`${logTime(nowMicros())} INFO simrun.browser: ${line}`);
      progressDirty = true;
    };
    const flushFiles = async () => {
      if (!progressDirty) return;
      progressDirty = false;
      await Promise.all([
        store.write(`${dir}/progress.jsonl`, progressLines.map((l) => `${l}\n`).join("")),
        store.write(`${dir}/logs/${pod}.log`, logLines.map((l) => `${l}\n`).join("")),
      ]);
    };
    const flusher = setInterval(() => void flushFiles(), PROGRESS_FLUSH_MS);
    const progressLine = (event: string, unit: number | null, fields: string | null) => {
      const head = `{"time":${JSON.stringify(pythonTime(nowMicros()))},"worker":${JSON.stringify(worker)},"event":${JSON.stringify(event)},"unit":${unit === null ? "null" : unit}`;
      const rest = fields !== null && fields.trim() !== "{}" ? `,${fields.trim().slice(1)}` : "}";
      const line = this.options.pythonJson(head + rest);
      progressLines.push(line);
      progressDirty = true;
      const parsed = JSON.parse(line) as Record<string, unknown>;
      const current = run.progress[task.id] ?? { counts: null, first: null, last: null };
      run.progress[task.id] = { ...current, first: current.first ?? parsed, last: parsed };
    };
    const workers: TaskWorker[] = [];
    const unitsDone: number[] = [];
    let unitSeconds = 0;
    let processes = 1;
    let perWorkerGb = task.resources.memory_per_worker_gb;
    let failed = false;
    let ledger: MemoryLedger | null = null;
    const workerView = (state: WorkerView["state"]): WorkerView => ({
      worker,
      node: NODE_NAME,
      processes,
      state,
      units_claimed: ledger?.counts().claimed ?? 0,
      units_done: unitsDone.length,
      attempts: 1,
      memory_limit_gb: (processes * perWorkerGb) + task.resources.memory_base_gb,
      peak_memory_gb: null,
      oom_killed: false,
    });
    const changed = () => {
      if (ledger !== null) run.progress[task.id] = { ...(run.progress[task.id] ?? { first: null, last: null }), counts: ledger.counts() };
      run.workers[task.id] = [workerView(failed ? "failed" : "running")];
      this.emit({ type: "run", id });
    };

    const halted = () => run.cancelled || run.stopping;
    const spawn = async (memoryGb: number): Promise<TaskWorker> => {
      if (halted()) throw new Cancelled();
      const memoryBytes = Math.min(memoryGb, MAX_INSTANCE_GB) * 2 ** 30;
      const module = await this.module(task, memoryBytes);
      const inputs = Object.fromEntries(Object.entries(task.inputs).map(([port, [from, out]]) => [port, `${taskDir(id, from)}/out/${out}`]));
      const instance: TaskWorker = new TaskWorker(
        this.options.createWorker(),
        { type: "init", module, name: worker, taskDir: dir, inputs, memoryLimit: memoryBytes, store: this.options.storeSpec },
        {
          store,
          ask: async (service, requests) => JSON.stringify({ op: "tell", ...(await this.options.services.answer(service, requests)) }),
          progress: (unit, text) => progressLine("progress", unit, text),
          log: (_stream, line) => {
            logLines.push(line);
            progressDirty = true;
          },
        },
      );
      workers.push(instance);
      run.live.add(instance);
      await instance.started();
      return instance;
    };
    const request = (op: string, extra = "") =>
      `{"op":${JSON.stringify(op)},"settings":${task.unit_settings}${extra},"paths":{"out":"/out","inputs":{${Object.keys(task.inputs)
        .sort()
        .map((p) => `${JSON.stringify(p)}:${JSON.stringify(`/inputs/${p}`)}`)
        .join(",")}},"scratch":"/scratch","task":"/task"}}`;
    // the cores this task holds of those of the page
    let held = 0;
    const plan = (units: number | null) => {
      const free = Math.max(1, this.options.node.cores - this.busyCores);
      const planned = rawFields(this.planText(task, units, free)).plan;
      if (planned === undefined) throw new TaskFailure(`no plan of ${task.id}`);
      run.record.plans[task.id] = planned;
      return JSON.parse(planned.text) as { shape: { processes: number; per_worker_gb: number; retry_per_worker_gb: number } };
    };

    try {
      info(`task ${task.id}: ${task.type} in the browser`);
      if (!task.split) {
        const shape = plan(null).shape;
        held = 1;
        this.busyCores += held;
        run.held.set(task.id, held);
        perWorkerGb = shape.per_worker_gb;
        await this.save(run);
        const first = await spawn(perWorkerGb);
        changed();
        const began = performance.now();
        const summary = await first.call(request("run"));
        result(summary, `task ${task.id} failed`);
        unitSeconds = (performance.now() - began) / 1000;
        await this.writeSummary(dir, summary);
      } else {
        const first = await spawn(perWorkerGb);
        const counted = result(await first.call(`{"op":"count_units","settings":${task.unit_settings}}`), `task ${task.id}: count_units`);
        if (typeof counted !== "number" || !Number.isInteger(counted) || counted < 0) throw new TaskFailure(`task ${task.id}: count_units answered no number of units: ${JSON.stringify(counted)}`);
        const units = counted;
        const shape = plan(units).shape;
        perWorkerGb = shape.per_worker_gb;
        processes = Math.max(1, Math.min(shape.processes, units || 1));
        held = processes;
        this.busyCores += held;
        run.held.set(task.id, held);
        await this.save(run);
        await store.write(`${dir}/units/size`, String(units));
        await store.write(`${dir}/units/heartbeats/${worker}`, "");
        const done = (await store.list(`${dir}/units/done`)).map((e) => Number(e.name)).filter((n) => Number.isInteger(n));
        ledger = new MemoryLedger(units, done);
        unitsDone.push(...ledger.doneUnits());
        run.progress[task.id] = { counts: ledger.counts(), first: null, last: null };
        info(`worker ${worker}: ${processes} web workers, ${units} units${done.length > 0 ? `, ${done.length} done before` : ""}`);
        await Promise.all(Array.from({ length: processes - workers.length }, () => spawn(perWorkerGb)));
        changed();
        let memoryRetries = 0;
        let stop: Error | null = null;
        // a worker gets a batch of units, as many as take about BATCH_S by the
        // units done so far (one before the first is done), and at most a share
        // of what is pending, so that the workers end together
        const batchSize = (): number => {
          const counts = ledger!.counts();
          const mean = unitsDone.length > done.length ? unitSeconds / (unitsDone.length - done.length) : Infinity;
          const share = Math.ceil(counts.pending / (processes * 2));
          return Math.max(1, Math.min(MAX_BATCH, share, Math.floor(BATCH_S / mean)));
        };
        const loop = async (instance: TaskWorker): Promise<void> => {
          let me = instance;
          result(await me.call(request("setup")), `task ${task.id}: setup`);
          while (stop === null && !halted()) {
            const claimed: number[] = [];
            for (let size = batchSize(); claimed.length < size; ) {
              const unit = ledger!.claim(worker);
              if (unit === null) break;
              claimed.push(unit);
            }
            if (claimed.length === 0) return;
            changed();
            const began = performance.now();
            let texts: string[];
            let broken: BrokenWorker | null = null;
            try {
              texts = await me.batch(
                claimed.map((unit) => request("unit", `,"index":${unit}`)),
                claimed,
                claimed.map((unit) => `${dir}/units/done/${unit}`),
              );
            } catch (error) {
              if (!(error instanceof BrokenWorker)) {
                for (const unit of claimed) ledger!.release(unit, worker);
                throw error;
              }
              broken = error;
              texts = error.texts;
            }
            const seconds = (performance.now() - began) / 1000;
            let failure: string | null = null;
            texts.forEach((text, k) => {
              const unit = claimed[k] as number;
              const response = JSON.parse(text) as { error?: { message: string } };
              if (response.error !== undefined) {
                failure ??= `task ${task.id} failed: unit ${unit}: ${response.error.message}`;
                ledger!.release(unit, worker);
                return;
              }
              ledger!.complete(unit, worker);
              unitsDone.push(unit);
              progressLine("unit_done", unit, null);
            });
            for (const unit of claimed.slice(texts.length)) ledger!.release(unit, worker);
            unitSeconds += (seconds * texts.length) / Math.max(1, claimed.length);
            changed();
            if (failure !== null) throw new TaskFailure(failure);
            if (broken !== null) {
              const unit = claimed[texts.length] as number;
              if (broken.memory && memoryRetries < MEMORY_RETRIES && !halted()) {
                memoryRetries++;
                (run.record.oom_kills[worker] ??= []).push(0);
                perWorkerGb = shape.retry_per_worker_gb;
                info(`unit ${unit}: ${broken.message}; again with ${perWorkerGb} GiB per worker`);
                me.end();
                run.live.delete(me);
                me = await spawn(perWorkerGb);
                result(await me.call(request("setup")), `task ${task.id}: setup`);
                continue;
              }
              throw new TaskFailure(`task ${task.id} failed: unit ${unit}: ${broken.message}`);
            }
          }
        };
        await Promise.all(
          [...workers].map((instance) =>
            loop(instance).catch((error: unknown) => {
              if (error instanceof Ended && (stop !== null || halted())) return;
              stop ??= error instanceof Error ? error : new Error(String(error));
              for (const w of workers) if (w !== instance) w.end();
            }),
          ),
        );
        if (halted()) throw new Cancelled();
        if (stop !== null) throw stop;
        if (!ledger.isComplete()) throw new TaskFailure(`task ${task.id}: units ${ledger.missing().join(", ")} are not done`);
        const merger = workers[workers.length - 1]!;
        const began = performance.now();
        await merger.loadOutputs();
        const summary = await merger.call(request("merge"));
        result(summary, `task ${task.id} failed: merge`);
        await this.writeSummary(dir, summary);
        await store.write(`${dir}/out/.simrun-merged`, "");
        info(`merged ${task.id} in ${((performance.now() - began) / 1000).toFixed(1)} s`);
      }
    } catch (error) {
      failed = true;
      if (!(error instanceof Cancelled) && !halted()) info(`task ${task.id} failed: ${error instanceof Error ? error.message : String(error)}`);
      throw error;
    } finally {
      this.busyCores -= held;
      run.held.delete(task.id);
      clearInterval(flusher);
      for (const instance of workers) {
        instance.end();
        run.live.delete(instance);
      }
      const report = {
        worker,
        node: NODE_NAME,
        processes,
        units_done: [...unitsDone].sort((a, b) => a - b),
        seconds: (performance.now() - started) / 1000,
        // not measured: the browser gives no peak of the memory of a web worker
        // (`performance.measureUserAgentSpecificMemory` samples the whole page
        // and its workers at its next garbage collection, no peak of a task),
        // and the memory of a module (its linear memory) is only a part of it;
        // null is a report without a measurement, which learns no memory
        peak_memory_bytes: null,
        memory_limit_bytes: Math.round((processes * perWorkerGb + task.resources.memory_base_gb) * 2 ** 30),
        per_worker_gb: perWorkerGb,
        oom_kills: 0,
        unit_seconds: unitSeconds,
        failed,
        started: startedEpoch,
        prepare_seconds: 0,
        cpu_seconds: 0,
        throttled_seconds: null,
      };
      progressDirty = true;
      await flushFiles();
      await store.write(`${dir}/workers/${pod}.json`, this.options.pythonJson(floatReport(report), 2));
      await store.write(`${dir}/logs/index.json`, this.options.pythonJson(JSON.stringify([{ node: NODE_NAME, pod, file: `${pod}.log` }]), 2));
      run.workers[task.id] = [workerView(failed ? "failed" : "done")];
      this.emit({ type: "run", id });
    }
  }

  private planText(task: BrowserTask, units: number | null, cores: number): string {
    // the core is loaded: the plan of the task on the browser as a node with the cores no other task uses
    const node = this.options.node;
    const request = {
      // planned alone: its inputs name tasks the request of the plan does not have
      task: { ...(task.task as Record<string, unknown>), inputs: {}, stage: [] },
      resources: task.resources,
      nodes: [{ name: NODE_NAME, cores, memory_gb: node.memoryGb, gpus: 0, reserved_by: null, allocatable_cores: cores, allocatable_memory_gb: node.memoryGb }],
      mode: task.mode,
      priority: "owner",
      units,
      pod_start_s: 0,
    };
    if (this.core === null) throw new TaskFailure("the core is not loaded");
    try {
      return this.core.planText(request);
    } catch (error) {
      throw new TaskFailure(`task ${task.id}: ${error instanceof Error ? error.message : String(error)}`);
    }
  }


  private async writeSummary(dir: string, response: string): Promise<void> {
    const summary = JSON.parse(response) as { ok?: unknown };
    if (summary.ok === null || summary.ok === undefined) return;
    await this.options.store.write(`${dir}/out/summary.json`, this.options.pythonJson(response, undefined, "ok"));
  }

  /** The files of a run below its directory, for a download or an upload. */
  async files(id: string): Promise<{ path: string; data: Uint8Array }[]> {
    const store = this.options.store;
    const files = await store.walk(runDir(id));
    return Promise.all(files.map(async (f) => ({ path: f.path, data: (await store.read(`${runDir(id)}/${f.path}`)) ?? new Uint8Array(0) })));
  }

  /** The output files of a task, as `/runs/{id}/outputs/{task}` lists them: their paths relative to the store. */
  async outputs(id: string, task: string): Promise<{ path: string; bytes: number }[]> {
    const out = `${taskDir(id, task)}/out`;
    const files = await this.options.store.walk(out);
    // relative to the store, without the marker of the merge, as the service lists them
    return files.filter((f) => f.path.split("/").pop() !== ".simrun-merged").map((f) => ({ path: `${out}/${f.path}`, bytes: f.size }));
  }

  /** An output file of a task. */
  outputFile(id: string, task: string, path: string): Promise<Uint8Array | null> {
    return this.options.store.read(`${taskDir(id, task)}/out/${path}`);
  }

  /** The logs of a task: the lines of every worker, each after a header. */
  async logs(id: string, task: string, tailLines = 300): Promise<string> {
    const dir = `${taskDir(id, task)}/logs`;
    const index = await readText(this.options.store, `${dir}/index.json`);
    const pods = index === null ? (await this.options.store.list(dir)).filter((e) => e.name.endsWith(".log")).map((e) => ({ pod: e.name.slice(0, -4), file: e.name })) : (JSON.parse(index) as { pod: string; file: string }[]);
    const parts: string[] = [];
    for (const { pod, file } of pods) {
      const text = (await readText(this.options.store, `${dir}/${file}`)) ?? "";
      const lines = text.split("\n").filter((l) => l !== "");
      parts.push(`==> ${NODE_NAME} (${pod}) <==\n${lines.slice(-tailLines).join("\n")}`);
    }
    return parts.join("\n");
  }
}

function lockName(id: string): string {
  return `simrun-browser-run-${id}`;
}

/** The report as JSON text with its float fields written as floats, as the dataclass of python writes them. */
function floatReport(report: Record<string, unknown>): string {
  const float = (value: unknown) => (typeof value === "number" && Number.isInteger(value) ? `${value}.0` : JSON.stringify(value));
  const floats = new Set(["seconds", "per_worker_gb", "unit_seconds", "started", "prepare_seconds", "cpu_seconds"]);
  return `{${Object.entries(report)
    .map(([key, value]) => `${JSON.stringify(key)}:${floats.has(key) && value !== null ? float(value) : JSON.stringify(value)}`)
    .join(",")}}`;
}
