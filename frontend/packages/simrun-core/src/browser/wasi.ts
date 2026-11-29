/**
 * A host of WASI preview 1 for the unit modules of `simrun.unit/1` in a page
 * (a web worker) or in node, over the files of `memfs.ts`.
 *
 * It provides what a unit may use and nothing more: the preopens `/out`,
 * `/inputs/<port>` (read only), `/scratch` and `/task`, the clocks, random
 * numbers, sleeping (`poll_oneoff` on a clock) and the standard output and
 * error, which go to the log of the task. There are no arguments, no
 * environment and no sockets; a function a module imports which is not
 * provided answers `NOSYS`. The design and the rules are those of the host of
 * the harness (`crates/simrun-exec/src/carrier/wasm.rs`, wasmtime), see
 * `docs/unit-abi.md`.
 */
import { Errno, FsError, MemFs, normalize, type FileNode } from "./memfs.js";

/** A preopened directory: the path a module sees and whether it may write. */
export interface Preopen {
  path: string;
  writable: boolean;
}

/** What the host needs of its page. */
export interface WasiOptions {
  fs: MemFs;
  preopens: Preopen[];
  /** A line the module wrote to its standard output or error. */
  log: (stream: "stdout" | "stderr", line: string) => void;
  /** Blocks for `ms` milliseconds (`Atomics.wait` in a worker, a busy wait without). */
  sleep?: (ms: number) => void;
}

/** The module ended itself with `proc_exit`. */
export class WasiExit extends Error {
  readonly code: number;
  constructor(code: number) {
    super(`the module exited with ${code}`);
    this.code = code;
  }
}

const FILETYPE = { UNKNOWN: 0, CHARACTER_DEVICE: 2, DIRECTORY: 3, REGULAR_FILE: 4 } as const;
const OFLAGS = { CREAT: 1, DIRECTORY: 2, EXCL: 4, TRUNC: 8 } as const;
const FDFLAGS = { APPEND: 1 } as const;
// the rights of a descriptor: every right; a read-only preopen loses the writing ones
const RIGHTS_ALL = (1n << 30n) - 1n;
const RIGHT_FD_WRITE = 1n << 6n;
const WRITING_RIGHTS =
  RIGHT_FD_WRITE |
  (1n << 4n) | // fd_sync
  (1n << 0n) | // fd_datasync
  (1n << 8n) | // fd_allocate
  (1n << 9n) | // path_create_directory
  (1n << 10n) | // path_create_file
  (1n << 16n) | // path_rename_source
  (1n << 17n) | // path_rename_target
  (1n << 19n) | // path_filestat_set_size
  (1n << 22n) | // fd_filestat_set_size
  (1n << 25n) | // path_remove_directory
  (1n << 26n); // path_unlink_file

interface Descriptor {
  path: string;
  kind: "dir" | "file" | "stdio";
  writable: boolean;
  append: boolean;
  /** The preopen it is below, whose root a path may not leave. */
  root: string;
  file?: FileNode;
  position: number;
  /** The name of a preopen, for `fd_prestat_dir_name`. */
  preopen?: string;
}

const encoder = new TextEncoder();
const decoder = new TextDecoder();

function busyWait(ms: number): void {
  const end = performance.now() + ms;
  while (performance.now() < end) {
    // a page without SharedArrayBuffer cannot block otherwise
  }
}

/** A sleep which blocks the thread: `Atomics.wait` where it is allowed (a worker of an isolated page, node), else a busy wait. */
export function blockingSleep(): (ms: number) => void {
  try {
    const cell = new Int32Array(new SharedArrayBuffer(4));
    Atomics.wait(cell, 0, 0, 0);
    return (ms) => {
      Atomics.wait(cell, 0, 0, ms);
    };
  } catch {
    return busyWait;
  }
}

/** The host of one instance. */
export class Wasi {
  private memory: WebAssembly.Memory | null = null;
  private readonly fds = new Map<number, Descriptor>();
  private nextFd: number;
  private readonly lines: Record<"stdout" | "stderr", string> = { stdout: "", stderr: "" };
  private readonly options: WasiOptions;
  private readonly sleep: (ms: number) => void;

  constructor(options: WasiOptions) {
    this.options = options;
    this.sleep = options.sleep ?? blockingSleep();
    this.fds.set(0, { path: "", kind: "stdio", writable: false, append: false, root: "/", position: 0 });
    this.fds.set(1, { path: "stdout", kind: "stdio", writable: true, append: true, root: "/", position: 0 });
    this.fds.set(2, { path: "stderr", kind: "stdio", writable: true, append: true, root: "/", position: 0 });
    let fd = 3;
    for (const preopen of options.preopens) {
      const path = normalize(preopen.path);
      options.fs.mkdirs(path);
      this.fds.set(fd++, { path, kind: "dir", writable: preopen.writable, append: false, root: path, position: 0, preopen: path });
    }
    this.nextFd = fd;
  }

  /** The memory of the instance, which the functions read and write. */
  bind(memory: WebAssembly.Memory): void {
    this.memory = memory;
  }

  /** Writes what is left of the lines of the standard output and error to the log. */
  flush(): void {
    for (const stream of ["stdout", "stderr"] as const) {
      if (this.lines[stream] !== "") this.options.log(stream, this.lines[stream]);
      this.lines[stream] = "";
    }
  }

  private view(): DataView {
    if (this.memory === null) throw new Error("the memory of the module is not bound");
    return new DataView(this.memory.buffer);
  }

  private bytes(ptr: number, len: number): Uint8Array {
    if (this.memory === null) throw new Error("the memory of the module is not bound");
    return new Uint8Array(this.memory.buffer, ptr, len);
  }

  private text(ptr: number, len: number): string {
    return decoder.decode(this.bytes(ptr, len));
  }

  private descriptor(fd: number): Descriptor {
    const descriptor = this.fds.get(fd);
    if (descriptor === undefined) throw new FsError(Errno.BADF);
    return descriptor;
  }

  /** The path of a name relative to a directory descriptor, which may not leave its preopen. */
  private resolve(fd: number, name: string): { path: string; dir: Descriptor } {
    const dir = this.descriptor(fd);
    if (dir.kind !== "dir") throw new FsError(Errno.NOTDIR);
    if (name.startsWith("/")) throw new FsError(Errno.NOTCAPABLE);
    const path = normalize(`${dir.path}/${name}`);
    if (path !== dir.root && !path.startsWith(`${dir.root}/`)) throw new FsError(Errno.NOTCAPABLE);
    return { path, dir };
  }

  private writeLog(stream: "stdout" | "stderr", bytes: Uint8Array): void {
    const text = this.lines[stream] + decoder.decode(bytes, { stream: true });
    const lines = text.split("\n");
    this.lines[stream] = lines.pop() ?? "";
    for (const line of lines) this.options.log(stream, line);
  }

  private filestat(ptr: number, node: { ino: number; kind: string; size: number; mtime: bigint }): void {
    const view = this.view();
    view.setBigUint64(ptr, 0n, true); // dev
    view.setBigUint64(ptr + 8, BigInt(node.ino), true);
    view.setUint8(ptr + 16, node.kind === "dir" ? FILETYPE.DIRECTORY : node.kind === "file" ? FILETYPE.REGULAR_FILE : FILETYPE.CHARACTER_DEVICE);
    view.setBigUint64(ptr + 24, 1n, true); // nlink
    view.setBigUint64(ptr + 32, BigInt(node.size), true);
    view.setBigUint64(ptr + 40, node.mtime, true);
    view.setBigUint64(ptr + 48, node.mtime, true);
    view.setBigUint64(ptr + 56, node.mtime, true);
  }

  private iovecs(ptr: number, count: number): Uint8Array[] {
    const view = this.view();
    const buffers: Uint8Array[] = [];
    for (let i = 0; i < count; i++) {
      const base = view.getUint32(ptr + i * 8, true);
      const len = view.getUint32(ptr + i * 8 + 4, true);
      buffers.push(this.bytes(base, len));
    }
    return buffers;
  }

  private readInto(descriptor: Descriptor, buffers: Uint8Array[], offset: number): number {
    const file = descriptor.file;
    if (file === undefined) return 0;
    let read = 0;
    for (const buffer of buffers) {
      const start = offset + read;
      if (start >= file.size) break;
      const n = Math.min(buffer.length, file.size - start);
      buffer.set(file.data.subarray(start, start + n));
      read += n;
      if (n < buffer.length) break;
    }
    return read;
  }

  private writeFrom(descriptor: Descriptor, buffers: Uint8Array[], offset: number): number {
    const file = descriptor.file;
    if (file === undefined) throw new FsError(Errno.BADF);
    if (!descriptor.writable) throw new FsError(Errno.BADF);
    let written = 0;
    for (const buffer of buffers) {
      this.options.fs.write(descriptor.path, file, offset + written, buffer.slice());
      written += buffer.length;
    }
    return written;
  }

  private call(f: () => number | void): number {
    try {
      return f() ?? Errno.SUCCESS;
    } catch (error) {
      if (error instanceof FsError) return error.errno;
      throw error;
    }
  }

  /** The functions of `wasi_snapshot_preview1`. */
  functions(): Record<string, (...args: never[]) => number | void> {
    const fs = this.options.fs;
    const f = {
      args_get: () => Errno.SUCCESS,
      args_sizes_get: (argc: number, size: number) =>
        this.call(() => {
          this.view().setUint32(argc, 0, true);
          this.view().setUint32(size, 0, true);
        }),
      environ_get: () => Errno.SUCCESS,
      environ_sizes_get: (count: number, size: number) =>
        this.call(() => {
          this.view().setUint32(count, 0, true);
          this.view().setUint32(size, 0, true);
        }),
      clock_res_get: (_id: number, ptr: number) =>
        this.call(() => {
          this.view().setBigUint64(ptr, 1000n, true);
        }),
      clock_time_get: (id: number, _precision: bigint, ptr: number) =>
        this.call(() => {
          const ns = id === 0 ? BigInt(Math.round((performance.timeOrigin + performance.now()) * 1e6)) : BigInt(Math.round(performance.now() * 1e6));
          this.view().setBigUint64(ptr, ns, true);
        }),
      fd_advise: () => Errno.SUCCESS,
      fd_allocate: (fd: number, offset: bigint, len: bigint) =>
        this.call(() => {
          const d = this.descriptor(fd);
          if (d.file === undefined) throw new FsError(Errno.BADF);
          const end = Number(offset + len);
          if (end > d.file.size) fs.truncate(d.path, d.file, end);
        }),
      fd_close: (fd: number) =>
        this.call(() => {
          const d = this.descriptor(fd);
          if (d.preopen !== undefined || fd < 3) throw new FsError(Errno.BADF);
          this.fds.delete(fd);
        }),
      fd_datasync: (fd: number) => this.call(() => void this.descriptor(fd)),
      fd_sync: (fd: number) => this.call(() => void this.descriptor(fd)),
      fd_fdstat_get: (fd: number, ptr: number) =>
        this.call(() => {
          const d = this.descriptor(fd);
          const view = this.view();
          view.setUint8(ptr, d.kind === "dir" ? FILETYPE.DIRECTORY : d.kind === "file" ? FILETYPE.REGULAR_FILE : FILETYPE.CHARACTER_DEVICE);
          view.setUint16(ptr + 2, d.append ? FDFLAGS.APPEND : 0, true);
          const rights = d.writable ? RIGHTS_ALL : RIGHTS_ALL & ~WRITING_RIGHTS;
          view.setBigUint64(ptr + 8, rights, true);
          view.setBigUint64(ptr + 16, rights, true);
        }),
      fd_fdstat_set_flags: (fd: number, flags: number) =>
        this.call(() => {
          this.descriptor(fd).append = (flags & FDFLAGS.APPEND) !== 0;
        }),
      fd_fdstat_set_rights: () => Errno.SUCCESS,
      fd_filestat_get: (fd: number, ptr: number) =>
        this.call(() => {
          const d = this.descriptor(fd);
          if (d.kind === "stdio") this.filestat(ptr, { ino: 0, kind: "stdio", size: 0, mtime: 0n });
          else {
            const node = d.file ?? fs.get(d.path);
            if (node === undefined) throw new FsError(Errno.NOENT);
            this.filestat(ptr, { ino: node.ino, kind: node.kind, size: node.kind === "file" ? node.size : 0, mtime: node.mtime });
          }
        }),
      fd_filestat_set_size: (fd: number, size: bigint) =>
        this.call(() => {
          const d = this.descriptor(fd);
          if (d.file === undefined || !d.writable) throw new FsError(Errno.BADF);
          fs.truncate(d.path, d.file, Number(size));
        }),
      fd_filestat_set_times: () => Errno.SUCCESS,
      fd_pread: (fd: number, iovs: number, count: number, offset: bigint, nread: number) =>
        this.call(() => {
          const d = this.descriptor(fd);
          if (d.kind !== "file") throw new FsError(d.kind === "dir" ? Errno.ISDIR : Errno.SPIPE);
          this.view().setUint32(nread, this.readInto(d, this.iovecs(iovs, count), Number(offset)), true);
        }),
      fd_pwrite: (fd: number, iovs: number, count: number, offset: bigint, nwritten: number) =>
        this.call(() => {
          const d = this.descriptor(fd);
          if (d.kind !== "file") throw new FsError(d.kind === "dir" ? Errno.ISDIR : Errno.SPIPE);
          this.view().setUint32(nwritten, this.writeFrom(d, this.iovecs(iovs, count), Number(offset)), true);
        }),
      fd_prestat_get: (fd: number, ptr: number) =>
        this.call(() => {
          const d = this.fds.get(fd);
          if (d?.preopen === undefined) throw new FsError(Errno.BADF);
          this.view().setUint8(ptr, 0);
          this.view().setUint32(ptr + 4, encoder.encode(d.preopen).length, true);
        }),
      fd_prestat_dir_name: (fd: number, ptr: number, len: number) =>
        this.call(() => {
          const d = this.fds.get(fd);
          if (d?.preopen === undefined) throw new FsError(Errno.BADF);
          const name = encoder.encode(d.preopen);
          this.bytes(ptr, Math.min(len, name.length)).set(name.subarray(0, len));
        }),
      fd_read: (fd: number, iovs: number, count: number, nread: number) =>
        this.call(() => {
          const d = this.descriptor(fd);
          if (d.kind === "dir") throw new FsError(Errno.ISDIR);
          const read = d.kind === "stdio" ? 0 : this.readInto(d, this.iovecs(iovs, count), d.position);
          d.position += read;
          this.view().setUint32(nread, read, true);
        }),
      fd_readdir: (fd: number, buf: number, len: number, cookie: bigint, used: number) =>
        this.call(() => {
          const d = this.descriptor(fd);
          if (d.kind !== "dir") throw new FsError(Errno.NOTDIR);
          const names = [".", "..", ...fs.list(d.path)];
          const out = this.bytes(buf, len);
          let at = 0;
          for (let i = Number(cookie); i < names.length && at < len; i++) {
            const name = encoder.encode(names[i]);
            const child = i < 2 ? undefined : fs.get(`${d.path === "/" ? "" : d.path}/${names[i]}`);
            const entry = new Uint8Array(24 + name.length);
            const view = new DataView(entry.buffer);
            view.setBigUint64(0, BigInt(i + 1), true);
            view.setBigUint64(8, BigInt(child?.ino ?? 0), true);
            view.setUint32(16, name.length, true);
            view.setUint8(20, i < 2 || child?.kind === "dir" ? FILETYPE.DIRECTORY : FILETYPE.REGULAR_FILE);
            entry.set(name, 24);
            const n = Math.min(entry.length, len - at);
            out.set(entry.subarray(0, n), at);
            at += n;
          }
          this.view().setUint32(used, at, true);
        }),
      fd_renumber: (from: number, to: number) =>
        this.call(() => {
          const d = this.descriptor(from);
          if (this.fds.get(to)?.preopen !== undefined || to < 3) throw new FsError(Errno.BADF);
          this.fds.set(to, d);
          this.fds.delete(from);
        }),
      fd_seek: (fd: number, offset: bigint, whence: number, ptr: number) =>
        this.call(() => {
          const d = this.descriptor(fd);
          if (d.kind !== "file" || d.file === undefined) throw new FsError(d.kind === "dir" ? Errno.ISDIR : Errno.SPIPE);
          const base = whence === 0 ? 0 : whence === 1 ? d.position : whence === 2 ? d.file.size : NaN;
          const position = base + Number(offset);
          if (!(position >= 0)) throw new FsError(Errno.INVAL);
          d.position = position;
          this.view().setBigUint64(ptr, BigInt(position), true);
        }),
      fd_tell: (fd: number, ptr: number) =>
        this.call(() => {
          this.view().setBigUint64(ptr, BigInt(this.descriptor(fd).position), true);
        }),
      fd_write: (fd: number, iovs: number, count: number, nwritten: number) =>
        this.call(() => {
          const d = this.descriptor(fd);
          const buffers = this.iovecs(iovs, count);
          let written = 0;
          if (d.kind === "stdio") {
            if (!d.writable) throw new FsError(Errno.BADF);
            for (const buffer of buffers) {
              this.writeLog(d.path as "stdout" | "stderr", buffer);
              written += buffer.length;
            }
          } else if (d.kind === "dir") throw new FsError(Errno.ISDIR);
          else {
            if (d.append && d.file !== undefined) d.position = d.file.size;
            written = this.writeFrom(d, buffers, d.position);
            d.position += written;
          }
          this.view().setUint32(nwritten, written, true);
        }),
      path_create_directory: (fd: number, ptr: number, len: number) =>
        this.call(() => {
          const { path, dir } = this.resolve(fd, this.text(ptr, len));
          if (!dir.writable) throw new FsError(Errno.ROFS);
          fs.mkdir(path);
        }),
      path_filestat_get: (fd: number, _flags: number, ptr: number, len: number, buf: number) =>
        this.call(() => {
          const { path } = this.resolve(fd, this.text(ptr, len));
          const node = fs.get(path);
          if (node === undefined) throw new FsError(Errno.NOENT);
          this.filestat(buf, { ino: node.ino, kind: node.kind, size: node.kind === "file" ? node.size : 0, mtime: node.mtime });
        }),
      path_filestat_set_times: () => Errno.SUCCESS,
      path_link: () => Errno.NOTSUP,
      path_open: (
        fd: number,
        _dirflags: number,
        ptr: number,
        len: number,
        oflags: number,
        rightsBase: bigint,
        _rightsInheriting: bigint,
        fdflags: number,
        out: number,
      ) =>
        this.call(() => {
          const { path, dir } = this.resolve(fd, this.text(ptr, len));
          const wantsWrite = (rightsBase & RIGHT_FD_WRITE) !== 0n || (oflags & (OFLAGS.CREAT | OFLAGS.TRUNC)) !== 0 || (fdflags & FDFLAGS.APPEND) !== 0;
          const existing = fs.get(path);
          let descriptor: Descriptor;
          if ((oflags & OFLAGS.DIRECTORY) !== 0 || existing?.kind === "dir") {
            if (existing === undefined) throw new FsError(Errno.NOENT);
            if (existing.kind !== "dir") throw new FsError(Errno.NOTDIR);
            if ((oflags & (OFLAGS.CREAT | OFLAGS.EXCL)) === (OFLAGS.CREAT | OFLAGS.EXCL)) throw new FsError(Errno.EXIST);
            if ((rightsBase & RIGHT_FD_WRITE) !== 0n) throw new FsError(Errno.ISDIR);
            descriptor = { path, kind: "dir", writable: dir.writable, append: false, root: dir.root, position: 0 };
          } else {
            if (wantsWrite && !dir.writable) throw new FsError(Errno.ROFS);
            const file = fs.file(path, (oflags & OFLAGS.CREAT) !== 0, (oflags & OFLAGS.EXCL) !== 0);
            if ((oflags & OFLAGS.TRUNC) !== 0) fs.truncate(path, file, 0);
            descriptor = {
              path,
              kind: "file",
              writable: wantsWrite,
              append: (fdflags & FDFLAGS.APPEND) !== 0,
              root: dir.root,
              position: 0,
              file,
            };
          }
          const opened = this.nextFd++;
          this.fds.set(opened, descriptor);
          this.view().setUint32(out, opened, true);
        }),
      path_readlink: () => Errno.INVAL,
      path_remove_directory: (fd: number, ptr: number, len: number) =>
        this.call(() => {
          const { path, dir } = this.resolve(fd, this.text(ptr, len));
          if (!dir.writable) throw new FsError(Errno.ROFS);
          if (path === dir.root) throw new FsError(Errno.PERM);
          fs.rmdir(path);
        }),
      path_rename: (fd: number, ptr: number, len: number, toFd: number, toPtr: number, toLen: number) =>
        this.call(() => {
          const from = this.resolve(fd, this.text(ptr, len));
          const to = this.resolve(toFd, this.text(toPtr, toLen));
          if (!from.dir.writable || !to.dir.writable) throw new FsError(Errno.ROFS);
          fs.rename(from.path, to.path);
          for (const d of this.fds.values()) {
            if (d.path === from.path) d.path = to.path;
          }
        }),
      path_symlink: () => Errno.NOTSUP,
      path_unlink_file: (fd: number, ptr: number, len: number) =>
        this.call(() => {
          const { path, dir } = this.resolve(fd, this.text(ptr, len));
          if (!dir.writable) throw new FsError(Errno.ROFS);
          fs.unlink(path);
        }),
      poll_oneoff: (subscriptions: number, events: number, count: number, nevents: number) =>
        this.call(() => {
          const view = this.view();
          const nowNs = (clock: number) => (clock === 0 ? (performance.timeOrigin + performance.now()) * 1e6 : performance.now() * 1e6);
          let waitMs = Infinity;
          const ready: { userdata: bigint; type: number }[] = [];
          for (let i = 0; i < count; i++) {
            const at = subscriptions + i * 48;
            const userdata = view.getBigUint64(at, true);
            const type = view.getUint8(at + 8);
            if (type === 0) {
              const clock = view.getUint32(at + 16, true);
              const timeout = Number(view.getBigUint64(at + 24, true));
              const absolute = (view.getUint16(at + 40, true) & 1) !== 0;
              const ns = absolute ? timeout - nowNs(clock) : timeout;
              waitMs = Math.min(waitMs, ns / 1e6);
            }
            ready.push({ userdata, type });
          }
          const fdReady = ready.some((r) => r.type !== 0);
          if (!fdReady && waitMs > 0 && waitMs !== Infinity) this.sleep(waitMs);
          let written = 0;
          for (const { userdata, type } of ready) {
            if (fdReady && type === 0) continue;
            const at = events + written * 32;
            view.setBigUint64(at, userdata, true);
            view.setUint16(at + 8, 0, true);
            view.setUint8(at + 10, type);
            view.setBigUint64(at + 16, 0n, true);
            view.setUint16(at + 24, 0, true);
            written++;
          }
          view.setUint32(nevents, written, true);
        }),
      proc_exit: (code: number) => {
        throw new WasiExit(code);
      },
      proc_raise: () => Errno.NOSYS,
      sched_yield: () => Errno.SUCCESS,
      random_get: (ptr: number, len: number) =>
        this.call(() => {
          for (let at = 0; at < len; at += 65536) crypto.getRandomValues(this.bytes(ptr + at, Math.min(65536, len - at)) as Uint8Array<ArrayBuffer>);
        }),
      sock_accept: () => Errno.NOSYS,
      sock_recv: () => Errno.NOSYS,
      sock_send: () => Errno.NOSYS,
      sock_shutdown: () => Errno.NOSYS,
    };
    return f as unknown as Record<string, (...args: never[]) => number | void>;
  }
}
