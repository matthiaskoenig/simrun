/**
 * The files of a unit instance in memory, by the paths the module sees
 * (`/out/...`, `/inputs/<port>/...`, `/scratch/...`, `/task/...`): the
 * `MemoryFs` of the unit ABI for the WASI host of `wasi.ts`.
 *
 * A file is an inode which the open descriptors share; a rename moves it under
 * its new name at once, so the write of a temporary file and its rename is
 * atomic, as on a filesystem. The changes since the last `takeChanges` (the
 * files written, created or renamed to, and the paths removed) are what the
 * worker writes to the store of the run after an operation.
 */

/** The errno of WASI preview 1 a failed operation answers. */
export const Errno = {
  SUCCESS: 0,
  ACCES: 2,
  BADF: 8,
  EXIST: 20,
  FAULT: 21,
  INVAL: 28,
  IO: 29,
  ISDIR: 31,
  NOENT: 44,
  NOSYS: 52,
  NOTDIR: 54,
  NOTEMPTY: 55,
  NOTSUP: 58,
  PERM: 63,
  ROFS: 69,
  SPIPE: 70,
  NOTCAPABLE: 76,
} as const;

/** A failed operation of the filesystem, with its errno. */
export class FsError extends Error {
  readonly errno: number;
  constructor(errno: number, message = `errno ${errno}`) {
    super(message);
    this.errno = errno;
  }
}

/** A file: its bytes (a buffer of at least `size` bytes) and its times in nanoseconds. */
export interface FileNode {
  kind: "file";
  ino: number;
  data: Uint8Array;
  size: number;
  mtime: bigint;
}

/** A directory. */
export interface DirNode {
  kind: "dir";
  ino: number;
  mtime: bigint;
}

export type FsNode = FileNode | DirNode;

/** The changes of the files since the last call: the files written (with their bytes) and the paths removed. */
export interface FsChanges {
  written: [path: string, data: Uint8Array][];
  removed: string[];
}

/** The normalized absolute form of a path, without `.`, `..` is refused. */
export function normalize(path: string): string {
  const parts: string[] = [];
  for (const part of path.split("/")) {
    if (part === "" || part === ".") continue;
    if (part === "..") {
      if (parts.length === 0) throw new FsError(Errno.NOTCAPABLE, `${path} leaves the root`);
      parts.pop();
      continue;
    }
    parts.push(part);
  }
  return `/${parts.join("/")}`;
}

/** The directory of a path, `/` for a name at the root. */
export function parent(path: string): string {
  const at = path.lastIndexOf("/");
  return at <= 0 ? "/" : path.slice(0, at);
}

const now = (): bigint => BigInt(Math.floor((performance.timeOrigin + performance.now()) * 1e6));

/** The files of an instance. */
export class MemFs {
  private readonly nodes = new Map<string, FsNode>();
  private readonly changed = new Set<string>();
  private readonly removedPaths = new Set<string>();
  // the files the store has: preloaded, or written by a change taken
  private readonly persisted = new Set<string>();
  private nextIno = 1;

  constructor() {
    this.nodes.set("/", { kind: "dir", ino: this.nextIno++, mtime: now() });
  }

  /** The node of a path, undefined when there is none. */
  get(path: string): FsNode | undefined {
    return this.nodes.get(path);
  }

  private dirOf(path: string): DirNode {
    const dir = this.nodes.get(parent(path));
    if (dir === undefined) throw new FsError(Errno.NOENT, `${parent(path)} does not exist`);
    if (dir.kind !== "dir") throw new FsError(Errno.NOTDIR, `${parent(path)} is no directory`);
    return dir;
  }

  private mark(path: string): void {
    this.changed.add(path);
    this.removedPaths.delete(path);
  }

  private markRemoved(path: string): void {
    this.changed.delete(path);
    this.removedPaths.add(path);
  }

  /** Creates a directory whose parent exists. */
  mkdir(path: string): void {
    this.dirOf(path);
    if (this.nodes.has(path)) throw new FsError(Errno.EXIST, `${path} exists`);
    this.nodes.set(path, { kind: "dir", ino: this.nextIno++, mtime: now() });
  }

  /** Creates a directory and its parents, the host's preparation of the preopens. */
  mkdirs(path: string): void {
    if (path === "/") return;
    const node = this.nodes.get(path);
    if (node?.kind === "dir") return;
    if (node) throw new FsError(Errno.NOTDIR, `${path} is a file`);
    this.mkdirs(parent(path));
    this.nodes.set(path, { kind: "dir", ino: this.nextIno++, mtime: now() });
  }

  /** The names in a directory, sorted. */
  list(path: string): string[] {
    const dir = this.nodes.get(path);
    if (dir === undefined) throw new FsError(Errno.NOENT, `${path} does not exist`);
    if (dir.kind !== "dir") throw new FsError(Errno.NOTDIR, `${path} is no directory`);
    const prefix = path === "/" ? "/" : `${path}/`;
    const names: string[] = [];
    for (const key of this.nodes.keys()) {
      if (key.startsWith(prefix) && key !== path && !key.slice(prefix.length).includes("/")) names.push(key.slice(prefix.length));
    }
    return names.sort();
  }

  /** The file of a path, created empty when `create` and it does not exist. */
  file(path: string, create: boolean, exclusive = false): FileNode {
    const node = this.nodes.get(path);
    if (node !== undefined) {
      if (exclusive) throw new FsError(Errno.EXIST, `${path} exists`);
      if (node.kind !== "file") throw new FsError(Errno.ISDIR, `${path} is a directory`);
      return node;
    }
    if (!create) throw new FsError(Errno.NOENT, `${path} does not exist`);
    this.dirOf(path);
    const file: FileNode = { kind: "file", ino: this.nextIno++, data: new Uint8Array(0), size: 0, mtime: now() };
    this.nodes.set(path, file);
    this.mark(path);
    return file;
  }

  /** Writes `bytes` at `offset` of a file, growing it. */
  write(path: string, file: FileNode, offset: number, bytes: Uint8Array): void {
    const end = offset + bytes.length;
    if (end > file.data.length) {
      const grown = new Uint8Array(Math.max(end, file.data.length * 2, 64));
      grown.set(file.data.subarray(0, file.size));
      file.data = grown;
    }
    file.data.set(bytes, offset);
    file.size = Math.max(file.size, end);
    file.mtime = now();
    if (this.nodes.get(path) === file) this.mark(path);
  }

  /** Sets the size of a file. */
  truncate(path: string, file: FileNode, size: number): void {
    if (size > file.data.length) {
      const grown = new Uint8Array(size);
      grown.set(file.data.subarray(0, file.size));
      file.data = grown;
    } else if (size > file.size) file.data.fill(0, file.size, size);
    file.size = size;
    file.mtime = now();
    if (this.nodes.get(path) === file) this.mark(path);
  }

  /** The bytes of a file. */
  read(path: string): Uint8Array {
    const node = this.file(path, false);
    return node.data.subarray(0, node.size);
  }

  /** Puts a file with its parents, the host's preload (not a change). */
  put(path: string, bytes: Uint8Array): void {
    this.mkdirs(parent(path));
    this.nodes.set(path, { kind: "file", ino: this.nextIno++, data: bytes, size: bytes.length, mtime: now() });
    this.persisted.add(path);
  }

  /** Renames a file or a directory, replacing a file or an empty directory of the target name. */
  rename(from: string, to: string): void {
    const node = this.nodes.get(from);
    if (node === undefined) throw new FsError(Errno.NOENT, `${from} does not exist`);
    if (from === to) return;
    this.dirOf(to);
    const target = this.nodes.get(to);
    if (target !== undefined) {
      if (node.kind === "file" && target.kind === "dir") throw new FsError(Errno.ISDIR, `${to} is a directory`);
      if (node.kind === "dir" && target.kind === "file") throw new FsError(Errno.NOTDIR, `${to} is a file`);
      if (target.kind === "dir" && this.list(to).length > 0) throw new FsError(Errno.NOTEMPTY, `${to} is not empty`);
    }
    if (node.kind === "dir" && to.startsWith(`${from}/`)) throw new FsError(Errno.INVAL, `${to} is inside ${from}`);
    const moved: [string, FsNode][] = [];
    for (const [key, value] of this.nodes) {
      if (key === from || key.startsWith(`${from}/`)) moved.push([key, value]);
    }
    for (const [key] of moved) {
      this.nodes.delete(key);
      if (this.nodes.get(key) === undefined) this.markRemoved(key);
    }
    for (const [key, value] of moved) {
      const renamed = to + key.slice(from.length);
      this.nodes.set(renamed, value);
      if (value.kind === "file") this.mark(renamed);
      else this.removedPaths.delete(renamed);
    }
  }

  /** Removes a file. */
  unlink(path: string): void {
    const node = this.nodes.get(path);
    if (node === undefined) throw new FsError(Errno.NOENT, `${path} does not exist`);
    if (node.kind === "dir") throw new FsError(Errno.ISDIR, `${path} is a directory`);
    this.nodes.delete(path);
    this.markRemoved(path);
  }

  /** Removes an empty directory. */
  rmdir(path: string): void {
    const node = this.nodes.get(path);
    if (node === undefined) throw new FsError(Errno.NOENT, `${path} does not exist`);
    if (node.kind !== "dir") throw new FsError(Errno.NOTDIR, `${path} is no directory`);
    if (this.list(path).length > 0) throw new FsError(Errno.NOTEMPTY, `${path} is not empty`);
    this.nodes.delete(path);
  }

  /** Every file below a directory, with its path. */
  files(below = "/"): [string, Uint8Array][] {
    const prefix = below === "/" ? "/" : `${below}/`;
    const files: [string, Uint8Array][] = [];
    for (const [key, node] of this.nodes) {
      if (node.kind === "file" && key.startsWith(prefix)) files.push([key, node.data.subarray(0, node.size)]);
    }
    return files.sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
  }

  /**
   * The changes below the directories `below` since the last call, which it
   * forgets: the files which exist with their bytes (copies), and the paths
   * of the store which were removed. A temporary file which was renamed away
   * is neither.
   */
  takeChanges(below: string[]): FsChanges {
    const inside = (path: string) => below.some((dir) => path.startsWith(`${dir}/`));
    const written: [string, Uint8Array][] = [];
    for (const path of [...this.changed].sort()) {
      const node = this.nodes.get(path);
      if (node?.kind === "file" && inside(path)) {
        written.push([path, node.data.slice(0, node.size)]);
        this.persisted.add(path);
      }
    }
    const removed = [...this.removedPaths].filter((path) => inside(path) && !this.nodes.has(path) && this.persisted.has(path)).sort();
    for (const path of removed) this.persisted.delete(path);
    this.changed.clear();
    this.removedPaths.clear();
    return { written, removed };
  }
}
