/**
 * The host services of the browser backend: what a unit module asks the page
 * (an `ask` of `simrun.unit/1`), registered from JavaScript by name and
 * version, `<name>/<version>`.
 *
 * Every host provides `simrun.echo/1`, which answers every request with
 * itself. A page registers more, e.g. sbmlsim-core its simulations:
 *
 * ```ts
 * import { services } from "./browser/services.js";
 * services.register("sbmlsim.simulation/1", async (requests) => requests.map(simulate));
 * ```
 *
 * A task type whose wasm implementation requires a service runs in the browser
 * only while the page provides it; the Editor says which one is missing.
 */

/** A service: the answers of the requests of an ask, one per request in order. */
export type ServiceHandler = (requests: unknown[]) => unknown[] | Promise<unknown[]>;

/** The echo service every host provides. */
export const ECHO = "simrun.echo/1";

const NAME = /^[A-Za-z0-9._-]+\/[0-9]+$/;

/** Whether a name is a service name, `<name>/<version>`. */
export function isServiceName(name: string): boolean {
  return NAME.test(name);
}

/** The registry of the services of a page. */
export class Services {
  private readonly handlers = new Map<string, ServiceHandler>();
  private readonly listeners = new Set<() => void>();

  constructor() {
    this.handlers.set(ECHO, (requests) => requests);
  }

  /** Registers a service, replacing one of its name; the function returned unregisters it. */
  register(name: string, handler: ServiceHandler): () => void {
    if (!isServiceName(name)) throw new Error(`no service name, <name>/<version>: ${name}`);
    this.handlers.set(name, handler);
    this.changed();
    return () => {
      if (this.handlers.get(name) === handler && name !== ECHO) {
        this.handlers.delete(name);
        this.changed();
      }
    };
  }

  /** Whether the page provides a service. */
  provides(name: string): boolean {
    return this.handlers.has(name);
  }

  /** The names of the services, sorted. */
  names(): string[] {
    return [...this.handlers.keys()].sort();
  }

  /** Calls `listener` whenever a service is registered or unregistered; the function returned stops it. */
  watch(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  private changed(): void {
    for (const listener of this.listeners) listener();
  }

  /**
   * The `tell` of an ask: `{answers}` of the service, or `{error}` for a
   * service the page does not provide or one which failed or answered
   * another number of answers.
   */
  async answer(service: string, requests: unknown[]): Promise<{ answers: unknown[] } | { error: { kind: "unsupported" | "failed"; message: string } }> {
    const handler = this.handlers.get(service);
    if (handler === undefined) return { error: { kind: "unsupported", message: `the browser does not provide ${service}` } };
    try {
      const answers = await handler(requests);
      if (!Array.isArray(answers) || answers.length !== requests.length) {
        return { error: { kind: "failed", message: `${service} answered ${Array.isArray(answers) ? answers.length : "no list of"} answers to ${requests.length} requests` } };
      }
      return { answers };
    } catch (error) {
      return { error: { kind: "failed", message: `${service}: ${error instanceof Error ? error.message : String(error)}` } };
    }
  }
}

/** The services of this page. */
export const services = new Services();
