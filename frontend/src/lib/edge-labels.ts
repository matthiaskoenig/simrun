/**
 * The places of the labels of the edges of a canvas, decided together so no
 * label covers a card, another label or its own short edge. A label sits on
 * the middle of its edge when the line stays visible for `LABEL_MIN_SIDE` on
 * both sides of it and the spot is free; otherwise beside its line, near the
 * middle, at the first free spot clear of the line; and when no spot near
 * the line is free, it is a tooltip of the edge, shown on hover and while the
 * edge is selected.
 */
import { LABEL_MIN_SIDE, inside, overlaps, type Point, type Rect, type Sample, type Size } from "./edge-geometry";

/** The distance of a label beside its line from the line. */
export const LABEL_GAP = 4;

/** The room a label keeps from a card and from another label. */
export const LABEL_CLEARANCE = 2;

/** Where along its line a label beside the line is tried, the middle first. */
const BESIDE_AT = [0.5, 0.42, 0.58, 0.34, 0.66, 0.26, 0.74, 0.18, 0.82];

/** The line of an edge and the size of the box of its label. */
export interface LabelRequest {
  id: string;
  samples: Sample[];
  box: Size;
}

/** How a label is shown: on its line, beside it, or as a tooltip of the edge. */
export type LabelMode = "edge" | "beside" | "tooltip";

/** The middle of a label and how it is shown. */
export interface LabelPlacement extends Point {
  mode: LabelMode;
}

/** The point at a share of the length of a line. */
function pointAt(samples: Sample[], share: number): Point {
  const total = samples.at(-1)?.length ?? 0;
  const goal = total * share;
  const i = samples.findIndex((s) => s.length >= goal);
  const after = samples[Math.max(0, i)];
  const before = samples[Math.max(0, i - 1)];
  if (!after || !before) return { x: 0, y: 0 };
  const span = after.length - before.length;
  const t = span > 0 ? (goal - before.length) / span : 0;
  return { x: before.point.x + (after.point.x - before.point.x) * t, y: before.point.y + (after.point.y - before.point.y) * t };
}

/** The box of a label of a size around its middle. */
const boxAt = (at: Point, size: Size): Rect => ({ x: at.x - size.width / 2, y: at.y - size.height / 2, ...size });

/** Whether a box keeps `LABEL_CLEARANCE` from every card and every label placed before. */
function free(box: Rect, cards: Rect[], taken: Rect[]): boolean {
  const grown = { x: box.x - LABEL_CLEARANCE, y: box.y - LABEL_CLEARANCE, width: box.width + 2 * LABEL_CLEARANCE, height: box.height + 2 * LABEL_CLEARANCE };
  return cards.every((c) => !overlaps(grown, c)) && taken.every((t) => !overlaps(grown, t));
}

/** The place on the middle of the line, when the line stays visible on both sides of the label. */
function onEdge(request: LabelRequest): Point | null {
  const middle = pointAt(request.samples, 0.5);
  const box = boxAt(middle, request.box);
  const covered = request.samples.filter(({ point }) => inside(point, box, 0.01));
  const total = request.samples.at(-1)?.length ?? 0;
  const before = covered[0]?.length ?? 0;
  const after = total - (covered.at(-1)?.length ?? total);
  return before >= LABEL_MIN_SIDE && after >= LABEL_MIN_SIDE ? middle : null;
}

/** The spots beside the line, near its middle first: above, below, left and right of a point of the line. */
function besideSpots(request: LabelRequest): Point[] {
  const { width, height } = request.box;
  return BESIDE_AT.flatMap((share) => {
    const p = pointAt(request.samples, share);
    return [
      { x: p.x, y: p.y - LABEL_GAP - height / 2 },
      { x: p.x, y: p.y + LABEL_GAP + height / 2 },
      { x: p.x - LABEL_GAP - width / 2, y: p.y },
      { x: p.x + LABEL_GAP + width / 2, y: p.y },
    ];
  });
}

/** Whether a box keeps clear of the lines of the other edges. */
function clean(box: Rect, own: LabelRequest, requests: LabelRequest[]): boolean {
  return requests.every((other) => other === own || other.samples.every(({ point }) => !inside(point, box, 1)));
}

/**
 * The places of the labels of the edges of a canvas with these cards. The
 * edges are taken in the order of their ids, so the result does not depend on
 * the order in which they ask. A label never covers a card or another label;
 * the spots which cover no other line are taken first, on the line before
 * beside it, and a label covers another line only where no clean spot is left.
 */
export function placeLabels(requests: LabelRequest[], cards: Rect[]): Map<string, LabelPlacement> {
  const ordered = [...requests].sort((a, b) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0));
  const placed = new Map<string, LabelPlacement>();
  const taken: Rect[] = [];
  const take = (request: LabelRequest, at: Point, mode: LabelMode): void => {
    placed.set(request.id, { ...at, mode });
    taken.push(boxAt(at, request.box));
  };
  const besides = (request: LabelRequest, strict: boolean): Point | undefined =>
    besideSpots(request).find((at) => {
      const box = boxAt(at, request.box);
      // clear of its own line, with a pixel to spare
      return (
        request.samples.every(({ point }) => !inside(point, box, 1)) && free(box, cards, taken) && (!strict || clean(box, request, ordered))
      );
    });
  for (const strict of [true, false]) {
    for (const request of ordered) {
      if (placed.has(request.id)) continue;
      const middle = onEdge(request);
      if (middle && free(boxAt(middle, request.box), cards, taken) && (!strict || clean(boxAt(middle, request.box), request, ordered))) {
        take(request, middle, "edge");
      }
    }
    for (const request of ordered) {
      if (placed.has(request.id)) continue;
      const spot = besides(request, strict);
      if (spot) take(request, spot, "beside");
    }
  }
  // a tooltip is drawn above the nodes, so it may cover a card, but not its own line: it sits above the line's top
  for (const request of ordered) {
    if (placed.has(request.id)) continue;
    const top = Math.min(...request.samples.map(({ point }) => point.y));
    placed.set(request.id, { x: pointAt(request.samples, 0.5).x, y: top - LABEL_GAP - request.box.height / 2, mode: "tooltip" });
  }
  return placed;
}
