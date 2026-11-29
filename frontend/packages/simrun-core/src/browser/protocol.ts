/**
 * The messages between the page (the coordinator of a task) and a web worker
 * which hosts one instance of a unit module (`worker-host.ts`).
 *
 * The page sends the module (compiled once), the directories of the task in
 * the store and the requests of the unit ABI as text; the worker answers the
 * responses as text, asks the host services through the page, reports the
 * progress of the module and its log lines, and writes the files of the module
 * into the store after every operation (itself into OPFS, through the page into
 * a store in memory), so that an operation answered is an operation whose
 * outputs are stored.
 */

/** The most memory an instance may grow to, in GiB: the 32 bit memory of a module. */
export const MAX_INSTANCE_GB = 4;

/** Where the worker finds the store: the directory of OPFS, or the page (a store in memory). */
export type StoreSpec = { kind: "opfs"; root: string } | { kind: "page" };

/** What the page sends a worker. */
export type ToWorker =
  | {
      type: "init";
      module: WebAssembly.Module;
      /** The worker, for its log. */
      name: string;
      /** The directory of the task in the store, `runs/<id>/tasks/<task>`. */
      taskDir: string;
      /** The directories in the store of the outputs its input ports read, by port. */
      inputs: Record<string, string>;
      /** The memory the instance may grow to, in bytes. */
      memoryLimit: number | null;
      store: StoreSpec;
    }
  /**
   * Requests answered one after the other, a batch of units or one operation:
   * the unit of each (for its progress), and the mark of the ledger the worker
   * writes into the store once the outputs of the units are stored. The batch
   * ends at the first answer which is no result.
   */
  | { type: "call"; id: number; requests: string[]; units: (number | null)[]; done: (string | null)[] }
  | { type: "tell"; id: number; request: string }
  | { type: "load"; id: number }
  | { type: "store-reply"; id: number; result?: unknown; error?: string };

/** What a worker sends the page. */
export type FromWorker =
  | { type: "ready" }
  /** The instance broke (`id` null: it did not start); `texts` the answers before, whose outputs are stored. */
  | { type: "broken"; id: number | null; message: string; memory: boolean; texts?: string[] }
  /** The answers of a call, as many as were answered: the last one is an error when there are fewer than requests. */
  | { type: "result"; id: number; texts: string[] }
  | { type: "ask"; id: number; service: string; requests: unknown[] }
  | { type: "progress"; id: number; unit: number | null; text: string }
  | { type: "log"; stream: "stdout" | "stderr"; line: string }
  | { type: "loaded"; id: number }
  | { type: "store"; id: number; op: "read" | "write" | "remove" | "walk" | "readAll"; path: string; data?: Uint8Array };

/** A port of messages: a worker, its `self`, or one end of the in-process pair of the tests. */
export interface Port {
  postMessage(message: unknown, transfer?: Transferable[]): void;
  addEventListener(type: "message", listener: (event: MessageEvent) => void): void;
  removeEventListener(type: "message", listener: (event: MessageEvent) => void): void;
}

/** A worker the page can end. */
export interface WorkerLike extends Port {
  terminate(): void;
  addEventListener(type: "message" | "error", listener: (event: MessageEvent & ErrorEvent) => void): void;
}
