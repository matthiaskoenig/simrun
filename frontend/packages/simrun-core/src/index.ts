/**
 * simrun-core: the core of simrun for web pages, the code of the service
 * compiled to WebAssembly (`crates/simrun-wasm`) with its typed wrapper
 * (`core.ts`) and the types of the API of the service (`types.ts`).
 *
 * The browser backend, which runs a workflow of WebAssembly units in web
 * workers of the page, is the entry `simrun-core/browser`, each of its modules
 * also `simrun-core/browser/<module>` (e.g. `simrun-core/browser/executor`),
 * so that a page loads it only when it runs a workflow.
 */
export * from "./core.js";
export type * from "./types.js";
export { MAX_INSTANCE_GB } from "./browser/protocol.js";
export { BROWSER_BACKEND } from "./browser/formats.js";
