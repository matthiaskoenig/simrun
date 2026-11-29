/**
 * A web worker in the same thread, for the tests in node: a pair of ports
 * whose messages are delivered in a later task, as a worker's are, and the
 * unit host of `worker-host.ts` on one end.
 */
import type { Port, WorkerLike } from "./protocol.js";
import { serveUnitWorker } from "./worker-host.js";

type Listener = (event: MessageEvent & ErrorEvent) => void;

class End implements Port {
  other: End | null = null;
  private readonly listeners = new Set<Listener>();
  closed = false;

  postMessage(message: unknown): void {
    const other = this.other;
    setTimeout(() => {
      if (this.closed || other === null || other.closed) return;
      for (const listener of other.listeners) listener({ data: message } as MessageEvent & ErrorEvent);
    }, 0);
  }

  addEventListener(type: string, listener: Listener): void {
    if (type === "message") this.listeners.add(listener);
  }

  removeEventListener(_type: string, listener: Listener): void {
    this.listeners.delete(listener);
  }
}

/** A worker which serves a unit instance in this thread. */
export function inProcessWorker(): WorkerLike {
  const page = new End();
  const worker = new End();
  page.other = worker;
  worker.other = page;
  serveUnitWorker(worker);
  return Object.assign(page, {
    terminate: () => {
      page.closed = true;
      worker.closed = true;
    },
  }) as unknown as WorkerLike;
}
