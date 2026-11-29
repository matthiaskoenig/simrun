<!--
  The bar of the Editor above its canvas, the canvas header of the mockup in
  its editor mode: the branch and commit of the model source, its uncommitted
  files, the machine of the session, the state of the draft, Save (Download
  YAML without a connected machine) and Run, with the choice where the
  workflow runs: in this browser or on the backend of the service (this
  machine, the cluster); a target which cannot run the draft says why. It holds
  no state but whether its menu is open; the view does the calls.
-->
<script setup lang="ts">
import { computed, nextTick, ref } from "vue";
import type { TreeState } from "../api/client";
import { shortRun } from "../lib/format";
import type { Target } from "../stores/targets";
import AppIcon from "./AppIcon.vue";

const props = defineProps<{
  /** The trees of the sources, the model first. */
  tree: Pick<TreeState, "branch" | "commit" | "changed_files">[];
  host: string | null;
  connected: boolean;
  valid: boolean | null;
  errorCount: number;
  dirty: boolean;
  changedOnDisk: boolean;
  saving: boolean;
  running: boolean;
  error: string | null;
  /** The run a rerun comes from, null for a session. */
  run?: string | null;
  /** Where the workflow can run, and the one chosen (null while the backends of the service are not known). */
  targets?: Target[];
  target?: Target | null;
}>();

const emit = defineEmits<{
  save: [force: boolean];
  reload: [];
  run: [];
  download: [];
  choose: [id: string];
}>();

// the menu of the targets
const menu = ref(false);
const menuButton = ref<HTMLButtonElement | null>(null);
const runLabel = computed(() => {
  if (props.running) return "Running...";
  const target = props.target;
  if (!target || (props.targets?.length ?? 0) < 2) return "Run workflow";
  return target.kind === "browser" ? "Run in this browser" : target.kind === "local" ? "Run on this machine" : "Run on the cluster";
});
const blocked = computed(() => props.target?.unavailable ?? null);

function choose(id: string): void {
  emit("choose", id);
  menu.value = false;
  void nextTick(() => menuButton.value?.focus());
}

const model = computed(() => props.tree[0] ?? null);

// where the draft lives: the machine of the session, or the run a rerun comes from
const machine = computed(() => {
  if (props.run) return `from run #${shortRun(props.run)}`;
  if (props.connected) return props.host ?? "";
  return props.host ? `${props.host} not connected` : "not connected";
});
const changed = computed(() => model.value?.changed_files ?? []);

// what the state says, in the order of what matters most
const state = computed(() => {
  if (props.changedOnDisk && props.connected) return { text: "changed on disk", tone: "text-amber-800" };
  if (props.valid === false) return { text: `${props.errorCount} ${props.errorCount === 1 ? "error" : "errors"}`, tone: "text-red-700" };
  if (props.valid === null) return { text: "checking", tone: "text-gray-500" };
  // without a connected machine there is no file to be saved: the edits live in the browser only
  if (!props.connected) {
    if (props.dirty) return { text: "unsaved changes, download to keep them", tone: "text-amber-800" };
    return { text: "valid", tone: "text-emerald-700" };
  }
  if (props.dirty) return { text: "unsaved changes", tone: "text-gray-600" };
  return { text: "valid, saved", tone: "text-emerald-700" };
});

const button = "inline-flex items-center gap-1.5 rounded-lg px-3 py-1.5 text-sm font-medium whitespace-nowrap shadow-sm";
</script>

<template>
  <!-- floats over the top of the canvas, as the run bar of the Executions -->
  <div class="pointer-events-none absolute inset-x-3 top-3 z-10 flex flex-col items-stretch gap-2">
    <!-- the actions wrap under the bar where both do not fit -->
    <div class="flex flex-wrap items-start justify-between gap-2">
      <div
        data-edit-bar
        class="pointer-events-auto flex min-w-0 items-center gap-2 rounded-lg border border-gray-200 bg-white/95 px-3 py-2 text-xs whitespace-nowrap shadow-sm"
      >
        <!-- one line: a long branch and the count of uncommitted files are cut (a short branch stays whole), the separators never end a line -->
        <template v-if="model">
          <AppIcon name="git-branch" class="size-3.5 shrink-0 text-gray-500" />
          <span data-branch class="min-w-[5ch] truncate font-mono text-gray-700" :title="model.branch ?? undefined">{{ model.branch ?? "detached" }}</span>
          <span data-commit class="shrink-0 font-mono text-gray-400">{{ model.commit.slice(0, 7) }}</span>
          <span
            v-if="changed.length"
            data-uncommitted
            class="min-w-[4ch] truncate rounded bg-amber-50 px-1.5 py-0.5 text-amber-800"
            :title="changed.join('\n')"
            >{{ changed.length }} uncommitted {{ changed.length === 1 ? "file" : "files" }}</span
          >
          <span class="shrink-0 text-gray-300">|</span>
        </template>
        <span class="inline-flex shrink-0 items-center gap-1.5" :class="connected || run ? 'text-gray-700' : 'text-gray-500'">
          <span v-if="!run" data-dot class="size-2 rounded-full" :class="connected ? 'bg-emerald-500' : 'bg-gray-300'"></span>
          <AppIcon v-else name="rotate-ccw" class="size-3.5 text-gray-500" />
          <span data-machine>{{ machine }}</span>
        </span>
        <span class="shrink-0 text-gray-300">|</span>
        <span data-state class="inline-flex shrink-0 items-center gap-1" :class="state.tone">
          <AppIcon v-if="state.text.startsWith('valid')" name="check" class="size-3.5" />{{ state.text }}
        </span>
        <!-- only the machine of the session can reload the file or save over it -->
        <template v-if="changedOnDisk && connected">
          <button type="button" data-reload class="font-medium text-gray-700 underline hover:text-gray-900" @click="$emit('reload')">Reload</button>
          <button type="button" data-save-anyway class="font-medium text-gray-700 underline hover:text-gray-900" @click="$emit('save', true)">
            Save anyway
          </button>
        </template>
      </div>

      <div data-actions class="pointer-events-auto ml-auto flex shrink-0 items-center gap-2">
        <button
          v-if="connected"
          type="button"
          data-save
          :class="[button, 'border border-gray-200 bg-white text-gray-700 hover:bg-gray-50 disabled:opacity-60 disabled:hover:bg-white']"
          :disabled="saving || !(dirty || changedOnDisk)"
          :title="dirty || changedOnDisk ? undefined : 'Nothing to save'"
          @click="$emit('save', false)"
        >
          {{ saving ? "Saving..." : "Save" }}
        </button>
        <button
          v-else
          type="button"
          data-download
          :class="[button, 'border border-gray-200 bg-white text-gray-700 hover:bg-gray-50']"
          @click="$emit('download')"
        >
          <AppIcon name="download" class="size-4" />Download YAML
        </button>
        <div class="relative flex">
          <button
            type="button"
            data-run
            :class="[
              button,
              'bg-blue-600 text-white hover:bg-blue-700 disabled:opacity-60 disabled:hover:bg-blue-600',
              (targets?.length ?? 0) > 1 ? 'rounded-r-none' : '',
            ]"
            :disabled="valid === false || running || blocked !== null"
            :title="blocked ?? undefined"
            @click="$emit('run')"
          >
            <AppIcon :name="target?.kind === 'browser' ? 'app-window' : 'play'" class="size-4" />{{ runLabel }}
          </button>
          <button
            v-if="(targets?.length ?? 0) > 1"
            ref="menuButton"
            type="button"
            data-targets
            aria-haspopup="menu"
            :aria-expanded="menu"
            aria-label="Where the workflow runs"
            class="inline-flex items-center rounded-lg rounded-l-none border-l border-blue-500 bg-blue-600 px-1.5 text-white shadow-sm hover:bg-blue-700"
            @click="menu = !menu"
          >
            <AppIcon name="chevron-down" class="size-4" />
          </button>
          <template v-if="menu">
            <div class="fixed inset-0 z-10" aria-hidden="true" @click="menu = false"></div>
            <div
              data-target-menu
              role="menu"
              class="absolute top-full right-0 z-20 mt-2 w-80 rounded-lg border border-gray-200 bg-white p-1 text-xs shadow-lg"
              @keydown.esc="menu = false"
            >
              <button
                v-for="t in targets"
                :key="t.id"
                type="button"
                role="menuitemradio"
                :aria-checked="t.id === target?.id"
                :data-target="t.id"
                class="flex w-full items-start gap-2 rounded-md px-2 py-1.5 text-left hover:bg-gray-50"
                @click="choose(t.id)"
              >
                <AppIcon :name="t.id === target?.id ? 'check' : t.kind === 'browser' ? 'app-window' : t.kind === 'local' ? 'cpu' : 'server'" class="mt-0.5 size-3.5 shrink-0" :class="t.id === target?.id ? 'text-blue-600' : 'text-gray-400'" />
                <span class="min-w-0 flex-1">
                  <span class="block font-medium text-gray-900">{{ t.label }}</span>
                  <span v-if="t.unavailable" data-unavailable class="mt-0.5 block leading-snug whitespace-pre-line text-amber-800">{{ t.unavailable }}</span>
                  <span v-else class="mt-0.5 block leading-snug text-gray-500">{{
                    t.kind === "browser" ? "Web workers of this page, the files in the store of the browser" : t.kind === "local" ? "The local service, with snapshots of the sources" : "Pods of the cluster, with snapshots of the sources"
                  }}</span>
                </span>
              </button>
            </div>
          </template>
        </div>
      </div>
    </div>
    <p v-if="error" data-error class="pointer-events-auto self-start rounded-md bg-red-50 px-3 py-2 text-xs text-red-800 shadow-sm ring-1 ring-red-200">{{ error }}</p>
    <!-- the messages of the canvas, under the bar -->
    <slot />
  </div>
</template>
