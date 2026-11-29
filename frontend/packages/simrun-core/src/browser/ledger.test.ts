import { describe, expect, it } from "vitest";
import { golden } from "../../test/files.mjs";
import { LedgerError, MemoryLedger } from "./ledger.js";

interface Case {
  op: string;
  args: (string | number)[];
  result: unknown;
  counts: [number, number, number];
  claims: Record<string, number[]>;
  missing: number[];
}

const ledgerGolden = golden("ledger.json") as { n_units: number; old_beat: number; cases: Case[] };

function answer(f: () => unknown): unknown {
  try {
    return f() ?? null;
  } catch (error) {
    if (error instanceof LedgerError) return { error: error.message };
    throw error;
  }
}

describe("the ledger of the page", () => {
  it("replays the transitions of the python ledger", () => {
    const ledger = new MemoryLedger(ledgerGolden.n_units);
    ledger.now = () => 1.0e9;
    ledgerGolden.cases.forEach((c, i) => {
      const w = (k: number) => c.args[k] as string;
      const n = (k: number) => c.args[k] as number;
      const result = answer(() => {
        switch (c.op) {
          case "claim":
            return ledger.claim(w(0));
          case "complete":
            return ledger.complete(n(0), w(1));
          case "release":
            return ledger.release(n(0), w(1));
          case "release_all":
            return ledger.releaseAll(w(0));
          case "heartbeat":
            return ledger.heartbeat(w(0));
          case "age":
            return ledger.setBeat(w(0), ledgerGolden.old_beat);
          case "release_stale":
            return ledger.releaseStale(n(0), w(1));
          default:
            throw new Error(`unknown op ${c.op}`);
        }
      });
      expect(result, `case ${i}: ${JSON.stringify(c)}`).toEqual(c.result);
      const counts = ledger.counts();
      expect([counts.pending, counts.claimed, counts.done], `case ${i}`).toEqual(c.counts);
      expect(ledger.claims(), `case ${i}`).toEqual(c.claims);
      expect(ledger.missing(), `case ${i}`).toEqual(c.missing);
    });
  });

  it("starts with the units a resumed run has done", () => {
    const ledger = new MemoryLedger(4, [1, 9]);
    expect(ledger.claim("t-w0")).toBe(0);
    expect(ledger.claim("t-w0")).toBe(2);
    ledger.complete(0, "t-w0");
    ledger.release(2, "t-w0");
    expect(ledger.counts()).toEqual({ pending: 2, claimed: 0, done: 2, total: 4 });
    expect(ledger.claim("t-w0")).toBe(2);
    expect(ledger.claim("t-w0")).toBe(3);
    expect(ledger.claim("t-w0")).toBeNull();
    expect(ledger.doneUnits()).toEqual([0, 1]);
    expect(() => ledger.claim("a@b")).toThrow("invalid worker id 'a@b'");
  });
});
