/**
 * A run of the browser backend, described in the terms of the browser (web
 * workers on the cores of a browser, no measure of their memory) wherever it
 * is viewed: by the backend its record names (`backend`, which an upload
 * keeps), not by the store it is read from.
 */
import { BROWSER_BACKEND } from "simrun-core";

/**
 * A run which ran in a browser: `"this"` a run of the store of this browser,
 * followed in the page; `"other"` one of a browser which the service has (an
 * uploaded run, viewed through the service).
 */
export type BrowserRun = "this" | "other";

/**
 * Where a run ran in a browser, null for a run of the backend of a service:
 * `run` is its record or its item of the list, `here` a run of the store of
 * this browser.
 */
export function browserOf(run: { backend?: string | null }, here: boolean): BrowserRun | null {
  if (here) return "this";
  return run.backend === BROWSER_BACKEND ? "other" : null;
}

/** The browser a run ran in: `"this browser"`, or `"a browser"` for one which the service has. */
export function browserName(browser: BrowserRun): string {
  return browser === "this" ? "this browser" : "a browser";
}
