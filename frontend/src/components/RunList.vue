<!-- The left column of the executions: the filter chips, the group and a card per run, those of this browser marked. -->
<script setup lang="ts">
import { computed, ref, watch } from "vue";
import type { Identity, RunItem } from "../api/client";
import { browserOf } from "../lib/browser-run";
import { BROWSER_FILTER, filterRuns, groupsOf, RUN_FILTERS, type RunFilter } from "../lib/filters";
import RunCard from "./RunCard.vue";

const props = defineProps<{
  runs: RunItem[];
  selected: string | null;
  identity: Identity | null;
  /** The ids of the runs of this browser. */
  browser?: ReadonlySet<string>;
}>();
defineEmits<{ select: [id: string] }>();

const filter = ref<RunFilter>("all");
const group = ref<string | null>(null);

const groups = computed(() => groupsOf(props.runs));
// a group whose runs left the list is no longer offered, nor kept
watch(groups, (names) => {
  if (group.value !== null && !names.includes(group.value)) group.value = null;
});

const browserIds = computed<ReadonlySet<string>>(() => props.browser ?? new Set());
// the chip of the browser while it has runs
const filters = computed(() => (browserIds.value.size > 0 ? [...RUN_FILTERS, BROWSER_FILTER] : RUN_FILTERS));
watch(filters, (chips) => {
  if (!chips.some((chip) => chip.id === filter.value)) filter.value = "all";
});

const visible = computed(() => filterRuns(props.runs, filter.value, props.identity, group.value, browserIds.value));
</script>

<template>
  <aside class="flex w-64 shrink-0 flex-col border-r border-line bg-surface-soft/60 max-md:w-full max-md:flex-1 max-md:border-r-0">
    <div class="border-b border-line p-3">
      <div class="mb-2 text-sm font-semibold">Executions</div>
      <div class="flex flex-wrap gap-1">
        <button
          v-for="f in filters"
          :key="f.id"
          type="button"
          :data-filter="f.id"
          class="rounded-full border px-2.5 py-0.5 text-xs"
          :class="
            filter === f.id
              ? 'border-inverse bg-inverse text-on-inverse'
              : 'border-line bg-surface text-fg-3 hover:border-line-strong'
          "
          :aria-pressed="filter === f.id"
          @click="filter = f.id"
        >
          {{ f.label }}
        </button>
      </div>
      <select
        v-if="groups.length > 0"
        v-model="group"
        name="group"
        aria-label="Group"
        class="mt-2 w-full rounded-md border border-line bg-surface px-2 py-1 text-xs text-fg-2"
      >
        <option :value="null">All groups</option>
        <option v-for="name in groups" :key="name" :value="name">{{ name }}</option>
      </select>
    </div>
    <div class="flex-1 overflow-y-auto p-2">
      <RunCard
        v-for="run in visible"
        :key="run.id"
        :run="run"
        :selected="run.id === selected"
:browser="browserOf(run, browserIds.has(run.id))"
        @select="$emit('select', $event)"
      />
      <div v-if="visible.length === 0" class="px-2.5 py-2 text-xs text-fg-muted">
        {{ runs.length === 0 ? "No runs yet." : "No runs match the filter." }}
      </div>
    </div>
  </aside>
</template>
