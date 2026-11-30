/**
 * The text of the files of a run as the local service writes them: the run
 * record as pydantic's `model_dump_json(indent=2)` writes it, the times of the
 * records and of the progress lines, the run ids and python's `repr` of a
 * text in messages.
 *
 * JSON of python's `json.dumps` (summaries, settings, reports, progress lines)
 * is written by the core (`pythonJson` of the module), which keeps a float a
 * float. A record keeps the plans of its tasks as the text the core planned
 * them in ([`Raw`]), so that their floats are written as the core writes them.
 */

/**
 * The backend of a run in the browser, `backend` of its record: the service
 * keeps it when the run is uploaded, so that the run is described in the terms
 * of the browser wherever it is viewed.
 */
export const BROWSER_BACKEND = "browser";

/** JSON text written as it is, e.g. a plan of the core. */
export class Raw {
  readonly text: string;
  constructor(text: string) {
    this.text = text;
  }
}

function isPrintable(code: number): boolean {
  return !(
    code < 0x20 ||
    (code >= 0x7f && code <= 0xa0) ||
    code === 0xad ||
    code === 0x1680 ||
    (code >= 0x2000 && code <= 0x200f) ||
    (code >= 0x2028 && code <= 0x202f) ||
    (code >= 0x205f && code <= 0x2064) ||
    (code >= 0x2066 && code <= 0x206f) ||
    code === 0x3000 ||
    code === 0xfeff ||
    (code >= 0xe000 && code <= 0xf8ff) ||
    (code >= 0xfff9 && code <= 0xfffb) ||
    code >= 0xf0000
  );
}

/** `repr(text)` of a python `str`, as the messages of simrun quote names. */
export function reprStr(text: string): string {
  const quote = text.includes("'") && !text.includes('"') ? '"' : "'";
  let out = quote;
  for (const c of text) {
    const code = c.codePointAt(0) ?? 0;
    if (c === "\\") out += "\\\\";
    else if (c === "\n") out += "\\n";
    else if (c === "\r") out += "\\r";
    else if (c === "\t") out += "\\t";
    else if (c === quote) out += `\\${c}`;
    else if (!isPrintable(code)) {
      const hex = code.toString(16);
      out += code < 0x100 ? `\\x${hex.padStart(2, "0")}` : code < 0x10000 ? `\\u${hex.padStart(4, "0")}` : `\\U${hex.padStart(8, "0")}`;
    } else out += c;
  }
  return out + quote;
}

/** The microseconds since the epoch of now, as precise as the page measures. */
export function nowMicros(): number {
  return Math.floor((performance.timeOrigin + performance.now()) * 1000);
}

function parts(micros: number): { date: string; time: string; fraction: string } {
  const millis = Math.floor(micros / 1000);
  const iso = new Date(millis).toISOString(); // 2026-11-29T13:51:35.206Z
  const fraction = String(micros - Math.floor(micros / 1e6) * 1e6).padStart(6, "0");
  return { date: iso.slice(0, 10), time: iso.slice(11, 19), fraction };
}

/** A time as pydantic writes it in a record, `2026-11-29T13:51:35.206776Z`. */
export function recordTime(micros: number): string {
  const p = parts(micros);
  return `${p.date}T${p.time}.${p.fraction}Z`;
}

/** A time as python's `isoformat` writes it in a progress line, `2026-11-29T13:51:35.437978+00:00`. */
export function pythonTime(micros: number): string {
  const p = parts(micros);
  return `${p.date}T${p.time}.${p.fraction}+00:00`;
}

/** A time as the python logging writes it in a log line, `2026-11-29 14:51:35,336`, in the local time. */
export function logTime(micros: number): string {
  const d = new Date(Math.floor(micros / 1000));
  const two = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${two(d.getMonth() + 1)}-${two(d.getDate())} ${two(d.getHours())}:${two(d.getMinutes())}:${two(d.getSeconds())},${String(d.getMilliseconds()).padStart(3, "0")}`;
}

/** A new run id, `YYYYMMDD-HHMMSS-<6 hex>`, as the service makes them. */
export function newRunId(micros: number, random: Uint8Array = crypto.getRandomValues(new Uint8Array(3))): string {
  const p = parts(micros);
  const hex = [...random.slice(0, 3)].map((b) => b.toString(16).padStart(2, "0")).join("");
  return `${p.date.replaceAll("-", "")}-${p.time.replaceAll(":", "")}-${hex}`;
}

/** Whether a text is a run id. */
export function isRunId(text: string): boolean {
  return /^\d{8}-\d{6}-[0-9a-f]{6}$/.test(text);
}

function indentRaw(text: string, indent: number): string {
  // re-indents compact JSON text as serde_json's pretty printer does, the
  // tokens (numbers above all) as they are
  let out = "";
  let level = indent;
  let inString = false;
  let escaped = false;
  const pad = (n: number) => " ".repeat(n * 2);
  for (let i = 0; i < text.length; i++) {
    const c = text[i] as string;
    if (inString) {
      out += c;
      if (escaped) escaped = false;
      else if (c === "\\") escaped = true;
      else if (c === '"') inString = false;
      continue;
    }
    if (c === '"') {
      inString = true;
      out += c;
    } else if (c === "{" || c === "[") {
      const close = c === "{" ? "}" : "]";
      let j = i + 1;
      while (text[j] === " " || text[j] === "\n") j++;
      if (text[j] === close) {
        out += c + close;
        i = j;
      } else {
        level++;
        out += `${c}\n${pad(level)}`;
      }
    } else if (c === "}" || c === "]") {
      level--;
      out += `\n${pad(level)}${c}`;
    } else if (c === ",") out += `,\n${pad(level)}`;
    else if (c === ":") out += ": ";
    else if (c !== " " && c !== "\n" && c !== "\t" && c !== "\r") out += c;
  }
  return out;
}

/** JSON of a value as pydantic's `model_dump_json(indent=2)` writes it; a [`Raw`] as its text. */
export function pydanticJson(value: unknown, level = 0): string {
  const pad = (n: number) => " ".repeat(n * 2);
  if (value instanceof Raw) return indentRaw(value.text, level);
  if (value === null || value === undefined) return "null";
  if (typeof value === "number") {
    if (!Number.isFinite(value)) return "null";
    return String(value);
  }
  if (typeof value === "string" || typeof value === "boolean") return JSON.stringify(value);
  if (Array.isArray(value)) {
    if (value.length === 0) return "[]";
    return `[\n${value.map((v) => pad(level + 1) + pydanticJson(v, level + 1)).join(",\n")}\n${pad(level)}]`;
  }
  const entries = Object.entries(value as Record<string, unknown>).filter(([, v]) => v !== undefined);
  if (entries.length === 0) return "{}";
  return `{\n${entries.map(([k, v]) => `${pad(level + 1)}${JSON.stringify(k)}: ${pydanticJson(v, level + 1)}`).join(",\n")}\n${pad(level)}}`;
}

/**
 * The raw text of the value of every key of the JSON object of a text, the
 * numbers as they were written; empty for a text which is no object.
 */
export function rawFields(text: string): Record<string, Raw> {
  const fields: Record<string, Raw> = {};
  let i = 0;
  const space = () => {
    while (i < text.length && " \n\r\t".includes(text[i] as string)) i++;
  };
  const string = () => {
    i++;
    while (i < text.length && text[i] !== '"') i += text[i] === "\\" ? 2 : 1;
    i++;
  };
  const value = () => {
    space();
    if (text[i] === '"') return string();
    if (text[i] === "{" || text[i] === "[") {
      let depth = 0;
      while (i < text.length) {
        const c = text[i];
        if (c === '"') {
          string();
          continue;
        }
        if (c === "{" || c === "[") depth++;
        else if (c === "}" || c === "]") {
          depth--;
          if (depth === 0) {
            i++;
            return;
          }
        }
        i++;
      }
      return;
    }
    while (i < text.length && !",}] \n\r\t".includes(text[i] as string)) i++;
  };
  space();
  if (text[i] !== "{") return fields;
  i++;
  for (;;) {
    space();
    if (i >= text.length || text[i] === "}") return fields;
    const keyStart = i;
    string();
    const key = JSON.parse(text.slice(keyStart, i)) as string;
    space();
    i++; // the colon
    space();
    const valueStart = i;
    value();
    fields[key] = new Raw(text.slice(valueStart, i));
    space();
    if (text[i] === ",") i++;
  }
}

/** The raw text of the values of the object at `field` of a JSON object text, e.g. the plans of a record as they were written. */
export function rawEntries(text: string, field: string): Record<string, Raw> {
  const value = rawFields(text)[field];
  return value === undefined ? {} : rawFields(value.text);
}
