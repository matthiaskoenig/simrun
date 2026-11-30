/**
 * The store of the browser backend: the runs of the page with the layout of
 * the store of a service (`runs/<id>/run.json`, `runs/<id>/tasks/<task>/...`,
 * see `simrun_core::store`), in the origin private file system (OPFS) of the
 * browser, or in memory where the browser has none (then the runs end with the
 * page).
 *
 * Paths are relative to the root of the store, `/` separated. A write is
 * atomic: `createWritable` commits a file when it is closed, and a worker,
 * which has the faster synchronous access, writes a temporary file and moves
 * it into place. The parents of a file are created with it.
 */

/** An entry of a directory. */
export interface Entry {
  name: string;
  kind: "file" | "dir";
}

/** A file below a directory, its path relative to it. */
export interface StoredFile {
  path: string;
  size: number;
}

/** The store of the runs. */
export interface Store {
  /** `opfs` (kept by the browser) or `memory` (gone with the page). */
  readonly kind: "opfs" | "memory";
  /** The bytes of a file, null when there is none. */
  read(path: string): Promise<Uint8Array | null>;
  /** Writes a file atomically, its directories with it. */
  write(path: string, data: Uint8Array | string): Promise<void>;
  /** The entries of a directory, sorted by name; none for a directory which does not exist. */
  list(dir: string): Promise<Entry[]>;
  /** Removes a file or a directory with what it holds; nothing for a path which does not exist. */
  remove(path: string): Promise<void>;
  /** Every file below a directory, sorted by path. */
  walk(dir: string): Promise<StoredFile[]>;
  /** The bytes of every file below a directory but those `skip` names, by path relative to it, read in parallel. */
  readAll(dir: string, skip?: (path: string) => boolean): Promise<[path: string, data: Uint8Array][]>;
}

const encoder = new TextEncoder();
const decoder = new TextDecoder();

const bytesOf = (data: Uint8Array | string): Uint8Array => (typeof data === "string" ? encoder.encode(data) : data);

function split(path: string): string[] {
  return path.split("/").filter((part) => part !== "" && part !== ".");
}

/** The text of a file, null when there is none. */
export async function readText(store: Store, path: string): Promise<string | null> {
  const bytes = await store.read(path);
  return bytes === null ? null : decoder.decode(bytes);
}

/** The store in memory. */
export class MemoryStore implements Store {
  readonly kind = "memory" as const;
  private readonly files = new Map<string, Uint8Array>();

  async read(path: string): Promise<Uint8Array | null> {
    return this.files.get(split(path).join("/")) ?? null;
  }

  async write(path: string, data: Uint8Array | string): Promise<void> {
    this.files.set(split(path).join("/"), bytesOf(data).slice());
  }

  async list(dir: string): Promise<Entry[]> {
    const prefix = split(dir).join("/");
    const start = prefix === "" ? "" : `${prefix}/`;
    const entries = new Map<string, Entry>();
    for (const key of this.files.keys()) {
      if (!key.startsWith(start)) continue;
      const rest = key.slice(start.length).split("/");
      const name = rest[0] as string;
      entries.set(name, { name, kind: rest.length > 1 ? "dir" : "file" });
    }
    return [...entries.values()].sort((a, b) => (a.name < b.name ? -1 : 1));
  }

  async remove(path: string): Promise<void> {
    const key = split(path).join("/");
    for (const name of [...this.files.keys()]) {
      if (name === key || name.startsWith(`${key}/`)) this.files.delete(name);
    }
  }

  async walk(dir: string): Promise<StoredFile[]> {
    const prefix = split(dir).join("/");
    const start = prefix === "" ? "" : `${prefix}/`;
    return [...this.files]
      .filter(([key]) => key.startsWith(start))
      .map(([key, data]) => ({ path: key.slice(start.length), size: data.length }))
      .sort((a, b) => (a.path < b.path ? -1 : 1));
  }

  async readAll(dir: string, skip: (path: string) => boolean = () => false): Promise<[string, Uint8Array][]> {
    const prefix = split(dir).join("/");
    const start = prefix === "" ? "" : `${prefix}/`;
    return [...this.files]
      .filter(([key]) => key.startsWith(start) && !skip(key.slice(start.length)))
      .map(([key, data]): [string, Uint8Array] => [key.slice(start.length), data.slice()])
      .sort(([a], [b]) => (a < b ? -1 : 1));
  }
}

// a dedicated worker of a browser which moves files of OPFS: the synchronous access of its files
const SYNC_ACCESS =
  typeof FileSystemFileHandle !== "undefined" &&
  "createSyncAccessHandle" in FileSystemFileHandle.prototype &&
  typeof FileSystemHandle !== "undefined" &&
  "move" in FileSystemHandle.prototype;

type SyncHandle = {
  write(data: Uint8Array, options?: { at: number }): number;
  truncate(size: number): void;
  flush(): void;
  close(): void;
};

/** The store in the origin private file system, below a directory of it. */
export class OpfsStore implements Store {
  readonly kind = "opfs" as const;
  private readonly root: FileSystemDirectoryHandle;
  private readonly dirs = new Map<string, Promise<FileSystemDirectoryHandle>>();

  constructor(root: FileSystemDirectoryHandle) {
    this.root = root;
  }

  /** The store below the directory `name` of the origin private file system; null where the browser has none or refuses it. */
  static async open(name = "simrun"): Promise<OpfsStore | null> {
    try {
      const storage = globalThis.navigator?.storage;
      if (storage?.getDirectory === undefined) return null;
      const top = await storage.getDirectory();
      const root = await top.getDirectoryHandle(name, { create: true });
      const store = new OpfsStore(root);
      // a browser which lists OPFS but cannot write it (private windows of some) is none
      await store.write(".probe", "");
      return store;
    } catch {
      return null;
    }
  }

  private dir(parts: string[], create: boolean): Promise<FileSystemDirectoryHandle> {
    const key = parts.join("/");
    if (parts.length === 0) return Promise.resolve(this.root);
    const cached = this.dirs.get(key);
    if (cached !== undefined) return cached;
    const handle = this.dir(parts.slice(0, -1), create).then((up) => up.getDirectoryHandle(parts[parts.length - 1] as string, { create }));
    // a lookup which failed (no such directory) is not kept
    this.dirs.set(key, handle);
    handle.catch(() => {
      if (this.dirs.get(key) === handle) this.dirs.delete(key);
    });
    return handle;
  }

  async read(path: string): Promise<Uint8Array | null> {
    const parts = split(path);
    try {
      const dir = await this.dir(parts.slice(0, -1), false);
      const file = await (await dir.getFileHandle(parts[parts.length - 1] as string)).getFile();
      return new Uint8Array(await file.arrayBuffer());
    } catch {
      return null;
    }
  }

  async write(path: string, data: Uint8Array | string): Promise<void> {
    const parts = split(path);
    const dir = await this.dir(parts.slice(0, -1), true);
    const name = parts[parts.length - 1] as string;
    const bytes = bytesOf(data);
    if (bytes.length === 0) {
      // an empty file (a mark of the ledger) is whole as soon as it exists
      const handle = await dir.getFileHandle(name, { create: true });
      if ((await handle.getFile()).size === 0) return;
    }
    if (SYNC_ACCESS) {
      // a worker: a temporary file written synchronously and moved into place,
      // many times faster than a writable stream
      const temporary = await dir.getFileHandle(`.${name}.${crypto.randomUUID()}`, { create: true });
      const access = await (temporary as unknown as { createSyncAccessHandle(): Promise<SyncHandle> }).createSyncAccessHandle();
      try {
        // no flush: the file is closed before it is moved, and a write which a crash lost is redone with its unit
        access.write(bytes, { at: 0 });
      } finally {
        access.close();
      }
      await (temporary as unknown as { move(dir: FileSystemDirectoryHandle, name: string): Promise<void> }).move(dir, name);
      return;
    }
    // the page: committed atomically when it is closed
    const writable = await (await dir.getFileHandle(name, { create: true })).createWritable();
    await writable.write(bytes as Uint8Array<ArrayBuffer>);
    await writable.close();
  }

  async list(dir: string): Promise<Entry[]> {
    let handle: FileSystemDirectoryHandle;
    try {
      handle = await this.dir(split(dir), false);
    } catch {
      return [];
    }
    const entries: Entry[] = [];
    for await (const [name, child] of (handle as unknown as { entries(): AsyncIterable<[string, FileSystemHandle]> }).entries()) {
      entries.push({ name, kind: child.kind === "directory" ? "dir" : "file" });
    }
    return entries.sort((a, b) => (a.name < b.name ? -1 : 1));
  }

  async remove(path: string): Promise<void> {
    const parts = split(path);
    if (parts.length === 0) return;
    try {
      const dir = await this.dir(parts.slice(0, -1), false);
      await dir.removeEntry(parts[parts.length - 1] as string, { recursive: true });
    } catch {
      // nothing to remove
    }
    const key = parts.join("/");
    for (const cached of [...this.dirs.keys()]) {
      if (cached === key || cached.startsWith(`${key}/`)) this.dirs.delete(cached);
    }
  }

  /** The file handles below a directory, by path relative to it; none for a directory which does not exist. */
  private async handles(dir: string): Promise<[string, FileSystemFileHandle][]> {
    const found: [string, FileSystemFileHandle][] = [];
    const visit = async (handle: FileSystemDirectoryHandle, prefix: string): Promise<void> => {
      const below: Promise<void>[] = [];
      for await (const [name, child] of (handle as unknown as { entries(): AsyncIterable<[string, FileSystemHandle]> }).entries()) {
        if (child.kind === "directory") below.push(visit(child as FileSystemDirectoryHandle, `${prefix}${name}/`));
        else found.push([`${prefix}${name}`, child as FileSystemFileHandle]);
      }
      await Promise.all(below);
    };
    try {
      await visit(await this.dir(split(dir), false), "");
    } catch {
      return [];
    }
    return found.sort(([a], [b]) => (a < b ? -1 : 1));
  }

  async walk(dir: string): Promise<StoredFile[]> {
    const handles = await this.handles(dir);
    const sizes = await Promise.all(handles.map(async ([, handle]) => (await handle.getFile()).size));
    return handles.map(([path], i) => ({ path, size: sizes[i] as number }));
  }

  async readAll(dir: string, skip: (path: string) => boolean = () => false): Promise<[string, Uint8Array][]> {
    const handles = (await this.handles(dir)).filter(([path]) => !skip(path));
    return Promise.all(handles.map(async ([path, handle]): Promise<[string, Uint8Array]> => [path, new Uint8Array(await (await handle.getFile()).arrayBuffer())]));
  }
}
