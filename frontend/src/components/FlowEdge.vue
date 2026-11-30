<!--
  An edge of the canvases, the edge type `port`: a bezier curve from an output
  handle to an input handle with an arrowhead whose tip is the visible edge of
  the input handle, and the label of the edge (the output port it reads) on the
  middle of the curve when the curve is long enough to stay visible on both
  sides of it, above the curve otherwise (`lib/edge-geometry.ts`). The label
  is measured where it is drawn, in the layer of the labels of Vue Flow, above
  every edge and below the nodes, so no other edge crosses it.
-->
<script setup lang="ts">
import { EdgeLabelRenderer } from "@vue-flow/core";
import { computed, nextTick, onMounted, ref, watch, type CSSProperties } from "vue";
import { edgeShape, estimateLabelText, labelBox, placeLabel, type Size } from "../lib/edge-geometry";

// Vue Flow passes every prop of an edge (`EdgeProps`); these are the ones the edge draws with
defineOptions({ inheritAttrs: false });
const props = defineProps<{
  id: string;
  sourceX: number;
  sourceY: number;
  targetX: number;
  targetY: number;
  label?: unknown;
  style?: CSSProperties;
  interactionWidth?: number;
}>();

const shape = computed(() => edgeShape({ x: props.sourceX, y: props.sourceY }, { x: props.targetX, y: props.targetY }));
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
const label = computed(() => placeLabel(shape.value.curve, box.value));
</script>

<template>
  <path :id="id" class="vue-flow__edge-path" :d="shape.path" :style="style" />
  <path :d="shape.path" fill="none" stroke-opacity="0" :stroke-width="hitWidth" class="vue-flow__edge-interaction" />
  <polygon data-arrow :points="shape.arrow" :style="{ fill: stroke }" />
  <EdgeLabelRenderer v-if="text">
    <div
      ref="labelEl"
      data-label
      :data-edge="id"
      :data-on-edge="label.onEdge"
      class="edge-label"
      :style="{ transform: `translate(${label.x - box.width / 2}px, ${label.y - box.height / 2}px)` }"
    >
      {{ text }}
    </div>
  </EdgeLabelRenderer>
</template>
