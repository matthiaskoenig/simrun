/**
 * The web worker of a unit instance of the browser backend, `worker-host.ts`
 * on the messages of the page.
 */
import type { Port } from "./protocol.js";
import { serveUnitWorker } from "./worker-host.js";

serveUnitWorker(self as unknown as Port);
