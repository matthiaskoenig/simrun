<!-- The top bar of the mockup: the logo and where the user is, the capacity of the cluster, the user. -->
<script setup lang="ts">
import { computed } from "vue";
import type { Identity, RunItem, ServerUsage } from "../api/client";
import { formatCores, initials } from "../lib/format";
import AppIcon from "./AppIcon.vue";
import LogoMark from "./LogoMark.vue";

const props = withDefaults(defineProps<{
  identity: Identity | null;
  runs: RunItem[];
  servers: ServerUsage[];
  connected: boolean;
  /** The workflow of the selected run, null without one. */
  workflow: string | null;
  /** The mode of the app the page is in. */
  mode?: "editor" | "exec";
  /** The edit session open, which the Editor switch returns to. */
  session?: string | null;
  /** The title (tooltip) of the last part of the breadcrumb, e.g. the path of a file. */
  crumbTitle?: string | null;
}>(), { mode: "exec", session: null, crumbTitle: null });

const cluster = computed(() => ({
  used: props.servers.reduce((sum, s) => sum + s.pods.reduce((cores, pod) => cores + pod.cores, 0), 0),
  total: props.servers.reduce((sum, s) => sum + s.cores, 0),
  queued: props.runs.filter((r) => r.state === "queued").length,
}));
</script>

<template>
  <!-- on a phone the logo, the modes and the avatar: the breadcrumbs and the capacity need the width of a desktop -->
  <header class="flex h-12 shrink-0 items-center gap-4 border-b border-gray-200 px-4 max-md:gap-2 max-md:px-3">
    <nav class="flex min-w-0 items-center gap-2" aria-label="Breadcrumbs">
      <LogoMark />
      <span class="text-sm font-semibold max-md:hidden">simrun</span>
      <AppIcon name="chevron-right" class="size-3.5 text-gray-300 max-md:hidden" />
      <span class="text-sm max-md:hidden" :class="workflow === null ? 'font-medium' : 'text-gray-500'">{{ mode === "editor" ? "Editor" : "Executions" }}</span>
      <template v-if="workflow !== null">
        <AppIcon name="chevron-right" class="size-3.5 text-gray-300 max-md:hidden" />
        <span data-crumb class="truncate text-sm font-medium max-md:hidden" :title="crumbTitle ?? undefined">{{ workflow }}</span>
      </template>
    </nav>
    <nav class="mx-auto flex rounded-lg bg-gray-100 p-0.5 text-sm" aria-label="Mode">
      <a
        data-mode="editor"
        :href="session ? `#/edit/${session}` : '#/edit'"
        class="rounded-md px-3.5 py-1 font-medium"
        :class="mode === 'editor' ? 'bg-white text-gray-900 shadow-sm' : 'text-gray-500 hover:text-gray-800'"
        >Editor</a
      >
      <a
        data-mode="exec"
        href="#/"
        class="rounded-md px-3.5 py-1 font-medium"
        :class="mode === 'exec' ? 'bg-white text-gray-900 shadow-sm' : 'text-gray-500 hover:text-gray-800'"
        >Executions</a
      >
    </nav>
    <div class="flex shrink-0 items-center gap-3">
      <span
        v-if="!connected"
        data-reconnecting
        class="inline-flex items-center gap-1 rounded-md bg-amber-50 px-2 py-1 text-xs font-medium text-amber-800 ring-1 ring-amber-200"
        title="The connection to the service dropped; the app reconnects"
        ><AppIcon name="loader-circle" class="size-3 animate-spin" />reconnecting</span
      >
      <div
        data-capacity
        class="flex items-center gap-2 rounded-md border max-md:hidden border-gray-200 px-2.5 py-1 text-xs text-gray-600"
        title="All servers of the cluster"
      >
        <AppIcon name="server" class="size-3.5" />
        <span class="tabular-nums"
          ><b class="font-semibold text-gray-900">{{ formatCores(cluster.used) }}</b>/{{ formatCores(cluster.total) }} cores</span
        >
        <span class="text-gray-300">|</span>
        <span class="tabular-nums">{{ cluster.queued }} queued</span>
      </div>
      <span
        v-if="identity"
        data-avatar
        class="grid size-7 place-items-center rounded-full text-xs font-semibold"
        :class="identity.kind === 'agent' ? 'bg-violet-100 text-violet-700' : 'bg-blue-600 text-white'"
        :title="identity.kind === 'agent' ? `${identity.name}, an agent of ${identity.owner}` : identity.name"
        >{{ initials(identity.name) }}</span
      >
    </div>
  </header>
</template>
