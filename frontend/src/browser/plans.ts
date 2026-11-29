/**
 * The plans of the tasks of a workflow before it is submitted from the browser,
 * as the client of the command line plans them (`simrun.client.plan_tasks`).
 *
 * The core of the page (`taskPlans` of `simrun-wasm`) names the tasks whose type
 * has a plan and the implementation of the plan which runs in the browser: a
 * unit module with the operation `plan`, called here in an instance of its own,
 * whose answer replaces the settings of the task. A plan which runs only where
 * its type is installed (python) refuses the submission: such a workflow runs
 * through `simrun edit`, whose command plans it. A type without a plan keeps its
 * settings as written.
 */

import type { Workflow } from "../api/client";
import type { BrowserImplementation, Core } from "../wasm/simrun";
import { MemFs } from "./memfs";
import { UnitInstance } from "./unit";

/** Where the modules of the plans come from: the services and the modules of the page, the ones of the service. */
export interface PlanHost {
  services: string[];
  natives: Record<string, () => Promise<Uint8Array>>;
  fetchModule: (taskType: string, module: string) => Promise<Uint8Array>;
}

/** The answer of `taskPlans` of the core. */
export interface TaskPlans {
  ok: boolean;
  errors: string[];
  tasks: { id: string; type: string; settings: Record<string, unknown>; implementation: BrowserImplementation | null; why: string[] }[];
}

/** A workflow whose plans do not run in the browser, with the reasons. */
export class PlanRefusal extends Error {
  readonly errors: string[];

  constructor(errors: string[]) {
    super(errors.join("; "));
    this.name = "PlanRefusal";
    this.errors = errors;
  }
}

/** Runs the operation `plan` of a module on settings: the planned settings. */
export type CallPlan = (module: Uint8Array, settings: Record<string, unknown>) => Promise<Record<string, unknown>>;

async function digest(bytes: Uint8Array): Promise<string> {
  const hash = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes as Uint8Array<ArrayBuffer>));
  return [...hash].map((b) => b.toString(16).padStart(2, "0")).join("");
}

/** The plan of a module in an instance of its own, without files: a plan only computes settings. */
export const callPlan: CallPlan = async (bytes, settings) => {
  const module = await WebAssembly.compile(bytes as Uint8Array<ArrayBuffer>);
  const unit = await UnitInstance.instantiate(module, { fs: new MemFs(), preopens: [], log: () => undefined, progress: () => undefined });
  const { response } = unit.call({ op: "plan", settings });
  if ("ok" in response && typeof response.ok === "object" && response.ok !== null && !Array.isArray(response.ok)) {
    return response.ok as Record<string, unknown>;
  }
  if ("error" in response) throw new Error(response.error.message);
  throw new Error(`the plan answered no settings: ${JSON.stringify(response)}`);
};

/** The bytes of the module of an implementation, checked against its sha256. */
async function moduleOf(host: PlanHost, taskType: string, implementation: BrowserImplementation): Promise<Uint8Array> {
  if (implementation.kind === "native") {
    const load = host.natives[implementation.entry];
    if (load === undefined) throw new Error(`no module of ${implementation.entry}`);
    return load();
  }
  const bytes = await host.fetchModule(taskType, implementation.module);
  if (implementation.sha256 !== undefined && (await digest(bytes)) !== implementation.sha256.toLowerCase()) {
    throw new Error(`the sha256 of ${implementation.module} is not ${implementation.sha256}`);
  }
  return bytes;
}

/**
 * The workflow with the settings of its tasks planned, a copy; the workflow
 * itself when no task has a plan.
 *
 * @throws PlanRefusal A plan runs only where its type is installed.
 */
export async function planTasks(core: Core, workflow: Workflow, host: PlanHost, call: CallPlan = callPlan): Promise<Workflow> {
  const answer = core.taskPlans({ workflow, services: host.services, natives: Object.keys(host.natives) });
  if (!answer.ok) throw new PlanRefusal(answer.errors);
  if (answer.tasks.length === 0) return workflow;
  const planned = structuredClone(workflow);
  for (const task of answer.tasks) {
    const implementation = task.implementation;
    if (implementation === null) throw new PlanRefusal([`task '${task.id}': ${task.why.join("; ")}`]);
    const settings = await call(await moduleOf(host, task.type, implementation), task.settings);
    const target = planned.tasks.find((t) => t.id === task.id);
    if (target !== undefined) target.settings = settings;
  }
  return planned;
}
