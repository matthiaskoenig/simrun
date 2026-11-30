<!--
  The executions: the runs on the left, the canvas of the selected run in the
  center with its run bar above and the servers below, from the live streams
  of the service, the inspector of the run or its selected task on the right.
  The route `/runs/:id` selects a run, a click on a task of the canvas
  selects the task for the inspector. The runs of this browser (`stores/browser.ts`)
  are listed with those of the service and followed in the page.
-->
<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { useRouter } from "vue-router";
import { auth } from "../auth";
import AppIcon from "../components/AppIcon.vue";
import Inspector from "../components/Inspector.vue";
import RunBar from "../components/RunBar.vue";
import RunCanvas from "../components/RunCanvas.vue";
import RunList from "../components/RunList.vue";
import ServerStrip from "../components/ServerStrip.vue";
import TopBar from "../components/TopBar.vue";
import { browserOf } from "../lib/browser-run";
import { mergeRuns } from "../lib/filters";
import { browserNode, browserReady, browserUsage, useBrowserRun, useBrowserRuns } from "../stores/browser";
import { useLive } from "../stores/live";
import { useRun } from "../stores/run";

const props = defineProps<{ id?: string }>();

const router = useRouter();
const live = useLive();

const browserRuns = useBrowserRuns();
const browserIds = computed<ReadonlySet<string>>(() => new Set(browserRuns.value.map((r) => r.id)));
const runs = computed(() => mergeRuns(live.runs.value, browserRuns.value));

const selectedId = computed(() => props.id ?? null);
const selectedRun = computed(() => runs.value.find((r) => r.id === selectedId.value) ?? null);
// a run of this browser is followed in the page, any other through the service, once the store of the browser was read
const inBrowser = computed(() => selectedId.value !== null && browserIds.value.has(selectedId.value));
const serviceId = computed(() => (browserReady.value && !inBrowser.value ? selectedId.value : null));
const serviceRun = useRun(serviceId);
const browserRun = useBrowserRun(computed(() => (inBrowser.value ? selectedId.value : null)));
const run = computed(() => (inBrowser.value ? browserRun : serviceRun));
const notFound = computed(() => !inBrowser.value && serviceRun.notFound.value);
// a run in a browser is described in the terms of the browser, this one or another whose run the service has (its record names the backend)
const browser = computed(() => {
  const record = run.value.record.value;
  return record ? browserOf(record, inBrowser.value) : null;
});
// a run of this browser shows the cores of the browser below its canvas instead of the servers
const browserStrip = computed(() => (inBrowser.value ? { cores: browserNode().cores, usage: browserUsage.value } : null));

/** The task selected on the canvas, which the inspector shows; another run clears it. */
const selectedTask = ref<string | null>(null);
watch(selectedId, () => (selectedTask.value = null));

// a run of the browser which was removed (here or in another tab) leaves the selection
watch(browserIds, (ids, before) => {
  const id = selectedId.value;
  if (id !== null && before?.has(id) && !ids.has(id) && !live.runs.value.some((r) => r.id === id)) void router.push({ name: "executions" });
});

function select(id: string): void {
  void router.push({ name: "run", params: { id } });
}
</script>

<template>
  <div class="flex h-full flex-col bg-surface text-fg">
    <TopBar
      :identity="auth.identity.value"
      :runs="runs"
      :servers="live.servers.value"
      :connected="live.connected.value"
      :workflow="selectedRun?.workflow ?? null"
    />
    <!-- on a phone one column which scrolls: the list without a run, else the canvas of the run (the Executions of the top bar go back to the list) and its inspector under it -->
    <div class="flex min-h-0 flex-1 max-md:flex-col max-md:overflow-y-auto">
      <RunList
        :runs="runs"
        :selected="selectedId"
        :identity="auth.identity.value"
        :browser="browserIds"
        :class="selectedId !== null ? 'max-md:hidden' : ''"
        @select="select"
      />

      <main class="relative flex min-w-0 flex-1 flex-col" :class="selectedId !== null ? 'max-md:h-[70svh] max-md:flex-none' : 'max-md:flex-none'">
        <RunCanvas
          v-if="run.record.value"
          :key="run.record.value.id"
          v-model:selected="selectedTask"
          :record="run.record.value"
          :progress="run.progress.value"
          :workers="run.workers.value"
          :browser="browser"
        >
          <RunBar
            :record="run.record.value"
            :progress="run.progress.value"
            :browser="inBrowser ? { interrupted: browserRun.interrupted.value, uploaded: live.runs.value.some((r) => r.id === selectedId) } : null"
            :other-browser="browser === 'other'"
          />
        </RunCanvas>
        <div v-else data-canvas class="relative grid min-h-0 flex-1 place-items-center bg-surface-soft" :class="selectedId === null ? 'max-md:hidden' : ''">
          <div v-if="selectedId === null" class="text-center">
            <div class="text-sm font-medium text-fg-2">Select a run</div>
            <div class="mt-1 text-xs text-fg-muted">Its tasks and their progress show here.</div>
          </div>
          <div v-else-if="notFound" data-not-found class="text-center">
            <div class="text-sm font-medium text-fg-2">Run not found</div>
            <div class="mt-1 text-xs text-fg-muted">
              The service knows no run <span class="font-mono">#{{ selectedId }}</span>; it may have been deleted.
            </div>
          </div>
          <div v-else class="inline-flex items-center gap-2 text-xs text-fg-muted">
            <AppIcon name="loader-circle" class="size-3.5 animate-spin" />Loading run
            <span class="font-mono">#{{ selectedId }}</span>
          </div>
        </div>
        <ServerStrip
          :servers="live.servers.value"
          :selected="notFound ? null : selectedId"
          :browser="browserStrip"
          :other-browser="browser === 'other'"
        />
      </main>

      <Inspector
        v-if="run.record.value"
        :record="run.record.value"
        :progress="run.progress.value"
        :workers="run.workers.value"
        :task="selectedTask"
        :browser="browser"
      />
      <!-- the column of the inspector while the run loads, so that the canvas keeps its width -->
      <aside
        v-else-if="selectedId !== null && !notFound"
        class="w-[352px] shrink-0 border-l border-line bg-surface max-md:hidden"
        aria-hidden="true"
      ></aside>
    </div>
  </div>
</template>
