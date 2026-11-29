import { describe, expect, it } from "vitest";
import { frontendText, sources } from "./test/sources.mjs";
import { THEME_STORAGE_KEY } from "./theme";

// The colour tokens of `theme.css` are every colour of the app: the colours of
// text have 4.5:1 and the marks 3:1 against the surfaces they are drawn on, in
// both schemes (WCAG 1.4.3 and 1.4.11), and no source but `theme.css` writes a
// colour of its own. The table is read out of `theme.css`, the one place its
// values are written, so a colour which is changed there is checked here.

const css = frontendText("src/theme.css");

type Rgb = [number, number, number];

/** The light and the dark value of every token, by its name without `--color-`. */
const TOKENS: ReadonlyMap<string, [Rgb, Rgb]> = (() => {
  const channels = (text: string): Rgb => {
    const [r = 0, g = 0, b = 0] = (/rgb\(([^)]*)\)/.exec(text)?.[1] ?? "").split(/[\s/]+/).map(Number);
    return [r, g, b];
  };
  const tokens = new Map<string, [Rgb, Rgb]>();
  for (const [, name, value] of css.matchAll(/--color-([a-z0-9-]+):\s*([^;]+);/g)) {
    if (name === undefined || value === undefined) continue;
    const pair = /^light-dark\((rgb\([^)]*\)),\s*(rgb\([^)]*\))\)$/.exec(value.trim());
    if (pair?.[1] !== undefined && pair[2] !== undefined) tokens.set(name, [channels(pair[1]), channels(pair[2])]);
    else if (/^rgb\([^)]*\)$/.test(value.trim())) tokens.set(name, [channels(value), channels(value)]);
    else throw new Error(`--color-${name} is neither an rgb() nor a light-dark() of two: ${value}`);
  }
  return tokens;
})();

function token(name: string, scheme: 0 | 1): Rgb {
  const pair = TOKENS.get(name);
  if (!pair) throw new Error(`theme.css has no --color-${name}`);
  return pair[scheme];
}

/** The relative luminance of WCAG of a colour. */
function luminance(rgb: Rgb): number {
  const [r = 0, g = 0, b = 0] = rgb.map((value) => {
    const share = value / 255;
    return share <= 0.03928 ? share / 12.92 : ((share + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

/** The contrast ratio of WCAG of two colours. */
function contrast(one: Rgb, other: Rgb): number {
  const [a, b] = [luminance(one), luminance(other)];
  return (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
}

/** The surfaces text and marks are drawn on: the page and cards, the lists and the canvas, chips, a selected card. */
const SURFACES = ["surface", "surface-soft", "surface-muted", "accent-soft"];
/** The colours of text on any surface. */
const TEXT = ["fg", "fg-2", "fg-3", "fg-muted", "fg-subtle", "accent", "success", "warning", "danger"];
/** The colours of marks: bars, edges, the focus ring, the border of a field with an error. */
const MARKS = ["accent-mark", "success-mark", "warning-mark", "danger-mark", "mark-neutral", "edge", "focus", "danger-line-strong"];
/** Text on a background of its own: a pill, a chip, a note, a button, the logs. */
const ON: [string, string[], number][] = [
  ["accent", ["accent-soft"], 4.5],
  ["success", ["success-soft"], 4.5],
  ["warning", ["warning-soft"], 4.5],
  ["danger", ["danger-soft"], 4.5],
  ["agent", ["agent-soft", "surface"], 4.5],
  ["browser", ["browser-soft", "surface"], 4.5],
  ["split", ["split-soft", "surface"], 4.5],
  ["fg-2", ["surface-muted"], 4.5],
  ["on-solid", ["accent-solid", "accent-solid-hover", "danger-solid", "danger-solid-hover"], 4.5],
  ["on-inverse", ["inverse"], 4.5],
  ["log-fg", ["log"], 4.5],
  ["log-fg-muted", ["log"], 4.5],
  ["log-fg-dim", ["log"], 4.5],
  ["log-error", ["log"], 4.5],
  // the icon on the square of a task type
  ["on-solid", ["kind-command", "kind-1", "kind-2", "kind-3", "kind-4", "kind-5", "kind-6", "kind-7", "kind-8"], 3],
];

describe("the colour tokens", () => {
  for (const [scheme, name] of [
    [0, "light"],
    [1, "dark"],
  ] as const) {
    it(`give text 4.5:1 against every surface of the ${name} scheme`, () => {
      for (const text of TEXT) {
        for (const surface of SURFACES) {
          expect(contrast(token(text, scheme), token(surface, scheme)), `${text} on ${surface}`).toBeGreaterThanOrEqual(4.5);
        }
      }
    });

    it(`give a mark 3:1 against the surfaces of the ${name} scheme`, () => {
      for (const mark of MARKS) {
        for (const surface of ["surface", "surface-soft"]) {
          expect(contrast(token(mark, scheme), token(surface, scheme)), `${mark} on ${surface}`).toBeGreaterThanOrEqual(3);
        }
      }
    });

    it(`give text on a background of its own its contrast in the ${name} scheme`, () => {
      for (const [text, backgrounds, least] of ON) {
        for (const background of backgrounds) {
          expect(contrast(token(text, scheme), token(background, scheme)), `${text} on ${background}`).toBeGreaterThanOrEqual(least);
        }
      }
    });
  }

  it("are dark in the dark scheme and light in the light one", () => {
    expect(luminance(token("surface", 0))).toBeGreaterThan(0.9);
    expect(luminance(token("surface", 1))).toBeLessThan(0.05);
    expect(luminance(token("fg", 1))).toBeGreaterThan(0.7);
  });
});

/** The sources of the app: every file but the tests and the token table. */
const isSource = (path: string): boolean => /\.(vue|ts|css|mjs)$/.test(path) && !/\.test\.ts$/.test(path) && path !== "theme.css";

const HARD_CODED: [string, RegExp][] = [
  ["a hexadecimal colour", /(?<![\w&])#(?:[0-9a-fA-F]{8}|[0-9a-fA-F]{6}|[0-9a-fA-F]{3,4})(?![\w-])/],
  ["a colour function", /\b(?:rgba?|hsla?|hwb|lab|lch|oklab|oklch|light-dark)\(/],
  [
    "a colour of the Tailwind palette",
    /\b(?:bg|text|border(?:-[lrtbxy])?|ring(?:-offset)?|outline|divide|fill|stroke|from|via|to|shadow|accent|caret|decoration)-(?:white|black|(?:slate|gray|zinc|neutral|stone|red|orange|amber|yellow|lime|green|emerald|teal|cyan|sky|blue|indigo|violet|purple|fuchsia|pink|rose)-\d{2,3})\b/,
  ],
  ["a named colour", /(?:[:=]\s*|["'])(?:white|black|red|green|blue|gray|grey|silver|yellow|orange|purple)(?=\s*[;"'}]|\s*$)/],
];

/** The families of the tokens: a class whose colour starts with one names a token. */
const FAMILIES = /^(?:surface|line|fg|inverse|on|accent|focus|success|warning|danger|mark|agent|browser|split|log|canvas|edge|minimap|stripe|kind)(?:-|$)/;

describe("the sources", () => {
  const files = sources(isSource);

  it("are found", () => {
    expect(files.map((f) => f.path)).toEqual(expect.arrayContaining(["style.css", "flow.css", "components/TaskNode.vue", "lib/kinds.ts"]));
  });

  it("write no colour of their own, only the tokens of theme.css", () => {
    const found: string[] = [];
    for (const { path, text } of files) {
      text.split("\n").forEach((line: string, i: number) => {
        for (const [what, pattern] of HARD_CODED) {
          const match = pattern.exec(line);
          if (match) found.push(`${path}:${i + 1}: ${what}, ${match[0]}`);
        }
      });
    }
    expect(found).toEqual([]);
  });

  it("name only tokens which theme.css defines", () => {
    const unknown = new Set<string>();
    const classes = /(?<![\w-])(?:[a-z-]+:)*(?:bg|text|border(?:-[lrtbxy])?|ring(?:-offset)?|outline|divide|fill|stroke|shadow|accent|caret|decoration)-([a-z][a-z0-9-]*)(?:\/\d+)?(?![\w-])/g;
    for (const { path, text } of files) {
      for (const [, name] of text.matchAll(classes)) {
        if (name !== undefined && FAMILIES.test(name) && !TOKENS.has(name)) unknown.add(`${path}: ${name}`);
      }
      for (const [, name] of text.matchAll(/var\(--color-([a-z0-9-]+)\)/g)) {
        if (name !== undefined && !TOKENS.has(name)) unknown.add(`${path}: --color-${name}`);
      }
    }
    expect([...unknown]).toEqual([]);
  });

  it("set the chosen theme before the first paint, from the key of theme.ts", () => {
    const html = frontendText("index.html");
    expect(html).toContain(`localStorage.getItem("${THEME_STORAGE_KEY}")`);
    expect(html).toContain('<meta name="color-scheme" content="light dark" />');
    for (const [what, pattern] of HARD_CODED) expect(pattern.test(html), what).toBe(false);
  });
});
