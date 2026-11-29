<!--
  The inspector of the Editor, the right column: the task panel when a task is
  selected, the workflow panel otherwise.
-->
<script setup lang="ts">
import { computed } from "vue";
import type { TaskEstimate, TaskTypeView, Workflow } from "../api/client";
import type { BrowserFit } from "../stores/targets";
import EditTaskPanel from "./EditTaskPanel.vue";
import EditWorkflowPanel, { type TreeInfo } from "./EditWorkflowPanel.vue";

const props = defineProps<{
  workflow: Workflow;
  types: TaskTypeView[];
  estimate: Record<string, TaskEstimate>;
  /** Why the valid workflow has no estimate, null otherwise. */
  estimateError?: string | null;
  /** Whether the workflow is valid, null while not validated. */
  valid?: boolean | null;
  taskErrors: Record<string, string[]>;
  errors: string[];
  group: string | null;
  tree: TreeInfo[];
  selected: string | null;
  /** Whether each task runs in the browser, while the browser is where the draft runs; null otherwise. */
  browser?: Record<string, BrowserFit> | null;
}>();
const emit = defineEmits<{
  change: [workflow: Workflow];
  rename: [from: string, to: string, workflow: Workflow];
  "update:selected": [task: string | null];
  "update:group": [group: string | null];
}>();

const task = computed(() => props.workflow.tasks.find((t) => t.id === props.selected) ?? null);

// what the task panel says without an estimate: why there is none, its own refusal without the prefix of the task
const noEstimate = computed((): { text: string; refused: boolean } => {
  if (props.valid === false) return { text: "No estimate while the workflow is not valid.", refused: false };
  const error = props.estimateError;
  if (!error) return { text: "No estimate yet.", refused: false };
  const own = `task '${task.value?.id}': `;
  return { text: `No estimate: ${error.startsWith(own) ? error.slice(own.length) : error}`, refused: true };
});
</script>

<template>
  <div class="h-full overflow-y-auto">
    <EditTaskPanel
      v-if="task"
      :key="task.id"
      :workflow="workflow"
      :task="task"
      :type="types.find((t) => t.name === task!.type) ?? null"
      :estimate="estimate[task.id] ?? null"
      :no-estimate="noEstimate"
      :errors="taskErrors[task.id] ?? []"
      :browser="browser ? (browser[task.id] ?? null) : null"
      @change="(next) => emit('change', next)"
      @rename="(from, to, next) => emit('rename', from, to, next)"
      @removed="emit('update:selected', null)"
    />
    <EditWorkflowPanel
      v-else
      :workflow="workflow"
      :group="group"
      :tree="tree"
      :errors="errors"
      @change="(next) => emit('change', next)"
      @update:group="(value) => emit('update:group', value)"
    />
  </div>
</template>
