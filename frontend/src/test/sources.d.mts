/** A file of frontend/ by its path there, as text. */
export function frontendText(path: string): string;
/** The sources of the app: every file under src/ whose path relative to src/ `accepts`, with its text. */
export function sources(accepts: (path: string) => boolean): { path: string; text: string }[];
