import { describe, expect, it } from "vitest";
import { LABEL_MIN_SIDE, edgeShape, estimateLabelText, inside, labelBox, overlaps, type Point, type Rect, type Size } from "./edge-geometry";
import { LABEL_GAP, placeLabels, type LabelPlacement, type LabelRequest } from "./edge-labels";

const box: Size = labelBox(estimateLabelText("out"));

const request = (id: string, source: Point, target: Point, cards: Rect[] = [], size = box): LabelRequest => ({
  id,
  samples: edgeShape(source, target, cards).samples,
  box: size,
});

const boxOf = (at: Point, size: Size): Rect => ({ x: at.x - size.width / 2, y: at.y - size.height / 2, ...size });

/** Whether a label covers a point of a line, with a pixel to spare as the placement keeps. */
const covers = (at: Point, size: Size, samples: LabelRequest["samples"]): boolean => samples.some(({ point }) => inside(point, boxOf(at, size), 0.5));

describe("placeLabels", () => {
  it("puts a label on the middle of a long edge", () => {
    const at = placeLabels([request("e", { x: 0, y: 0 }, { x: 300, y: 0 })], []).get("e")!;
    expect(at.mode).toBe("edge");
    expect(at.y).toBeCloseTo(0);
  });

  it("puts the label of a short edge beside it, clear of the line", () => {
    for (const target of [
      { x: 50, y: 0 },
      { x: 60, y: 14 },
      { x: 40, y: -20 },
    ]) {
      const r = request("e", { x: 0, y: 0 }, target);
      const at = placeLabels([r], []).get("e")!;
      expect(at.mode).toBe("beside");
      expect(covers(at, box, r.samples)).toBe(false);
      // near the line: within a label and its gap of it
      const near = r.samples.some(({ point }) => Math.abs(point.x - at.x) <= box.width && Math.abs(point.y - at.y) <= box.height / 2 + LABEL_GAP + 1);
      expect(near).toBe(true);
    }
  });

  it("keeps a label on the edge exactly while each side keeps the visible length", () => {
    const fits = (length: number): boolean => placeLabels([request("e", { x: 0, y: 0 }, { x: length + 8, y: 0 })], []).get("e")?.mode === "edge";
    const needed = box.width + 2 * LABEL_MIN_SIDE;
    expect(fits(needed + 2)).toBe(true);
    expect(fits(needed - 2)).toBe(false);
  });

  it("never puts a label on a card: the label of a short edge between two cards goes above them", () => {
    // two cards 28 px apart, the handles on their sides: the spots beside the line touch the cards
    const cards = [
      { x: -200, y: -50, width: 195, height: 100 },
      { x: 23, y: -50, width: 195, height: 100 },
    ];
    const r = request("e", { x: 0, y: 0 }, { x: 18, y: 0 }, cards);
    const at = placeLabels([r], cards).get("e")!;
    expect(at.mode).toBe("tooltip");
    // a tooltip sits above its line
    expect(at.y + box.height / 2).toBeLessThanOrEqual(Math.min(...r.samples.map((s) => s.point.y)) - LABEL_GAP + 1e-9);
  });

  it("never puts two labels on each other, nor on a card", () => {
    // many edges into the inputs of one card, from the same place: their labels compete for the room before the card
    const cards = [{ x: 200, y: -100, width: 256, height: 200 }];
    const requests = Array.from({ length: 8 }, (_, i) => request(`e${i}`, { x: 0, y: -60 + i * 4 }, { x: 195, y: -70 + i * 20 }, cards));
    const placed = placeLabels(requests, cards);
    const boxes = requests
      .map((r) => [r, placed.get(r.id)!] as [LabelRequest, LabelPlacement])
      .filter(([, at]) => at.mode !== "tooltip")
      .map(([r, at]) => boxOf(at, r.box));
    boxes.forEach((b, i) => {
      for (const card of cards) expect(overlaps(b, card)).toBe(false);
      boxes.slice(i + 1).forEach((other) => expect(overlaps(b, other)).toBe(false));
    });
    // every edge got a place, and the ones without a free spot are tooltips
    expect(placed.size).toBe(8);
  });

  it("prefers a spot which covers no other line", () => {
    // a short edge right above a long straight one: the label goes above, not onto the other line below
    const long = request("a-long", { x: -100, y: 30 }, { x: 200, y: 30 });
    const short = request("b-short", { x: 0, y: 12 }, { x: 50, y: 12 });
    const at = placeLabels([long, short], []).get("b-short")!;
    expect(at.mode).toBe("beside");
    expect(at.y).toBeLessThan(12);
    expect(covers(at, box, long.samples)).toBe(false);
  });

  it("decides alike whatever the order in which the edges ask", () => {
    const requests = Array.from({ length: 5 }, (_, i) => request(`e${i}`, { x: 0, y: i * 6 }, { x: 60, y: i * 18 }));
    const one = placeLabels(requests, []);
    const other = placeLabels([...requests].reverse(), []);
    expect([...other.entries()].sort()).toEqual([...one.entries()].sort());
  });
});
