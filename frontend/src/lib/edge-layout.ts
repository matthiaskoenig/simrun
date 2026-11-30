/**
 * The edges of a canvas laid out together: the line of every edge
 * (`edgeLine`), the routed lines spread so two edges from different outputs
 * never run on top of each other (`separateLanes`), their shapes, and the
 * places of their labels (`placeLabels`). `layoutEdges` is the pure layout,
 * `useEdgeLayout` the shared state of the edges of one canvas, which each
 * edge feeds with its points and reads its shape and label from.
 */
import { computed, effectScope, shallowReactive, type ComputedRef, type EffectScope } from "vue";
import { ROUTE_PAD, edgeLine, shapeOf, type EdgeLine, type EdgeShape, type Point, type Rect, type Size } from "./edge-geometry";
import { placeLabels, type LabelPlacement } from "./edge-labels";

/** The distance of two lanes of a channel which several edges pass. */
export const LANE_PX = 6;

/** An edge to lay out: its points from Vue Flow, the output it leaves (edges of one output may share a way), its label. */
export interface EdgeRequest {
  id: string;
  source: Point;
  target: Point;
  /** The output the edge reads, `<task>.<port>`: edges of one output share their lanes. */
  net: string;
  /** The size of the box of the label, none for an edge without a label. */
  label: Size | null;
}

/** The edges of a canvas laid out. */
export interface EdgeLayout {
  shapes: Map<string, EdgeShape>;
  labels: Map<string, LabelPlacement>;
}

/** A segment of a routed line: the index of its first point in the line, its axis and its place. */
interface Segment {
  line: number;
  index: number;
  vertical: boolean;
  at: number;
  low: number;
  high: number;
  net: string;
}

/**
 * The routed lines with the segments which several outputs share spread into
 * lanes `LANE_PX` apart around the channel they share. A segment moves across
 * its axis, its corners with it, so the line stays orthogonal; the first and
 * the last segment stay on their handles, and a segment moves at most so far
 * that its neighbours keep a length and the line keeps `ROUTE_PAD` - 2 from
 * every card.
 */
export function separateLanes(lines: { points: Point[]; net: string }[]): Point[][] {
  const out = lines.map(({ points }) => points.map((p) => ({ ...p })));
  const segments: Segment[] = [];
  lines.forEach(({ points, net }, line) => {
    for (let index = 1; index < points.length - 2; index += 1) {
      const a = points[index]!;
      const b = points[index + 1]!;
      const vertical = a.x === b.x;
      segments.push({
        line,
        index,
        vertical,
        at: vertical ? a.x : a.y,
        low: vertical ? Math.min(a.y, b.y) : Math.min(a.x, b.x),
        high: vertical ? Math.max(a.y, b.y) : Math.max(a.x, b.x),
        net,
      });
    }
  });
  // the segments on one line of the grid which overlap, by axis and place
  const groups = new Map<string, Segment[]>();
  for (const s of segments) {
    const key = `${s.vertical ? "v" : "h"}${Math.round(s.at * 2) / 2}`;
    groups.set(key, [...(groups.get(key) ?? []), s]);
  }
  for (const group of groups.values()) {
    group.sort((a, b) => a.low - b.low || a.high - b.high);
    let cluster: Segment[] = [];
    let end = Number.NEGATIVE_INFINITY;
    const flush = (): void => {
      const nets = [...new Set(cluster.map((s) => s.net))].sort();
      if (nets.length > 1) {
        // the outputs in the order of where their segments start, so lanes cross as little as the ways allow
        const first = new Map<string, number>();
        for (const s of cluster) first.set(s.net, Math.min(first.get(s.net) ?? Number.POSITIVE_INFINITY, s.low));
        nets.sort((a, b) => (first.get(a) ?? 0) - (first.get(b) ?? 0) || (a < b ? -1 : 1));
        const lane = Math.min(LANE_PX, (2 * (ROUTE_PAD - 2)) / (nets.length - 1));
        for (const s of cluster) {
          const offset = (nets.indexOf(s.net) - (nets.length - 1) / 2) * lane;
          move(out[s.line]!, s, offset);
        }
      }
      cluster = [];
    };
    for (const s of group) {
      if (cluster.length && s.low >= end) flush();
      cluster.push(s);
      end = Math.max(end, s.high);
    }
    flush();
  }
  return out;
}

/** Moves a segment of a line across its axis, at most so far that its neighbours keep a length of 2. */
function move(points: Point[], s: Segment, offset: number): void {
  const a = points[s.index]!;
  const b = points[s.index + 1]!;
  const before = points[s.index - 1]!;
  const after = points[s.index + 2]!;
  const key = s.vertical ? "x" : "y";
  // the neighbours run along the offset: neither may turn back
  const room = (from: Point, to: Point): number => (to[key] - from[key]) * Math.sign(offset);
  const limit = Math.min(room(before, a) < 0 ? Math.abs(room(before, a)) - 2 : Number.POSITIVE_INFINITY, room(b, after) > 0 ? room(b, after) - 2 : Number.POSITIVE_INFINITY);
  const shift = Math.sign(offset) * Math.max(0, Math.min(Math.abs(offset), limit));
  a[key] += shift;
  b[key] += shift;
}

/** The lines, shapes and label places of the edges of a canvas with these cards; the edges are taken in the order of their ids. */
export function layoutEdges(requests: EdgeRequest[], cards: Rect[]): EdgeLayout {
  const ordered = [...requests].sort((a, b) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0));
  const lines: EdgeLine[] = ordered.map((r) => edgeLine(r.source, r.target, cards));
  const routed = lines.flatMap((line, i) => (line.kind === "route" ? [{ i, points: line.points, net: ordered[i]!.net }] : []));
  const spread = separateLanes(routed);
  routed.forEach(({ i }, k) => (lines[i] = { kind: "route", points: spread[k]! }));
  const shapes = new Map(ordered.map((r, i) => [r.id, shapeOf(lines[i]!, r.target)]));
  const labels = placeLabels(
    ordered.flatMap((r) => (r.label ? [{ id: r.id, samples: shapes.get(r.id)!.samples, box: r.label }] : [])),
    cards,
  );
  return { shapes, labels };
}

/** The edges of one canvas: each edge sets its request, and reads its shape and the place of its label. */
interface Registry {
  requests: Map<string, EdgeRequest>;
  layout: ComputedRef<EdgeLayout>;
  scope: EffectScope;
  users: number;
}

const registries = new Map<string, Registry>();

/** The shared edges of the canvas `flowId`, whose cards `cards` gives; `release` when the edge goes. */
export function useEdgeLayout(
  flowId: string,
  cards: () => Rect[],
): {
  set: (request: EdgeRequest) => void;
  remove: (id: string) => void;
  shape: (id: string) => EdgeShape | undefined;
  label: (id: string) => LabelPlacement | undefined;
  release: () => void;
} {
  let registry = registries.get(flowId);
  if (!registry) {
    // the requests are replaced whole, so the map is reactive and its values are not
    const requests = shallowReactive(new Map<string, EdgeRequest>());
    // a scope of its own: the edge which made the registry may go before the others
    const scope = effectScope(true);
    const layout = scope.run(() => computed(() => layoutEdges([...requests.values()], cards())))!;
    registry = { requests, layout, scope, users: 0 };
    registries.set(flowId, registry);
  }
  registry.users += 1;
  const own = registry;
  return {
    set: (request) => void own.requests.set(request.id, request),
    remove: (id) => void own.requests.delete(id),
    shape: (id) => own.layout.value.shapes.get(id),
    label: (id) => own.layout.value.labels.get(id),
    release: () => {
      own.users -= 1;
      if (own.users > 0) return;
      own.scope.stop();
      if (registries.get(flowId) === own) registries.delete(flowId);
    },
  };
}
