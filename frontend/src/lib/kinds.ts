/**
 * The look of a task type on the canvas, the `KINDS` of the mockup: the icon
 * and the color of the square of a node and of the node in the minimap.
 *
 * The types the app knows get their own; any other type of a plugin gets a
 * color of the mockup's kinds by a hash of its name, so that it keeps it from
 * run to run. The colors are the tokens `--color-kind-*` of `theme.css`.
 */
import type { IconName } from "./icons";

/** The icon and the color of a task type. */
export interface Kind {
  icon: IconName;
  /** The token of the color, `kind-<name>`: the class `kind-<name>` colors the node of the minimap (`style.css`). */
  tone: string;
  /** The color as a CSS value, `var(--color-kind-<name>)`. */
  color: string;
}

const kind = (icon: IconName, tone: string): Kind => ({ icon, tone, color: `var(--color-${tone})` });

const KNOWN: Record<string, Kind> = {
  command: kind("terminal", "kind-command"),
  "demo.squares": kind("layers", "kind-2"),
};

// the colors of the analyses of the mockup
const TONES = ["kind-1", "kind-2", "kind-3", "kind-4", "kind-5", "kind-6", "kind-7", "kind-8"];

/** The look of a task type. */
export function kindOf(type: string): Kind {
  const known = KNOWN[type];
  if (known) return known;
  let hash = 0;
  for (const char of type) hash = (hash * 31 + char.charCodeAt(0)) >>> 0;
  return kind("box", TONES[hash % TONES.length] ?? "kind-1");
}
