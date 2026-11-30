import { describe, expect, it } from "vitest";
import type { Workflow } from "../api/client";
import { edgeShape, estimateLabelText, HANDLE_PX, labelBox, labelGap } from "./edge-geometry";
import { placeLabels } from "./edge-labels";
import { COLUMN_PX, MIN_ZOOM, NODE_PX, layout } from "./graph";

/** The distance of two columns whose edges carry a label of this text. */
const column = (label: string): number => Math.max(COLUMN_PX, NODE_PX + labelGap(labelBox(estimateLabelText(label))));

const diamond: Workflow = {
  name: "diamond",
  split: "fastest",
  tasks: [
    { id: "a", type: "demo.squares" },
    { id: "b", type: "demo.squares", inputs: { left: "a.squares" } },
    { id: "c", type: "demo.squares", inputs: { right: "a.squares" } },
    { id: "d", type: "command", inputs: { x: "b.squares", y: "c.out" } },
  ],
};

describe("layout", () => {
  it("places a task one column after the deepest task of its inputs", () => {
    const { nodes } = layout(diamond);
    expect(nodes.map((n) => n.id)).toEqual(["a", "b", "c", "d"]);
    // the edges between the columns carry the label `squares`
    expect(nodes.map((n) => n.position.x)).toEqual([0, column("squares"), column("squares"), 2 * column("squares")]);
    const [, b, c] = nodes;
    expect(b?.position.y).not.toBe(c?.position.y);
    expect(Math.abs((b?.position.y ?? 0) - (c?.position.y ?? 0))).toBe(200);
    expect(nodes.map((n) => n.data)).toEqual([
      { taskId: "a", type: "demo.squares" },
      { taskId: "b", type: "demo.squares" },
      { taskId: "c", type: "demo.squares" },
      { taskId: "d", type: "command" },
    ]);
  });

  it("draws an edge per input, labelled with the port it reads", () => {
    const { edges } = layout(diamond);
    expect(edges.map(({ source, target, label }) => ({ source, target, label }))).toEqual([
      { source: "a", target: "b", label: "squares" },
      { source: "a", target: "c", label: "squares" },
      { source: "b", target: "d", label: "squares" },
      { source: "c", target: "d", label: "out" },
    ]);
    expect(new Set(edges.map((e) => e.id)).size).toBe(4);
  });

  it("gives a workflow of one task one node and no edge", () => {
    const { nodes, edges } = layout({ name: "one", split: "fastest", tasks: [{ id: "squares", type: "demo.squares" }] });
    expect(nodes).toEqual([{ id: "squares", position: { x: 0, y: 0 }, data: { taskId: "squares", type: "demo.squares" } }]);
    expect(edges).toEqual([]);
  });

  it("places a task after its inputs whatever their order in the workflow", () => {
    const { nodes } = layout({
      name: "late",
      split: "fastest",
      tasks: [
        { id: "report", type: "command", inputs: { results: "scan.results" } },
        { id: "scan", type: "demo.squares" },
      ],
    });
    expect(nodes.map((n) => [n.id, n.position.x])).toEqual([
      ["report", column("results")],
      ["scan", 0],
    ]);
  });

  it("spaces two columns so the label of an edge between neighbours sits on the edge", () => {
    for (const port of ["out", "squares", "the-results-of-a-long-fit"]) {
      const { nodes } = layout({
        name: "two",
        split: "fastest",
        tasks: [
          { id: "a", type: "command" },
          { id: "b", type: "command", inputs: { x: `a.${port}` } },
        ],
      });
      const [a, b] = nodes;
      // the edge runs from the outer side of the output handle of a to the outer side of the input handle of b
      const source = { x: (a?.position.x ?? 0) + NODE_PX + HANDLE_PX / 2, y: 0 };
      const target = { x: (b?.position.x ?? 0) - HANDLE_PX / 2, y: 0 };
      const box = labelBox(estimateLabelText(port));
      expect(placeLabels([{ id: "e", samples: edgeShape(source, target).samples, box }], []).get("e")?.mode).toBe("edge");
      expect(b?.position.x).toBeGreaterThanOrEqual(COLUMN_PX);
    }
  });
});

describe("MIN_ZOOM", () => {
  it("fits a workflow of seven columns with the padding of the view on a phone of 390 px", () => {
    const tasks = Array.from({ length: 7 }, (_, i) => ({ id: `t${i}`, type: "command", ...(i ? { inputs: { x: `t${i - 1}.squares` } } : {}) }));
    const { nodes } = layout({ name: "long", split: "fastest", tasks });
    const width = Math.max(...nodes.map((n) => n.position.x)) + NODE_PX;
    // the padding of `fitView` of the canvases, 0.14, on both sides
    expect(width * MIN_ZOOM * (1 + 2 * 0.14)).toBeLessThan(390 - 2 * 16);
  });
});
