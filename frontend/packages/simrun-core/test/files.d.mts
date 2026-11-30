/** The bytes of the module of `npm run wasm`. */
export function moduleBytes(): Uint8Array<ArrayBuffer>;
/** The bytes of the example unit module of `npm run wasm`, the native entry `demo.squares` of the browser. */
export function unitModuleBytes(): Uint8Array<ArrayBuffer>;
/** A golden of `crates/simrun-core/tests/data/goldens/`, parsed. */
export function golden(name: string): unknown;
