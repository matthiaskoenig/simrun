<!--
  An edge of the canvases, the edge type `port`: a line from an output handle
  to an input handle, Vue Flow's bezier where it passes every card and a way
  around the cards otherwise, with an arrowhead whose tip is the visible edge
  of the input handle (`lib/edge-geometry.ts`). Its label (the output port it
  reads) is placed together with the labels of the other edges of the canvas
  (`lib/edge-labels.ts`), and the lines of the canvas are laid out together
  (`lib/edge-layout.ts`): on the middle of the line, beside it, or as a
  tooltip shown on hover and while the edge is selected. The label is measured
  where it is drawn, in the layer of the labels of Vue Flow, above every edge
  and below the nodes; a tooltip is raised above the nodes.
-->
<script setup lang="ts">
import { EdgeLabelRenderer, useVueFlow } from "@vue-flow/core";
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch, watchEffect, type CSSProperties } from "vue";
import { edgeShape, estimateLabelText, labelBox, type Rect, type Size } from "../lib/edge-geometry";
import { useEdgeLayout } from "../lib/edge-layout";

// Vue Flow passes every prop of an edge (`EdgeProps`); these are the ones the edge draws with
defineOptions({ inheritAttrs: false });
const props = defineProps<{
  id: string;
  source: string;
  sourceHandleId?: string | null;
  sourceX: number;
  sourceY: number;
  targetX: number;
  targetY: number;
  label?: unknown;
  style?: CSSProperties;
  interactionWidth?: number;
  selected?: boolean;
}>();

// the cards of the canvas, in flow coordinates
const { id: flowId, getNodes } = useVueFlow();
const cards = computed<Rect[]>(() =>
  getNodes.value
    .filter((node) => !node.hidden && node.dimensions.width > 0 && node.dimensions.height > 0)
    .map((node) => ({ x: node.computedPosition.x, y: node.computedPosition.y, ...node.dimensions })),
);

const text = computed(() => (typeof props.label === "string" ? props.label : ""));
const stroke = computed(() => String(props.style?.stroke ?? "var(--color-edge)"));
// the width of the invisible path which takes the clicks, the default of Vue Flow's edges
const hitWidth = computed(() => props.interactionWidth ?? 20);

// the size of the box of the label as drawn, the estimate of the layout until it is measured (and in a DOM without layout)
const labelEl = ref<HTMLElement | null>(null);
const measured = ref<Size | null>(null);
function measure(): void {
  // the size of the layout, which the zoom of the canvas does not change
  const el = labelEl.value;
  measured.value = el && el.offsetWidth > 0 ? { width: el.offsetWidth, height: el.offsetHeight } : null;
}
onMounted(() => {
  measure();
  // a web font which arrives later changes the width of the text
  void document.fonts?.ready.then(measure);
});
watch(text, () => void nextTick(measure));

const box = computed(() => measured.value ?? labelBox(estimateLabelText(text.value)));

const edges = useEdgeLayout(flowId, () => cards.value);
watchEffect(() =>
  edges.set({
    id: props.id,
    source: { x: props.sourceX, y: props.sourceY },
    target: { x: props.targetX, y: props.targetY },
    net: `${props.source}.${props.sourceHandleId ?? ""}`,
    label: text.value ? box.value : null,
  }),
);
onBeforeUnmount(() => {
  edges.remove(props.id);
  edges.release();
});
// the shape of the edge laid out with the others, its own until the layout has it
const shape = computed(
  () => edges.shape(props.id) ?? edgeShape({ x: props.sourceX, y: props.sourceY }, { x: props.targetX, y: props.targetY }, cards.value),
);
const placement = computed(() => edges.label(props.id));

// a label which is a tooltip shows while the pointer is on the edge or the edge is selected
const hovered = ref(false);
const shown = computed(() => placement.value !== undefined && (placement.value.mode !== "tooltip" || hovered.value || props.selected === true));
</script>

<template>
  <path :id="id" class="vue-flow__edge-path" :d="shape.path" :style="style" @mouseenter="hovered = true" @mouseleave="hovered = false" />
  <path
    :d="shape.path"
    fill="none"
    stroke-opacity="0"
    :stroke-width="hitWidth"
    class="vue-flow__edge-interaction"
    @mouseenter="hovered = true"
    @mouseleave="hovered = false"
  />
  <polygon data-arrow :points="shape.arrow" :style="{ fill: stroke }" />
  <EdgeLabelRenderer v-if="text">
    <!-- hidden by visibility, so a tooltip keeps the size it is placed with -->
    <div
      ref="labelEl"
      data-label
      :data-edge="id"
      :data-mode="placement?.mode"
      class="edge-label"
      :class="{ 'edge-tooltip': placement?.mode === 'tooltip', invisible: !shown }"
      :style="placement ? { transform: `translate(${placement.x - box.width / 2}px, ${placement.y - box.height / 2}px)` } : undefined"
    >
      {{ text }}
    </div>
  </EdgeLabelRenderer>
</template>
