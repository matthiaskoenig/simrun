/**
 * Where the Editor runs a workflow: in this browser (the browser backend of
 * `stores/browser.ts`) or on a backend of the service (`/backends`: this
 * machine for the local service, the cluster), with the choice kept in the
 * browser (`localStorage["simrun.backend"]`).
 *
 * The browser runs a workflow only when every task has an implementation which
 * runs in the page (a `wasm` module whose services the page provides, or a
 * native entry with a module of the page); for every task the target says
 * whether it does and why not, as the core decides it (`browserTasks`).
 */
import { computed, ref, shallowRef, watch, type ComputedRef, type Ref } from "vue";
import { api, type BackendView, type Workflow } from "../api/client";
import { services } from "simrun-core/browser/services";
import { browserRuns, supported } from "./browser";

/** A place to run a workflow. */
export interface Target {
  /** `browser`, or the name of a backend of the service. */
  id: string;
  kind: "browser" | "local" | "cluster";
  /** What the menu says, `In this browser`, `On this machine`, `On the cluster`. */
  label: string;
  /** Why the workflow cannot run there, null when it can. */
  unavailable: string | null;
}

/** Whether a task runs in the browser, with which implementation, or why not. */
export interface BrowserFit {
  runs: boolean;
  /** `native demo.squares`, `wasm squares.wasm`. */
  implementation: string | null;
  why: string[];
}

const STORAGE_KEY = "simrun.backend";
const BROWSER = "browser";

function stored(): string | null {
  try {
    return localStorage.getItem(STORAGE_KEY);
  } catch {
    return null;
  }
}

let backends: Promise<BackendView[]> | null = null;

function serviceBackends(): Promise<BackendView[]> {
  backends ??= api.backends().catch((error: unknown) => {
    backends = null;
    throw error;
  });
  return backends;
}

function labelOf(backend: BackendView): string {
  return backend.kind === "local" ? "On this machine" : backend.name === "argo" || backend.name === "fake" ? "On the cluster" : `On ${backend.name}`;
}

/** What `useTargets` gives. */
export interface Targets {
  targets: ComputedRef<Target[]>;
  /** The id of the chosen target. */
  chosen: Ref<string>;
  /** The chosen target, null before the backends of the service are known. */
  target: ComputedRef<Target | null>;
  /** Whether each task of the draft runs in the browser, by task id. */
  fits: Ref<Record<string, BrowserFit>>;
}

/** The targets of the draft of the Editor. */
export function useTargets(draft: Readonly<Ref<Workflow | null>>): Targets {
  const service = shallowRef<BackendView[]>([]);
  const browserErrors = shallowRef<string[] | null>(null);
  const fits = shallowRef<Record<string, BrowserFit>>({});
  const servicesVersion = ref(0);
  const chosen = ref(stored() ?? "");

  void serviceBackends().then(
    (found) => (service.value = Array.isArray(found) && found.length > 0 ? found : [{ name: "service", kind: "cluster" }]),
    () => (service.value = [{ name: "service", kind: "cluster" }]),
  );
  services.watch(() => (servicesVersion.value += 1));

  let generation = 0;
  watch(
    [draft, servicesVersion],
    async ([workflow]) => {
      const mine = ++generation;
      if (workflow === null || !supported) {
        browserErrors.value = supported ? null : ["this browser has no web workers or WebAssembly"];
        fits.value = {};
        return;
      }
      try {
        const planned = await browserRuns.plan(workflow);
        if (mine !== generation) return;
        browserErrors.value = planned.errors;
        const byTask: Record<string, BrowserFit> = {};
        for (const task of planned.tasks) {
          const implementation = task.implementation;
          byTask[task.id] = {
            runs: implementation !== null,
            implementation: implementation === null ? null : implementation.kind === "native" ? `native ${implementation.entry}` : `wasm ${implementation.module}`,
            why: task.why,
          };
        }
        fits.value = byTask;
      } catch (error) {
        if (mine !== generation) return;
        browserErrors.value = [error instanceof Error ? error.message : String(error)];
        fits.value = {};
      }
    },
    { immediate: true },
  );

  const targets = computed((): Target[] => {
    const errors = browserErrors.value;
    const browser: Target = {
      id: BROWSER,
      kind: "browser",
      label: "In this browser",
      unavailable: errors === null || errors.length === 0 ? null : errors.join("\n"),
    };
    const own = service.value.map((b): Target => ({ id: b.name, kind: b.kind, label: labelOf(b), unavailable: null }));
    // a browser without web workers or WebAssembly runs nothing itself
    return supported ? [...own, browser] : own;
  });

  // the stored choice while the service offers it, else the backend of the service
  const target = computed((): Target | null => {
    if (service.value.length === 0) return null;
    return targets.value.find((t) => t.id === chosen.value) ?? targets.value[0] ?? null;
  });

  watch(chosen, (value) => {
    try {
      localStorage.setItem(STORAGE_KEY, value);
    } catch {
      // storage disabled: the choice lasts as long as the page
    }
  });

  return { targets, chosen, target, fits };
}
