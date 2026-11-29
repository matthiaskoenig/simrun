/**
 * The web worker of a unit instance (`unit.worker.ts`), started from beside
 * this module. A bundler (vite, webpack) emits the worker with its imports;
 * served unbundled, the files of the package must be of the origin of the page,
 * since a browser starts no worker of a script of another origin.
 */
import type { WorkerLike } from "./protocol.js";

/** A web worker which hosts one instance of a unit module, `createWorker` of the backend. */
export function createUnitWorker(): WorkerLike {
  return new Worker(new URL("./unit.worker.js", import.meta.url), { type: "module", name: "simrun unit" }) as unknown as WorkerLike;
}
