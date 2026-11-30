<!--
  A task on the canvas of the Editor, `tpl-node` of the mockup in its editor
  mode: the type icon, the type in small caps and the task id, the count of
  its errors, and the chips of the estimate (workers, memory per worker,
  duration, split). The ports are rows under the title: an input port (of the
  type, read by the task, and a `+` to add one on a `command`) on the left of
  a row with its target handle, an output port on the right with its source
  handle. A handle sits in the row of its name, so the name is centred on the
  handle whatever the size of the card.
-->
<script setup lang="ts">
import { Handle, Position } from "@vue-flow/core";
import { computed } from "vue";
import type { TaskEstimate, TaskSpec, TaskTypeView } from "../api/client";
import { NEW_INPUT, inputPorts } from "../lib/edit-graph";
import { formatDuration, formatGb } from "../lib/format";
import { kindOf } from "../lib/kinds";
import AppIcon from "./AppIcon.vue";

const props = defineProps<{
  task: TaskSpec;
  type: TaskTypeView | null;
  errors: string[];
  estimate: TaskEstimate | null;
  selected: boolean;
}>();

const kind = computed(() => kindOf(props.task.type));
const inputs = computed(() => inputPorts(props.task, props.type));
const outputs = computed(() => props.type?.outputs ?? []);
/** The rows of the ports: the i-th input port on the left, the i-th output port on the right. */
const rows = computed(() =>
  Array.from({ length: Math.max(inputs.value.length, outputs.value.length) }, (_, i) => ({
    input: inputs.value[i] ?? null,
    output: outputs.value[i] ?? null,
  })),
);

const chips = computed(() => {
  const e = props.estimate;
  if (!e) return null;
  const pods = e.plan.pods;
  return {
    workers: pods * e.plan.shape.processes,
    // the memory per process of the plan: the learned one, or the override, or the settings of a command
    memory: formatGb(e.plan.shape.per_worker_gb),
    time: e.seconds === null ? null : formatDuration(e.seconds),
    split: pods > 1 ? `${pods} pods` : null,
  };
});

const CHIP = "inline-flex items-center gap-1 rounded px-1.5 py-0.5 text-[11px]";
</script>

<template>
  <div class="relative w-64" :data-task="task.id">
    <div
      data-card
      class="relative rounded-xl border bg-surface shadow-sm"
      :class="[errors.length ? 'border-danger-border' : 'border-line', selected ? 'ring-2 ring-accent-mark ring-offset-2 ring-offset-surface-soft' : '']"
    >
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
        <span
          v-if="errors.length"
          data-errors
          class="shrink-0 rounded-full bg-danger-soft px-2 py-0.5 text-[11px] font-medium whitespace-nowrap text-danger"
          :title="errors.join('\n')"
          >{{ errors.length }} {{ errors.length === 1 ? "error" : "errors" }}</span
        >
      </div>
      <div v-if="rows.length" data-ports class="pb-1 font-mono text-[10px] text-fg-subtle">
        <div v-for="(row, i) in rows" :key="i" data-port-row class="grid h-5 grid-cols-2 items-center gap-2">
          <div class="relative flex h-full min-w-0 items-center pl-3">
            <template v-if="row.input !== null">
              <Handle
                :id="row.input"
                type="target"
                :position="Position.Left"
                :title="row.input === NEW_INPUT ? 'connect an output to add an input' : row.input"
                :class="row.input === NEW_INPUT ? 'new-input' : ''"
              />
              <span v-if="row.input !== NEW_INPUT" data-port="input" class="truncate" :title="row.input">{{ row.input }}</span>
            </template>
          </div>
          <div class="relative flex h-full min-w-0 items-center justify-end pr-3">
            <template v-if="row.output !== null">
              <span data-port="output" class="truncate" :title="row.output">{{ row.output }}</span>
              <Handle :id="row.output" type="source" :position="Position.Right" :title="row.output" />
            </template>
          </div>
        </div>
      </div>
      <div class="px-3 pb-3 text-xs text-fg-3">
        <div v-if="chips" data-chips class="mt-1 flex flex-wrap gap-1">
          <span data-chip="workers" :class="[CHIP, 'bg-surface-muted text-fg-2']"
            ><AppIcon name="cpu" class="size-3" />{{ chips.workers }}</span
          >
          <span data-chip="memory" :class="[CHIP, 'bg-surface-muted text-fg-2']"
            ><AppIcon name="memory-stick" class="size-3" />{{ chips.memory }}</span
          >
          <span v-if="chips.time" data-chip="time" :class="[CHIP, 'bg-surface-muted text-fg-2']"
            ><AppIcon name="clock" class="size-3" />{{ chips.time }}</span
          >
          <span v-if="chips.split" data-chip="split" :class="[CHIP, 'bg-split-soft text-split']"
            ><AppIcon name="layers" class="size-3" />{{ chips.split }}</span
          >
        </div>
      </div>
    </div>
  </div>
</template>
