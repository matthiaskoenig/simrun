import { mount } from "@vue/test-utils";
import { describe, expect, it } from "vitest";
import { servers } from "../test/fixtures";
import ServerStrip from "./ServerStrip.vue";

function mountStrip(selected: string | null = "r6") {
  return mount(ServerStrip, { props: { servers, selected } });
}

describe("ServerStrip", () => {
  it("renders a tile per server with its used cores and memory", () => {
    const wrapper = mountStrip();
    expect(wrapper.findAll("[data-server]").map((t) => t.attributes("data-server"))).toEqual(["node-a", "node-b", "node-c"]);
    const tile = wrapper.get('[data-server="node-a"]');
    expect(tile.get("[data-name]").text()).toBe("node-a");
    expect(tile.get("[data-capacity]").text()).toBe("8 c · 16 GB");
    expect(tile.get("[data-used-cores]").text()).toBe("3/8 cores");
    expect(tile.get("[data-used-memory]").text()).toBe("6.5 GB");
    const idle = wrapper.get('[data-server="node-b"]');
    expect(idle.get("[data-capacity]").text()).toBe("4 c · 7.5 GB");
    expect(idle.get("[data-used-cores]").text()).toBe("0/4 cores");
    expect(idle.get("[data-used-memory]").text()).toBe("0 GB");
  });

  it("shows the capacity the scheduler counts, which may be fractional", () => {
    // 20 cores and 6.14 GiB allocatable, less 0.65 cores and 1 GiB of DaemonSets
    const fractional = [{ ...servers[1]!, cores: 19.35, memory_gb: 6442450 / 1024 ** 2 - 1 }];
    const tile = mount(ServerStrip, { props: { servers: fractional, selected: null } }).get("[data-server]");
    expect(tile.get("[data-capacity]").text()).toBe("19.4 c · 5.1 GB");
    expect(tile.get("[data-used-cores]").text()).toBe("0/19.4 cores");
  });

  it("shows the pods of the selected run in blue and those of other runs in gray, by their share of the cores", () => {
    const tile = mountStrip().get('[data-server="node-a"]');
    const segments = tile.findAll("[data-pod]");
    expect(segments.map((s) => s.attributes("data-pod"))).toEqual(["r6-fit-w0", "r5-squares-w0"]);
    expect(segments[0]?.classes()).toContain("bg-accent-mark");
    expect(segments[0]?.attributes("style")).toContain("width: 25%");
    expect(segments[1]?.classes()).toContain("bg-mark-neutral");
    expect(segments[1]?.attributes("style")).toContain("width: 12.5%");
    expect(tile.classes()).toContain("border-accent-line");
    expect(mountStrip().get('[data-server="node-b"]').classes()).not.toContain("border-accent-line");
  });

  it("shows every pod in gray without a selected run", () => {
    const wrapper = mountStrip(null);
    expect(wrapper.findAll(".bg-accent-mark").filter((e) => e.attributes("data-pod") !== undefined)).toEqual([]);
    expect(wrapper.text()).not.toContain("run #");
  });

  it("shows a reserved server striped, with the run holding it", () => {
    const tile = mountStrip().get('[data-server="node-c"]');
    expect(tile.get("[data-bar]").classes()).toContain("stripes");
    expect(tile.attributes("title")).toContain("reserved by run r3");
    expect(mountStrip().get('[data-server="node-a"] [data-bar]').classes()).not.toContain("stripes");
  });

  it("names the selected run in the legend, with other runs and reserved", () => {
    const legend = mountStrip().get("[data-legend]").text();
    expect(legend).toContain("run #r6");
    expect(legend).toContain("other runs");
    expect(legend).toContain("reserved");
    expect(legend).not.toContain("checkpointing");
  });

  it("names the selected run by its short id, the full one in its title", () => {
    const strip = mount(ServerStrip, { props: { servers, selected: "20261129-221253-96947e" } });
    const legend = strip.get("[data-selected]");
    expect(legend.text()).toBe("run #96947e");
    expect(legend.attributes("title")).toBe("run #20261129-221253-96947e");
  });

  it("shows this browser for a run of the browser: its cores and the web workers of its runs", () => {
    const usage = [
      { runId: "20261129-221253-96947e", taskId: "squares", workers: 6 },
      { runId: "20261129-221216-225ab5", taskId: "fit", workers: 2 },
    ];
    const wrapper = mount(ServerStrip, { props: { servers, selected: "20261129-221253-96947e", browser: { cores: 16, usage } } });
    expect(wrapper.text()).toContain("This browser");
    expect(wrapper.findAll("[data-server]")).toEqual([]);
    expect(wrapper.get("[data-legend]").text()).not.toContain("reserved");
    const tile = wrapper.get("[data-browser]");
    expect(tile.get("[data-name]").text()).toBe("this browser");
    expect(tile.get("[data-capacity]").text()).toBe("16 c");
    expect(tile.get("[data-used-cores]").text()).toBe("8/16 cores");
    expect(tile.text()).not.toMatch(/pod|GB/);
    expect(tile.classes()).toContain("border-accent-line");
    const segments = tile.findAll("[data-use]");
    expect(segments.map((s) => s.attributes("style"))).toEqual(["width: 37.5%;", "width: 12.5%;"]);
    expect(segments[0]?.classes()).toContain("bg-accent-mark");
    expect(segments[0]?.attributes("title")).toBe("#20261129-221253-96947e squares: 6 web workers");
    expect(segments[1]?.classes()).toContain("bg-mark-neutral");
  });

  it("shows this browser idle once the run is over", () => {
    const tile = mount(ServerStrip, { props: { servers: [], selected: "r6", browser: { cores: 4, usage: [] } } }).get("[data-browser]");
    expect(tile.get("[data-used-cores]").text()).toBe("0/4 cores");
    expect(tile.findAll("[data-use]")).toEqual([]);
    expect(tile.classes()).not.toContain("border-accent-line");
  });

  it("says that a selected run of another browser holds none of the servers", () => {
    const strip = mount(ServerStrip, { props: { servers, selected: "20261129-221253-96947e", otherBrowser: true } });
    const legend = strip.get("[data-selected]");
    expect(legend.attributes("data-other-browser")).toBeDefined();
    expect(legend.text()).toBe("run #96947e ran in a browser");
    expect(legend.attributes("title")).toBe("run #20261129-221253-96947e ran in a browser, on none of the servers");
    expect(legend.find(".bg-accent-mark").exists()).toBe(false);
    // the servers are those of the service, with their pods of other runs
    expect(strip.findAll("[data-server]")).toHaveLength(servers.length);
    expect(strip.find(".border-accent-line").exists()).toBe(false);
  });

    it("says when the cluster has no servers", () => {
    expect(mount(ServerStrip, { props: { servers: [], selected: null } }).text()).toContain("No servers");
  });
});
