/**
 * The theme of the app: the colour scheme the reader chose, `light`, `dark`, or
 * `system` (the default), which follows `prefers-color-scheme`.
 *
 * The choice is kept per browser in `localStorage["simrun.theme"]` and shows
 * as `data-theme` on the root element (none for `system`), which sets the
 * `color-scheme` the tokens of `theme.css` resolve against. The inline script
 * of `index.html` sets the same attribute before the first paint, so a page in
 * a chosen theme does not flash the other one while the app loads; a choice in
 * another tab of the app follows here through the `storage` event.
 */
import { ref, watch } from "vue";

/** The themes the reader can choose. */
export type ThemeChoice = "system" | "light" | "dark";

/** The themes in the order of the menu. */
export const THEME_CHOICES: readonly ThemeChoice[] = ["light", "dark", "system"];

/** The key of the choice in the local storage, also read by `index.html`. */
export const THEME_STORAGE_KEY = "simrun.theme";

const isChoice = (value: unknown): value is ThemeChoice => value === "system" || value === "light" || value === "dark";

function stored(): ThemeChoice {
  try {
    const value = localStorage.getItem(THEME_STORAGE_KEY);
    return isChoice(value) ? value : "system";
  } catch {
    // storage disabled: the system decides
    return "system";
  }
}

function store(choice: ThemeChoice): void {
  try {
    if (choice === "system") localStorage.removeItem(THEME_STORAGE_KEY);
    else localStorage.setItem(THEME_STORAGE_KEY, choice);
  } catch {
    // storage disabled: the choice lasts as long as the page
  }
}

/** Sets the scheme of `root` for a choice: `data-theme` for light and dark, none for the system. */
export function applyTheme(choice: ThemeChoice, root: HTMLElement = document.documentElement): void {
  if (choice === "system") delete root.dataset.theme;
  else root.dataset.theme = choice;
}

/** The theme chosen; setting it applies and stores it. */
export const theme = ref<ThemeChoice>(stored());

watch(
  theme,
  (choice) => {
    applyTheme(choice);
    store(choice);
  },
  { flush: "sync", immediate: true },
);

window.addEventListener("storage", (event) => {
  if (event.key === THEME_STORAGE_KEY || event.key === null) theme.value = stored();
});
