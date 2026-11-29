<!--
  The Editor: the draft of a workflow of an edit session (`#/edit/:id`) or of a
  run (`#/runs/:id/edit`). The palette, the canvas, the inspector and the bar
  plug into the three columns; this view owns the draft and the page chrome.
  The bar runs the draft where it is chosen to run (`stores/targets.ts`): in
  this browser, or on the backend of the service.
-->
<script setup lang="ts">
import { computed, onBeforeUnmount, ref, watch } from "vue";
import { useRouter } from "vue-router";
import { ApiError } from "../api/client";
import { auth } from "../auth";
import EditBar from "../components/EditBar.vue";
import EditCanvas from "../components/EditCanvas.vue";
import EditInspector from "../components/EditInspector.vue";
import TaskPalette from "../components/TaskPalette.vue";
import TopBar from "../components/TopBar.vue";
import { addTask } from "../lib/edit-graph";
import { fileOf, shortRun } from "../lib/format";
import type { TaskTypeView, Workflow } from "../api/client";
import { browserRuns } from "../stores/browser";
import { useEdit } from "../stores/edit";
import { useLive } from "../stores/live";
import { useTargets } from "../stores/targets";

const props = defineProps<{ id: string; run?: boolean }>();

const live = useLive();
const edit = useEdit();
const runTargets = useTargets(edit.draft);

// the selected task, which the inspector shows
const selected = ref<string | null>(null);
// why the last connection was refused, shown over the canvas until the next edit
const refused = ref<string | null>(null);
const canvas = ref<InstanceType<typeof EditCanvas> | null>(null);

// the last part of the breadcrumb: the file of a session, or the run of a rerun
const crumb = computed(() => {
  if (props.run) return `rerun of #${shortRun(props.id)}`;
  const path = edit.session.value?.path;
  return path ? fileOf(path).name : null;
});

// the sources shown in the workflow panel: the trees of the session, else those of the run
const tree = computed(() => edit.session.value?.tree ?? edit.runSources.value);

function rename(from: string, to: string, workflow: Workflow): void {
  canvas.value?.rename(from, to);
  refused.value = null;
  edit.change(workflow);
  selected.value = to;
}

function add(type: TaskTypeView): void {
  if (edit.draft.value === null) return;
  const added = addTask(edit.draft.value, type);
  refused.value = null;
  edit.change(added.workflow);
  selected.value = added.id;
}

const router = useRouter();
// the request of the bar which waits, and why the last one failed
const saving = ref(false);
const running = ref(false);
const failure = ref<string | null>(null);

const errorCount = computed(() => edit.errors.value.length + Object.values(edit.taskErrors.value).reduce((n, list) => n + list.length, 0));

function describe(cause: unknown): string {
  if (cause instanceof ApiError) return cause.message;
  return cause instanceof Error ? cause.message : String(cause);
}

async function save(force: boolean): Promise<void> {
  saving.value = true;
  failure.value = null;
  try {
    await edit.save(force);
  } catch (cause) {
    failure.value = describe(cause);
  } finally {
    saving.value = false;
  }
}

async function runDraft(): Promise<void> {
  running.value = true;
  failure.value = null;
  try {
    const target = runTargets.target.value;
    let id: string;
    if (target?.kind === "browser") {
      const workflow = edit.draft.value;
      if (workflow === null) throw new Error("there is no workflow to run");
      id = (await browserRuns.submit(workflow, edit.group.value)).id;
    } else id = (await edit.run({})).id;
    await router.push({ name: "run", params: { id } });
  } catch (cause) {
    failure.value = describe(cause);
  } finally {
    running.value = false;
  }
}

async function download(): Promise<void> {
  failure.value = null;
  try {
    await edit.download();
  } catch (cause) {
    failure.value = describe(cause);
  }
}

let controller: AbortController | null = null;

watch(
  () => [props.id, props.run] as const,
  ([id, run]) => {
    selected.value = null;
    failure.value = null;
    controller?.abort();
    controller = null;
    if (run) void edit.openRun(id);
    else {
      controller = new AbortController();
      edit.openSession(id, controller.signal);
    }
  },
  { immediate: true },
);
onBeforeUnmount(() => controller?.abort());
</script>

<template>
  <div class="flex h-full flex-col bg-surface text-fg">
    <TopBar
      :identity="auth.identity.value"
      :runs="live.runs.value"
      :servers="live.servers.value"
      :connected="live.connected.value"
      :workflow="crumb"
      :crumb-title="run ? null : (edit.session.value?.path ?? null)"
      mode="editor"
      :session="run ? null : id"
    />
    <!-- on a phone one column which scrolls: the canvas, the inspector, the palette -->
    <div class="flex min-h-0 flex-1 max-md:flex-col max-md:overflow-y-auto">
      <aside data-palette class="w-[260px] shrink-0 border-r border-line bg-surface max-md:order-last max-md:w-full max-md:border-t max-md:border-r-0">
        <TaskPalette :types="edit.types.value" @add="add">
          <template v-if="run" #footer>The workflow of run <span class="font-mono text-fg-2">#{{ shortRun(id) }}</span></template>
          <template v-else-if="edit.session.value" #footer>
            Saves to <span class="font-mono text-fg-2" :title="edit.session.value.path">{{ fileOf(edit.session.value.path).name }}</span> on
            {{ edit.session.value.host }}
          </template>
        </TaskPalette>
      </aside>
      <main data-canvas class="relative flex min-w-0 flex-1 flex-col bg-surface-soft max-md:h-[70svh] max-md:flex-none">
        <EditBar
          v-if="edit.draft.value"
          :tree="tree"
          :host="edit.session.value?.host ?? null"
          :connected="edit.connected.value"
          :valid="edit.valid.value"
          :error-count="errorCount"
          :dirty="edit.dirty.value"
          :changed-on-disk="edit.changedOnDisk.value"
          :saving="saving"
          :running="running"
          :error="failure"
          :run="run ? id : null"
          :targets="runTargets.targets.value"
          :target="runTargets.target.value"
          @choose="(target) => (runTargets.chosen.value = target)"
          @save="save"
          @reload="edit.reload()"
          @run="runDraft"
          @download="download"
        >
          <p
            v-if="runTargets.target.value?.unavailable && edit.valid.value !== false"
            data-not-in-browser
            class="pointer-events-auto max-w-xl self-end rounded-md bg-warning-soft px-3 py-2 text-xs whitespace-pre-line text-warning shadow-sm ring-1 ring-warning-line"
          >
            {{ runTargets.target.value.unavailable }}
          </p>
          <p
            v-if="refused"
            data-refused
            class="pointer-events-auto self-center rounded-md bg-warning-soft px-3 py-2 text-xs text-warning shadow-sm ring-1 ring-warning-line"
          >
            {{ refused }}
          </p>
        </EditBar>
        <p v-if="edit.loadError.value" data-load-error class="m-4 rounded-md bg-danger-soft px-3 py-2 text-xs text-danger ring-1 ring-danger-line">
          {{ edit.loadError.value }}
        </p>
        <EditCanvas
          v-if="edit.draft.value"
          :key="`${id}:${edit.loaded.value}`"
          ref="canvas"
          v-model:selected="selected"
          :workflow="edit.draft.value"
          :types="edit.types.value"
          :estimate="edit.estimate.value"
          :task-errors="edit.taskErrors.value"
          @change="(workflow) => ((refused = null), edit.change(workflow))"
          @refused="(message) => (refused = message)"
        />
      </main>
      <aside data-inspector class="w-[352px] shrink-0 border-l border-line bg-surface max-md:w-full max-md:border-t max-md:border-l-0">
        <EditInspector
          v-if="edit.draft.value"
          v-model:selected="selected"
          v-model:group="edit.group.value"
          :workflow="edit.draft.value"
          :types="edit.types.value"
          :estimate="edit.estimate.value"
          :estimate-error="edit.estimateError.value"
          :valid="edit.valid.value"
          :task-errors="edit.taskErrors.value"
          :errors="edit.errors.value"
          :tree="tree"
          :browser="runTargets.target.value?.kind === 'browser' ? runTargets.fits.value : null"
          @change="(workflow) => ((refused = null), edit.change(workflow))"
          @rename="rename"
        />
      </aside>
    </div>
  </div>
</template>
