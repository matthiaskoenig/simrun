import { flushPromises, mount } from "@vue/test-utils";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { TaskSpec, TaskTypeView, Workflow } from "../api/client";
import EditCanvas from "./EditCanvas.vue";

const type = (name: string, inputs: string[], outputs: string[]): TaskTypeView => ({
  name,
  settings_schema: {},
  inputs,
  outputs,
  splittable: false,
  uses_cores: false,
  has_plan: false,
  cost_setting: null,
  hint: { gpus: 0, memory_base_gb: 0, memory_per_worker_gb: 0, scratch_gb: 0 },
  description: "",
});

beforeEach(() => {
  vi.stubGlobal(
    "ResizeObserver",
    class {
      observe() {}
      unobserve() {}
      disconnect() {}
    },
  );
});

/** A task as the node of the canvas of the Editor, which its handles need. */
async function mountNode(task: TaskSpec, taskType: TaskTypeView) {
  const workflow = { name: "w", tasks: [task] } as Workflow;
  const wrapper = mount(EditCanvas, {
    props: { workflow, types: [taskType], estimate: {}, taskErrors: {}, selected: null },
    attachTo: document.body,
  });
  await flushPromises();
  return wrapper;
}

describe("EditNode", () => {
  it("puts every port name in the row of its handle, inputs on the left and outputs on the right", async () => {
    const wrapper = await mountNode(
      { id: "fit", type: "fit.run", settings: {}, inputs: { model: "m.out", extra: "e.out" } },
      type("fit.run", ["model", "data", "priors"], ["result", "report"]),
    );
    const rows = wrapper.findAll("[data-port-row]");
    // the ports of the type first, then the ones the task reads besides them
    expect(rows).toHaveLength(4);
    const inputs = ["model", "data", "priors", "extra"];
    const outputs = ["result", "report"];
    rows.forEach((row, i) => {
      const [left, right] = row.element.children;
      const input = inputs[i];
      expect(left?.querySelector(".vue-flow__handle.target")?.getAttribute("data-handleid")).toBe(input);
      expect(left?.querySelector("[data-port='input']")?.textContent).toBe(input);
      const output = outputs[i];
      expect(right?.querySelector(".vue-flow__handle.source")?.getAttribute("data-handleid") ?? undefined).toBe(output);
      expect(right?.querySelector("[data-port='output']")?.textContent ?? undefined).toBe(output);
    });
    wrapper.unmount();
  });

  it("centres a name on its handle: the handle is placed in the middle of the row which centres the name", async () => {
    const wrapper = await mountNode({ id: "c", type: "command", settings: {} }, type("command", [], ["out"]));
    for (const handle of wrapper.findAll(".vue-flow__handle")) {
      const cell = handle.element.parentElement!;
      // the cell is the containing block of the handle (`relative`), as tall as the row, and centres its content
      expect(cell.classList).toContain("relative");
      expect(cell.classList).toContain("h-full");
      expect(cell.classList).toContain("items-center");
      // Vue Flow puts a handle of a side at 50% of the height of its containing block
      expect(handle.classes()).toContain(handle.attributes("data-handlepos") === "left" ? "vue-flow__handle-left" : "vue-flow__handle-right");
    }
    wrapper.unmount();
  });

  it("gives the `+` of a command a row of its own without a name, beside the first output", async () => {
    const wrapper = await mountNode({ id: "c", type: "command", settings: {} }, type("command", [], ["out"]));
    const rows = wrapper.findAll("[data-port-row]");
    expect(rows).toHaveLength(1);
    expect(rows[0]!.find(".vue-flow__handle.target.new-input").attributes("data-handleid")).toBe("+");
    expect(rows[0]!.find("[data-port='input']").exists()).toBe(false);
    expect(rows[0]!.find("[data-port='output']").text()).toBe("out");
    wrapper.unmount();
  });
});
