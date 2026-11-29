/**
 * The ledger of a split task in the page: units are pending, claimed by a
 * worker or done, with the transitions of `simrun_core::ledger` (and of the
 * python `simrun.ledger`) over a store in memory.
 *
 * The page is the only coordinator of its web workers, so the ledger lives in
 * memory; the done units are also written to the store of the run
 * (`units/done/<i>`), so that a page which resumes the run starts with them.
 * `ledger.test.ts` replays the transitions of the python ledger
 * (`crates/simrun-core/tests/data/parity/ledger.json`).
 */

/** The number of units per state, `LedgerCounts`. */
export interface LedgerCounts {
  pending: number;
  claimed: number;
  done: number;
  total: number;
}

import { reprStr } from "./formats.js";

/** A transition which the ledger refuses, with the message of the python ledger. */
export class LedgerError extends Error {}

function checkWorker(worker: string): void {
  if (worker === "" || worker.includes("@") || worker.includes("/")) {
    throw new LedgerError(`invalid worker id ${reprStr(worker)}`);
  }
}

/** The ledger of `units` units, those of `done` done already. */
export class MemoryLedger {
  readonly total: number;
  private readonly pending = new Set<number>();
  /** The claimed units with their worker. */
  private readonly claimed = new Map<number, string>();
  private readonly done = new Set<number>();
  private readonly beats = new Map<string, number>();
  private candidates: number[] | null = null;
  private position = 0;
  /** The clock of the heartbeats in seconds; the tests set it. */
  now: () => number = () => Date.now() / 1000;

  constructor(units: number, done: Iterable<number> = []) {
    this.total = units;
    for (let i = 0; i < units; i++) this.pending.add(i);
    for (const unit of done) {
      if (this.pending.delete(unit)) this.done.add(unit);
    }
  }

  /**
   * Claims the lowest pending unit for `worker`, null when none is pending.
   *
   * The pending units are listed once and claimed in order; a listing which
   * was passed by released units is listed afresh once.
   */
  claim(worker: string): number | null {
    checkWorker(worker);
    for (const fresh of [this.candidates === null, true]) {
      if (this.candidates === null) {
        this.candidates = [...this.pending].sort((a, b) => a - b);
        this.position = 0;
      }
      const candidates = this.candidates;
      while (this.position < candidates.length) {
        const unit = candidates[this.position++] as number;
        if (this.pending.delete(unit)) {
          this.claimed.set(unit, worker);
          return unit;
        }
        if (this.claimed.get(unit) === worker) return unit;
      }
      this.candidates = null;
      if (fresh) return null;
    }
    return null;
  }

  private take(unit: number, worker: string): void {
    checkWorker(worker);
    if (this.claimed.get(unit) !== worker) throw new LedgerError(`unit ${unit} is not claimed by ${worker}`);
    this.claimed.delete(unit);
  }

  /** Marks a unit claimed by `worker` done. */
  complete(unit: number, worker: string): void {
    this.take(unit, worker);
    this.done.add(unit);
  }

  /** Returns a unit claimed by `worker` to pending. */
  release(unit: number, worker: string): void {
    this.take(unit, worker);
    this.pending.add(unit);
    this.candidates = null;
  }

  /** Frees every unit claimed by `worker`; the units released, sorted. */
  releaseAll(worker: string): number[] {
    checkWorker(worker);
    const released = [...this.claimed].filter(([, w]) => w === worker).map(([unit]) => unit);
    for (const unit of released) this.release(unit, worker);
    return released.sort((a, b) => a - b);
  }

  /** Touches the heartbeat of `worker`. */
  heartbeat(worker: string): void {
    checkWorker(worker);
    this.beats.set(worker, this.now());
  }

  /** Sets the time of the heartbeat of a worker, as an old one; for the tests. */
  setBeat(worker: string, time: number): void {
    this.beats.set(worker, time);
  }

  /**
   * Returns the claims of workers without a recent heartbeat to pending: the
   * heartbeat of `reference` is touched and is "now", the claims of another
   * worker with no heartbeat or one older than `now - staleS` are released.
   */
  releaseStale(staleS: number, reference: string): number[] {
    this.heartbeat(reference);
    const now = this.beats.get(reference) ?? Infinity;
    const released: number[] = [];
    for (const [unit, worker] of [...this.claimed]) {
      if (worker === reference) continue;
      const beat = this.beats.get(worker);
      if (beat !== undefined && beat >= now - staleS) continue;
      this.claimed.delete(unit);
      this.pending.add(unit);
      released.push(unit);
    }
    if (released.length > 0) this.candidates = null;
    return released.sort((a, b) => a - b);
  }

  /** The number of units per state. */
  counts(): LedgerCounts {
    return { pending: this.pending.size, claimed: this.claimed.size, done: this.done.size, total: this.total };
  }

  /** The claimed units by worker, sorted by worker and unit. */
  claims(): Record<string, number[]> {
    const claims: Record<string, number[]> = {};
    for (const [unit, worker] of this.claimed) (claims[worker] ??= []).push(unit);
    const sorted: Record<string, number[]> = {};
    for (const worker of Object.keys(claims).sort()) sorted[worker] = (claims[worker] ?? []).sort((a, b) => a - b);
    return sorted;
  }

  /** Whether every unit is done. */
  isComplete(): boolean {
    return this.done.size === this.total;
  }

  /** The units not done, sorted. */
  missing(): number[] {
    const missing: number[] = [];
    for (let i = 0; i < this.total; i++) if (!this.done.has(i)) missing.push(i);
    return missing;
  }

  /** The done units, sorted. */
  doneUnits(): number[] {
    return [...this.done].sort((a, b) => a - b);
  }
}
