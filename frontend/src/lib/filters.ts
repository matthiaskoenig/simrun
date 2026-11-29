/** The filters of the list of runs: the chips of the mockup and the group. */
import type { Identity, RunItem, RunState } from "../api/client";

/** A chip of the list of runs. */
export type RunFilter = "all" | "mine" | "agents" | "active" | "browser";

/** The chips in the order of the mockup. */
export const RUN_FILTERS: { id: RunFilter; label: string }[] = [
  { id: "all", label: "All" },
  { id: "mine", label: "Mine" },
  { id: "agents", label: "Agents" },
  { id: "active", label: "Active" },
];

/** The chip of the runs of this browser, shown while it has runs. */
export const BROWSER_FILTER: { id: RunFilter; label: string } = { id: "browser", label: "Browser" };

/** The states of a run which is not over yet. */
export const ACTIVE_STATES: ReadonlySet<RunState> = new Set<RunState>(["submitting", "queued", "running"]);

function matches(run: RunItem, filter: RunFilter, identity: Identity | null, browser: ReadonlySet<string>): boolean {
  switch (filter) {
    case "all":
      return true;
    case "mine":
      // the runs of the person, those of the agents acting for the person included
      return identity !== null && run.owner === identity.owner;
    case "agents":
      return run.agent !== null;
    case "active":
      return ACTIVE_STATES.has(run.state);
    case "browser":
      return browser.has(run.id);
  }
}

/** The runs of `filter` and of `group` (null: every group), in their order; `browser` the ids of the runs of this browser. */
export function filterRuns(runs: RunItem[], filter: RunFilter, identity: Identity | null, group: string | null, browser: ReadonlySet<string> = new Set()): RunItem[] {
  return runs.filter((run) => (group === null || run.group === group) && matches(run, filter, identity, browser));
}

/**
 * The runs of the service and of this browser in one list, newest first; a
 * run of the browser which was uploaded to the service is listed once.
 */
export function mergeRuns(service: RunItem[], browser: RunItem[]): RunItem[] {
  const ids = new Set(service.map((r) => r.id));
  const merged = [...service, ...browser.filter((r) => !ids.has(r.id))];
  return merged.sort((a, b) => (a.created < b.created ? 1 : a.created > b.created ? -1 : 0));
}

/** The groups of the runs, each once, sorted. */
export function groupsOf(runs: RunItem[]): string[] {
  const groups = new Set<string>();
  for (const run of runs) if (run.group !== null) groups.add(run.group);
  return [...groups].sort();
}
