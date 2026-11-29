/**
 * The types of the API of the service, which the records, the workflows and
 * the answers of the core share: `schema.d.ts`, generated from the OpenAPI
 * document of the service (`npm run types` in `frontend/`), and its schemas by
 * name.
 */
import type { components } from "./schema.js";

export type { components, paths, operations } from "./schema.js";

type Schemas = components["schemas"];
export type BackendView = Schemas["BackendView"];
export type EditSession = Schemas["EditSession"];
export type EstimateContext = Schemas["EstimateContext"];
export type Identity = Schemas["Identity"];
export type OutputFile = Schemas["OutputFile"];
export type PodUsage = Schemas["PodUsage"];
export type ResourceOverride = Schemas["ResourceOverride"];
export type RunItem = Schemas["RunItem"];
export type RunRecord = Schemas["RunRecord"];
export type RunState = Schemas["RunState"];
export type RunSummary = Schemas["RunSummary"];
export type ServerUsage = Schemas["ServerUsage"];
export type TaskProgress = Schemas["TaskProgress"];
export type TaskEstimate = Schemas["TaskEstimate"];
export type TaskSpec = Schemas["TaskSpec"];
export type TaskState = Schemas["TaskState"];
export type TaskTypeView = Schemas["TaskTypeView"];
export type TreeState = Schemas["TreeState"];
export type ValidationResult = Schemas["ValidationResult"];
export type SourceProvenance = Schemas["SourceProvenance"];
export type SplitMode = Schemas["SplitMode"];
export type WorkerView = Schemas["WorkerView"];
export type Workflow = Schemas["Workflow"];
