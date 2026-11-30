import { mount } from "@vue/test-utils";
import { describe, expect, it } from "vitest";
import { ARROW, edgeShape } from "../lib/edge-geometry";
import FlowEdge from "./FlowEdge.vue";

/** An edge from (0, 0) to a target point, with a label; Vue Flow passes the points of the handles. */
function mountEdge(targetX: number, targetY: number, label = "out") {
  return mount(
    { components: { FlowEdge }, template: `<svg><FlowEdge v-bind="$attrs" /></svg>` },
    {
      attrs: { id: "a.out->b.x", sourceX: 0, sourceY: 0, targetX, targetY, label, style: { stroke: "var(--color-edge)", strokeWidth: 2 } },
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

  it("puts the label on a long edge and above a short one", () => {
    const long = mountEdge(400, 0);
    expect(long.get("[data-label]").attributes("data-on-edge")).toBe("true");
    expect(long.get("[data-label]").text()).toBe("out");
    long.unmount();

    const short = mountEdge(40, 0);
    const label = short.get("[data-label]");
    expect(label.attributes("data-on-edge")).toBe("false");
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
