<!--
  The servers below the canvas: per server the cores and memory its pods request
  against those the scheduler gives the pods of runs, those of the selected run in blue.
  With a run of this browser selected, this browser instead: its cores
  (`navigator.hardwareConcurrency`) and the web workers of the tasks which run
  in the page, one core each, those of the selected run in blue. A selected run
  of another browser, which the service has, holds none of the servers: the
  legend says where it ran.
-->
<script setup lang="ts">
import { computed } from "vue";
import type { ServerUsage } from "../api/client";
import type { CoreUse } from "simrun-core/browser/executor";
import { formatCores, formatGb, serverLabel, shortRun } from "../lib/format";
import AppIcon from "./AppIcon.vue";

const props = defineProps<{
  servers: ServerUsage[];
  selected: string | null;
  /** A run of this browser is selected: the cores of the browser and the web workers of its runs. */
  browser?: { cores: number; usage: CoreUse[] } | null;
  /** The selected run ran in another browser: none of its workers is on a server. */
  otherBrowser?: boolean;
}>();

const page = computed(() => {
  const browser = props.browser;
  if (!browser) return null;
  const used = browser.usage.reduce((sum, use) => sum + use.workers, 0);
  return {
    cores: browser.cores,
    used,
    mine: props.selected !== null && browser.usage.some((use) => use.runId === props.selected),
    segments: browser.usage.map((use) => ({
      key: `${use.runId}/${use.taskId}`,
      width: browser.cores > 0 ? (use.workers / browser.cores) * 100 : 0,
      color: use.runId === props.selected ? "bg-accent-mark" : "bg-mark-neutral",
      title: `#${use.runId} ${use.taskId}: ${use.workers} ${use.workers === 1 ? "web worker" : "web workers"}`,
    })),
  };
});

const tiles = computed(() =>
  props.servers.map((server) => ({
    server,
    mine: props.selected !== null && server.pods.some((pod) => pod.run_id === props.selected),
    cores: server.pods.reduce((sum, pod) => sum + pod.cores, 0),
    memory: server.pods.reduce((sum, pod) => sum + pod.memory_gb, 0),
    title: server.reserved_by === null ? server.name : `${server.name}: reserved by run ${server.reserved_by}`,
    segments: server.pods.map((pod) => ({
      pod,
      width: server.cores > 0 ? (pod.cores / server.cores) * 100 : 0,
      color: pod.run_id !== null && pod.run_id === props.selected ? "bg-accent-mark" : "bg-mark-neutral",
      title: `${pod.run_id === null ? pod.pod : `#${pod.run_id} ${pod.task_id}`}: ${formatCores(pod.cores)} cores, ${formatGb(pod.memory_gb)}, ${pod.phase}`,
    })),
  })),
);
</script>

<template>
  <section class="@container shrink-0 border-t border-line bg-surface px-3 pt-2 pb-3">
    <div class="mb-2 flex flex-wrap items-center justify-between gap-x-3 gap-y-1">
      <div v-if="page" class="flex items-center gap-2 text-xs font-semibold text-fg-2">
        <AppIcon name="app-window" class="size-3.5" />This browser
      </div>
      <div v-else class="flex items-center gap-2 text-xs font-semibold text-fg-2">
        <AppIcon name="server" class="size-3.5" />Servers
      </div>
      <div data-legend class="flex flex-wrap items-center gap-x-3 gap-y-0.5 text-[11px] whitespace-nowrap text-fg-muted">
        <span
          v-if="selected !== null && otherBrowser"
          data-selected
          data-other-browser
          class="inline-flex items-center gap-1"
          :title="`run #${selected} ran in a browser, on none of the servers`"
          ><AppIcon name="app-window" class="size-3" />run #{{ shortRun(selected) }} ran in a browser</span
        >
        <span v-else-if="selected !== null" data-selected class="inline-flex items-center gap-1" :title="`run #${selected}`"
          ><span class="size-2.5 rounded-sm bg-accent-mark"></span>run #{{ shortRun(selected) }}</span
        >
        <span class="inline-flex items-center gap-1"><span class="size-2.5 rounded-sm bg-mark-neutral"></span>other runs</span>
        <span v-if="!page" class="inline-flex items-center gap-1"><span class="stripes size-2.5 rounded-sm"></span>reserved</span>
      </div>
    </div>
    <div v-if="page" data-tiles class="grid grid-cols-3 gap-2 @[32rem]:grid-cols-4 @[48rem]:grid-cols-6">
      <div
        data-browser
        title="The web workers of the runs of this page, one core of the browser each"
        class="min-w-0 rounded-md border px-2 py-1.5"
        :class="page.mine ? 'border-accent-line bg-accent-soft/40' : 'border-line'"
      >
        <div class="flex flex-wrap items-baseline justify-between gap-x-1">
          <span data-name class="min-w-0 truncate text-[11px] font-semibold text-fg">this browser</span>
          <span data-capacity class="shrink-0 text-[10px] text-fg-subtle">{{ page.cores }} c</span>
        </div>
        <div data-bar class="mt-1 flex h-2 overflow-hidden rounded-sm bg-surface-muted">
          <div
            v-for="segment in page.segments"
            :key="segment.key"
            :data-use="segment.key"
            :title="segment.title"
            class="h-full shrink-0 border-r border-surface last:border-r-0"
            :class="segment.color"
            :style="{ width: segment.width + '%' }"
          ></div>
        </div>
        <div class="mt-1 flex justify-between gap-1 text-[10px] whitespace-nowrap text-fg-muted tabular-nums">
          <span data-used-cores>{{ page.used }}/{{ page.cores }} cores</span>
        </div>
      </div>
    </div>
    <!-- six tiles in a row as in the mockup while a tile keeps 120 px, else four or three (the inspector narrows the canvas) -->
    <div v-else-if="tiles.length > 0" data-tiles class="grid grid-cols-3 gap-2 @[32rem]:grid-cols-4 @[48rem]:grid-cols-6">
      <div
        v-for="tile in tiles"
        :key="tile.server.name"
        :data-server="tile.server.name"
        :title="tile.title"
        class="min-w-0 rounded-md border px-2 py-1.5"
        :class="tile.mine ? 'border-accent-line bg-accent-soft/40' : 'border-line'"
      >
        <!-- a long name pushes the capacity to a line of its own instead of being cut -->
        <div class="flex flex-wrap items-baseline justify-between gap-x-1">
          <!-- names of a cluster share their start (`k3d-simrun-test-agent-0`): the label keeps their end -->
          <span data-name class="min-w-0 truncate font-mono text-[11px] font-semibold text-fg">{{
            serverLabel(tile.server.name)
          }}</span>
          <span data-capacity class="shrink-0 text-[10px] text-fg-subtle"
            >{{ formatCores(tile.server.cores) }} c · {{ formatGb(tile.server.memory_gb) }}</span
          >
        </div>
        <div data-bar class="mt-1 flex h-2 overflow-hidden rounded-sm" :class="tile.server.reserved_by === null ? 'bg-surface-muted' : 'stripes'">
          <div
            v-for="segment in tile.segments"
            :key="segment.pod.pod"
            :data-pod="segment.pod.pod"
            :title="segment.title"
            class="h-full shrink-0 border-r border-surface last:border-r-0"
            :class="segment.color"
            :style="{ width: segment.width + '%' }"
          ></div>
        </div>
        <div class="mt-1 flex justify-between gap-1 text-[10px] whitespace-nowrap text-fg-muted tabular-nums">
          <span data-used-cores>{{ formatCores(tile.cores) }}/{{ formatCores(tile.server.cores) }} cores</span
          ><span data-used-memory>{{ formatGb(tile.memory) }}</span>
        </div>
      </div>
    </div>
    <div v-else class="text-xs text-fg-muted">No servers reported by the cluster.</div>
  </section>
</template>
