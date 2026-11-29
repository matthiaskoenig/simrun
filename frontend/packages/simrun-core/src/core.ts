/**
 * The core of simrun in the browser: the module of `crates/simrun-wasm`, the
 * code of the service compiled to WebAssembly, with the answers of the service.
 *
 * The Editor of the web app validates and estimates a draft with it on every
 * change, without a request: `validate` answers as `/validate`, `validateYaml`
 * as `simrun validate` of a file, `estimate` as `/estimate` with the context of
 * `/estimate/context`, `workflowYaml` as `/workflows/yaml`. The module is
 * built by `npm run wasm` into `./pkg` (`simrun_wasm_bg.wasm` and the bindings
 * of wasm-bindgen) and loaded once, from beside this module, when it is first
 * needed; the service stays the authority at a save and a run.
 */
import init, { errorDetail as coreErrorDetail, initSync, pythonJson as corePythonJson, Simrun, submissionBody as coreSubmissionBody } from "./pkg/simrun_wasm.js";
import type { TaskPlans } from "./browser/plans.js";
import type { EstimateContext, SourceProvenance, SplitMode, TaskEstimate, ValidationResult, Workflow } from "./types.js";

/** The module of the core, beside this module; a bundler (vite) emits it as an asset. */
export const moduleUrl = new URL("./pkg/simrun_wasm_bg.wasm", import.meta.url);

/** The example unit module, the native entry `demo.squares` of the browser backend, beside this module. */
export const demoSquaresUrl = new URL("./pkg/demo_squares.wasm", import.meta.url);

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

/** A task of a workflow as the browser backend runs it (`browser_tasks` of `crates/simrun-wasm/src/browser.rs`). */
export interface BrowserTask {
  id: string;
  type: string;
  /** The settings as the workflow writes them, JSON text. */
  settings: string;
  /** The settings a unit gets, with the defaults of the type, JSON text. */
  unit_settings: string;
  /** The output of another task each input port reads, `[task, port]`. */
  inputs: Record<string, [string, string]>;
  outputs: string[];
  split: boolean;
  mode: SplitMode;
  /** The resources of the task, `ResolvedResources` of the core. */
  resources: { memory_base_gb: number; memory_per_worker_gb: number; scratch_gb: number; gpus: number; seconds_per_unit: number | null; samples: number; source: string };
  /** The workers the task asks for, null for the choice of the planner. */
  workers: number | null;
  /** The implementation the browser runs, null when none runs in the browser. */
  implementation: BrowserImplementation | null;
  /** Why no implementation of the type runs in the browser, one line per implementation. */
  why: string[];
  /** The task as a plan request names it. */
  task: unknown;
}

/** An implementation of a task type which runs in the browser. */
export type BrowserImplementation =
  | { kind: "native"; entry: string; ops: string[] }
  | { kind: "wasm"; module: string; sha256?: string; abi: string; ops: string[]; requires?: string[] };

/** The tasks of a workflow as the browser runs them, or why it does not. */
export interface BrowserTasks {
  ok: boolean;
  errors: string[];
  tasks: BrowserTask[];
  /** The workflow as a run record writes it, JSON text. */
  workflow?: string;
}

/** What the browser provides to the tasks of a workflow. */
export interface BrowserRequest {
  workflow: Workflow;
  services: string[];
  natives: string[];
}

/** The functions of the core on the task types of a service. */
export interface Core {
  validate(workflow: Workflow): ValidationResult;
  /** The validation of the YAML text of a workflow file, as `simrun validate` of the file; throws for a text which is no YAML. */
  validateYaml(text: string): ValidationResult;
  estimate(request: EstimateRequest, context: EstimateContext): EstimateAnswer;
  /** The YAML of a workflow as a save writes it; throws for a body which is no workflow. */
  workflowYaml(workflow: Workflow): string;
  /** The tasks of a workflow as the browser backend runs them. */
  browserTasks(request: BrowserRequest): BrowserTasks;
  /** The plan of a task, `{plan, warnings}` as JSON text, so that its floats stay floats; throws for a task which fits on no node. */
  planText(request: unknown): string;
  /** The tasks whose types have a plan, and the implementation of each plan which runs in the browser. */
  taskPlans(request: BrowserRequest): TaskPlans;
}

/**
 * JSON text as python's `json.dumps` writes it (with `indent`); with `field`,
 * the value of that field of the object of the text. Needs the module loaded
 * (`loadModule`).
 */
export function pythonJson(text: string, indent?: number, field?: string): string {
  return corePythonJson(text, indent, field);
}

let loading: Promise<unknown> | null = null;
// whether the module is loaded, so its functions without a core can be called
let loaded = false;

/** The message of a refusal of the API as the command line gives it, null before the module is loaded. */
export function errorDetail(body: string, reason: string): string | null {
  return loaded ? coreErrorDetail(body, reason) : null;
}

/** The body of a submission or an estimate as the command line sends it (`simrun_client::api`), null before the module is loaded. */
export function submissionBody(workflow: Workflow, sources: SourceProvenance[], group: string | null, split?: SplitMode | null): string | null {
  return loaded ? coreSubmissionBody(JSON.stringify(workflow), JSON.stringify(sources), group ?? undefined, split ?? undefined, undefined) : null;
}
// the core of the last manifests, by their text: an Editor opened again reuses it
let last: { manifests: string; core: Core } | null = null;

/**
 * Loads the module once, from `moduleUrl` or from where `source` says (a URL,
 * a response, its bytes or a compiled module); a load which failed is tried
 * again by the next call.
 */
export function loadModule(source: URL | string | Response | BufferSource | WebAssembly.Module = moduleUrl): Promise<unknown> {
  loading ??= init({ module_or_path: source }).then((module: unknown) => {
    loaded = true;
    return module;
  }, (error: unknown) => {
    loading = null;
    throw error;
  });
  return loading;
}

/** Instantiates the module of these bytes (or a compiled module) at once, as in node or a test. */
export function loadModuleSync(bytes: BufferSource | WebAssembly.Module): void {
  initSync({ module: bytes });
  loaded = true;
  loading = Promise.resolve();
}

function wrap(simrun: Simrun): Core {
  return {
    validate: (workflow) => JSON.parse(simrun.validate(JSON.stringify(workflow))) as ValidationResult,
    validateYaml: (text) => JSON.parse(simrun.validateYaml(text)) as ValidationResult,
    estimate: (request, context) => JSON.parse(simrun.estimate(JSON.stringify(request), JSON.stringify(context))) as EstimateAnswer,
    workflowYaml: (workflow) => simrun.workflowYaml(JSON.stringify(workflow)),
    browserTasks: (request) => JSON.parse(simrun.browserTasks(JSON.stringify(request))) as BrowserTasks,
    planText: (request) => simrun.plan(JSON.stringify(request)),
    taskPlans: (request) => JSON.parse(simrun.taskPlans(JSON.stringify(request))) as TaskPlans,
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
