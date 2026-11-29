// The types of the package as a project of its own sees them: compiled with
// tsc against the installed tarball, the declarations of the package checked.
import { createCore, type Core, type RunRecord, type ValidationResult, type Workflow } from "simrun-core";
import { BrowserBackend, createUnitWorker, MemoryStore, OpfsStore, services, type BackendOptions } from "simrun-core/browser";
import type { CoreUse } from "simrun-core/browser/executor";

export async function validate(manifests: unknown[], text: string): Promise<ValidationResult> {
  const core: Core = await createCore(manifests);
  return core.validateYaml(text);
}

export async function backend(options: Omit<BackendOptions, "store" | "createWorker">): Promise<BrowserBackend> {
  const store = (await OpfsStore.open()) ?? new MemoryStore();
  return new BrowserBackend({ ...options, store, createWorker: createUnitWorker });
}

export const echo: string[] = services.names();
export const record = (r: RunRecord): Workflow => r.workflow;
export const used = (u: CoreUse[]): number => u.reduce((sum, use) => sum + use.workers, 0);
