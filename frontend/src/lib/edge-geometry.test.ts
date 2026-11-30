import { describe, expect, it } from "vitest";
import {
  ARROW,
  CARD_CLEARANCE,
  HANDLE_PX,
  LABEL_MIN_SIDE,
  ROUTE_PAD,
  curvePoint,
  edgeCurve,
  edgeLine,
  edgeShape,
  estimateLabelText,
  inside,
  labelBox,
  labelGap,
  roundedPath,
  simplify,
  type Rect,
} from "./edge-geometry";
import { placeLabels } from "./edge-labels";

/** A card between the two ends of an edge from (0, 0) to (600, 0). */
const wall: Rect = { x: 250, y: -60, width: 100, height: 120 };

describe("edgeShape", () => {
  it("ends the arrowhead with its tip on the target point, the outer side of the input handle", () => {
    for (const cards of [[], [wall]]) {
      for (const target of [
        { x: 600, y: 0 },
        { x: 600, y: 180 },
        { x: 12, y: 3 },
      ]) {
        const shape = edgeShape({ x: 0, y: 0 }, target, cards);
        expect(shape.tip).toEqual(target);
        const [tip, upper, lower] = shape.arrow.split(" ").map((pair) => pair.split(",").map(Number));
        expect(tip).toEqual([target.x, target.y]);
        // the base of the arrowhead is where the line ends, one arrow length before the tip, across the edge
        expect(upper).toEqual([target.x - ARROW.width, target.y - ARROW.height / 2]);
        expect(lower).toEqual([target.x - ARROW.width, target.y + ARROW.height / 2]);
        expect(shape.samples.at(-1)?.point).toEqual({ x: target.x - ARROW.width, y: target.y });
        expect(shape.path.endsWith(`${target.x - ARROW.width},${target.y}`)).toBe(true);
      }
    }
  });

  it("enters the base of the arrowhead horizontally, so the arrowhead continues the line", () => {
    for (const cards of [[], [wall]]) {
      const { samples } = edgeShape({ x: 0, y: 0 }, { x: 600, y: 40 }, cards);
      const [before, last] = samples.slice(-2);
      // the direction of the last piece of the line is horizontal
      expect(Math.abs((last!.point.y - before!.point.y) / (last!.point.x - before!.point.x))).toBeLessThan(0.02);
      expect(before!.point.x).toBeLessThan(last!.point.x);
    }
  });

  it("draws Vue Flow's bezier where it passes every card", () => {
    const line = edgeLine({ x: 0, y: 0 }, { x: 600, y: 0 }, [{ x: 250, y: 40, width: 100, height: 100 }]);
    expect(line.kind).toBe("curve");
    expect(edgeShape({ x: 0, y: 0 }, { x: 600, y: 0 }).routed).toBe(false);
  });

  it("goes around a card in its way, clear of it by the room of a route", () => {
    const shape = edgeShape({ x: 0, y: 0 }, { x: 600, y: 0 }, [wall]);
    expect(shape.routed).toBe(true);
    // the rounded corners cut into the room of the route by less than a third of their radius
    for (const { point } of shape.samples) expect(inside(point, wall, ROUTE_PAD - 4)).toBe(false);
  });

  it("keeps the bezier when the handles are too close to the cards to go around", () => {
    // a card overlaps the source handle: there is no way around, the line is drawn as before
    const shape = edgeShape({ x: 0, y: 0 }, { x: 600, y: 0 }, [{ x: -20, y: -50, width: 700, height: 100 }]);
    expect(shape.routed).toBe(false);
  });

  it("draws Vue Flow's curve, also backwards", () => {
    expect(edgeCurve({ x: 0, y: 0 }, { x: 200, y: 50 })).toEqual([
      { x: 0, y: 0 },
      { x: 100, y: 0 },
      { x: 100, y: 50 },
      { x: 200, y: 50 },
    ]);
    const back = edgeCurve({ x: 100, y: 0 }, { x: 0, y: 0 });
    expect(back[1].x).toBeCloseTo(100 + 0.25 * 25 * 10);
    expect(back[2].x).toBeCloseTo(0 - 0.25 * 25 * 10);
    expect(curvePoint(edgeCurve({ x: 0, y: 0 }, { x: 200, y: 50 }), 0.5)).toEqual({ x: 100, y: 25 });
  });
});

describe("roundedPath", () => {
  it("rounds the corners of a polyline, cutting at most half of a segment on either side", () => {
    const { path, samples } = roundedPath([
      { x: 0, y: 0 },
      { x: 100, y: 0 },
      { x: 100, y: 10 },
      { x: 200, y: 10 },
    ]);
    expect(path).toBe("M0,0 L95,0 Q100,0 100,5 L100,5 Q100,10 105,10 L200,10");
    expect(samples[0]?.point).toEqual({ x: 0, y: 0 });
    expect(samples.at(-1)?.point).toEqual({ x: 200, y: 10 });
    // the samples follow the rounded line and measure it
    expect(samples.at(-1)!.length).toBeGreaterThan(200);
    expect(samples.at(-1)!.length).toBeLessThan(210);
  });

  it("drops repeated points and the middle points of straight runs", () => {
    expect(
      simplify([
        { x: 0, y: 0 },
        { x: 0, y: 0 },
        { x: 50, y: 0 },
        { x: 100, y: 0 },
        { x: 100, y: 80 },
      ]),
    ).toEqual([
      { x: 0, y: 0 },
      { x: 100, y: 0 },
      { x: 100, y: 80 },
    ]);
  });
});

describe("labelGap", () => {
  it("gives an edge between neighbouring nodes the room to carry its label on the edge", () => {
    for (const name of ["out", "squares", "results-of-the-fit"]) {
      const box = labelBox(estimateLabelText(name));
      const gap = labelGap(box);
      // the handles stick out half their width from the cards on both sides
      const source = { x: HANDLE_PX / 2, y: 0 };
      const target = { x: gap - HANDLE_PX / 2, y: 0 };
      const { samples } = edgeShape(source, target);
      expect(placeLabels([{ id: "e", samples, box }], []).get("e")?.mode).toBe("edge");
      expect(samples.at(-1)!.length).toBeGreaterThanOrEqual(box.width + 2 * LABEL_MIN_SIDE);
    }
  });

  it("leaves the bezier between neighbouring columns clear of the cards", () => {
    const gap = labelGap(labelBox(estimateLabelText("out")));
    const cards = [
      { x: -256, y: -60, width: 256, height: 120 },
      { x: gap, y: 40, width: 256, height: 120 },
    ];
    // a target a row lower: the curve passes the corners of both cards
    expect(edgeLine({ x: HANDLE_PX / 2, y: 0 }, { x: gap - HANDLE_PX / 2, y: 100 }, cards).kind).toBe("curve");
    expect(CARD_CLEARANCE).toBeLessThan(HANDLE_PX / 2);
  });
});
