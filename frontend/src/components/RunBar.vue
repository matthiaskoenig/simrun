<!--
  The bar of a run above its canvas, the canvas header of the mockup in its
  execution mode: the run, who submitted it, when it started, its state and
  its progress (`lib/progress.ts`); "Stop" cancels a run which is not over, after a
  confirmation in the bar itself. A run of this browser says so and has its
  own actions: "Resume" for a run whose page was closed, "Download" (a zip of
  its directory), "Upload" to the service (once it is over), "Remove" from the
  store of the browser.
-->
<script setup lang="ts">
import { computed, nextTick, ref, watch } from "vue";
import { api, ApiError, type RunRecord, type TaskProgress } from "../api/client";
import { ACTIVE_STATES } from "../lib/filters";
import { browserRuns } from "../stores/browser";
import { formatTime, shortRun } from "../lib/format";
import { FINISHED_TASK_STATES, runPercent } from "../lib/progress";
import AppIcon from "./AppIcon.vue";
import StatusPill from "./StatusPill.vue";

const props = defineProps<{
  record: RunRecord;
  progress: Record<string, TaskProgress>;
  /** A run of this browser: whether its page was closed while it ran, and whether the service has it. */
  browser?: { interrupted: boolean; uploaded: boolean } | null;
  /** A run of another browser, which the service has: marked as the runs of this browser, without their actions. */
  otherBrowser?: boolean;
}>();

const agent = computed(() => props.record.agent !== null);
const who = computed(() => props.record.agent ?? props.record.submitted_by);
// a run starts once its image is ready and its workflow is submitted
const started = computed(() => props.record.built ?? props.record.created);

// the progress of the run as its card in the list counts it, with the ledgers of its tasks
const percent = computed(() => runPercent(props.record.tasks, props.progress));
const detail = computed(() => {
  const states = Object.values(props.record.tasks);
  const parts = [`${states.filter((s) => FINISHED_TASK_STATES.has(s)).length} of ${states.length} tasks done`];
  let done = 0;
  let total = 0;
  for (const progress of Object.values(props.progress)) {
    done += progress.counts?.done ?? 0;
    total += progress.counts?.total ?? 0;
  }
  if (total > 0) parts.push(`${done.toLocaleString("en-US")} of ${total.toLocaleString("en-US")} units`);
  return parts.join(", ");
});

// a run of the browser whose page was closed is stopped here as well
const stoppable = computed(() => ACTIVE_STATES.has(props.record.state));
const iconAction =
  "inline-flex items-center gap-1.5 rounded-md px-2 py-1.5 text-xs font-medium whitespace-nowrap text-fg-2 hover:bg-surface-muted disabled:opacity-50 disabled:hover:bg-transparent";
const confirming = ref(false);
const stopping = ref(false);
const error = ref<string | null>(null);
const confirmButton = ref<HTMLButtonElement | null>(null);

async function ask(): Promise<void> {
  error.value = null;
  confirming.value = true;
  await nextTick();
  confirmButton.value?.focus();
}

function dismiss(): void {
  if (!stopping.value) confirming.value = false;
}

async function stop(): Promise<void> {
  stopping.value = true;
  error.value = null;
  try {
    if (props.browser) await browserRuns.cancel(props.record.id);
    else await api.cancel(props.record.id);
    confirming.value = false;
  } catch (cause) {
    error.value = cause instanceof ApiError ? cause.message : "The service cannot be reached.";
  } finally {
    stopping.value = false;
  }
}

// the actions of a run of this browser, and why the last one failed
const busy = ref<"download" | "upload" | "resume" | "remove" | null>(null);
const actionError = ref<string | null>(null);
const over = computed(() => !ACTIVE_STATES.has(props.record.state));

async function act(action: "download" | "upload" | "resume" | "remove"): Promise<void> {
  busy.value = action;
  actionError.value = null;
  try {
    await browserRuns[action](props.record.id);
  } catch (cause) {
    actionError.value = cause instanceof ApiError ? `${action === "upload" ? "Upload" : "The action"} failed: ${cause.message}` : String(cause);
  } finally {
    busy.value = null;
  }
}

// a run which ended meanwhile has nothing to stop
watch(stoppable, (value) => {
  if (!value) confirming.value = false;
});
</script>

<template>
  <!-- the actions wrap under the bar where both do not fit, and the bar wraps its parts on a phone -->
  <div class="pointer-events-none absolute inset-x-3 top-3 z-10 flex flex-wrap items-start justify-between gap-2">
    <div
      data-run-bar
      class="pointer-events-auto flex min-w-0 items-center gap-3 rounded-lg border border-line bg-surface/95 px-3 py-2 text-xs whitespace-nowrap shadow-sm max-md:flex-wrap max-md:gap-x-2 max-md:gap-y-1"
    >
      <!-- the short id, as the breadcrumb of a rerun: the full one, in the list and the tooltip, would leave no room for who submitted it -->
      <span data-run-id class="shrink-0 font-semibold text-fg" :title="`Run #${record.id}`">Run #{{ shortRun(record.id) }}</span>
      <span
        data-who
        class="inline-flex min-w-0 items-center gap-1 text-fg-3"
        :title="agent ? `${who}, an agent of ${record.owner}` : who"
      >
        <AppIcon :name="agent ? 'bot' : 'user'" class="size-3.5 shrink-0" />
        <span class="truncate">{{ who }}<span v-if="agent" class="text-fg-subtle"> for {{ record.owner }}</span></span>
      </span>
      <span data-started class="shrink-0 text-fg-muted" :title="`submitted ${formatTime(record.created)}`">started {{ formatTime(started) }}</span>
      <!-- the state and the mark of a browser run wrap together on a phone, never the mark alone -->
      <span class="inline-flex shrink-0 items-center gap-3 max-md:gap-2">
        <StatusPill :status="record.state" small />
        <span
          v-if="browser"
          data-browser-run
          class="inline-flex shrink-0 items-center gap-1 rounded bg-browser-soft px-1 py-0.5 font-medium text-browser"
          :aria-label="browser.interrupted ? 'interrupted' : 'in this browser'"
          :title="browser.interrupted ? 'Its page was closed while it ran: resume it here' : 'Runs in this browser, its files in the store of the browser'"
          ><AppIcon name="app-window" class="size-3.5" /><span v-if="browser.interrupted" class="pr-0.5">interrupted</span></span
        >
        <span
          v-else-if="otherBrowser"
          data-browser-run
          class="inline-flex shrink-0 items-center gap-1 rounded bg-browser-soft px-1 py-0.5 font-medium text-browser"
          aria-label="in a browser"
          title="Ran in a browser, uploaded to the service with its outputs and logs"
          ><AppIcon name="app-window" class="size-3.5"
        /></span>
      </span>
      <span
        v-if="record.state === 'running'"
        data-percent
        class="shrink-0 text-fg-3 tabular-nums"
        :title="detail"
        >{{ percent }} %</span
      >
    </div>

    <div class="pointer-events-auto relative ml-auto flex shrink-0 items-center gap-2">
      <div v-if="browser" data-browser-actions class="flex items-center gap-1 rounded-lg border border-line bg-surface p-0.5 shadow-sm">
        <button v-if="browser.interrupted" type="button" data-resume :class="iconAction" :disabled="busy !== null" title="Resume the run in this page, from the units it has done" @click="act('resume')">
          <AppIcon name="play" class="size-3.5" /><span>Resume</span>
        </button>
        <button type="button" data-download-run :class="iconAction" :disabled="busy !== null" aria-label="Download" title="Download a zip of the files of the run" @click="act('download')">
          <AppIcon name="download" class="size-3.5" />
        </button>
        <button
          v-if="over"
          type="button"
          data-upload
          :class="iconAction"
          :disabled="busy !== null || browser.uploaded"
          :aria-label="browser.uploaded ? 'Uploaded' : 'Upload'"
          :title="browser.uploaded ? 'The service has this run' : 'Upload the run to the service, with its outputs and logs'"
          @click="act('upload')"
        >
          <AppIcon :name="browser.uploaded ? 'check' : busy === 'upload' ? 'loader-circle' : 'upload'" class="size-3.5" :class="busy === 'upload' ? 'animate-spin' : ''" />
        </button>
        <button v-if="over" type="button" data-remove :class="iconAction" :disabled="busy !== null" aria-label="Remove" title="Remove the run from the store of this browser" @click="act('remove')">
          <AppIcon name="trash-2" class="size-3.5" />
        </button>
      </div>
      <a
        data-rerun
        :href="`#/runs/${encodeURIComponent(record.id)}/edit`"
        class="inline-flex items-center gap-1.5 rounded-lg border border-line bg-surface px-2.5 py-1.5 text-xs font-medium whitespace-nowrap text-fg-2 shadow-sm hover:bg-surface-soft"
      >
        <AppIcon name="settings-2" class="size-3.5" />Rerun with changes
      </a>
      <button
        v-if="stoppable"
        type="button"
        data-stop
        class="inline-flex items-center gap-1.5 rounded-lg border border-danger-line bg-surface px-2.5 py-1.5 text-xs font-medium whitespace-nowrap text-danger shadow-sm hover:bg-danger-soft"
        :aria-expanded="confirming"
        @click="confirming ? dismiss() : ask()"
      >
        <AppIcon name="square" class="size-3.5" />Stop
      </button>

      <div v-if="actionError" data-action-error role="alert" class="absolute top-full right-0 z-20 mt-2 w-72 rounded-lg border border-danger-line bg-surface p-3 text-xs leading-snug text-danger shadow-lg">
        {{ actionError }}
      </div>
      <template v-if="stoppable && confirming">
        <!-- a click beside the confirmation dismisses it -->
        <div class="fixed inset-0 z-10" aria-hidden="true" @click="dismiss"></div>
        <div
          data-stop-confirm
          role="alertdialog"
          aria-labelledby="stop-title"
          class="absolute top-full right-0 z-20 mt-2 w-72 rounded-lg border border-line bg-surface p-3 text-xs shadow-lg"
          @keydown.esc="dismiss"
        >
          <div id="stop-title" class="font-semibold text-fg">Stop this run?</div>
          <div class="mt-1 leading-snug text-fg-muted">
            {{ browser ? "Its web workers stop" : "Its pods stop" }} and the run ends as cancelled.
          </div>
          <div v-if="error" data-stop-error class="mt-2 leading-snug text-danger">{{ error }}</div>
          <div class="mt-3 flex justify-end gap-2">
            <button
              type="button"
              class="rounded-md border border-line bg-surface px-2.5 py-1 font-medium text-fg-2 hover:bg-surface-soft"
              :disabled="stopping"
              @click="dismiss"
            >
              Keep running
            </button>
            <button
              ref="confirmButton"
              type="button"
              data-stop-yes
              class="rounded-md bg-danger-solid px-2.5 py-1 font-medium text-on-solid hover:bg-danger-solid-hover focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-danger-solid disabled:opacity-60"
              :disabled="stopping"
              @click="stop"
            >
              {{ stopping ? "Stopping" : "Stop run" }}
            </button>
          </div>
        </div>
      </template>
    </div>
  </div>
</template>
