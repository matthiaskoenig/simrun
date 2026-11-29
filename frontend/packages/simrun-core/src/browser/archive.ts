/**
 * The archives of a run of the browser: a zip to download it, and an
 * uncompressed tar to upload it to a service (`POST /runs/import`), both with
 * the files of the run directory at their paths below it (`run.json`,
 * `tasks/<task>/...`).
 *
 * The files are stored, not compressed: the outputs of a run are small or
 * compressed already, and neither format needs a library this way.
 */

/** A file of an archive. */
export interface ArchiveFile {
  path: string;
  data: Uint8Array;
}

const encoder = new TextEncoder();

let table: Uint32Array | null = null;

/** The CRC-32 of the zip format. */
export function crc32(data: Uint8Array): number {
  if (table === null) {
    table = new Uint32Array(256);
    for (let n = 0; n < 256; n++) {
      let c = n;
      for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
      table[n] = c >>> 0;
    }
  }
  let crc = 0xffffffff;
  for (const byte of data) crc = (table[(crc ^ byte) & 0xff] as number) ^ (crc >>> 8);
  return (crc ^ 0xffffffff) >>> 0;
}

function dosTime(date: Date): { time: number; day: number } {
  return {
    time: (date.getHours() << 11) | (date.getMinutes() << 5) | Math.floor(date.getSeconds() / 2),
    day: ((date.getFullYear() - 1980) << 9) | ((date.getMonth() + 1) << 5) | date.getDate(),
  };
}

/** A zip of files, stored, with UTF-8 names. */
export function zip(files: ArchiveFile[], date = new Date()): Uint8Array<ArrayBuffer> {
  const { time, day } = dosTime(date);
  const local: Uint8Array[] = [];
  const central: Uint8Array[] = [];
  let offset = 0;
  for (const file of files) {
    const name = encoder.encode(file.path);
    const crc = crc32(file.data);
    const header = new Uint8Array(30 + name.length);
    const h = new DataView(header.buffer);
    h.setUint32(0, 0x04034b50, true);
    h.setUint16(4, 20, true); // version needed
    h.setUint16(6, 0x0800, true); // UTF-8 names
    h.setUint16(8, 0, true); // stored
    h.setUint16(10, time, true);
    h.setUint16(12, day, true);
    h.setUint32(14, crc, true);
    h.setUint32(18, file.data.length, true);
    h.setUint32(22, file.data.length, true);
    h.setUint16(26, name.length, true);
    header.set(name, 30);
    const entry = new Uint8Array(46 + name.length);
    const c = new DataView(entry.buffer);
    c.setUint32(0, 0x02014b50, true);
    c.setUint16(4, 20, true);
    c.setUint16(6, 20, true);
    c.setUint16(8, 0x0800, true);
    c.setUint16(10, 0, true);
    c.setUint16(12, time, true);
    c.setUint16(14, day, true);
    c.setUint32(16, crc, true);
    c.setUint32(20, file.data.length, true);
    c.setUint32(24, file.data.length, true);
    c.setUint16(28, name.length, true);
    c.setUint32(38, 0o100644 << 16, true); // a regular file, rw-r--r--
    c.setUint32(42, offset, true);
    entry.set(name, 46);
    local.push(header, file.data);
    central.push(entry);
    offset += header.length + file.data.length;
  }
  const size = central.reduce((n, e) => n + e.length, 0);
  const end = new Uint8Array(22);
  const e = new DataView(end.buffer);
  e.setUint32(0, 0x06054b50, true);
  e.setUint16(8, files.length, true);
  e.setUint16(10, files.length, true);
  e.setUint32(12, size, true);
  e.setUint32(16, offset, true);
  return concat([...local, ...central, end]);
}

function octal(value: number, width: number): string {
  return `${value.toString(8).padStart(width - 1, "0")}\0`;
}

/** An uncompressed tar (ustar, a pax header for a path longer than 100 bytes) of files with their directories, and of empty directories. */
export function tar(files: ArchiveFile[], date = new Date(), emptyDirs: string[] = []): Uint8Array<ArrayBuffer> {
  const mtime = Math.floor(date.getTime() / 1000);
  const parts: Uint8Array[] = [];
  const dirs = new Set<string>();
  const header = (path: string, size: number, type: "0" | "5" | "x"): Uint8Array => {
    const block = new Uint8Array(512);
    // a longer name is in the extended header before (pax), here it is cut
    block.set(encoder.encode(path).subarray(0, 100), 0);
    block.set(encoder.encode(octal(type === "5" ? 0o755 : 0o644, 8)), 100);
    block.set(encoder.encode(octal(0, 8)), 108);
    block.set(encoder.encode(octal(0, 8)), 116);
    block.set(encoder.encode(octal(size, 12)), 124);
    block.set(encoder.encode(octal(mtime, 12)), 136);
    block.set(encoder.encode("        "), 148);
    block.set(encoder.encode(type), 156);
    block.set(encoder.encode("ustar\0" + "00"), 257);
    let sum = 0;
    for (const byte of block) sum += byte;
    block.set(encoder.encode(`${sum.toString(8).padStart(6, "0")}\0 `), 148);
    return block;
  };
  const padding = (size: number) => new Uint8Array((512 - (size % 512)) % 512);
  const entry = (path: string, data: Uint8Array, type: "0" | "5") => {
    if (encoder.encode(path).length > 100) {
      // a pax record `<length> path=<path>\n`, whose length counts itself
      const body = ` path=${path}\n`;
      const bodyLength = encoder.encode(body).length;
      let length = bodyLength;
      while (String(length).length + bodyLength !== length) length = String(length).length + bodyLength;
      const record = encoder.encode(`${length}${body}`);
      parts.push(header(`PaxHeader/${path}`.slice(0, 99), record.length, "x"), record, padding(record.length));
    }
    parts.push(header(path, data.length, type), data, padding(data.length));
  };
  const withDirs = [...emptyDirs.map((dir) => ({ path: `${dir.replace(/\/$/, "")}/.`, data: null })), ...files.map((f) => ({ path: f.path, data: f.data as Uint8Array | null }))];
  for (const file of withDirs) {
    const segments = file.path.split("/");
    for (let i = 1; i < segments.length; i++) {
      const dir = `${segments.slice(0, i).join("/")}/`;
      if (!dirs.has(dir)) {
        dirs.add(dir);
        entry(dir, new Uint8Array(0), "5");
      }
    }
    if (file.data !== null) entry(file.path, file.data, "0");
  }
  parts.push(new Uint8Array(1024));
  return concat(parts);
}

function concat(parts: Uint8Array[]): Uint8Array<ArrayBuffer> {
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
  let at = 0;
  for (const part of parts) {
    out.set(part, at);
    at += part.length;
  }
  return out;
}
