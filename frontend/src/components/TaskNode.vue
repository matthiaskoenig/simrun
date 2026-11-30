<!--
  A task on the canvas, `tpl-node` of the mockup in its execution mode: the
  type in small caps, the task id, its state, its settings, the units of its
  ledger with a progress bar, and the workers on their servers (a task of a
  run in a browser: its web workers in this browser or another); a task split over
  several workers is drawn as a stack. The handles of the canvas go into
  the default slot, so that the card renders without Vue Flow in the tests.
-->
<script setup lang="ts">
import { computed } from "vue";
import type { TaskProgress, TaskSpec, TaskState, WorkerView } from "../api/client";
import { browserName, type BrowserRun } from "../lib/browser-run";
import { serverLabel } from "../lib/format";
import { kindOf } from "../lib/kinds";
import { rankWorkers, workerLook } from "../lib/workers";
import AppIcon from "./AppIcon.vue";
import StatusPill from "./StatusPill.vue";

const props = defineProps<{
  task: TaskSpec;
  state: TaskState;
  progress: TaskProgress | null;
  workers: WorkerView[];
  selected: boolean;
  /** The browser of a run in a browser, whose workers are web workers; null for a run of a service. */
  browser?: BrowserRun | null;
}>();

const kind = computed(() => kindOf(props.task.type));

const BORDER: Partial<Record<TaskState, string>> = {
  running: "border-accent-line shadow-accent-soft shadow-md",
  done: "border-success-line",
  failed: "border-danger-border",
  preempted: "border-warning-line",
  retrying: "border-warning-line",
  queued: "border-line-strong",
};
const border = computed(() => BORDER[props.state] ?? "border-line border-dashed");

const BAR: Partial<Record<TaskState, string>> = {
  running: "bg-accent-mark",
  done: "bg-success-mark",
  failed: "bg-danger-mark",
  preempted: "bg-warning-mark",
  retrying: "bg-warning-mark",
};
const barColor = (state: TaskState): string => BAR[state] ?? "bg-mark-neutral";

/** A setting on one line: a scalar as it is, a list of scalars joined by spaces; anything else is left out. */
function setting(value: unknown): string | null {
  if (value === null || ["string", "number", "boolean"].includes(typeof value)) return String(value);
  if (Array.isArray(value) && value.every((v) => v === null || typeof v !== "object")) return value.join(" ");
  return null;
}

const settings = computed(() =>
  Object.entries(props.task.settings ?? {})
    .flatMap(([name, value]) => {
      const text = setting(value);
      return text === null ? [] : [`${name} ${text}`];
    })
    .join(" · "),
);

const counts = computed(() => props.progress?.counts ?? null);
const number = (n: number): string => n.toLocaleString("en-US");
const percent = (frac: number): string => (Math.min(1, Math.max(0, frac)) * 100).toFixed(1) + "%";

const split = computed(() => props.workers.length > 1);

/** The worker rows a node shows; the inspector lists every worker. */
const MAX_ROWS = 3;

const shown = computed(() => rankWorkers(props.workers).slice(0, MAX_ROWS));
const look = (w: WorkerView) => workerLook(w, props.state);
const more = computed(() => props.workers.length - shown.value.length);

/** The share of the units of the task a worker has done, from the `unit_done` lines it wrote. */
function workerFrac(worker: WorkerView): number {
  const total = counts.value?.total ?? 0;
  return total === 0 ? 0 : worker.units_done / total;
}

/** The web workers of a worker of a run in a browser, `"20 web workers"`. */
function webWorkers(worker: WorkerView): string {
  const n = worker.processes ?? 1;
  return `${number(n)} ${n === 1 ? "web worker" : "web workers"}`;
}

function workerTitle(worker: WorkerView): string {
  if (props.browser) {
    const workers = worker.processes ?? 1;
    return `${worker.worker} in ${browserName(props.browser)}, ${workers} ${workers === 1 ? "web worker" : "web workers"}, ${number(worker.units_done)} units done`;
  }
  if (worker.node === null) return `${worker.worker} waits for a server`;
  const parts = [`${worker.worker} on ${worker.node}`, `${number(worker.units_done)} units done`];
  if (worker.units_claimed > 0) parts.push(`${number(worker.units_claimed)} claimed`);
  if (worker.attempts > 1) parts.push(`attempt ${worker.attempts}`);
  if (worker.oom_killed) parts.push("killed for memory");
  return parts.join(", ");
}
</script>

<template>
  <div class="relative w-64" :data-task="task.id">
    <template v-if="split">
      <div data-stack class="absolute inset-0 translate-x-2 translate-y-2 rounded-xl border border-line bg-surface-soft"></div>
      <div class="absolute inset-0 translate-x-1 translate-y-1 rounded-xl border border-line bg-surface"></div>
    </template>
    <div
      data-card
      class="relative rounded-xl border bg-surface shadow-sm"
      :class="[border, selected ? 'ring-2 ring-accent-mark ring-offset-2 ring-offset-surface-soft' : '']"
    >
      <slot />
      <div class="flex items-center gap-2.5 px-3 pt-3 pb-2">
        <span class="grid size-8 shrink-0 place-items-center rounded-lg text-on-solid" :style="{ background: kind.color }">
          <AppIcon :name="kind.icon" class="size-4" />
        </span>
        <div class="min-w-0 flex-1">
          <div data-type class="truncate text-[10px] font-semibold tracking-wide text-fg-subtle uppercase" :title="task.type">
            {{ task.type }}
          </div>
          <div data-title class="truncate text-sm font-semibold text-fg" :title="task.id">{{ task.id }}</div>
        </div>
        <StatusPill :status="state" small />
      </div>
      <div class="px-3 pb-3 text-xs text-fg-3">
        <div v-if="settings" data-settings class="truncate" :title="settings">{{ settings }}</div>
        <div v-else class="text-fg-subtle">no settings</div>

        <template v-if="counts">
          <div data-units class="mt-2 font-medium text-fg tabular-nums">
            {{ number(counts.done) }} / {{ number(counts.total) }} units
          </div>
          <div data-progress class="mt-1.5 h-1.5 overflow-hidden rounded-full bg-surface-muted" :title="`${counts.done}/${counts.total}`">
            <div
              class="h-full rounded-full transition-all duration-300"
              :class="barColor(state)"
              :style="{ width: percent(counts.total === 0 ? 0 : counts.done / counts.total) }"
            ></div>
          </div>
        </template>

        <div v-if="split" class="mt-2 space-y-1">
          <div
            v-for="w in shown"
            :key="w.worker"
            :data-worker="w.worker"
            class="flex items-center gap-2 text-[11px]"
            :title="workerTitle(w)"
          >
            <!-- a worker whose pod is not bound to a server yet waits for one -->
            <span v-if="w.node === null" data-node class="w-20 shrink-0 text-fg-subtle italic">pending</span>
            <span v-else data-node class="w-20 shrink-0 truncate font-mono text-fg-muted" :title="w.node">{{
              serverLabel(w.node)
            }}</span>
            <div class="h-1 flex-1 overflow-hidden rounded-full bg-surface-muted">
              <div data-bar class="h-full rounded-full" :class="look(w).bar" :style="{ width: percent(workerFrac(w)) }"></div>
            </div>
            <AppIcon
              :name="look(w).icon"
              class="size-3"
              :class="[look(w).color, look(w).spin ? 'animate-spin' : '']"
            />
          </div>
          <div v-if="more > 0" data-more class="text-[11px] text-fg-subtle">+{{ more }} more {{ more === 1 ? "worker" : "workers" }}</div>
        </div>
        <div v-else-if="workers.length === 1 && browser" class="mt-2 flex items-center gap-1.5 text-[11px] text-fg-muted" :title="workerTitle(workers[0]!)">
          <AppIcon name="app-window" class="size-3 shrink-0" />
          <span data-server class="min-w-0 truncate">{{ browserName(browser) }} · {{ webWorkers(workers[0]!) }}</span>
        </div>
        <div v-else-if="workers.length === 1" class="mt-2 flex items-center gap-1.5 text-[11px] text-fg-muted" :title="workerTitle(workers[0]!)">
          <AppIcon name="server" class="size-3 shrink-0" />
          <span data-server class="min-w-0 truncate font-mono" :title="workers[0]?.node ?? undefined">{{
            workers[0]?.node ? serverLabel(workers[0].node) : "no server yet"
          }}</span>
        </div>
      </div>
    </div>
  </div>
</template>
