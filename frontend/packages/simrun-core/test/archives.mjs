// The archives of the browser backend read by the tools of the system, in
// node: python's zipfile and tar.
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

function inTemporary(f) {
  const dir = mkdtempSync(join(tmpdir(), "simrun-archive-"));
  try {
    return f(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

export const unzipNames = (bytes) =>
  inTemporary((dir) => {
    writeFileSync(join(dir, "run.zip"), bytes);
    const script = "import json, sys, zipfile; z = zipfile.ZipFile(sys.argv[1]); assert z.testzip() is None; print(json.dumps({n: z.read(n).decode('latin-1') for n in z.namelist()}))";
    return JSON.parse(execFileSync("python3", ["-c", script, join(dir, "run.zip")], { encoding: "utf8" }));
  });

export const untar = (bytes, paths) =>
  inTemporary((dir) => {
    writeFileSync(join(dir, "run.tar"), bytes);
    execFileSync("tar", ["-xf", join(dir, "run.tar"), "-C", dir]);
    const names = execFileSync("tar", ["-tf", join(dir, "run.tar")], { encoding: "utf8" }).trim().split("\n");
    return { names, files: Object.fromEntries(paths.map((p) => [p, [...readFileSync(join(dir, p))]])) };
  });
