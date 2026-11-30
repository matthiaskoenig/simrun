import { describe, expect, it } from "vitest";
import { simplify, type Point, type Rect } from "./edge-geometry";
import { routeAround } from "./edge-route";

const PAD = 12;

/** Whether an axis-parallel segment passes through the inside of a card grown by `pad` - 0.5. */
function crosses(a: Point, b: Point, card: Rect, pad = PAD - 0.5): boolean {
  const steps = Math.max(1, Math.ceil(Math.hypot(b.x - a.x, b.y - a.y)));
  for (let i = 0; i <= steps; i += 1) {
    const x = a.x + ((b.x - a.x) * i) / steps;
    const y = a.y + ((b.y - a.y) * i) / steps;
    if (x > card.x - pad && x < card.x + card.width + pad && y > card.y - pad && y < card.y + card.height + pad) return true;
  }
  return false;
}

function check(way: Point[] | null, start: Point, end: Point, cards: Rect[]): Point[] {
  expect(way).not.toBeNull();
  const points = simplify(way!);
  expect(points[0]).toEqual(start);
  expect(points.at(-1)).toEqual(end);
  points.slice(1).forEach((b, i) => {
    const a = points[i]!;
    // orthogonal, and clear of every card
    expect(a.x === b.x || a.y === b.y).toBe(true);
    for (const card of cards) expect(crosses(a, b, card)).toBe(false);
  });
  // it leaves to the right and does not arrive at the end from its right
  const second = points.find((p) => p.x !== start.x || p.y !== start.y)!;
  expect(second.x).toBeGreaterThanOrEqual(start.x);
  const before = [...points].reverse().find((p) => p.x !== end.x || p.y !== end.y)!;
  expect(before.x).toBeLessThanOrEqual(end.x);
  return points;
}

describe("routeAround", () => {
  it("goes straight when nothing is in the way", () => {
    const way = check(routeAround({ x: 0, y: 0 }, { x: 300, y: 0 }, [], PAD), { x: 0, y: 0 }, { x: 300, y: 0 }, []);
    expect(way).toEqual([
      { x: 0, y: 0 },
      { x: 300, y: 0 },
    ]);
  });

  it("goes around a card between the two points, with the fewest turns", () => {
    const cards = [{ x: 100, y: -50, width: 100, height: 100 }];
    const start = { x: 0, y: 0 };
    const end = { x: 300, y: 0 };
    const way = check(routeAround(start, end, cards, PAD), start, end, cards);
    // around the card and into the end: three or four corners, the last one may be the turn into the arrowhead
    expect(way.length).toBeLessThanOrEqual(6);
  });

  it("passes between the rows of a column, through the channel between two cards", () => {
    const cards = [
      { x: 100, y: -200, width: 256, height: 150 },
      { x: 100, y: 50, width: 256, height: 150 },
    ];
    const start = { x: 0, y: -100 };
    const end = { x: 500, y: 120 };
    const way = check(routeAround(start, end, cards, PAD), start, end, cards);
    // the horizontal run across the column lies in the channel between the cards
    const across = way.find((p, i) => i > 0 && p.y === way[i - 1]!.y && p.x > 356);
    expect(across?.y).toBeGreaterThanOrEqual(-50 + PAD);
    expect(across?.y).toBeLessThanOrEqual(50 - PAD);
  });

  it("reaches around a wall taller than the region it looks at first", () => {
    const cards = [{ x: 100, y: -900, width: 60, height: 1800 }];
    const start = { x: 0, y: 0 };
    const end = { x: 300, y: 0 };
    check(routeAround(start, end, cards, PAD), start, end, cards);
  });

  it("goes around cards of a whole layout, from a column to the column after the next", () => {
    const cards: Rect[] = [];
    for (let column = 0; column < 3; column += 1) {
      for (let row = -1; row <= 1; row += 1) cards.push({ x: column * 360, y: row * 200, width: 256, height: 140 });
    }
    const start = { x: 256 + 5 + PAD, y: -130 };
    const end = { x: 720 - 13 - PAD, y: 270 };
    check(routeAround(start, end, cards, PAD), start, end, cards);
  });

  it("finds no way from a point inside the room of a card", () => {
    expect(routeAround({ x: 0, y: 0 }, { x: 300, y: 0 }, [{ x: -5, y: -5, width: 10, height: 10 }], PAD)).toBeNull();
  });
});
