/**
 * The way of an edge around the cards of a canvas: an orthogonal polyline
 * from a point right of the output handle to a point left of the input
 * handle which keeps `pad` from every card, found with A* on the grid of the
 * lines `pad` off the sides of the cards and the middles between them (the
 * channels between columns and rows). A turn costs as much as `BEND_COST` of
 * length, so the way has few corners. The search looks at the cards near the
 * two points first and widens the region when it finds no way there; a way
 * inside a region passes every card outside it, which it never reaches.
 */
import type { Point, Rect } from "./edge-geometry";

/** The length a turn of the way costs. */
export const BEND_COST = 40;

/** How far around the two points the search looks first, then further; the last is every card. */
const REGIONS = [160, 480, Number.POSITIVE_INFINITY];

const RIGHT = 0;
const LEFT = 1;
const DOWN = 2;
const UP = 3;
const STEPS: [number, number][] = [
  [1, 0],
  [-1, 0],
  [0, 1],
  [0, -1],
];
const REVERSE = [LEFT, RIGHT, UP, DOWN];

/** A binary heap of states by their estimated cost. */
class Heap {
  private items: [number, number][] = [];
  get size(): number {
    return this.items.length;
  }
  push(cost: number, state: number): void {
    const items = this.items;
    items.push([cost, state]);
    let i = items.length - 1;
    while (i > 0) {
      const parent = (i - 1) >> 1;
      if (items[parent]![0] <= items[i]![0]) break;
      [items[parent], items[i]] = [items[i]!, items[parent]!];
      i = parent;
    }
  }
  pop(): [number, number] {
    const items = this.items;
    const top = items[0]!;
    const last = items.pop()!;
    if (items.length) {
      items[0] = last;
      let i = 0;
      for (;;) {
        const l = 2 * i + 1;
        const r = l + 1;
        let m = i;
        if (l < items.length && items[l]![0] < items[m]![0]) m = l;
        if (r < items.length && items[r]![0] < items[m]![0]) m = r;
        if (m === i) break;
        [items[m], items[i]] = [items[i]!, items[m]!];
        i = m;
      }
    }
    return top;
  }
}

/** Sorted distinct values with the middle between each two neighbours added. */
function channels(values: number[]): number[] {
  const sorted = [...new Set(values)].sort((a, b) => a - b);
  const out: number[] = [];
  sorted.forEach((value, i) => {
    const next = sorted[i + 1];
    out.push(value);
    if (next !== undefined) out.push((value + next) / 2);
  });
  return out;
}

/** The way within one region, or null. */
function search(start: Point, end: Point, cards: Rect[], pad: number, region: Rect): Point[] | null {
  const grown = cards
    .map((c) => ({ x: c.x - pad, y: c.y - pad, width: c.width + 2 * pad, height: c.height + 2 * pad }))
    .filter((c) => c.x < region.x + region.width && region.x < c.x + c.width && c.y < region.y + region.height && region.y < c.y + c.height);
  const within = (v: number, low: number, size: number): boolean => v >= low && v <= low + size;
  const xs = channels([start.x, end.x, region.x, region.x + region.width, ...grown.flatMap((c) => [c.x, c.x + c.width])]).filter((x) =>
    within(x, region.x, region.width),
  );
  const ys = channels([start.y, end.y, region.y, region.y + region.height, ...grown.flatMap((c) => [c.y, c.y + c.height])]).filter((y) =>
    within(y, region.y, region.height),
  );
  const blocked = (x: number, y: number): boolean => grown.some((c) => x > c.x && x < c.x + c.width && y > c.y && y < c.y + c.height);
  const nx = xs.length;
  const ny = ys.length;
  const si = xs.indexOf(start.x);
  const sj = ys.indexOf(start.y);
  const ei = xs.indexOf(end.x);
  const ej = ys.indexOf(end.y);
  if (si < 0 || sj < 0 || ei < 0 || ej < 0 || blocked(start.x, start.y) || blocked(end.x, end.y)) return null;

  const cell = (i: number, j: number): number => i * ny + j;
  const state = (c: number, dir: number): number => c * 4 + dir;
  const cost = new Float64Array(nx * ny * 4).fill(Number.POSITIVE_INFINITY);
  const from = new Int32Array(nx * ny * 4).fill(-1);
  const guess = (i: number, j: number): number => Math.abs(xs[i]! - end.x) + Math.abs(ys[j]! - end.y);
  const heap = new Heap();
  const first = state(cell(si, sj), RIGHT);
  cost[first] = 0;
  heap.push(guess(si, sj), first);
  let best = Number.POSITIVE_INFINITY;
  let goal = -1;
  while (heap.size) {
    const [estimate, current] = heap.pop();
    if (estimate >= best) break;
    const dir = current % 4;
    const c = (current - dir) / 4;
    const i = Math.floor(c / ny);
    const j = c % ny;
    const g = cost[current]!;
    if (estimate - guess(i, j) > g + 1e-9) continue;
    if (i === ei && j === ej && dir !== LEFT) {
      // the line goes on to the right into the arrowhead: arriving from above or below is one more turn
      const total = g + (dir === RIGHT ? 0 : BEND_COST);
      if (total < best) {
        best = total;
        goal = current;
      }
      continue;
    }
    for (let next = 0; next < 4; next += 1) {
      if (next === REVERSE[dir]) continue;
      const [di, dj] = STEPS[next]!;
      const ni = i + di;
      const nj = j + dj;
      if (ni < 0 || nj < 0 || ni >= nx || nj >= ny) continue;
      const x = xs[ni]!;
      const y = ys[nj]!;
      if (blocked(x, y) || blocked((x + xs[i]!) / 2, (y + ys[j]!) / 2)) continue;
      const step = Math.abs(x - xs[i]!) + Math.abs(y - ys[j]!) + (next === dir ? 0 : BEND_COST);
      const target = state(cell(ni, nj), next);
      if (g + step < cost[target]!) {
        cost[target] = g + step;
        from[target] = current;
        heap.push(g + step + guess(ni, nj), target);
      }
    }
  }
  if (goal < 0) return null;
  const way: Point[] = [];
  for (let s = goal; s >= 0; s = from[s]!) {
    const c = (s - (s % 4)) / 4;
    way.push({ x: xs[Math.floor(c / ny)]!, y: ys[c % ny]! });
  }
  return way.reverse();
}

/**
 * The way from `start` to `end` which keeps `pad` from every card, leaving
 * `start` to the right and never arriving at `end` from its right, as an
 * orthogonal polyline with both points; null when no way exists, e.g. when a
 * point lies within `pad` of a card.
 */
export function routeAround(start: Point, end: Point, cards: Rect[], pad: number): Point[] | null {
  const low = { x: Math.min(start.x, end.x), y: Math.min(start.y, end.y) };
  const high = { x: Math.max(start.x, end.x), y: Math.max(start.y, end.y) };
  for (const margin of REGIONS) {
    const near = Number.isFinite(margin);
    const all = cards.reduce(
      (box, c) => ({
        x: Math.min(box.x, c.x - 2 * pad),
        y: Math.min(box.y, c.y - 2 * pad),
        right: Math.max(box.right, c.x + c.width + 2 * pad),
        bottom: Math.max(box.bottom, c.y + c.height + 2 * pad),
      }),
      { x: low.x - 2 * pad, y: low.y - 2 * pad, right: high.x + 2 * pad, bottom: high.y + 2 * pad },
    );
    const region = near
      ? { x: low.x - margin, y: low.y - margin, width: high.x - low.x + 2 * margin, height: high.y - low.y + 2 * margin }
      : { x: all.x, y: all.y, width: all.right - all.x, height: all.bottom - all.y };
    const way = search(start, end, cards, pad, region);
    if (way) return way;
  }
  return null;
}
