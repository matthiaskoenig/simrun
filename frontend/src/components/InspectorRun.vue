<!--
  The run in the inspector while no task is selected: its message, who
  submitted it with which priority and when, the backend which ran it, its
  kills for memory, and its sources, the snapshots of the working trees with
  their branches, commits and changed files (the sources of the mockup). A run
  in a browser built no image: it has no time of a build.
-->
<script setup lang="ts">
import { computed } from "vue";
import type { RunRecord } from "../api/client";
import { browserName, type BrowserRun } from "../lib/browser-run";
import { formatTime } from "../lib/format";
import AppIcon from "./AppIcon.vue";

const props = defineProps<{
  record: RunRecord;
  /** The browser of a run in a browser, null for a run of a service. */
  browser?: BrowserRun | null;
}>();

const failed = computed(() => props.record.state === "failed");

const details = computed(() => {
  const r = props.record;
  const who = r.agent === null ? r.submitted_by : `${r.agent} for ${r.owner}`;
  const rows: { label: string; value: string; mono?: boolean }[] = [
    { label: "Run", value: `#${r.id}`, mono: true },
    { label: "Submitted by", value: who },
    { label: "Priority", value: r.priority },
  ];
  if (props.browser) rows.push({ label: "Ran in", value: browserName(props.browser) });
  else if (r.backend) rows.push({ label: "Backend", value: r.backend, mono: true });
  rows.push({ label: "Created", value: formatTime(r.created) });
  if (r.built && !props.browser) rows.push({ label: "Built", value: formatTime(r.built) });
  if (r.finished) rows.push({ label: "Finished", value: formatTime(r.finished) });
  if (r.group) rows.push({ label: "Group", value: r.group });
  if (r.image) rows.push({ label: "Image", value: r.image, mono: true });
  return rows;
});

/** The workers killed for memory, with their attempts counted from 1. */
const kills = computed(() =>
  Object.entries(props.record.oom_kills ?? {})
    .filter(([, attempts]) => attempts.length > 0)
    .map(([worker, attempts]) => {
      const numbers = attempts.map((a) => String(a + 1));
      const listed = numbers.length === 1 ? `attempt ${numbers[0]}` : `attempts ${numbers.slice(0, -1).join(", ")} and ${numbers.at(-1)}`;
      return `${worker}: ${listed}`;
    }),
);

const short = (commit: string): string => commit.slice(0, 7);
</script>

<template>
  <div data-run class="min-h-0 flex-1 space-y-4 overflow-y-auto px-4 py-4 text-sm">
    <div
      v-if="record.message"
      data-message
      class="rounded-lg px-3 py-2 text-xs leading-snug"
      :class="failed ? 'bg-danger-soft text-danger' : 'bg-surface-soft text-fg-3'"
    >
      {{ record.message }}
    </div>

    <div class="rounded-lg border border-line bg-surface-soft/70 p-3 text-xs leading-relaxed text-fg-3">
      <div v-for="d in details" :key="d.label" :data-detail="d.label" class="flex justify-between gap-3">
        <span class="shrink-0">{{ d.label }}</span>
        <b
          class="min-w-0 text-fg"
          :class="d.mono ? 'truncate-start font-mono font-medium' : 'truncate font-semibold'"
          :title="d.value"
          ><bdi>{{ d.value }}</bdi></b
        >
      </div>
    </div>

    <div v-if="kills.length" class="space-y-1">
      <div class="text-xs font-semibold text-fg-2">Killed for memory</div>
      <div v-for="k in kills" :key="k" data-oom class="font-mono text-[11px] text-danger">{{ k }}</div>
    </div>

    <div class="space-y-2">
      <div class="text-xs font-semibold text-fg-2">Sources, snapshot of the working trees</div>
      <div v-if="record.sources.length === 0" data-no-sources class="text-xs text-fg-subtle italic">
        {{ browser ? `No sources, the units ran in ${browserName(browser)} on their modules alone.` : "No sources, the workflow runs on the image alone." }}
      </div>
      <div v-else class="rounded-lg border border-line">
        <div
          v-for="src in record.sources"
          :key="src.name"
          :data-source="src.name"
          class="border-b border-line-soft px-3 py-2 last:border-b-0"
        >
          <div class="flex items-center justify-between gap-2 text-xs">
            <span class="truncate font-medium" :title="src.name">{{ src.name }}</span>
            <span data-branch class="inline-flex shrink-0 items-center gap-1 font-mono text-fg-3" :title="src.commit"
              ><AppIcon name="git-branch" class="size-3" />{{ src.branch ?? "detached" }}@{{ short(src.commit) }}</span
            >
          </div>
          <div v-if="src.changed_files.length" class="mt-1 space-y-0.5">
            <div
              v-for="f in src.changed_files"
              :key="f"
              data-changed
              class="flex items-center gap-1.5 font-mono text-[11px] text-warning"
              :title="f"
            >
              <AppIcon name="file-diff" class="size-3 shrink-0" /><span class="truncate">{{ f }}</span>
            </div>
          </div>
          <div v-else data-clean class="mt-0.5 text-[11px] text-fg-subtle">clean</div>
        </div>
      </div>
    </div>

    <div data-hint class="text-xs text-fg-muted">Select a task on the canvas for its workers, outputs and logs.</div>
  </div>
</template>
