/**
 * A unit module of `simrun.unit/1` instantiated in a page or in node: the four
 * exports of the ABI (`simrun_abi`, `simrun_alloc`, `simrun_free`,
 * `simrun_call`), the WASI host of `wasi.ts` and the import
 * `simrun.progress(ptr, len)`, as the harness hosts a module in wasmtime
 * (`crates/simrun-exec/src/carrier/wasm.rs`).
 *
 * One instance is one "process": `setup` once, then units one after the
 * other. A trap breaks the instance, which is not used again. The memory of a
 * module is capped by its declared maximum (`limitMemory`), so a module which
 * needs more than the memory per worker of its plan fails as a process killed
 * for its memory does.
 */
import { MemFs } from "./memfs";
import { Wasi, WasiExit, type Preopen } from "./wasi";

/** The ABI of the unit modules. */
export const UNIT_ABI = "simrun.unit/1";

/** The answer of an operation. */
export type UnitResponse =
  | { ok: unknown }
  | { error: { kind: "settings" | "failed" | "unsupported"; message: string } }
  | { ask: { service: string; requests: unknown[] } };

/** A module which cannot be hosted, or an instance which broke: its operation failed for good. */
export class UnitBroken extends Error {
  /** Whether the instance ran out of the memory it is allowed. */
  readonly memory: boolean;
  constructor(message: string, memory = false) {
    super(message);
    this.memory = memory;
  }
}

/** What an instance needs of its host. */
export interface UnitOptions {
  fs: MemFs;
  preopens: Preopen[];
  log: (stream: "stdout" | "stderr", line: string) => void;
  /** A report of progress: the object, and its JSON text as the module wrote it. */
  progress: (value: Record<string, unknown>, text: string) => void;
  sleep?: (ms: number) => void;
  /** The memory the module may grow to, in bytes, to report a module beyond it. */
  memoryLimit?: number;
}

const PAGE = 65536;
const ALLOCATION_FAILED = /^memory allocation of \d+ bytes failed/;
const encoder = new TextEncoder();
const decoder = new TextDecoder();

function readLeb(bytes: Uint8Array, at: number): [value: number, next: number] {
  let value = 0;
  let shift = 0;
  let i = at;
  for (;;) {
    const byte = bytes[i++];
    if (byte === undefined) throw new UnitBroken("the module is truncated");
    value += (byte & 0x7f) * 2 ** shift;
    if ((byte & 0x80) === 0) return [value, i];
    shift += 7;
  }
}

function leb(value: number): number[] {
  const out: number[] = [];
  let rest = value;
  do {
    let byte = rest % 128;
    rest = Math.floor(rest / 128);
    if (rest > 0) byte |= 0x80;
    out.push(byte);
  } while (rest > 0);
  return out;
}

/**
 * The bytes of a module whose memory (defined by the module, 32 bit) may grow
 * to `maxBytes` at most: its declared maximum lowered to the limit. A module
 * whose initial memory is larger already is refused.
 */
export function limitMemory(bytes: Uint8Array, maxBytes: number): Uint8Array {
  const maxPages = Math.max(1, Math.min(65536, Math.floor(maxBytes / PAGE)));
  if (bytes.length < 8 || bytes[0] !== 0 || bytes[1] !== 0x61 || bytes[2] !== 0x73 || bytes[3] !== 0x6d) {
    throw new UnitBroken("no WebAssembly module");
  }
  let at = 8;
  while (at < bytes.length) {
    const id = bytes[at] as number;
    const [size, content] = readLeb(bytes, at + 1);
    const end = content + size;
    if (id === 5) {
      const [count, first] = readLeb(bytes, content);
      const memories: number[] = [...leb(count)];
      let i = first;
      for (let m = 0; m < count; m++) {
        const flags = bytes[i++] as number;
        if (flags > 1) return bytes; // shared or 64 bit memories keep their limits
        const [min, afterMin] = readLeb(bytes, i);
        i = afterMin;
        let max = 65536;
        if (flags === 1) [max, i] = readLeb(bytes, i);
        if (min > maxPages) throw new UnitBroken(`the module needs ${Math.ceil((min * PAGE) / 2 ** 20)} MiB of memory, more than ${Math.floor(maxBytes / 2 ** 20)} MiB`, true);
        memories.push(1, ...leb(min), ...leb(Math.min(max, maxPages)));
      }
      const section = [5, ...leb(memories.length), ...memories];
      const patched = new Uint8Array(bytes.length - (end - at) + section.length);
      patched.set(bytes.subarray(0, at));
      patched.set(section, at);
      patched.set(bytes.subarray(end), at + section.length);
      return patched;
    }
    at = end;
  }
  return bytes;
}

/** The imports of a module which no host provides, `module.name`. */
export function unknownImports(module: WebAssembly.Module): string[] {
  return WebAssembly.Module.imports(module)
    .filter((i) => !(i.module === "wasi_snapshot_preview1" || (i.module === "simrun" && i.name === "progress")))
    .map((i) => `${i.module}.${i.name}`);
}

interface Exports {
  memory: WebAssembly.Memory;
  simrun_abi: () => number;
  simrun_alloc: (len: number) => number;
  simrun_free: (ptr: number, len: number) => void;
  simrun_call: (ptr: number, len: number) => bigint;
  _initialize?: () => void;
}

/** An instance of a unit module. */
export class UnitInstance {
  private readonly exports: Exports;
  private readonly wasi: Wasi;
  private readonly memoryLimit: number | undefined;
  /** Why the instance is broken, null while it works. */
  broken: string | null = null;
  /** The largest memory of the instance in bytes. */
  peakMemory = 0;
  /** Whether the module reported an allocation which failed, before it trapped. */
  allocationFailed = false;

  private constructor(exports: Exports, wasi: Wasi, memoryLimit: number | undefined) {
    this.exports = exports;
    this.wasi = wasi;
    this.memoryLimit = memoryLimit;
    this.peakMemory = exports.memory.buffer.byteLength;
  }

  /**
   * Instantiates a module (compiled from the bytes of `limitMemory`) with its
   * host. A trap is a failure for the memory when the module reported an
   * allocation which failed (Rust's handler writes it before it aborts) or its
   * memory reached the limit.
   */
  static async instantiate(module: WebAssembly.Module, options: UnitOptions): Promise<UnitInstance> {
    const unknown = unknownImports(module);
    if (unknown.length > 0) throw new UnitBroken(`the module imports what no host provides: ${unknown.join(", ")}`);
    let unit: UnitInstance | null = null;
    const log = (stream: "stdout" | "stderr", line: string) => {
      // the report of an allocation which failed (Rust's handler) before the module aborts
      if (unit !== null && stream === "stderr" && ALLOCATION_FAILED.test(line)) unit.allocationFailed = true;
      options.log(stream, line);
    };
    const wasi = new Wasi({ fs: options.fs, preopens: options.preopens, log, sleep: options.sleep });
    const provided = wasi.functions();
    const imports: WebAssembly.Imports = { wasi_snapshot_preview1: {}, simrun: {} };
    let memory: WebAssembly.Memory | null = null;
    for (const i of WebAssembly.Module.imports(module)) {
      if (i.module === "wasi_snapshot_preview1") {
        (imports.wasi_snapshot_preview1 as Record<string, unknown>)[i.name] = provided[i.name] ?? (() => 52); // NOSYS
      }
    }
    (imports.simrun as Record<string, unknown>).progress = (ptr: number, len: number) => {
      if (memory === null) return;
      try {
        const text = decoder.decode(new Uint8Array(memory.buffer, ptr, len));
        const value: unknown = JSON.parse(text);
        if (value !== null && typeof value === "object" && !Array.isArray(value)) options.progress(value as Record<string, unknown>, text);
      } catch {
        // a report which is no JSON object is dropped, as the harness drops it
      }
    };
    let instance: WebAssembly.Instance;
    try {
      instance = await WebAssembly.instantiate(module, imports);
    } catch (error) {
      throw new UnitBroken(`the module cannot be instantiated: ${String(error)}`);
    }
    const exports = instance.exports as unknown as Exports;
    for (const name of ["memory", "simrun_abi", "simrun_alloc", "simrun_free", "simrun_call"] as const) {
      if (exports[name] === undefined) throw new UnitBroken(`the module exports no ${name}`);
    }
    memory = exports.memory;
    wasi.bind(exports.memory);
    unit = new UnitInstance(exports, wasi, options.memoryLimit);
    unit.guard(() => {
      exports._initialize?.();
      const abi = exports.simrun_abi();
      if (abi !== 1) throw new UnitBroken(`the module has the ABI version ${abi}, not 1`);
    });
    return unit;
  }

  private guard<T>(f: () => T): T {
    if (this.broken !== null) throw new UnitBroken(this.broken);
    try {
      return f();
    } catch (error) {
      this.wasi.flush();
      const size = this.exports.memory.buffer.byteLength;
      this.peakMemory = Math.max(this.peakMemory, size);
      if (error instanceof UnitBroken) {
        this.broken = error.message;
        throw error;
      }
      const memory = this.memoryLimit !== undefined && (this.allocationFailed || size + PAGE > this.memoryLimit);
      const message =
        error instanceof WasiExit
          ? error.message
          : memory
            ? `the module ran out of its memory of ${Math.round(this.memoryLimit! / 2 ** 20)} MiB (${String(error)})`
            : `the module trapped: ${String(error)}`;
      this.broken = message;
      throw new UnitBroken(message, memory);
    }
  }

  /** The memory of the instance now, in bytes. */
  memoryBytes(): number {
    return this.exports.memory.buffer.byteLength;
  }

  /** One message of the ABI, answered as its text: `{"ok"}`, `{"error"}` or `{"ask"}`. */
  callText(request: string): string {
    return this.guard(() => {
      const bytes = encoder.encode(request);
      const ptr = this.exports.simrun_alloc(bytes.length);
      new Uint8Array(this.exports.memory.buffer, ptr, bytes.length).set(bytes);
      const packed = this.exports.simrun_call(ptr, bytes.length);
      const responsePtr = Number(BigInt.asUintN(32, packed >> 32n));
      const responseLen = Number(BigInt.asUintN(32, packed));
      const text = decoder.decode(new Uint8Array(this.exports.memory.buffer, responsePtr, responseLen));
      this.exports.simrun_free(responsePtr, responseLen);
      this.wasi.flush();
      this.peakMemory = Math.max(this.peakMemory, this.exports.memory.buffer.byteLength);
      return text;
    });
  }

  /** One message of the ABI, answered. */
  call(request: unknown): { response: UnitResponse; text: string } {
    const text = this.callText(JSON.stringify(request));
    let response: UnitResponse;
    try {
      response = JSON.parse(text) as UnitResponse;
    } catch {
      this.broken = `the module answered no JSON: ${text.slice(0, 200)}`;
      throw new UnitBroken(this.broken);
    }
    if (response === null || typeof response !== "object" || Object.keys(response).length !== 1 || !("ok" in response || "error" in response || "ask" in response)) {
      this.broken = `the module answered no response of ${UNIT_ABI}: ${text.slice(0, 200)}`;
      throw new UnitBroken(this.broken);
    }
    return { response, text };
  }
}
