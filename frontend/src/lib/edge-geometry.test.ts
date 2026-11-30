import { describe, expect, it } from "vitest";
import {
  ARROW,
  HANDLE_PX,
  LABEL_GAP,
  LABEL_MIN_SIDE,
  curveLength,
  curvePoint,
  edgeCurve,
  edgeShape,
  estimateLabelText,
  labelBox,
  labelGap,
  placeLabel,
  type Curve,
  type Point,
  type Size,
} from "./edge-geometry";

const box: Size = labelBox(estimateLabelText("out"));

/** The points of a curve at many steps of its parameter. */
const along = (curve: Curve, count = 400): Point[] => Array.from({ length: count + 1 }, (_, i) => curvePoint(curve, i / count));

/** Whether a point of the curve lies in the box of a label placed at `at`. */
const covers = (curve: Curve, at: Point, size: Size): boolean =>
  along(curve).some((p) => Math.abs(p.x - at.x) <= size.width / 2 && Math.abs(p.y - at.y) <= size.height / 2);

describe("edgeShape", () => {
  it("ends the arrowhead with its tip on the target point, the outer side of the input handle", () => {
    for (const target of [
      { x: 400, y: 0 },
      { x: 400, y: 180 },
      { x: -200, y: -90 },
      { x: 12, y: 3 },
    ]) {
      const shape = edgeShape({ x: 0, y: 0 }, target);
      expect(shape.tip).toEqual(target);
      const [tip, upper, lower] = shape.arrow.split(" ").map((pair) => pair.split(",").map(Number));
      expect(tip).toEqual([target.x, target.y]);
      // the base of the arrowhead is where the line ends, one arrow length before the tip, across the edge
      expect(upper).toEqual([target.x - ARROW.width, target.y - ARROW.height / 2]);
      expect(lower).toEqual([target.x - ARROW.width, target.y + ARROW.height / 2]);
      expect(shape.curve[3]).toEqual({ x: target.x - ARROW.width, y: target.y });
      expect(shape.path.endsWith(`${target.x - ARROW.width},${target.y}`)).toBe(true);
    }
  });

  it("enters the base of the arrowhead horizontally, so the arrowhead continues the line", () => {
    const { curve } = edgeShape({ x: 0, y: 0 }, { x: 300, y: 140 });
    expect(curve[2].y).toBe(curve[3].y);
    expect(curve[2].x).toBeLessThan(curve[3].x);
    expect(curve[1].y).toBe(curve[0].y);
  });

  it("draws the curve of Vue Flow's bezier edge, also backwards", () => {
    expect(edgeCurve({ x: 0, y: 0 }, { x: 200, y: 50 })).toEqual([
      { x: 0, y: 0 },
      { x: 100, y: 0 },
      { x: 100, y: 50 },
      { x: 200, y: 50 },
    ]);
    const back = edgeCurve({ x: 100, y: 0 }, { x: 0, y: 0 });
    expect(back[1].x).toBeCloseTo(100 + 0.25 * 25 * 10);
    expect(back[2].x).toBeCloseTo(0 - 0.25 * 25 * 10);
  });
});

describe("placeLabel", () => {
  it("puts the label on the middle of a long edge, with the curve visible on both sides", () => {
    const { curve } = edgeShape({ x: 0, y: 0 }, { x: 300, y: 0 });
    const at = placeLabel(curve, box);
    expect(at.onEdge).toBe(true);
    expect(at.x).toBeCloseTo(curvePoint(curve, 0.5).x);
    expect(at.y).toBeCloseTo(0);
  });

  it("moves the label above a short edge, clear of the whole curve", () => {
    for (const target of [
      { x: 40, y: 0 },
      { x: 50, y: 12 },
      { x: 30, y: -20 },
      { x: -10, y: 8 },
    ]) {
      const { curve } = edgeShape({ x: 0, y: 0 }, target);
      const at = placeLabel(curve, box);
      expect(at.onEdge).toBe(false);
      expect(covers(curve, at, box)).toBe(false);
      const top = Math.min(...along(curve).map((p) => p.y));
      expect(at.y + box.height / 2).toBeCloseTo(top - LABEL_GAP, 1);
    }
  });

  it("keeps the label on the edge exactly while each side keeps the visible length", () => {
    // a straight edge: the label fits when the edge is the label and both sides long
    const fits = (length: number): boolean => placeLabel(edgeCurve({ x: 0, y: 0 }, { x: length, y: 0 }), box).onEdge;
    const needed = box.width + 2 * LABEL_MIN_SIDE;
    expect(fits(needed + 2)).toBe(true);
    expect(fits(needed - 2)).toBe(false);
  });

  it("places a label alike wherever its edge is on the canvas", () => {
    // flow coordinates, which the zoom of the canvas scales as a whole, so the decision is the same at every zoom
    const source = { x: 10, y: 20 };
    for (const target of [
      { x: 70, y: 20 },
      { x: 140, y: 90 },
    ]) {
      const at = placeLabel(edgeShape(source, target).curve, box);
      for (const shift of [-500, 0, 1234]) {
        const moved = placeLabel(edgeShape({ x: source.x + shift, y: source.y }, { x: target.x + shift, y: target.y }).curve, box);
        expect(moved.onEdge).toBe(at.onEdge);
        expect(moved.x - shift).toBeCloseTo(at.x);
        expect(moved.y).toBeCloseTo(at.y);
      }
    }
  });

  it("takes a longer label off an edge on which a shorter one fits", () => {
    const { curve } = edgeShape({ x: 0, y: 0 }, { x: 100, y: 0 });
    expect(placeLabel(curve, labelBox(estimateLabelText("out"))).onEdge).toBe(true);
    expect(placeLabel(curve, labelBox(estimateLabelText("a-very-long-output-port"))).onEdge).toBe(false);
  });
});

describe("labelGap", () => {
  it("gives an edge between neighbouring nodes the room to carry its label on the edge", () => {
    for (const name of ["out", "squares", "results-of-the-fit"]) {
      const size = labelBox(estimateLabelText(name));
      const gap = labelGap(size);
      // the handles stick out half their width from the cards on both sides
      const source = { x: HANDLE_PX / 2, y: 0 };
      const target = { x: gap - HANDLE_PX / 2, y: 0 };
      expect(placeLabel(edgeShape(source, target).curve, size).onEdge).toBe(true);
      expect(curveLength(edgeShape(source, target).curve)).toBeGreaterThanOrEqual(size.width + 2 * LABEL_MIN_SIDE);
    }
  });
});
