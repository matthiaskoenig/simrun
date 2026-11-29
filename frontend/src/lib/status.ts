/**
 * The look of the states of runs and tasks: the `STATUS` map of the mockup,
 * extended by the states it does not show (submitting, succeeded, cancelled,
 * retrying, skipped).
 */
import type { RunState, TaskState } from "../api/client";
import type { IconName } from "./icons";

/** How a state is shown: its label, the classes of its pill and its icon. */
export interface StatusStyle {
  label: string;
  pill: string;
  icon: IconName;
}

const DONE = "bg-success-soft text-success ring-1 ring-success-line";

export const STATUS: Record<RunState | TaskState, StatusStyle> = {
  submitting: { label: "submitting", pill: "bg-surface-muted text-fg-3", icon: "loader-circle" },
  waiting: { label: "waiting", pill: "bg-surface-muted text-fg-muted", icon: "circle-dashed" },
  queued: { label: "queued", pill: "bg-surface-muted text-fg-2", icon: "hourglass" },
  running: { label: "running", pill: "bg-accent-soft text-accent ring-1 ring-accent-line", icon: "loader-circle" },
  preempted: { label: "preempted", pill: "bg-warning-soft text-warning ring-1 ring-warning-line", icon: "pause" },
  retrying: { label: "retrying", pill: "bg-warning-soft text-warning ring-1 ring-warning-line", icon: "rotate-ccw" },
  done: { label: "done", pill: DONE, icon: "check" },
  succeeded: { label: "succeeded", pill: DONE, icon: "check" },
  failed: { label: "failed", pill: "bg-danger-soft text-danger ring-1 ring-danger-line", icon: "x" },
  cancelled: { label: "cancelled", pill: "bg-surface-muted text-fg-3", icon: "square" },
  skipped: { label: "skipped", pill: "bg-surface-muted text-fg-subtle", icon: "circle-dashed" },
};

/** Whether the icon of a state turns, as the loader of the mockup does. */
export function spins(style: StatusStyle): boolean {
  return style.icon === "loader-circle";
}
