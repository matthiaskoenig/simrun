/**
 * The draft of the Editor: the workflow being edited, from an edit session
 * (`/edits/{id}/events`) or from a run (`#/runs/:id/edit`), with its
 * validation and estimate.
 *
 * The draft is the browser's; the session brings the file on disk. A new hash
 * of the file replaces a clean draft and only flags a dirty one
 * (`changedOnDisk`). Every change is validated at once in the browser by the
 * core of simrun (the package simrun-core, with the manifests of the task types of the
 * service) and, when valid, estimated with the context of the service for the
 * last snapshots of the sources (`/estimate/context`, asked again when it is
 * older than `CONTEXT_MAX_AGE_MS`); the service validates again at a save and
 * a run, and its answer replaces the one of the browser. When the core does not
 * load, the service validates and estimates every change (debounced).
 */
import { computed, getCurrentScope, onScopeDispose, ref, shallowRef, type ComputedRef, type Ref } from "vue";
import { ApiError, api } from "../api/client";
import type { EditSession, EstimateContext, RunSummary, SourceProvenance, TaskEstimate, TaskTypeView, ValidationResult, Workflow } from "../api/client";
import { stream } from "../api/sse";
import { createCore, type Core } from "simrun-core";
import { planTasks } from "simrun-core/browser/plans";
import { browserRuns, planHost } from "./browser";

/** How long after the last change the service validates the draft, when the core of the browser is not loaded. */
export const VALIDATE_DEBOUNCE_MS = 400;

/** How long the context of the estimates (nodes, learned resources) is used before the service is asked again. */
export const CONTEXT_MAX_AGE_MS = 30_000;

/** How long the URL of a downloaded YAML stays valid after the click. */
const REVOKE_AFTER_MS = 30_000;

const TASK_ERROR = /^task '([^']+)': (.*)$/s;

/** What `useEdit` gives. */
export interface Edit {
  session: Ref<EditSession | null>;
  draft: Ref<Workflow | null>;
  /** The hash of the file the draft started from. */
  base: Ref<string>;
  /** The group of the run opened (`#/runs/:id/edit`), null for a session. */
  group: Ref<string | null>;
  /** Counts the times the draft took a workflow from disk or from a run; the canvas lays out again on a change. */
  loaded: Ref<number>;
  dirty: ComputedRef<boolean>;
  /** Whether the command of the session polls; false for a run. */
  connected: ComputedRef<boolean>;
  changedOnDisk: Ref<boolean>;
  /** The errors of the workflow which belong to no task. */
  errors: ComputedRef<string[]>;
  /** The errors per task, without the `task '<id>':` prefix. */
  taskErrors: ComputedRef<Record<string, string[]>>;
  estimate: Ref<Record<string, TaskEstimate>>;
  /** Why a valid draft has no estimate (a task which fits no node, a reserved node, sources without snapshots), null otherwise. */
  estimateError: Ref<string | null>;
  /** Whether the draft is valid: null while never validated or when the validation itself failed. */
  valid: Ref<boolean | null>;
  /** Why the run could not be opened, null otherwise. */
  loadError: Ref<string | null>;
  types: Ref<TaskTypeView[]>;
  /** The sources a run was made with, empty for a session. */
  runSources: Ref<SourceProvenance[]>;
  openSession(id: string, signal: AbortSignal): void;
  openRun(id: string): Promise<void>;
  change(workflow: Workflow): void;
  /** Drops the draft for the version on disk. */
  reload(): void;
  /** Saves through the command; `force` takes the hash on disk as the base. */
  save(force?: boolean): Promise<void>;
  /** Runs the draft: through the session when it is connected, else with `POST /runs`. */
  run(options: { group?: string | null }): Promise<RunSummary>;
  /** Downloads the YAML of the draft as `<workflow name>.yaml`. */
  download(): Promise<void>;
}

function clone(workflow: Workflow): Workflow {
  return structuredClone(workflow);
}

/** The draft of the workflow being edited; its timer and stream end with the scope of the caller. */
export function useEdit(): Edit {
  const session = shallowRef<EditSession | null>(null);
  const draft = shallowRef<Workflow | null>(null);
  const base = ref("");
  const group = ref<string | null>(null);
  const loaded = ref(0);
  const isDirty = ref(false);
  const changedOnDisk = ref(false);
  const messages = ref<string[]>([]);
  const estimate = shallowRef<Record<string, TaskEstimate>>({});
  const estimateError = ref<string | null>(null);
  const valid = ref<boolean | null>(null);
  const loadError = ref<string | null>(null);
  const types = shallowRef<TaskTypeView[]>([]);
  // the sources a run was made with, used while there is no session
  const runSources = shallowRef<SourceProvenance[]>([]);
  let sessionId: string | null = null;
  // the hash on disk which set `changedOnDisk`: the command sends the hash of a save before the save answers
  let diskHash: string | null = null;
  let timer: ReturnType<typeof setTimeout> | undefined;
  // a later validation makes the answer of an earlier one stale
  let generation = 0;
  // a later open makes the answer of an earlier openRun stale
  let opening = 0;
  // the core of the browser; null while it loads, and when it failed (`coreFailed`)
  let core: Core | null = null;
  let coreFailed = false;
  // the context of the estimates, for the sources of `contextKey`, asked at `contextAt`;
  // `contextProblem` is why the service refused it
  let context: EstimateContext | null = null;
  let contextKey: string | null = null;
  let contextAt = 0;
  let contextProblem: string | null = null;
  let contextLoading: string | null = null;

  const dirty = computed(() => isDirty.value);
  const connected = computed(() => session.value?.connected ?? false);
  const errors = computed(() => messages.value.filter((m) => !TASK_ERROR.test(m)));
  const taskErrors = computed(() => {
    const result: Record<string, string[]> = {};
    for (const message of messages.value) {
      const match = TASK_ERROR.exec(message);
      if (match) (result[match[1]!] ??= []).push(match[2]!);
    }
    return result;
  });

  const sources = (): SourceProvenance[] => session.value?.sources ?? runSources.value;

  const message = (error: unknown): string => (error instanceof Error ? error.message : String(error));

  function showValidation(result: ValidationResult): void {
    messages.value = result.errors;
    valid.value = result.ok;
    if (!result.ok) {
      estimate.value = {};
      estimateError.value = null;
    }
  }

  /** The service validates and estimates the draft, when the core of the browser is not loaded. */
  async function validateRemote(): Promise<void> {
    const workflow = draft.value;
    if (workflow === null) return;
    const mine = generation;
    try {
      const result = await api.validate(workflow);
      if (mine !== generation) return;
      showValidation(result);
      if (!result.ok) return;
    } catch (error) {
      if (mine !== generation) return;
      console.error("validate failed: %o", error);
      messages.value = [`validation failed: ${message(error)}`];
      valid.value = null;
      estimate.value = {};
      estimateError.value = null;
      return;
    }
    await estimateRemote(workflow, mine);
  }

  async function estimateRemote(workflow: Workflow, mine: number): Promise<void> {
    try {
      const planned = await api.estimate(workflow, sources());
      if (mine !== generation) return;
      estimate.value = planned;
      estimateError.value = null;
    } catch (error) {
      if (mine !== generation) return;
      // an estimate which fails (no snapshots yet) leaves the draft valid
      console.error("estimate failed: %o", error);
      estimate.value = {};
      estimateError.value = message(error);
    }
  }

  /** The context of the estimates for the sources of `key`, from the service; estimates again once it is there. */
  async function refreshContext(key: string): Promise<void> {
    if (contextLoading === key) return;
    contextLoading = key;
    try {
      const fresh = await api.estimateContext(sources());
      if (contextLoading !== key) return;
      context = fresh;
      contextProblem = null;
    } catch (error) {
      if (contextLoading !== key) return;
      console.error("the context of the estimate could not be loaded: %o", error);
      context = null;
      contextProblem = message(error);
    }
    contextKey = key;
    contextAt = Date.now();
    contextLoading = null;
    if (core !== null && valid.value === true && draft.value !== null) estimateLocal(draft.value);
  }

  function estimateLocal(workflow: Workflow): void {
    const key = JSON.stringify(sources());
    if (contextKey !== key || Date.now() - contextAt >= CONTEXT_MAX_AGE_MS) void refreshContext(key);
    // a context of other sources says nothing of these: the estimate waits for its context
    if (contextKey !== key || core === null) return;
    if (context === null) {
      estimate.value = {};
      estimateError.value = contextProblem;
      return;
    }
    const answer = core.estimate({ workflow }, context);
    if ("estimate" in answer) {
      estimate.value = answer.estimate;
      estimateError.value = null;
    } else if ("refused" in answer) {
      estimate.value = {};
      estimateError.value = answer.refused.detail;
    } else {
      // a type counts its units with python: the service estimates, after the last change
      const mine = generation;
      clearTimeout(timer);
      timer = setTimeout(() => void estimateRemote(workflow, mine), VALIDATE_DEBOUNCE_MS);
    }
  }

  function validateLocal(local: Core): void {
    const workflow = draft.value;
    if (workflow === null) return;
    const result = local.validate(workflow);
    showValidation(result);
    if (result.ok) estimateLocal(workflow);
  }

  /** Validates the draft after a change: at once in the browser, else by the service after the debounce. */
  function schedule(): void {
    clearTimeout(timer);
    generation += 1;
    if (core !== null) validateLocal(core);
    else if (coreFailed) timer = setTimeout(() => void validateRemote(), VALIDATE_DEBOUNCE_MS);
    // else the core is loading, and validates the draft once it is there
  }

  /** The service validates the draft at a save or a run; its answer replaces the one of the browser. */
  async function authority(workflow: Workflow): Promise<ValidationResult> {
    const result = await api.validate(workflow);
    if (draft.value === workflow) {
      if (core !== null && JSON.stringify(result) !== JSON.stringify(core.validate(workflow))) {
        console.warn("the service and the browser validate the draft differently: %o", result);
      }
      showValidation(result);
    }
    return result;
  }

  function loadCore(): void {
    api.taskTypeManifests().then(createCore).then(
      (loaded) => {
        core = loaded;
        coreFailed = false;
        schedule();
      },
      (error: unknown) => {
        console.warn("the core of the browser did not load, the service validates the drafts: %o", error);
        coreFailed = core === null;
        if (core === null) schedule();
      },
    );
  }

  function take(from: EditSession): void {
    draft.value = clone(from.workflow);
    base.value = from.file_sha256;
    loaded.value += 1;
    isDirty.value = false;
    changedOnDisk.value = false;
    diskHash = null;
    schedule();
  }

  function onSession(next: EditSession): void {
    session.value = next;
    if (draft.value === null) take(next);
    else if (next.file_sha256 !== base.value) {
      if (isDirty.value) {
        changedOnDisk.value = true;
        diskHash = next.file_sha256;
      } else take(next);
    }
  }

  function loadTypes(): void {
    api.taskTypes().then(
      (loaded) => (types.value = loaded),
      (error: unknown) => console.error("the task types could not be loaded: %o", error),
    );
  }

  function reset(): void {
    session.value = null;
    draft.value = null;
    base.value = "";
    group.value = null;
    isDirty.value = false;
    changedOnDisk.value = false;
    diskHash = null;
    messages.value = [];
    valid.value = null;
    estimate.value = {};
    estimateError.value = null;
    runSources.value = [];
    loadError.value = null;
  }

  function openSession(id: string, signal: AbortSignal): void {
    opening += 1;
    if (sessionId !== id) {
      clearTimeout(timer);
      generation += 1;
      reset();
      sessionId = id;
    }
    loadTypes();
    loadCore();
    stream(
      `/edits/${encodeURIComponent(id)}/events`,
      (event, data) => {
        if (event === "edit" && !signal.aborted) onSession(data as EditSession);
      },
      signal,
    );
    signal.addEventListener("abort", () => clearTimeout(timer), { once: true });
  }

  async function openRun(id: string): Promise<void> {
    clearTimeout(timer);
    sessionId = null;
    generation += 1;
    reset();
    const mine = ++opening;
    loadTypes();
    loadCore();
    let record;
    try {
      // a run of this browser, else one of the service
      record = (await browserRuns.record(id).catch(() => null)) ?? (await api.run(id));
    } catch (error) {
      if (mine === opening) loadError.value = error instanceof Error ? error.message : String(error);
      return;
    }
    if (mine !== opening) return;
    const workflow = clone(record.workflow);
    // a reservation given at the submission and not in the workflow: the rerun keeps it, editable in the inspector
    if (record.reserve && !workflow.reserve) workflow.reserve = record.reserve;
    draft.value = workflow;
    group.value = record.group ?? null;
    runSources.value = record.sources;
    loaded.value += 1;
    schedule();
  }

  function change(workflow: Workflow): void {
    draft.value = workflow;
    isDirty.value = true;
    schedule();
  }

  function reload(): void {
    if (session.value) take(session.value);
  }

  async function save(force = false): Promise<void> {
    const current = session.value;
    const workflow = draft.value;
    if (current === null || workflow === null) throw new Error("there is no session to save to");
    // a draft with errors is saved as well; the service tells its errors meanwhile
    authority(workflow).catch((error: unknown) => console.error("validate failed: %o", error));
    try {
      let target = base.value;
      if (force) {
        // the event with the new hash may not have arrived yet
        const fresh = await api.edit(current.id);
        session.value = fresh;
        target = fresh.file_sha256;
      }
      const saved = await api.save(current.id, workflow, target, force);
      session.value = saved;
      base.value = saved.file_sha256;
      // an edit made while the save was in flight is not on disk: the draft stays dirty
      if (draft.value === workflow) isDirty.value = false;
      // the file holds this save: a change on disk flagged by its own hash, or overwritten by force, is gone
      if (draft.value === workflow || force || diskHash === saved.file_sha256) {
        changedOnDisk.value = false;
        diskHash = null;
      }
    } catch (error) {
      if (error instanceof ApiError && error.status === 409) {
        changedOnDisk.value = true;
        return;
      }
      throw error;
    }
  }

  async function run(options: { group?: string | null }): Promise<RunSummary> {
    const workflow = draft.value;
    if (workflow === null) throw new Error("there is no workflow to run");
    const chosen = options.group === undefined ? group.value : options.group;
    const checked = await authority(workflow);
    if (!checked.ok) throw new Error(`the workflow is not valid: ${checked.errors.join("; ")}`);
    const current = session.value;
    // the command of a session plans the tasks with the types of its machine
    if (current?.connected) return api.runEdit(current.id, workflow, chosen);
    // else the plans which run in the browser; one which runs only where its type is installed refuses
    const planned = core !== null ? await planTasks(core, workflow, planHost()) : workflow;
    return api.submit(planned, sources(), chosen);
  }

  async function download(): Promise<void> {
    const workflow = draft.value;
    if (workflow === null) throw new Error("there is no workflow to download");
    const text = core !== null ? core.workflowYaml(workflow) : await api.workflowYaml(workflow);
    const url = URL.createObjectURL(new Blob([text], { type: "application/yaml" }));
    const link = document.createElement("a");
    link.href = url;
    link.download = `${workflow.name}.yaml`;
    link.click();
    // a browser may begin the download after the click returns: the URL stays a while
    setTimeout(() => URL.revokeObjectURL(url), REVOKE_AFTER_MS);
  }

  if (getCurrentScope()) onScopeDispose(() => clearTimeout(timer));

  return { session, draft, base, group, loaded, dirty, connected, changedOnDisk, errors, taskErrors, estimate, estimateError, valid, loadError, types, runSources, openSession, openRun, change, reload, save, run, download };
}
