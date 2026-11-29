// The WASI host and the unit host of the page with the example module of
// `npm run wasm` (demo.squares of crates/simrun-unit-example), the checks of
// the conformance kit (`simrun-abi check`) which a host relies on.
import { describe, expect, it, vi } from "vitest";
import { unitModuleBytes } from "../../test/files.mjs";
import { MemFs } from "./memfs.js";
import { UnitBroken, UnitInstance, limitMemory, unknownImports, type UnitResponse } from "./unit.js";

const bytes = unitModuleBytes();
const module = new WebAssembly.Module(bytes);
const paths = { out: "/out", inputs: {}, scratch: "/scratch", task: "/task" };
const preopens = [
  { path: "/out", writable: true },
  { path: "/scratch", writable: true },
  { path: "/task", writable: true },
];

async function instance(fs = new MemFs(), options: { progress?: (v: Record<string, unknown>) => void; memoryLimit?: number; sleep?: (ms: number) => void } = {}) {
  const log = vi.fn();
  const unit = await UnitInstance.instantiate(module, {
    fs,
    preopens,
    log,
    progress: options.progress ?? (() => {}),
    sleep: options.sleep,
    memoryLimit: options.memoryLimit,
  });
  return { unit, fs, log };
}

const ok = (response: UnitResponse) => {
  expect(response).toHaveProperty("ok");
  return (response as { ok: unknown }).ok;
};

describe("a unit module in the page", () => {
  it("imports only WASI preview 1 and the progress of simrun", () => {
    expect(unknownImports(module)).toEqual([]);
  });

  it("describes itself and counts its units", async () => {
    const { unit } = await instance();
    expect(ok(unit.call({ op: "describe" }).response)).toEqual({
      abi: "simrun.unit/1",
      name: "demo.squares",
      ops: ["count_units", "setup", "unit", "merge"],
      requires: ["simrun.echo/1"],
    });
    expect(ok(unit.call({ op: "count_units", settings: { n: 7 } }).response)).toBe(7);
    expect(unit.call({ op: "count_units", settings: { m: 7 } }).response).toMatchObject({ error: { kind: "settings" } });
  });

  it("computes the units and merges them, with the outputs of the native implementation", async () => {
    const { unit, fs } = await instance();
    const settings = { n: 5 };
    ok(unit.call({ op: "setup", settings, paths }).response);
    for (let index = 0; index < 5; index++) expect(ok(unit.call({ op: "unit", settings, index, paths }).response)).toBeNull();
    const merged = unit.call({ op: "merge", settings, paths });
    expect(ok(merged.response)).toEqual({ sum: 30, n: 5 });
    expect(new TextDecoder().decode(fs.read("/out/squares/3.json"))).toBe('{"i": 3, "square": 9}');
    // no temporary file is left, every output was renamed into place
    expect(fs.files("/out").map(([p]) => p)).toEqual([0, 1, 2, 3, 4].map((i) => `/out/squares/${i}.json`));
    const changes = fs.takeChanges(["/out"]);
    expect(changes.written.map(([p]) => p)).toEqual([0, 1, 2, 3, 4].map((i) => `/out/squares/${i}.json`));
    expect(changes.removed).toEqual([]);
    expect(fs.takeChanges(["/out"]).written).toEqual([]);
  });

  it("gives the same files whatever the split: units in reverse over three instances, one twice", async () => {
    const settings = { n: 6 };
    const one = await instance();
    for (let index = 0; index < 6; index++) one.unit.call({ op: "unit", settings, index, paths });
    const shared = new MemFs();
    const three = await Promise.all([0, 1, 2].map(() => instance(shared)));
    for (const index of [5, 4, 3, 2, 1, 0, 0]) three[index % 3]!.unit.call({ op: "unit", settings, index, paths });
    expect(shared.files("/out")).toEqual(one.fs.files("/out"));
    expect(ok(three[0]!.unit.call({ op: "merge", settings, paths }).response)).toEqual(ok(one.unit.call({ op: "merge", settings, paths }).response));
  });

  it("asks the host and is told the answers", async () => {
    const progress = vi.fn();
    const { unit, fs } = await instance(new MemFs(), { progress });
    const asked = unit.call({ op: "unit", settings: { n: 3, echo: true }, index: 2, paths }).response;
    expect(asked).toEqual({ ask: { service: "simrun.echo/1", requests: [{ i: 2, square: 4 }] } });
    expect(progress).toHaveBeenCalledWith({ square: 4 }, `{"square":4}`);
    const told = unit.call({ op: "tell", answers: [{ i: 2, square: 4 }] }).response;
    expect(ok(told)).toBeNull();
    expect(new TextDecoder().decode(fs.read("/out/squares/2.json"))).toBe('{"i": 2, "square": 4}');
    unit.call({ op: "unit", settings: { n: 3, echo: true }, index: 1, paths });
    expect(unit.call({ op: "tell", error: { kind: "unsupported", message: "no echo" } }).response).toMatchObject({ error: { kind: "failed" } });
  });

  it("answers an error for a malformed request and an operation it does not provide", async () => {
    const { unit } = await instance();
    expect(JSON.parse(unit.callText("{"))).toHaveProperty("error");
    expect(unit.call({ op: "run", settings: { n: 1 }, paths }).response).toMatchObject({ error: { kind: "unsupported" } });
    expect(unit.call({ op: "unit", settings: { n: 3, fail_at: 1 }, index: 1, paths }).response).toEqual({
      error: { kind: "failed", message: "unit 1 failed on request" },
    });
    expect(unit.broken).toBeNull();
  });

  it("sleeps as the settings ask, through poll_oneoff", async () => {
    const sleep = vi.fn();
    const { unit } = await instance(new MemFs(), { sleep });
    unit.call({ op: "unit", settings: { n: 1, sleep_s: 0.25 }, index: 0, paths });
    expect(sleep).toHaveBeenCalledOnce();
    expect(sleep.mock.calls[0]![0]).toBeCloseTo(250, 0);
  });

  it("breaks a module which needs more than its memory", async () => {
    const limited = new WebAssembly.Module(limitMemory(bytes, 32 * 2 ** 20) as Uint8Array<ArrayBuffer>);
    const unit = await UnitInstance.instantiate(limited, { fs: new MemFs(), preopens, log: () => {}, progress: () => {}, memoryLimit: 32 * 2 ** 20 });
    expect(ok(unit.call({ op: "unit", settings: { n: 2, memory_mb: 8 }, index: 0, paths }).response)).toBeNull();
    let error: unknown;
    try {
      unit.call({ op: "unit", settings: { n: 2, memory_mb: 64 }, index: 1, paths });
    } catch (caught) {
      error = caught;
    }
    expect(error).toBeInstanceOf(UnitBroken);
    expect((error as UnitBroken).memory).toBe(true);
    expect((error as UnitBroken).message).toMatch(/ran out of its memory of 32 MiB/);
    expect(() => unit.call({ op: "count_units", settings: { n: 1 } })).toThrow(UnitBroken);
    expect(() => limitMemory(bytes, 65536)).toThrow(/needs \d+ MiB of memory/);
  });
});
