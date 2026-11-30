import { mount } from "@vue/test-utils";
import { nextTick } from "vue";
import { describe, expect, it, vi } from "vitest";
import { ARROW, edgeShape } from "../lib/edge-geometry";
import FlowEdge from "./FlowEdge.vue";

/** An edge from (0, 0) to a target point, with a label; Vue Flow passes the points of the handles. */
function mountEdge(targetX: number, targetY: number, label = "out") {
  return mount(
    { components: { FlowEdge }, template: `<svg><FlowEdge v-bind="$attrs" /></svg>` },
    {
      attrs: {
        id: "a.out->b.x",
        source: "a",
        sourceHandleId: "out",
        sourceX: 0,
        sourceY: 0,
        targetX,
        targetY,
        label,
        style: { stroke: "var(--color-edge)", strokeWidth: 2 },
      },
      attachTo: document.body,
    },
  );
}

describe("FlowEdge", () => {
  it("ends the arrowhead on the outer side of the input handle and the line at its base", () => {
    const wrapper = mountEdge(400, 120);
    const [tip, ...base] = wrapper.get("[data-arrow]").attributes("points")!.split(" ");
    expect(tip).toBe("400,120");
    expect(base).toEqual([`${400 - ARROW.width},${120 - ARROW.height / 2}`, `${400 - ARROW.width},${120 + ARROW.height / 2}`]);
    expect(wrapper.get("path.vue-flow__edge-path").attributes("d")).toBe(edgeShape({ x: 0, y: 0 }, { x: 400, y: 120 }).path);
    // the arrowhead takes the colour of the line
    expect(wrapper.get("[data-arrow]").attributes("style")).toContain("var(--color-edge)");
    wrapper.unmount();
  });

  it("puts the label on a long edge and beside a short one", async () => {
    const long = mountEdge(400, 0);
    await nextTick();
    expect(long.get("[data-label]").attributes("data-mode")).toBe("edge");
    expect(long.get("[data-label]").text()).toBe("out");
    expect(long.get("[data-label]").classes()).not.toContain("invisible");
    long.unmount();

    const short = mountEdge(40, 0);
    await nextTick();
    const label = short.get("[data-label]");
    expect(label.attributes("data-mode")).toBe("beside");
    // translated so that its box ends above the line at y = 0
    const y = Number(/translate\([^,]+,\s*(-?[\d.]+)px\)/.exec(label.attributes("style") ?? "")?.[1]);
    expect(y).toBeLessThan(-16);
    short.unmount();
  });

  it("draws no label for an edge without one", () => {
    const wrapper = mountEdge(400, 0, "");
    expect(wrapper.find("[data-label]").exists()).toBe(false);
    wrapper.unmount();
  });
});

describe("FlowEdge as a tooltip", () => {
  it("shows a label without a free spot only on hover and while the edge is selected", async () => {
    vi.resetModules();
    vi.doMock("../lib/edge-layout", async (original) => {
      const actual = await original<typeof import("../lib/edge-layout")>();
      return {
        ...actual,
        useEdgeLayout: (...args: Parameters<typeof actual.useEdgeLayout>) => ({
          ...actual.useEdgeLayout(...args),
          label: () => ({ x: 20, y: -12, mode: "tooltip" as const }),
        }),
      };
    });
    const { default: Edge } = await import("./FlowEdge.vue");
    const wrapper = mount(
      { components: { Edge }, props: ["selected"], template: `<svg><Edge v-bind="$attrs" :selected="selected" /></svg>` },
      {
        props: { selected: false },
        attrs: { id: "a.out->b.x", source: "a", sourceHandleId: "out", sourceX: 0, sourceY: 0, targetX: 40, targetY: 0, label: "out" },
        attachTo: document.body,
      },
    );
    await nextTick();
    const label = () => wrapper.get("[data-label]");
    expect(label().attributes("data-mode")).toBe("tooltip");
    expect(label().classes()).toContain("edge-tooltip");
    expect(label().classes()).toContain("invisible");
    await wrapper.get(".vue-flow__edge-interaction").trigger("mouseenter");
    expect(label().classes()).not.toContain("invisible");
    await wrapper.get(".vue-flow__edge-interaction").trigger("mouseleave");
    expect(label().classes()).toContain("invisible");
    await wrapper.setProps({ selected: true });
    expect(label().classes()).not.toContain("invisible");
    wrapper.unmount();
    vi.doUnmock("../lib/edge-layout");
  });
});
