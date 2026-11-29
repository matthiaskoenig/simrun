/** The files of a zip as python's zipfile reads them, the bytes as latin-1 text, after its check of the CRCs. */
export function unzipNames(bytes: Uint8Array): Record<string, string>;
/** The names of a tar as tar lists them and the bytes of `paths` as tar extracts them. */
export function untar(bytes: Uint8Array, paths: string[]): { names: string[]; files: Record<string, number[]> };
