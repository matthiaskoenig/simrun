/**
 * The geometry of an edge of the canvases, in flow coordinates, as pure
 * functions: the line from an output handle to an input handle, around every
 * card in its way (`edge-route.ts`), and the arrowhead whose tip ends at the
 * visible edge of the input handle. Every length is in flow coordinates,
 * which the zoom of a canvas scales as a whole, so a decision taken here holds
 * at every zoom level.
 *
 * An edge leaves its source to the right and enters its target from the left,
 * as Vue Flow's bezier edge does with the handles of the canvases (`Position.Right`
 * and `Position.Left`), so the line ends horizontally and the arrowhead points
 * to the right.
 */
import { routeAround } from "./edge-route";

/** A point in flow coordinates. */
export interface Point {
  x: number;
  y: number;
}

/** A width and a height in flow coordinates. */
export interface Size {
  width: number;
  height: number;
}

/** A rectangle in flow coordinates: its top left corner and its size. */
export interface Rect extends Point, Size {}

/** A point of a line and the length of the line up to it. */
export interface Sample {
  point: Point;
  length: number;
}

/** A cubic bezier curve: start, the two control points, end. */
export type Curve = [Point, Point, Point, Point];

/** The length of the arrowhead along the edge and its width across it. */
export const ARROW: Readonly<Size> = { width: 8, height: 8 };

/** The room of a label around its text, `.edge-label` in `flow.css`: horizontal, vertical. */
export const LABEL_PADDING: Readonly<[number, number]> = [4, 2];

/** The font size and the line height of a label, `.edge-label` in `flow.css`. */
export const LABEL_FONT_PX = 10;
export const LABEL_LINE_PX = 12;

/**
 * The width of a character of the monospace font of a label, as a share of
 * its size: the widest of the fonts of `--font-mono` (DejaVu Sans Mono,
 * Menlo and Consolas are 0.60 to 0.62). A label is measured where it is drawn;
 * this estimate is for the layout, which places the nodes before any label
 * exists.
 */
export const MONO_ADVANCE = 0.62;

/** The length of the line which stays visible on either side of a label on the edge. */
export const LABEL_MIN_SIDE = 20;

/** The width of a handle (`.vue-flow__handle` in `flow.css`), half of it outside the card. */
export const HANDLE_PX = 10;

/** The room a line keeps from a card it passes: the bezier of a free edge, and a routed one. */
export const CARD_CLEARANCE = 4;
export const ROUTE_PAD = 12;

/** The radius of the rounded corners of a routed line. */
export const CORNER_RADIUS = 12;

/** Vue Flow's offset of a control point of a bezier edge (`calculateControlOffset`). */
function controlOffset(distance: number, curvature: number): number {
  return distance >= 0 ? 0.5 * distance : curvature * 25 * Math.sqrt(-distance);
}

/** The curve from a source handle (right side of a node) to a point which it enters horizontally from the left. */
export function edgeCurve(source: Point, end: Point, curvature = 0.25): Curve {
  const offset = controlOffset(end.x - source.x, curvature);
  return [source, { x: source.x + offset, y: source.y }, { x: end.x - offset, y: end.y }, end];
}

/** The point of a curve at the parameter `t` in [0, 1]. */
export function curvePoint([p0, p1, p2, p3]: Curve, t: number): Point {
  const u = 1 - t;
  const a = u * u * u;
  const b = 3 * u * u * t;
  const c = 3 * u * t * t;
  const d = t * t * t;
  return { x: a * p0.x + b * p1.x + c * p2.x + d * p3.x, y: a * p0.y + b * p1.y + c * p2.y + d * p3.y };
}

/** Points with the length of the line up to each. */
function measured(points: Point[]): Sample[] {
  let length = 0;
  return points.map((point, i) => {
    const last = points[i - 1];
    if (last) length += Math.hypot(point.x - last.x, point.y - last.y);
    return { point, length };
  });
}

/** The points of a curve at `count` + 1 equal steps of its parameter, with the length of the curve up to each. */
export function sampleCurve(curve: Curve, count = 96): Sample[] {
  return measured(Array.from({ length: count + 1 }, (_, i) => curvePoint(curve, i / count)));
}

/** The SVG path of a curve. */
export function curvePath([p0, p1, p2, p3]: Curve): string {
  return `M${p0.x},${p0.y} C${p1.x},${p1.y} ${p2.x},${p2.y} ${p3.x},${p3.y}`;
}

/** Whether a point lies inside a rectangle grown by `margin` on every side. */
export function inside(point: Point, rect: Rect, margin = 0): boolean {
  return (
    point.x > rect.x - margin && point.x < rect.x + rect.width + margin && point.y > rect.y - margin && point.y < rect.y + rect.height + margin
  );
}

/** Whether two rectangles overlap. */
export function overlaps(a: Rect, b: Rect): boolean {
  return a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height;
}

/** A polyline without repeated points and without the middle points of straight runs. */
export function simplify(points: Point[]): Point[] {
  const out: Point[] = [];
  for (const point of points) {
    const last = out.at(-1);
    if (last && last.x === point.x && last.y === point.y) continue;
    const before = out.at(-2);
    if (before && last && (before.x - last.x) * (last.y - point.y) === (before.y - last.y) * (last.x - point.x)) out.pop();
    out.push(point);
  }
  return out;
}

/**
 * A polyline drawn with rounded corners: its SVG path and its samples. A
 * corner is a quadratic curve whose control point is the corner, cut at most
 * `radius` and at most half of each of its segments before and after it.
 */
export function roundedPath(points: Point[], radius = CORNER_RADIUS): { path: string; samples: Sample[] } {
  const first = points[0];
  if (!first) return { path: "", samples: [] };
  const parts = [`M${first.x},${first.y}`];
  const dense: Point[] = [first];
  const line = (to: Point): void => {
    const from = dense.at(-1) ?? to;
    const steps = Math.max(1, Math.ceil(Math.hypot(to.x - from.x, to.y - from.y) / 3));
    for (let i = 1; i <= steps; i += 1) dense.push({ x: from.x + ((to.x - from.x) * i) / steps, y: from.y + ((to.y - from.y) * i) / steps });
  };
  for (let i = 1; i < points.length; i += 1) {
    const corner = points[i]!;
    const next = points[i + 1];
    if (!next) {
      parts.push(`L${corner.x},${corner.y}`);
      line(corner);
      break;
    }
    const prev = points[i - 1]!;
    const into = Math.hypot(corner.x - prev.x, corner.y - prev.y);
    const out = Math.hypot(next.x - corner.x, next.y - corner.y);
    const cut = Math.min(radius, into / 2, out / 2);
    const a = { x: corner.x - ((corner.x - prev.x) / into) * cut, y: corner.y - ((corner.y - prev.y) / into) * cut };
    const b = { x: corner.x + ((next.x - corner.x) / out) * cut, y: corner.y + ((next.y - corner.y) / out) * cut };
    parts.push(`L${a.x},${a.y}`, `Q${corner.x},${corner.y} ${b.x},${b.y}`);
    line(a);
    for (let s = 1; s <= 8; s += 1) {
      const t = s / 8;
      const u = 1 - t;
      dense.push({ x: u * u * a.x + 2 * u * t * corner.x + t * t * b.x, y: u * u * a.y + 2 * u * t * corner.y + t * t * b.y });
    }
  }
  return { path: parts.join(" "), samples: measured(dense) };
}

/** An edge drawn up to the base of its arrowhead, and the arrowhead whose tip is the target point. */
export interface EdgeShape {
  /** The SVG path of the line, from the source to the base of the arrowhead. */
  path: string;
  /** Points along the line with the length up to each, for the place of the label. */
  samples: Sample[];
  /** The points of the arrowhead, `points` of an SVG polygon: the tip, then the corners of its base. */
  arrow: string;
  tip: Point;
  /** Whether the line goes around cards, rather than the bezier of Vue Flow. */
  routed: boolean;
}

/** The line of an edge up to the base of its arrowhead: Vue Flow's bezier, or an orthogonal polyline around cards. */
export type EdgeLine = { kind: "curve"; curve: Curve } | { kind: "route"; points: Point[] };

/** The base of the arrowhead of an edge to `target`, where its line ends. */
export const arrowBase = (target: Point, arrow: Size = ARROW): Point => ({ x: target.x - arrow.width, y: target.y });

/**
 * The line of the edge from `source` to `target`, the points Vue Flow gives
 * an edge: the outer side of the output handle and the outer side of the
 * input handle, at the middle of each. It is Vue Flow's bezier when that
 * passes every card (`cards`, the nodes of the canvas) at `CARD_CLEARANCE`;
 * otherwise it goes around them, `ROUTE_PAD` clear of every card
 * (`routeAround`), and it is the bezier only when no way around exists (cards
 * which overlap a handle). The line ends at the base of the arrowhead.
 */
export function edgeLine(source: Point, target: Point, cards: Rect[] = [], arrow: Size = ARROW): EdgeLine {
  const base = arrowBase(target, arrow);
  const curve = edgeCurve(source, base);
  const free = sampleCurve(curve).every(({ point }) => cards.every((card) => !inside(point, card, CARD_CLEARANCE)));
  if (free) return { kind: "curve", curve };
  // the line leaves the source and enters the target straight, then turns where it is clear of their cards
  const way = routeAround({ x: source.x + ROUTE_PAD, y: source.y }, { x: base.x - ROUTE_PAD, y: base.y }, cards, ROUTE_PAD);
  return way ? { kind: "route", points: simplify([source, ...way, base]) } : { kind: "curve", curve };
}

/**
 * The shape of an edge with its line to `target`: the line ends where the
 * arrowhead starts, and the tip of the arrowhead is the target point, the
 * visible edge of the round input handle, so the handle hides nothing of it.
 * A routed line has rounded corners.
 */
export function shapeOf(line: EdgeLine, target: Point, arrow: Size = ARROW): EdgeShape {
  const base = arrowBase(target, arrow);
  const half = arrow.height / 2;
  const head = [target, { x: base.x, y: base.y - half }, { x: base.x, y: base.y + half }].map((p) => `${p.x},${p.y}`).join(" ");
  if (line.kind === "route") return { ...roundedPath(line.points), arrow: head, tip: target, routed: true };
  return { path: curvePath(line.curve), samples: sampleCurve(line.curve), arrow: head, tip: target, routed: false };
}

/** The shape of the edge from `source` to `target` on a canvas with these cards (`edgeLine`, `shapeOf`). */
export function edgeShape(source: Point, target: Point, cards: Rect[] = [], arrow: Size = ARROW): EdgeShape {
  return shapeOf(edgeLine(source, target, cards, arrow), target, arrow);
}

/** The size of the box of a label around a text of a size. */
export function labelBox(text: Size, padding: Readonly<[number, number]> = LABEL_PADDING): Size {
  return { width: text.width + 2 * padding[0], height: text.height + 2 * padding[1] };
}

/** The estimated size of the text of a label, for the layout before the label is drawn. */
export function estimateLabelText(label: string): Size {
  return { width: label.length * LABEL_FONT_PX * MONO_ADVANCE, height: LABEL_LINE_PX };
}

/**
 * The room between two columns of nodes which an edge between neighbouring
 * nodes with a label of a size needs to carry the label on the edge: the
 * halves of both handles outside the cards, the arrowhead, the label and the
 * visible line on each side of it, and one unit for rounding.
 */
export function labelGap(box: Size, minSide = LABEL_MIN_SIDE): number {
  return Math.ceil(HANDLE_PX + ARROW.width + box.width + 2 * minSide + 1);
}
