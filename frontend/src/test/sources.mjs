// The sources of the app which the tests read in node, as text. Vitest runs in
// frontend/, the root of the vite project (the `import.meta.url` of a module
// of a test in jsdom is no file).
import { readdirSync, readFileSync } from "node:fs";
import { relative, resolve } from "node:path";

/** A file of frontend/ by its path there, as text. */
export const frontendText = (path) => readFileSync(resolve(process.cwd(), path), "utf8");

/** The sources of the app: every file under src/ whose path relative to src/ `accepts`, with its text. */
export function sources(accepts) {
  const src = resolve(process.cwd(), "src");
  const walk = (dir) =>
    readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
      const path = resolve(dir, entry.name);
      if (entry.isDirectory()) return walk(path);
      const name = relative(src, path);
      return accepts(name) ? [{ path: name, text: readFileSync(path, "utf8") }] : [];
    });
  return walk(src);
}
