import { mount } from "@vue/test-utils";
import { describe, expect, it } from "vitest";
import type { TaskProgress, TaskSpec, TaskState, WorkerView } from "../api/client";
import type { BrowserRun } from "../lib/browser-run";
import TaskNode from "./TaskNode.vue";

const squares: TaskSpec = { id: "squares", type: "demo.squares", settings: { n: 3000, sleep_s: 0.1 } };

function worker(fields: Partial<WorkerView> & Pick<WorkerView, "worker">): WorkerView {
  return {
    node: null,
    state: "running",
    attempts: 1,
    processes: 2,
    units_done: 0,
    units_claimed: 0,
    peak_memory_gb: null,
    memory_limit_gb: null,
    oom_killed: false,
    ...fields,
  };
}

function mountNode(props: {
  task?: TaskSpec;
  state?: TaskState;
  progress?: TaskProgress | null;
  workers?: WorkerView[];
  selected?: boolean;
  browser?: BrowserRun | null;
}) {
  return mount(TaskNode, {
    props: { task: squares, state: "running", progress: null, workers: [], selected: false, ...props },
  });
}

const counts = (done: number, total: number): TaskProgress => ({
  counts: { pending: total - done, claimed: 0, done, total },
  first: null,
  last: null,
});

describe("TaskNode", () => {
  it("shows the type in small caps, the task id and the state", () => {
    const wrapper = mountNode({ state: "running" });
    const type = wrapper.get("[data-type]");
    expect(type.text()).toBe("demo.squares");
    expect(type.classes()).toContain("uppercase");
    expect(wrapper.get("[data-title]").text()).toBe("squares");
    expect(wrapper.get("[data-status]").text()).toBe("running");
  });

  it("shows a progress bar of the units when the task has a ledger", () => {
    const wrapper = mountNode({ progress: counts(750, 3000) });
    expect(wrapper.get("[data-units]").text()).toBe("750 / 3,000 units");
    const bar = wrapper.get("[data-progress]");
    expect(bar.attributes("title")).toBe("750/3000");
    expect(bar.get("div").attributes("style")).toContain("width: 25%");
    expect(bar.get("div").classes()).toContain("bg-accent-mark");
  });

  it("shows no progress bar for a task without a ledger", () => {
    const wrapper = mountNode({ task: { id: "plot", type: "command" }, progress: { counts: null, first: null, last: null } });
    expect(wrapper.find("[data-progress]").exists()).toBe(false);
    expect(wrapper.find("[data-units]").exists()).toBe(false);
    expect(wrapper.get("[data-status]").text()).toBe("running");
    expect(mountNode({ progress: null }).find("[data-progress]").exists()).toBe(false);
  });

  it("shows a mini bar per worker of a split task with its server, the running first", () => {
    const wrapper = mountNode({
      progress: counts(1500, 3000),
      workers: [
        worker({ worker: "w0", node: "node-a", units_done: 1000 }),
        worker({ worker: "w1", node: "node-b", units_done: 500, state: "done" }),
        worker({ worker: "w2", node: null }),
      ],
    });
    const rows = wrapper.findAll("[data-worker]");
    expect(rows.map((r) => r.attributes("data-worker"))).toEqual(["w0", "w2", "w1"]);
    expect(rows.map((r) => r.get("[data-node]").text())).toEqual(["node-a", "pending", "node-b"]);
    expect(rows[2]?.get("[data-bar]").classes()).toContain("bg-success-mark");
    expect(wrapper.find("[data-stack]").exists()).toBe(true);
    expect(wrapper.find("[data-more]").exists()).toBe(false);
  });

  it("draws the share of the units of the task each worker has done", () => {
    const wrapper = mountNode({
      progress: counts(900, 3000),
      workers: [
        worker({ worker: "w0", node: "node-a", units_done: 600 }),
        worker({ worker: "w1", node: "node-b", units_done: 300 }),
        worker({ worker: "w2", node: "node-c", state: "done" }),
      ],
    });
    const width = (id: string) => wrapper.get(`[data-worker="${id}"] [data-bar]`).attributes("style");
    expect(width("w0")).toContain("width: 20%");
    expect(width("w1")).toContain("width: 10%");
    // a worker which ended without a unit (an extra which found nothing pending) has done nothing
    expect(width("w2")).toContain("width: 0%");
    expect(wrapper.get('[data-worker="w0"]').attributes("title")).toBe("w0 on node-a, 600 units done");
  });

  it("marks a worker which waits for a server", () => {
    const wrapper = mountNode({
      progress: counts(0, 3000),
      workers: [worker({ worker: "w0", node: "node-a" }), worker({ worker: "w1", node: null })],
    });
    const pending = wrapper.get('[data-worker="w1"]');
    expect(pending.get("svg").classes()).not.toContain("animate-spin");
    expect(pending.attributes("title")).toBe("w1 waits for a server");
  });

  it("shows at most three workers, the running, then the failed, then the done, and how many more there are", () => {
    const states: WorkerView["state"][] = ["done", "done", "running", "failed", "done", "running", "done", "done"];
    const wrapper = mountNode({
      progress: counts(2000, 3000),
      workers: states.map((state, i) => worker({ worker: `w${i}`, node: `node-${i}`, state, units_done: 250 })),
    });
    expect(wrapper.findAll("[data-worker]").map((r) => r.attributes("data-worker"))).toEqual(["w2", "w5", "w3"]);
    expect(wrapper.get("[data-more]").text()).toBe("+5 more workers");
  });

  it("shows the workers of a task which is over as stopped, whatever their last state", () => {
    // the stream of a cancelled run ends before its pods are gone
    const wrapper = mountNode({
      state: "skipped",
      progress: counts(500, 3000),
      workers: [worker({ worker: "w0", node: "node-a" }), worker({ worker: "w1", node: "node-b", state: "done" })],
    });
    const [running, done] = wrapper.findAll("[data-worker]");
    expect(running?.get("[data-bar]").classes()).toContain("bg-mark-neutral");
    expect(running?.get("svg").classes()).not.toContain("animate-spin");
    expect(done?.get("[data-bar]").classes()).toContain("bg-success-mark");
  });

  it("names the server of a single worker without a mini bar", () => {
    const wrapper = mountNode({ progress: counts(10, 3000), workers: [worker({ worker: "w0", node: "node-a" })] });
    expect(wrapper.findAll("[data-worker]")).toHaveLength(0);
    expect(wrapper.get("[data-server]").text()).toBe("node-a");
    expect(wrapper.find("[data-stack]").exists()).toBe(false);
  });

  it("names the web workers of a task of a run of this browser, not a server", () => {
    const wrapper = mountNode({ workers: [worker({ worker: "squares-w0", node: "browser", processes: 20, units_done: 260 })], browser: "this" });
    const line = wrapper.get("[data-server]");
    expect(line.text()).toBe("this browser · 20 web workers");
    expect(line.element.parentElement?.getAttribute("title")).toBe("squares-w0 in this browser, 20 web workers, 260 units done");
    expect(wrapper.find("[data-worker]").exists()).toBe(false);
  });

  it("names the web workers of a task of a run of another browser, which the service has", () => {
    const wrapper = mountNode({ workers: [worker({ worker: "squares-w0", node: "browser", processes: 20, units_done: 260 })], browser: "other" });
    const line = wrapper.get("[data-server]");
    expect(line.text()).toBe("a browser · 20 web workers");
    expect(line.element.parentElement?.getAttribute("title")).toBe("squares-w0 in a browser, 20 web workers, 260 units done");
  });

  it("rings the selected task and colors the border by its state", () => {
    const card = (w: ReturnType<typeof mountNode>) => w.get("[data-card]").classes();
    expect(card(mountNode({ selected: true }))).toContain("ring-accent-mark");
    expect(card(mountNode({ selected: false }))).not.toContain("ring-accent-mark");
    expect(card(mountNode({ state: "failed" }))).toContain("border-danger-border");
    expect(card(mountNode({ state: "done" }))).toContain("border-success-line");
  });

  it("summarizes the settings of the task", () => {
    expect(mountNode({}).get("[data-settings]").text()).toBe("n 3000 · sleep_s 0.1");
  });
});
