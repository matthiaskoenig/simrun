/**
 * The web worker of a unit instance of the browser backend, `worker-host.ts`
 * on the messages of the page.
 */
import type { Port } from "./protocol";
import { serveUnitWorker } from "./worker-host";

serveUnitWorker(self as unknown as Port);
