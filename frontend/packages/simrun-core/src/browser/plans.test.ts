import { beforeAll, describe, expect, it, vi } from "vitest";
import type { Workflow } from "../types.js";
import { loadTheModule } from "../../test/wasm.js";
import { createCore, type Core } from "../core.js";
import { PlanRefusal, planTasks, type PlanHost } from "./plans.js";

// the plans of a submission from the browser with the core of the page: which
// tasks are planned, by which module, and the refusal of a plan of python
const schema = { properties: { n: { type: "integer" }, seed: { type: "integer" } }, required: ["n"], type: "object" };
const manifests = [
  {
    format: "simrun.task-type/1",
    name: "test.planned",
    settings: schema,
    splittable: true,
    implementations: [{ kind: "wasm", module: "planned.wasm", abi: "simrun.unit/1", ops: ["plan", "count_units", "setup", "unit", "merge"] }],
  },
  {
    format: "simrun.task-type/1",
    name: "test.python",
    settings: schema,
    splittable: true,
    implementations: [{ kind: "python", plan: "m:plan", count_units: { setting: "n" }, unit: "m:unit", merge: "m:merge" }],
  },
];

const task = (id: string, type: string, settings: Record<string, unknown>) => ({ id, type, settings }) as Workflow["tasks"][number];

describe("planTasks", () => {
  let core: Core;
  beforeAll(async () => {
    loadTheModule();
    core = await createCore(manifests);
  });

  const host = (fetchModule = vi.fn(async () => new Uint8Array([1, 2, 3]))): PlanHost => ({ services: [], natives: {}, fetchModule });

  it("plans a task by the plan of its module and keeps the others", async () => {
    const workflow: Workflow = { name: "w", split: "fastest", tasks: [task("a", "demo.squares", { n: 2 }), task("b", "test.planned", { n: 3 })] };
    const fetchModule = vi.fn(async () => new Uint8Array([1, 2, 3]));
    const call = vi.fn(async (_module: Uint8Array, settings: Record<string, unknown>) => ({ ...settings, seed: 7 }));
    const planned = await planTasks(core, workflow, host(fetchModule), call);
    expect(fetchModule).toHaveBeenCalledWith("test.planned", "planned.wasm");
    expect(call).toHaveBeenCalledWith(new Uint8Array([1, 2, 3]), { n: 3 });
    expect(planned.tasks.map((t) => t.settings)).toEqual([{ n: 2 }, { n: 3, seed: 7 }]);
    // the draft is not changed
    expect(workflow.tasks[1]?.settings).toEqual({ n: 3 });
  });

  it("submits a workflow without plans as written", async () => {
    const workflow: Workflow = { name: "w", split: "fastest", tasks: [task("a", "demo.squares", { n: 2 })] };
    await expect(planTasks(core, workflow, host(), vi.fn())).resolves.toBe(workflow);
  });

  it("refuses a plan which runs only where its type is installed", async () => {
    const workflow: Workflow = { name: "w", split: "fastest", tasks: [task("c", "test.python", { n: 1 })] };
    const refused = await planTasks(core, workflow, host(), vi.fn()).catch((error: unknown) => error);
    expect(refused).toBeInstanceOf(PlanRefusal);
    expect((refused as PlanRefusal).errors).toEqual([
      "task 'c' of type 'test.python': the plan of its type runs where the type is installed, not in the browser",
    ]);
  });
});
