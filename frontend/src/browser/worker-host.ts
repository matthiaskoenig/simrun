/**
 * The web worker side of the browser backend: one instance of a unit module
 * with its files in memory (`memfs.ts`), served over a port (`protocol.ts`).
 *
 * At its start the worker loads the outputs its input ports read
 * (`/inputs/<port>`, read only) and the files of the task (`/task`: the
 * settings, the provenance) from the store; `/out` starts empty and `load`
 * fills it with the outputs of every unit before a merge. After every
 * operation it writes what the module changed below `/out` and `/task` into
 * the store, before it answers.
 */
import type { FromWorker, Port, StoreSpec, ToWorker } from "./protocol";
import { MemFs } from "./memfs";
import { OpfsStore, type Store, type StoredFile } from "./store";
import { UnitBroken, UnitInstance } from "./unit";
import { blockingSleep } from "./wasi";

// the files of a task directory which are not the module's: the harness's
const NOT_TASK_FILES = /^(out|units|workers|logs|recorded)\/|^progress\.jsonl$/;

/** The store of the page, through messages (a store in memory). */
class PageStore implements Store {
  readonly kind = "memory" as const;
  private next = 0;
  private readonly waiting = new Map<number, { resolve: (value: unknown) => void; reject: (error: Error) => void }>();
  private readonly port: Port;

  constructor(port: Port) {
    this.port = port;
  }

  reply(id: number, result: unknown, error?: string): void {
    const waiter = this.waiting.get(id);
    this.waiting.delete(id);
    if (error !== undefined) waiter?.reject(new Error(error));
    else waiter?.resolve(result);
  }

  private ask<T>(op: "read" | "write" | "remove" | "walk" | "readAll", path: string, data?: Uint8Array): Promise<T> {
    const id = this.next++;
    return new Promise<T>((resolve, reject) => {
      this.waiting.set(id, { resolve: resolve as (value: unknown) => void, reject });
      const message: FromWorker = { type: "store", id, op, path, data };
      this.port.postMessage(message, data ? [data.buffer] : []);
    });
  }

  read(path: string): Promise<Uint8Array | null> {
    return this.ask("read", path);
  }
  write(path: string, data: Uint8Array | string): Promise<void> {
    const bytes = typeof data === "string" ? new TextEncoder().encode(data) : data.slice();
    return this.ask("write", path, bytes);
  }
  remove(path: string): Promise<void> {
    return this.ask("remove", path);
  }
  walk(dir: string): Promise<StoredFile[]> {
    return this.ask("walk", dir);
  }
  async readAll(dir: string, skip: (path: string) => boolean = () => false): Promise<[string, Uint8Array][]> {
    // the page reads them all: what to skip is the worker's
    const files: [string, Uint8Array][] = await this.ask("readAll", dir);
    return files.filter(([path]) => !skip(path));
  }
  list(): Promise<never[]> {
    return Promise.resolve([]);
  }
}

async function openStore(spec: StoreSpec, port: Port): Promise<Store> {
  if (spec.kind === "page") return new PageStore(port);
  const store = await OpfsStore.open(spec.root);
  if (store === null) throw new UnitBroken("the worker cannot open the store of the browser");
  return store;
}

/** Serves one instance over a port, `self` of a web worker or a port of the tests. */
export function serveUnitWorker(port: Port): void {
  let fs: MemFs | null = null;
  let unit: UnitInstance | null = null;
  let store: Store | null = null;
  let taskDir = "";
  let current: number | null = null;
  const post = (message: FromWorker, transfer: Transferable[] = []) => port.postMessage(message, transfer);

  /** Puts the files of a directory of the store at `at`, but those `skip` names and those the instance has. */
  const load = async (into: MemFs, dir: string, at: string, skip: (path: string) => boolean = () => false): Promise<void> => {
    for (const [path, data] of await store!.readAll(dir, (path) => skip(path) || into.get(`${at}/${path}`) !== undefined)) into.put(`${at}/${path}`, data);
  };

  const flush = async (): Promise<void> => {
    const changes = fs!.takeChanges(["/out", "/task"]);
    const where = (path: string) => (path.startsWith("/out/") ? `${taskDir}/out/${path.slice(5)}` : `${taskDir}/${path.slice(6)}`);
    await Promise.all([...changes.written.map(([path, data]) => store!.write(where(path), data)), ...changes.removed.map((path) => store!.remove(where(path)))]);
  };

  // the call which runs: its requests, the next one, the answers so far
  let call: { id: number; requests: string[]; units: (number | null)[]; done: (string | null)[]; next: number; texts: string[] } | null = null;

  /** Stores the outputs, then the marks of the units answered ok. */
  const persist = async (texts: string[]): Promise<void> => {
    await flush();
    const marks = call!.done.slice(0, texts.length).filter((mark, k) => mark !== null && (JSON.parse(texts[k] as string) as object).hasOwnProperty("ok")) as string[];
    await Promise.all(marks.map((mark) => store!.write(mark, "")));
  };

  /** Answers the requests of the call from `text`, the answer of the current one if given, until one asks or all are answered. */
  const step = async (text: string | null): Promise<void> => {
    const c = call!;
    let answer = text;
    try {
      for (;;) {
        if (answer === null) {
          if (c.next >= c.requests.length) break;
          current = c.units[c.next] ?? null;
          answer = unit!.callText(c.requests[c.next] as string);
        }
        const response = JSON.parse(answer) as { ask?: { service: string; requests: unknown[] }; ok?: unknown };
        if (response.ask !== undefined) {
          post({ type: "ask", id: c.id, service: response.ask.service, requests: response.ask.requests });
          return;
        }
        c.texts.push(answer);
        c.next += 1;
        answer = null;
        if (!("ok" in response)) break;
      }
    } catch (error) {
      const broken = error instanceof UnitBroken ? error : new UnitBroken(String(error));
      await persist(c.texts);
      call = null;
      post({ type: "broken", id: c.id, message: broken.message, memory: broken.memory, texts: c.texts });
      return;
    }
    await persist(c.texts);
    call = null;
    post({ type: "result", id: c.id, texts: c.texts, memory: unit!.peakMemory });
  };

  const handle = async (message: ToWorker): Promise<void> => {
    switch (message.type) {
      case "init": {
        try {
          taskDir = message.taskDir;
          store = await openStore(message.store, port);
          fs = new MemFs();
          const ports = Object.keys(message.inputs).sort();
          for (const name of ports) await load(fs, message.inputs[name] as string, `/inputs/${name}`);
          await load(fs, taskDir, "/task", (path) => NOT_TASK_FILES.test(path));
          unit = await UnitInstance.instantiate(message.module, {
            fs,
            preopens: [
              { path: "/out", writable: true },
              ...ports.map((name) => ({ path: `/inputs/${name}`, writable: false })),
              { path: "/scratch", writable: true },
              { path: "/task", writable: true },
            ],
            log: (stream, line) => post({ type: "log", stream, line }),
            progress: (_value, text) => post({ type: "progress", id: call?.id ?? -1, unit: current, text }),
            sleep: blockingSleep(),
            memoryLimit: message.memoryLimit ?? undefined,
          });
          post({ type: "ready" });
        } catch (error) {
          post({ type: "broken", id: null, message: error instanceof Error ? error.message : String(error), memory: error instanceof UnitBroken && error.memory });
        }
        return;
      }
      case "call":
        call = { id: message.id, requests: message.requests, units: message.units, done: message.done, next: 0, texts: [] };
        return step(null);
      case "tell": {
        let text: string;
        try {
          text = unit!.callText(message.request);
        } catch (error) {
          const c = call!;
          const broken = error instanceof UnitBroken ? error : new UnitBroken(String(error));
          await persist(c.texts);
          call = null;
          post({ type: "broken", id: c.id, message: broken.message, memory: broken.memory, texts: c.texts });
          return;
        }
        return step(text);
      }
      case "load":
        await load(fs!, `${taskDir}/out`, "/out");
        post({ type: "loaded", id: message.id });
        return;
      case "store-reply":
        if (store instanceof PageStore) store.reply(message.id, message.result, message.error);
        return;
    }
  };

  // the messages of one instance are handled one after the other, the replies of the store at once
  let queue: Promise<void> = Promise.resolve();
  port.addEventListener("message", (event: MessageEvent) => {
    const message = event.data as ToWorker;
    if (message.type === "store-reply") void handle(message);
    else queue = queue.then(() => handle(message));
  });
}
