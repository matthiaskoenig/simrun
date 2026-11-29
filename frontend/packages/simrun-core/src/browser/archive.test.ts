import { describe, expect, it } from "vitest";
import { untar, unzipNames } from "../../test/archives.mjs";
import { crc32, tar, zip } from "./archive.js";

const encoder = new TextEncoder();
const files = [
  { path: "run.json", data: encoder.encode('{"id": "r"}') },
  { path: "tasks/squares/out/squares/0.json", data: encoder.encode('{"i": 0, "square": 0}') },
  { path: `tasks/squares/out/${"x".repeat(120)}/ü.json`, data: new Uint8Array(1000).fill(7) },
];

describe("the archives of a run", () => {
  it("computes the CRC-32 of the zip format", () => {
    expect(crc32(encoder.encode("123456789"))).toBe(0xcbf43926);
  });

  it("writes a zip which python's zipfile reads", () => {
    const read = unzipNames(zip(files));
    expect(Object.keys(read)).toEqual(files.map((f) => f.path));
    expect(read["run.json"]).toBe('{"id": "r"}');
  });

  it("writes a tar which tar reads, with its directories and a long path", () => {
    const { names, files: extracted } = untar(
      tar(files, new Date(), ["tasks/squares/units/pending"]),
      files.map((f) => f.path),
    );
    expect(names).toContain("tasks/squares/units/pending/");
    for (const file of files) expect(extracted[file.path]).toEqual([...file.data]);
    expect(names).toContain("tasks/squares/out/squares/");
  });
});
