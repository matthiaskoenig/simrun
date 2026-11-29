/**
 * The core of the browser in the tests: the module of `npm run wasm` and the
 * goldens of the parity tests of the Rust workspace, which the python
 * implementation writes (the python implementation of simrun 0.5 (its `scripts/rust_parity.py`)).
 */
import type { EstimateContext, ValidationResult } from "../src/types.js";
import { loadModuleSync } from "../src/core.js";
import { golden, moduleBytes } from "./files.mjs";

/** Instantiates the module, so that the core needs no fetch. */
export function loadTheModule(): void {
  loadModuleSync(moduleBytes());
}

/** The answers of `/estimate` of the service on the fake backend, see `estimate_cases` of the script. */
export interface EstimateGolden {
  manifests: unknown[];
  contexts: EstimateContext[];
  cases: { name: string; request: Record<string, unknown>; context: number; status: number; answer: Record<string, unknown> }[];
}

export const estimateGolden = golden("estimate.json") as EstimateGolden;

/** The answers of `/validate` to the workflows of the corpus, in the typed encoding of the goldens. */
export const workflowGoldens = golden("workflows-builtin.json") as { name: string; data: unknown; validate: ValidationResult & { crash?: boolean } }[];

/** The bodies of `/workflows/yaml` and what it answers, null for a refusal. */
export const yamlGoldens = golden("workflow-yaml.json") as { name: string; body: string; yaml: string | null }[];

/**
 * A value of the typed encoding of the goldens as JSON text, a float with its
 * point; null for a value JSON cannot hold (a key which is no string, a
 * timestamp, nan).
 */
export function typedText(value: unknown): string | null {
  if (value === null || typeof value === "boolean" || typeof value === "string") return JSON.stringify(value);
  if (Array.isArray(value)) {
    const items = value.map(typedText);
    return items.includes(null) ? null : `[${items.join(",")}]`;
  }
  const tagged = value as { int?: string; float?: string; timestamp?: unknown; map?: [unknown, unknown][] };
  if (tagged.int !== undefined) return tagged.int;
  if (tagged.float !== undefined) return /^-?[0-9]/.test(tagged.float) ? tagged.float : null;
  if ("timestamp" in tagged || tagged.map === undefined) return null;
  const pairs = tagged.map.map(([k, v]) => (typeof k === "string" ? [JSON.stringify(k), typedText(v)] : null));
  if (pairs.some((p) => p === null || p[1] === null)) return null;
  return `{${pairs.map((p) => `${p![0]}:${p![1]}`).join(",")}}`;
}
