import { describe, expect, it } from "vitest";
import type { Workflow } from "../api/client";
import { HANDLE_PX, estimateLabelText, inside, labelBox, overlaps, type Point, type Rect } from "./edge-geometry";
import { LANE_PX, layoutEdges, separateLanes, type EdgeRequest } from "./edge-layout";
import { NODE_PX, layout } from "./graph";

describe("separateLanes", () => {
  it("spreads the segments of different outputs which share a channel into lanes", () => {
    const a = [
      { x: 0, y: 0 },
      { x: 20, y: 0 },
      { x: 100, y: 0 },
      { x: 100, y: 200 },
      { x: 180, y: 200 },
      { x: 200, y: 200 },
    ];
    const b = [
      { x: 0, y: 100 },
      { x: 20, y: 100 },
      { x: 100, y: 100 },
      { x: 100, y: 300 },
      { x: 180, y: 300 },
      { x: 200, y: 300 },
    ];
    const [la, lb] = separateLanes([
      { points: a, net: "a.out" },
      { points: b, net: "b.out" },
    ]);
    // the vertical runs at x = 100 overlap from y = 100 to 200: they move apart, by one lane
    expect(la![2]!.x).toBe(100 - LANE_PX / 2);
    expect(la![3]!.x).toBe(100 - LANE_PX / 2);
    expect(lb![2]!.x).toBe(100 + LANE_PX / 2);
    // the first and the last segment stay on their handles
    expect(la![0]).toEqual(a[0]);
    expect(la!.at(-1)).toEqual(a.at(-1));
    expect(la!.every((p, i) => i === 0 || p.x === la![i - 1]!.x || p.y === la![i - 1]!.y)).toBe(true);
  });

  it("keeps the edges of one output on one way", () => {
    const line = (y: number) => [
      { x: 0, y: 0 },
      { x: 20, y: 0 },
      { x: 100, y: 0 },
      { x: 100, y },
      { x: 180, y },
      { x: 200, y },
    ];
    const [la, lb] = separateLanes([
      { points: line(200), net: "a.out" },
      { points: line(300), net: "a.out" },
    ]);
    expect(la).toEqual(line(200));
    expect(lb).toEqual(line(300));
  });
});

/** The cards and the edges of a workflow as the canvas lays them out, the cards of a height. */
function canvas(workflow: Workflow, height = 140): { cards: Rect[]; requests: EdgeRequest[] } {
  const graph = layout(workflow);
  const cards = new Map(graph.nodes.map((n) => [n.id, { ...n.position, width: NODE_PX, height }]));
  // the handles: an output at the middle of the right side, an input per edge on the left side
  const inputs = new Map<string, number>();
  const requests = graph.edges.map((edge): EdgeRequest => {
    const from = cards.get(edge.source)!;
    const to = cards.get(edge.target)!;
    const k = inputs.get(edge.target) ?? 0;
    inputs.set(edge.target, k + 1);
    return {
      id: edge.id,
      source: { x: from.x + from.width + HANDLE_PX / 2, y: from.y + 50 },
      target: { x: to.x - HANDLE_PX / 2, y: to.y + 50 + 20 * k },
      net: `${edge.source}.${edge.label}`,
      label: labelBox(estimateLabelText(edge.label)),
    };
  });
  return { cards: [...cards.values()], requests };
}

/** The workflow of the screenshots: long edges which skip a column, several outputs and inputs. */
const routing: Workflow = {
  name: "routing",
  split: "fastest",
  tasks: [
    { id: "model", type: "command" },
    { id: "data", type: "command" },
    { id: "priors", type: "command" },
    { id: "fit", type: "edge.fit", inputs: { model: "model.out", data: "data.out", priors: "priors.out" } },
    { id: "report", type: "command", inputs: { parameters: "fit.parameters", "fit-report": "fit.report", model: "model.out", data: "data.out" } },
    { id: "squares", type: "demo.squares" },
    { id: "summary", type: "command", inputs: { squares: "squares.squares", report: "report.out" } },
  ],
};

describe("layoutEdges", () => {
  it("crosses no card with an edge, also the ones which skip columns", () => {
    const { cards, requests } = canvas(routing);
    const { shapes } = layoutEdges(requests, cards);
    expect(shapes.size).toBe(requests.length);
    for (const r of requests) {
      const shape = shapes.get(r.id)!;
      for (const card of cards) {
        for (const { point } of shape.samples) expect(inside(point, card)).toBe(false);
      }
    }
    // the edges which skip the column of fit go around it
    expect(shapes.get("model.out->report.model")?.routed).toBe(true);
    expect(shapes.get("squares.squares->summary.squares")?.routed).toBe(true);
    expect(shapes.get("report.out->summary.report")?.routed).toBe(false);
  });

  it("puts no label on a card or on another label", () => {
    const { cards, requests } = canvas(routing);
    const { labels } = layoutEdges(requests, cards);
    const boxes = requests.flatMap((r) => {
      const at = labels.get(r.id);
      return at && at.mode !== "tooltip" ? [{ x: at.x - r.label!.width / 2, y: at.y - r.label!.height / 2, ...r.label! }] : [];
    });
    expect(boxes.length).toBeGreaterThan(0);
    boxes.forEach((b, i) => {
      for (const card of cards) expect(overlaps(b, card)).toBe(false);
      boxes.slice(i + 1).forEach((other) => expect(overlaps(b, other)).toBe(false));
    });
  });

  it("separates the routed edges of different outputs", () => {
    const { cards, requests } = canvas(routing);
    const { shapes } = layoutEdges(requests, cards);
    const vertical = (id: string): Point[] =>
      shapes.get(id)!.samples.map((s) => s.point).filter((p, i, all) => i > 0 && Math.abs(p.x - all[i - 1]!.x) < 1e-9 && p.y !== all[i - 1]!.y);
    const xs = (id: string) => new Set(vertical(id).map((p) => p.x));
    // model.out and data.out both run down in the channel before report: on lanes of their own
    const shared = [...xs("model.out->report.model")].filter((x) => xs("data.out->report.data").has(x));
    expect(shared).toEqual([]);
  });
});
