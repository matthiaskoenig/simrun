/**
 * The core of simrun in the browser: the module of `crates/simrun-wasm`, the
 * code of the service compiled to WebAssembly, with the answers of the service.
 *
 * The Editor validates and estimates a draft with it on every change, without a
 * request: `validate` answers as `/validate`, `estimate` as `/estimate` with the
 * context of `/estimate/context`, `workflowYaml` as `/workflows/yaml`. The
 * module is built by `npm run wasm` into `./pkg` and loaded once, when the
 * Editor first needs it; the service stays the authority at a save and a run.
 */
import init, { initSync, Simrun } from "./pkg/simrun_wasm.js";
import moduleUrl from "./pkg/simrun_wasm_bg.wasm?url";
import type { EstimateContext, SplitMode, TaskEstimate, ValidationResult, Workflow } from "../api/client";

/** What the core answers to an estimate. */
export type EstimateAnswer =
  /** The answer of `/estimate`. */
  | { estimate: Record<string, TaskEstimate> }
  /** The refusal of `/estimate`: its status and detail. */
  | { refused: { status: number; detail: string } }
  /** Only the service estimates the workflow: a task type counts its units with python. */
  | { service: string };

/** The fields of a submission the estimate plans with besides the workflow. */
export interface EstimateRequest {
  workflow: Workflow;
  split?: SplitMode | null;
  reserve?: string | null;
}

/** The functions of the core on the task types of a service. */
export interface Core {
  validate(workflow: Workflow): ValidationResult;
  estimate(request: EstimateRequest, context: EstimateContext): EstimateAnswer;
  /** The YAML of a workflow as a save writes it; throws for a body which is no workflow. */
  workflowYaml(workflow: Workflow): string;
}

let loading: Promise<unknown> | null = null;
// the core of the last manifests, by their text: an Editor opened again reuses it
let last: { manifests: string; core: Core } | null = null;

/** Loads the module once; a load which failed is tried again by the next call. */
export function loadModule(): Promise<unknown> {
  loading ??= init({ module_or_path: moduleUrl }).catch((error: unknown) => {
    loading = null;
    throw error;
  });
  return loading;
}

/** Instantiates the module of these bytes, as the tests do in node. */
export function loadModuleSync(bytes: BufferSource): void {
  initSync({ module: bytes });
  loading = Promise.resolve();
}

function wrap(simrun: Simrun): Core {
  return {
    validate: (workflow) => JSON.parse(simrun.validate(JSON.stringify(workflow))) as ValidationResult,
    estimate: (request, context) => JSON.parse(simrun.estimate(JSON.stringify(request), JSON.stringify(context))) as EstimateAnswer,
    workflowYaml: (workflow) => simrun.workflowYaml(JSON.stringify(workflow)),
  };
}

/**
 * The core of the task types of the manifests of a service
 * (`/task-types/manifests`, the built-in types included).
 *
 * Throws when the module does not load or a manifest is not valid.
 */
export async function createCore(manifests: unknown[]): Promise<Core> {
  const text = JSON.stringify(manifests);
  if (last?.manifests === text) return last.core;
  await loadModule();
  const core = wrap(new Simrun(text));
  last = { manifests: text, core };
  return core;
}
