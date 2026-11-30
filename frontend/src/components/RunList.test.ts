import { mount } from "@vue/test-utils";
import { describe, expect, it } from "vitest";
import { mk, runs } from "../test/fixtures";
import RunList from "./RunList.vue";

function mountList(selected: string | null = null) {
  return mount(RunList, { props: { runs, selected, identity: mk } });
}

const cardIds = (wrapper: ReturnType<typeof mountList>): string[] =>
  wrapper.findAll("[data-run]").map((card) => card.attributes("data-run") ?? "");

describe("RunList", () => {
  it("renders a card per run with its workflow, its id, its group and its state", () => {
    const wrapper = mountList();
    expect(cardIds(wrapper)).toEqual(["r6", "r5", "r4", "r3", "r2", "r1"]);
    const card = wrapper.get('[data-run="r6"]');
    expect(card.get("[data-title]").text()).toBe("caffeine_fit");
    expect(card.get("[data-meta]").text()).toMatch(/^fits · mk-bot · /);
    expect(card.get("[data-id]").text()).toBe("#r6");
    expect(wrapper.get('[data-run="r1"] [data-meta]').text()).toMatch(/^mk · /);
    expect(card.get("[data-status]").text()).toBe("running");
    expect(wrapper.get('[data-run="r4"] [data-status]').text()).toBe("succeeded");
  });

  it("shows the progress of a running run as its run bar counts it, from the states of its tasks without ledgers", () => {
    const bar = mountList().get('[data-run="r6"] [data-progress]');
    expect(bar.attributes("title")).toBe("0 %, 0 of 2 tasks done");
    expect(bar.get("div").attributes("style")).toContain("width: 0%");
    const run = { ...runs[0]!, tasks: { fit: "done", sobol: "running", report: "waiting", plot: "skipped" } as const };
    const two = mount(RunList, { props: { runs: [run], selected: null, identity: mk } });
    expect(two.get("[data-progress] div").attributes("style")).toContain("width: 50%");
    expect(mountList().find('[data-run="r5"] [data-progress]').exists()).toBe(false);
  });

  it("shows the progress of a running run of a single task from its ledger", () => {
    const run = { ...runs[0]!, tasks: { squares: "running" } as const, progress: 0.425 };
    const wrapper = mount(RunList, { props: { runs: [run], selected: null, identity: mk } });
    const bar = wrapper.get("[data-progress]");
    expect(bar.attributes("title")).toBe("42 %, 0 of 1 task done");
    expect(bar.get("div").attributes("style")).toContain("width: 42.5%");
    const unknown = mount(RunList, { props: { runs: [{ ...run, progress: null }], selected: null, identity: mk } });
    expect(unknown.get("[data-progress] div").attributes("style")).toContain("width: 0%");
  });

  it("shows the message of a failed run in red", () => {
    const note = mountList().get('[data-run="r1"] [data-note]');
    expect(note.text()).toBe("task squares: out of memory, 8 of 8 GiB");
    expect(note.classes()).toContain("text-danger");
  });

  it("shows how long a finished run took", () => {
    const note = mountList().get('[data-run="r4"] [data-note]');
    expect(note.text()).toBe("done in 38 min");
    expect(note.classes()).toContain("text-fg-muted");
  });

  it("marks the runs of agents with the bot and the runs of people with their initials", () => {
    const wrapper = mountList();
    expect(wrapper.find('[data-run="r6"] [data-avatar] svg').exists()).toBe(true);
    expect(wrapper.get('[data-run="r3"] [data-avatar]').text()).toBe("MK");
  });

  it("filters with the chips", async () => {
    const wrapper = mountList();
    await wrapper.get('[data-filter="agents"]').trigger("click");
    expect(cardIds(wrapper)).toEqual(["r6", "r5", "r4"]);
    expect(wrapper.get('[data-filter="agents"]').classes()).toContain("bg-inverse");
    await wrapper.get('[data-filter="mine"]').trigger("click");
    expect(cardIds(wrapper)).toEqual(["r6", "r5", "r3", "r1"]);
    await wrapper.get('[data-filter="active"]').trigger("click");
    expect(cardIds(wrapper)).toEqual(["r6", "r5", "r3"]);
  });

  it("filters by group when the runs have groups", async () => {
    const wrapper = mountList();
    const select = wrapper.get("select");
    expect(select.findAll("option").map((o) => o.text())).toEqual(["All groups", "fits"]);
    await select.setValue("fits");
    expect(cardIds(wrapper)).toEqual(["r6", "r3"]);
  });

  it("has no group select when no run has a group", () => {
    const wrapper = mount(RunList, { props: { runs: runs.map((r) => ({ ...r, group: null })), selected: null, identity: mk } });
    expect(wrapper.find("select").exists()).toBe(false);
  });

  it("says when no run matches", async () => {
    const wrapper = mount(RunList, { props: { runs: [], selected: null, identity: mk } });
    expect(wrapper.text()).toContain("No runs");
  });

  it("emits select with the id of a card and marks the selected card", async () => {
    const wrapper = mountList("r5");
    expect(wrapper.get('[data-run="r5"]').classes()).toContain("bg-accent-soft/70");
    await wrapper.get('[data-run="r4"]').trigger("click");
    expect(wrapper.emitted("select")).toEqual([["r4"]]);
  });

  it("marks the runs of this browser and filters them with a chip of their own", async () => {
    const plain = mountList();
    expect(plain.find('[data-filter="browser"]').exists()).toBe(false);
    const wrapper = mount(RunList, { props: { runs, selected: null, identity: mk, browser: new Set(["r5", "r2"]) } });
    expect(wrapper.get('[data-run="r5"] [data-browser]').text()).toBe("browser");
    expect(wrapper.find('[data-run="r6"] [data-browser]').exists()).toBe(false);
    expect(wrapper.get('[data-run="r5"] [data-browser]').attributes("title")).toBe("Ran in this browser, kept in its store");
    await wrapper.get('[data-filter="browser"]').trigger("click");
    expect(cardIds(wrapper)).toEqual(["r5", "r2"]);
  });

  it("marks a run of another browser which the service has, by the backend of its summary", () => {
    const uploaded = runs.map((run) => (run.id === "r6" ? { ...run, backend: "browser" } : run.id === "r4" ? { ...run, backend: "argo" } : run));
    const wrapper = mount(RunList, { props: { runs: uploaded, selected: null, identity: mk } });
    const mark = wrapper.get('[data-run="r6"] [data-browser]');
    expect(mark.text()).toBe("browser");
    expect(mark.attributes("title")).toBe("Ran in a browser, uploaded to the service with its outputs and logs");
    expect(wrapper.find('[data-run="r4"] [data-browser]').exists()).toBe(false);
    expect(wrapper.find('[data-run="r5"] [data-browser]').exists()).toBe(false);
    // the chip filters the runs of this browser, which has none
    expect(wrapper.find('[data-filter="browser"]').exists()).toBe(false);
  });
});
