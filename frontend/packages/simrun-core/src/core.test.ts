import { beforeAll, describe, expect, it } from "vitest";
import type { Workflow } from "./types.js";
import { estimateGolden, loadTheModule, typedText, workflowGoldens, yamlGoldens } from "../test/wasm.js";
import { createCore, type Core } from "./core.js";

// the core answers as the service: the goldens of the python implementation
// through the module and its typed wrapper, as the Editor calls them
describe("the core of the browser", () => {
  let core: Core;
  beforeAll(async () => {
    loadTheModule();
    core = await createCore(estimateGolden.manifests);
  });

  it("validates as /validate", () => {
    let total = 0;
    for (const c of workflowGoldens) {
      const body = typedText(c.data);
      if (body === null || c.validate.crash) continue;
      total += 1;
      expect(core.validate(JSON.parse(body) as Workflow), c.name).toEqual(c.validate);
    }
    expect(total).toBeGreaterThan(400);
  });

  it("estimates as /estimate with the context of /estimate/context", () => {
    for (const c of estimateGolden.cases) {
      const answer = core.estimate(c.request as never, estimateGolden.contexts[c.context]!);
      const expected = c.status === 200 ? { estimate: c.answer } : { refused: { status: c.status, detail: c.answer.detail } };
      expect(answer, c.name).toEqual(expected);
    }
  });

  it("writes the YAML of /workflows/yaml", () => {
    // what javascript changes of a body: a float it reads as an integer (2.0), an
    // integer past its precision, the order of keys which are integers. The browser
    // sends it as changed to the service as well; those cases are checked in node
    // with the text of the body (crates/simrun-wasm/tests/parity.mjs)
    const lossless = yamlGoldens.filter((c) => !/[0-9]\.0\b|[0-9]e[-+]?[0-9]|[0-9]{16}|"[0-9]+":/.test(c.body));
    expect(lossless.length).toBeGreaterThan(700);
    for (const c of lossless) {
      const workflow = JSON.parse(c.body) as Workflow;
      if (c.yaml === null) expect(() => core.workflowYaml(workflow), c.name).toThrow();
      else expect(core.workflowYaml(workflow), c.name).toBe(c.yaml);
    }
  });

  it("reuses the core of the same manifests and refuses a manifest which is not valid", async () => {
    expect(await createCore(estimateGolden.manifests)).toBe(core);
    await expect(createCore([{ format: "nope" }])).rejects.toThrow();
  });
});
