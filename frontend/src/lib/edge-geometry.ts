/**
 * The geometry of an edge of the canvases, in flow coordinates, as pure
 * functions: the curve from an output handle to an input handle, the
 * arrowhead whose tip ends at the visible edge of the input handle, and the
 * place of the label of the edge. Every length is in flow coordinates, which
 * the zoom of a canvas scales as a whole, so a decision taken here holds at
 * every zoom level.
 *
 * An edge leaves its source to the right and enters its target from the left,
 * as Vue Flow's bezier edge does with the handles of the canvases (`Position.Right`
 * and `Position.Left`), so the curve ends horizontally and the arrowhead points
 * to the right.
 */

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

/** The length of the curve which stays visible on either side of a label on the edge. */
export const LABEL_MIN_SIDE = 20;

/** The distance of a label beside its edge from the curve. */
export const LABEL_GAP = 4;

/** The width of a handle (`.vue-flow__handle` in `flow.css`), half of it outside the card. */
export const HANDLE_PX = 10;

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

/** The points of a curve at `count` + 1 equal steps of its parameter, with the length of the curve up to each. */
function samples(curve: Curve, count = 96): { point: Point; length: number }[] {
  const out: { point: Point; length: number }[] = [];
  let length = 0;
  let last = curvePoint(curve, 0);
  for (let i = 0; i <= count; i += 1) {
    const point = curvePoint(curve, i / count);
    length += Math.hypot(point.x - last.x, point.y - last.y);
    out.push({ point, length });
    last = point;
  }
  return out;
}

/** The length of a curve. */
export function curveLength(curve: Curve): number {
  return samples(curve).at(-1)?.length ?? 0;
}

/** The SVG path of a curve. */
export function curvePath([p0, p1, p2, p3]: Curve): string {
  return `M${p0.x},${p0.y} C${p1.x},${p1.y} ${p2.x},${p2.y} ${p3.x},${p3.y}`;
}

/** An edge drawn up to the base of its arrowhead, and the arrowhead whose tip is the target point. */
export interface EdgeShape {
  curve: Curve;
  /** The SVG path of the line, from the source to the base of the arrowhead. */
  path: string;
  /** The points of the arrowhead, `points` of an SVG polygon: the tip, then the corners of its base. */
  arrow: string;
  tip: Point;
}

/**
 * The edge from `source` to `target`, the points Vue Flow gives an edge: the
 * outer side of the output handle and the outer side of the input handle, at
 * the middle of each. The line ends where the arrowhead starts, and the tip of
 * the arrowhead is the target point, the visible edge of the round input
 * handle, so the handle hides nothing of it.
 */
export function edgeShape(source: Point, target: Point, arrow: Size = ARROW): EdgeShape {
  const base = { x: target.x - arrow.width, y: target.y };
  const curve = edgeCurve(source, base);
  const half = arrow.height / 2;
  const points = [target, { x: base.x, y: base.y - half }, { x: base.x, y: base.y + half }];
  return { curve, path: curvePath(curve), arrow: points.map((p) => `${p.x},${p.y}`).join(" "), tip: target };
}

/** The size of the box of a label around a text of a size. */
export function labelBox(text: Size, padding: Readonly<[number, number]> = LABEL_PADDING): Size {
  return { width: text.width + 2 * padding[0], height: text.height + 2 * padding[1] };
}

/** The estimated size of the text of a label, for the layout before the label is drawn. */
export function estimateLabelText(label: string): Size {
  return { width: label.length * LABEL_FONT_PX * MONO_ADVANCE, height: LABEL_LINE_PX };
}

/** Where a label goes: its middle, and whether it sits on the edge or beside it. */
export interface LabelPlacement extends Point {
  onEdge: boolean;
}

/**
 * The place of a label of a size (its box) on a curve: on the middle of the
 * curve when at least `minSide` of the curve stays visible on each side of the
 * box, otherwise above the curve, `gap` clear of its highest point, so a label
 * never covers a short edge. A curve between handles on the sides of nodes
 * stays within the heights of its ends, so the box above it is clear of it.
 */
export function placeLabel(curve: Curve, box: Size, minSide = LABEL_MIN_SIDE, gap = LABEL_GAP): LabelPlacement {
  const points = samples(curve);
  const middle = curvePoint(curve, 0.5);
  const inside = (p: Point): boolean => Math.abs(p.x - middle.x) <= box.width / 2 && Math.abs(p.y - middle.y) <= box.height / 2;
  const covered = points.filter(({ point }) => inside(point));
  const total = points.at(-1)?.length ?? 0;
  const before = covered[0]?.length ?? 0;
  const after = total - (covered.at(-1)?.length ?? total);
  if (before >= minSide && after >= minSide) return { ...middle, onEdge: true };
  const top = Math.min(...points.map(({ point }) => point.y));
  return { x: middle.x, y: top - gap - box.height / 2, onEdge: false };
}

/**
 * The room between two columns of nodes which an edge between neighbouring
 * nodes with a label of a size needs to carry the label on the edge: the
 * halves of both handles outside the cards, the arrowhead, the label and the
 * visible curve on each side of it, and one unit for rounding.
 */
export function labelGap(box: Size, minSide = LABEL_MIN_SIDE): number {
  return Math.ceil(HANDLE_PX + ARROW.width + box.width + 2 * minSide + 1);
}
