/**
 * The browser backend of the app (`simrun-core/browser` of the package
 * simrun-core): the runs of this browser
 * beside the runs of the service, run in web workers of the page and kept in
 * the store of the browser (OPFS, in memory where it has none).
 *
 * The backend is made once, when the app first needs it, with the task types
 * of the service (`/task-types/manifests`), the host services of the page
 * (`simrun-core/browser/services`) and the native entries it has a module for
 * (`demo.squares`, the example unit module of the package). Its runs are
 * `RunItem`s of the list and `useBrowserRun` follows one, as `useRun` follows
 * a run of the service.
 */
import { createCore, demoSquaresUrl, loadModule, pythonJson } from "simrun-core";
import type { BrowserBackend, CoreUse } from "simrun-core/browser/executor";
import type { PlanHost } from "simrun-core/browser/plans";
import { services } from "simrun-core/browser/services";
import { getCurrentScope, onScopeDispose, ref, shallowRef, watch, type Ref } from "vue";
import { api, ApiError, type RunItem, type RunRecord, type TaskProgress, type WorkerView, type Workflow } from "../api/client";
import { authorized } from "../api/http";
import { auth } from "../auth";
import { runProgress } from "../lib/progress";

/** Whether this browser can run workflows: web workers and WebAssembly. */
export const supported = typeof Worker !== "undefined" && typeof WebAssembly !== "undefined";

/** The cores and the memory budget the browser plans its tasks with. */
export function browserNode(): { cores: number; memoryGb: number } {
  const cores = Math.max(1, globalThis.navigator?.hardwareConcurrency ?? 4);
  // `deviceMemory` is rounded and at most 8 (Chrome): a machine which reports 8
  // has at least as much, the budget of the instances is twice it
  const reported = (globalThis.navigator as { deviceMemory?: number } | undefined)?.deviceMemory;
  const memoryGb = reported === undefined || reported >= 8 ? 16 : Math.max(1, reported);
  return { cores, memoryGb };
}

let backend: Promise<BrowserBackend> | null = null;
const runs = shallowRef<RunItem[]>([]);
/** The web workers of the tasks which run in this page, by run and task (`BrowserBackend.usage`). */
export const browserUsage = shallowRef<CoreUse[]>([]);
const version = ref(0);
/** Whether the runs of the store were read (or there is no backend in this browser). */
export const browserReady = ref(!supported);

async function fetchBytes(path: string): Promise<Uint8Array> {
  const response = await fetch(path, { headers: path.startsWith("/") ? authorized(auth.token.value) : undefined });
  if (!response.ok) throw new ApiError(response.status, `${path}: ${response.status} ${response.statusText}`.trim());
  return new Uint8Array(await response.arrayBuffer());
}

function item(record: RunRecord, backendRuns: BrowserBackend): RunItem {
  const active = record.state === "running" || record.state === "queued" || record.state === "submitting";
  return {
    id: record.id,
    state: record.state,
    group: record.group ?? null,
    submitted_by: record.submitted_by,
    agent: record.agent ?? null,
    priority: record.priority,
    tasks: record.tasks,
    created: record.created,
    finished: record.finished ?? null,
    message: record.message ?? null,
    backend: record.backend ?? null,
    owner: record.owner,
    workflow: record.workflow.name,
    progress: active ? runProgress(record.tasks, backendRuns.progress(record.id)) : null,
  };
}

/** The modules of the page and of the service the plans and the units of the browser run. */
export function planHost(): PlanHost {
  return {
    services: services.names(),
    natives: { "demo.squares": () => fetchBytes(demoSquaresUrl.href) },
    fetchModule: (type, module) =>
      fetchBytes(/^https?:\/\//.test(module) ? module : `/task-types/${encodeURIComponent(type)}/modules/${module.split("/").map(encodeURIComponent).join("/")}`),
  };
}

/** The backend of this page, made at its first use. */
export function browserBackend(): Promise<BrowserBackend> {
  backend ??= (async () => {
    // the backend is a chunk of its own, loaded with the first run of the browser it shows
    const [{ BrowserBackend }, { MemoryStore, OpfsStore }, { createUnitWorker }] = await Promise.all([
      import("simrun-core/browser/executor"),
      import("simrun-core/browser/store"),
      import("simrun-core/browser/worker"),
    ]);
    const store = (await OpfsStore.open()) ?? new MemoryStore();
    let core: ReturnType<typeof createCore> | null = null;
    const made = new BrowserBackend({
      store,
      storeSpec: store.kind === "opfs" ? { kind: "opfs", root: "simrun" } : { kind: "page" },
      // the task types of the service, asked once per page
      core: () => (core ??= api.taskTypeManifests().then(createCore).catch((error: unknown) => {
        core = null;
        throw error;
      })),
      pythonJson,
      services,
      natives: planHost().natives,
      fetchModule: planHost().fetchModule,
      createWorker: createUnitWorker,
      node: browserNode(),
      identity: () => auth.identity.value,
    });
    await loadModule();
    const refresh = () => {
      runs.value = made.list().map((record) => item(record, made));
      browserUsage.value = made.usage();
      version.value += 1;
    };
    made.subscribe(refresh);
    await made.load();
    refresh();
    return made;
  })();
  return backend;
}

/** The runs of this browser, newest first; the first call reads the store. */
export function useBrowserRuns(): Ref<RunItem[]> {
  if (supported) {
    void browserBackend()
      .catch((error: unknown) => console.error("the browser backend failed: %o", error))
      .finally(() => (browserReady.value = true));
  }
  return runs;
}

/** What `useBrowserRun` gives, as `useRun` of a run of the service. */
export interface BrowserRun {
  record: Ref<RunRecord | null>;
  progress: Ref<Record<string, TaskProgress>>;
  workers: Ref<Record<string, WorkerView[]>>;
  /** Whether the run is active but runs in no page: its page was closed. */
  interrupted: Ref<boolean>;
}

/** The live state of the run `id` of this browser; empty while it is no run of the browser. */
export function useBrowserRun(id: Readonly<Ref<string | null>>): BrowserRun {
  const record = shallowRef<RunRecord | null>(null);
  const progress = shallowRef<Record<string, TaskProgress>>({});
  const workers = shallowRef<Record<string, WorkerView[]>>({});
  const interrupted = ref(false);
  let stop: (() => void) | null = null;
  // the changes of a run come in bursts (a unit done per worker): one update per frame
  let pending = false;

  const follow = async (runId: string | null): Promise<void> => {
    stop?.();
    stop = null;
    record.value = null;
    progress.value = {};
    workers.value = {};
    interrupted.value = false;
    if (runId === null || !supported) return;
    const b = await browserBackend();
    if (id.value !== runId) return;
    const update = () => {
      pending = false;
      record.value = b.record(runId);
      progress.value = b.progress(runId);
      workers.value = b.workers(runId);
      void b.interrupted(runId).then((value) => {
        if (id.value === runId) interrupted.value = value;
      });
    };
    stop = b.subscribe((event) => {
      if (event.type === "run" && event.id === runId && !pending) {
        pending = true;
        requestAnimationFrame(update);
      }
    });
    update();
  };

  watch(id, (value) => void follow(value), { immediate: true });
  if (getCurrentScope()) onScopeDispose(() => stop?.());
  return { record, progress, workers, interrupted };
}

/** Saves bytes as a file of the browser. */
function save(data: Uint8Array<ArrayBuffer>, name: string, type: string): void {
  const url = URL.createObjectURL(new Blob([data], { type }));
  const link = document.createElement("a");
  link.href = url;
  link.download = name;
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 10_000);
}

/** The actions on the runs of this browser. */
export const browserRuns = {
  /** Starts a run of a workflow in this browser. */
  async submit(workflow: Workflow, group: string | null): Promise<RunRecord> {
    return (await browserBackend()).submit(workflow, { group });
  },
  /** The tasks of a workflow as the browser runs them, or why it does not. */
  async plan(workflow: Workflow) {
    return (await browserBackend()).plan(workflow);
  },
  /** The record of a run of this browser, null for another run. */
  async record(id: string): Promise<RunRecord | null> {
    if (!supported) return null;
    const b = await browserBackend();
    await b.load();
    return b.record(id);
  },
  async cancel(id: string): Promise<void> {
    await (await browserBackend()).cancel(id);
  },
  async resume(id: string): Promise<void> {
    await (await browserBackend()).resume(id);
  },
  async remove(id: string): Promise<void> {
    await (await browserBackend()).remove(id);
  },
  /** Downloads a run as `<workflow>-<run>.zip`, the files of its directory. */
  async download(id: string): Promise<void> {
    const b = await browserBackend();
    const record = b.record(id);
    const { zip } = await import("simrun-core/browser/archive");
    save(zip(await b.files(id)), `${record?.workflow.name ?? "run"}-${id}.zip`, "application/zip");
  },
  /** Uploads a run which is over to the service, where it is one of its runs. */
  async upload(id: string): Promise<void> {
    const b = await browserBackend();
    const { tar } = await import("simrun-core/browser/archive");
    const files = await b.files(id);
    // the ledger of a task has its directories of pending and claimed units, empty once it is complete
    const ledgers = files.filter((f) => /^tasks\/[^/]+\/units\/size$/.test(f.path)).flatMap((f) => [f.path.replace(/size$/, "pending"), f.path.replace(/size$/, "claimed")]);
    await api.importRun(tar(files, new Date(), ledgers));
  },
  outputs: async (id: string, task: string) => (await browserBackend()).outputs(id, task),
  outputFile: async (id: string, task: string, path: string) => (await browserBackend()).outputFile(id, task, path),
  logs: async (id: string, task: string, tailLines?: number) => (await browserBackend()).logs(id, task, tailLines),
  /** The changes of the list, to recompute what depends on it. */
  version,
};
