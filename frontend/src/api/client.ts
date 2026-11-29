/**
 * The API of the service with the token of the session; a 401 ends the session.
 *
 * The types are those of the OpenAPI document of the service, the
 * `schema.d.ts` of the package simrun-core (`npm run types`).
 */
import { submissionBody } from "simrun-core";
import { auth } from "../auth";
import { ApiError, request } from "./http";

export { ApiError };

import type {
  BackendView,
  EditSession,
  EstimateContext,
  Identity,
  OutputFile,
  PodUsage,
  ResourceOverride,
  RunItem,
  RunRecord,
  RunState,
  RunSummary,
  ServerUsage,
  TaskEstimate,
  TaskProgress,
  TaskSpec,
  TaskState,
  TaskTypeView,
  TreeState,
  SourceProvenance,
  SplitMode,
  ValidationResult,
  WorkerView,
  Workflow,
} from "simrun-core";

export type {
  BackendView,
  EditSession,
  EstimateContext,
  Identity,
  OutputFile,
  PodUsage,
  ResourceOverride,
  RunItem,
  RunRecord,
  RunState,
  RunSummary,
  ServerUsage,
  TaskEstimate,
  TaskProgress,
  TaskSpec,
  TaskState,
  TaskTypeView,
  TreeState,
  SourceProvenance,
  SplitMode,
  ValidationResult,
  WorkerView,
  Workflow,
};

/** A request with the token of the session, which a 401 ends. */
async function call(path: string, init?: RequestInit): Promise<Response> {
  try {
    return await request(path, auth.token.value, init);
  } catch (error) {
    if (error instanceof ApiError && error.status === 401) auth.logout();
    throw error;
  }
}

async function json<T>(path: string, init?: RequestInit): Promise<T> {
  const response = await call(path, init);
  return (await response.json()) as T;
}

const segment = encodeURIComponent;

/** A POST with a JSON body. */
const post = (body: unknown): RequestInit => ({
  method: "POST",
  headers: { "Content-Type": "application/json" },
  body: JSON.stringify(body),
});

/** The calls of the service the app makes. */
export const api = {
  /** Who the token of the session is. */
  me: (): Promise<Identity> => json("/me"),
  /** The record of a run. */
  run: (id: string): Promise<RunRecord> => json(`/runs/${segment(id)}`),
  /** The last `tailLines` lines of the logs of a task. */
  logs: async (id: string, task: string, tailLines = 300): Promise<string> => {
    const response = await call(`/runs/${segment(id)}/logs/${segment(task)}?tail_lines=${tailLines}`);
    return response.text();
  },
  /** The output files of a task. */
  outputs: (id: string, task: string): Promise<OutputFile[]> => json(`/runs/${segment(id)}/outputs/${segment(task)}`),
  /** Cancels a run. */
  cancel: (id: string): Promise<RunSummary> => json(`/runs/${segment(id)}/cancel`, { method: "POST" }),
  /** The servers of the cluster with their usage. */
  servers: (): Promise<ServerUsage[]> => json("/servers"),
  /** The task types of the service. */
  taskTypes: (): Promise<TaskTypeView[]> => json("/task-types"),
  /** The manifests of the task types of the service, which the core in the browser validates and plans with. */
  taskTypeManifests: (): Promise<unknown[]> => json("/task-types/manifests"),
  /** The edit sessions of the caller, newest first. */
  edits: (): Promise<EditSession[]> => json("/edits"),
  /** One edit session. */
  edit: (id: string): Promise<EditSession> => json(`/edits/${segment(id)}`),
  /** Saves the workflow through the command of the session; a changed file is a 409. */
  save: (id: string, workflow: Workflow, base: string, force: boolean): Promise<EditSession> =>
    json(`/edits/${segment(id)}/save`, post({ workflow, base, force })),
  /** Runs the workflow through the command of the session, which snapshots the trees again. */
  runEdit: (id: string, workflow: Workflow, group: string | null): Promise<RunSummary> =>
    json(`/edits/${segment(id)}/run`, post({ workflow, group })),
  /** Submits a workflow with the snapshots of `sources`, the body as the command line sends it once the core is loaded. */
  submit: (workflow: Workflow, sources: SourceProvenance[], group: string | null): Promise<RunSummary> =>
    json("/runs", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: submissionBody(workflow, sources, group) ?? JSON.stringify({ workflow, sources, group }),
    }),
  /** The errors of a workflow, none when valid. */
  validate: (workflow: Workflow): Promise<ValidationResult> => json("/validate", post(workflow)),
  /** The resources, plan and duration per task of a workflow. */
  estimate: (workflow: Workflow, sources: SourceProvenance[]): Promise<Record<string, TaskEstimate>> =>
    json("/estimate", post({ workflow, sources })),
  /** What `/estimate` plans with for these sources besides the workflow, for the estimate in the browser. */
  estimateContext: (sources: SourceProvenance[]): Promise<EstimateContext> => json("/estimate/context", post({ sources })),
  /** The backends which run the runs of the service. */
  backends: (): Promise<BackendView[]> => json("/backends"),
  /** Takes a run of this browser into the service: an uncompressed tar of its directory. */
  importRun: (archive: Uint8Array<ArrayBuffer>): Promise<RunSummary> =>
    json("/runs/import", { method: "POST", headers: { "Content-Type": "application/x-tar" }, body: archive }),
  /** The YAML of a workflow as a save writes it. */
  workflowYaml: async (workflow: Workflow): Promise<string> => (await call("/workflows/yaml", post(workflow))).text(),
};
