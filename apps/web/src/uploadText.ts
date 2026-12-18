import { bytesLabel } from "./adminText";
import type { Summary, UploadItem } from "./upload/queue";

/** "4.2 MB/s". */
export const speedLabel = (bytesPerSecond: number): string => `${bytesLabel(bytesPerSecond)}/s`;

/** "less than a minute left", "about 21 min left", "about 2 h 5 min left". */
export function etaLabel(ms: number): string {
  const minutes = Math.round(ms / 60_000);
  if (minutes < 1) return "less than a minute left";
  if (minutes < 60) return `about ${minutes} min left`;
  const h = Math.floor(minutes / 60);
  const m = minutes % 60;
  return m ? `about ${h} h ${m} min left` : `about ${h} h left`;
}

/** "45 s", "33 min", "2 h 5 min": how long a batch took. */
export function durationLabel(ms: number): string {
  const s = Math.round(ms / 1000);
  if (s < 60) return `${Math.max(1, s)} s`;
  const minutes = Math.round(s / 60);
  if (minutes < 60) return `${minutes} min`;
  const h = Math.floor(minutes / 60);
  const m = minutes % 60;
  return m ? `${h} h ${m} min` : `${h} h`;
}

/** Files handled so far: finished ones, not counting those a quota left unstarted. */
export const processed = (s: Pick<Summary, "finished" | "stopped">): number => s.finished - s.stopped;

/** "Uploading 128 of 340". */
export const uploadingTitle = (s: Pick<Summary, "finished" | "stopped" | "total">): string => `Uploading ${processed(s)} of ${s.total}`;

/**
 * "26 already in library · 2 failed · 3 canceled"; once the batch ends the added count leads (while it runs the title says how far it is).
 * Files skipped by name, size and date count as already in the library, with how many of them were not read: "412 already in library · 380 of them not re-read".
 */
export function countsLine(s: Pick<Summary, "active" | "done" | "duplicate" | "known" | "failed" | "stopped" | "canceled">): string {
  const parts: string[] = [];
  if (!s.active && s.done) parts.push(`${s.done} added`);
  const inLibrary = s.duplicate + s.known;
  if (inLibrary) parts.push(`${inLibrary} already in library`);
  if (s.known) parts.push(`${s.known} of them not re-read`);
  if (s.failed) parts.push(`${s.failed} failed`);
  if (s.canceled) parts.push(`${s.canceled} canceled`);
  if (s.stopped) parts.push(`${s.stopped} not started`);
  return parts.join(" · ");
}

/** Where the batch is: "3.1 GB of 8.4 GB · 4.2 MB/s · about 21 min left". Speed and time left are left out until known; while files are only being read it says so instead. */
export function progressLine(
  s: Pick<Summary, "bytesSettled" | "bytesTotal">,
  speed: number | null,
  eta: number | null,
  reading: boolean,
): string {
  const parts = [`${bytesLabel(s.bytesSettled)} of ${bytesLabel(s.bytesTotal)}`];
  if (reading) parts.push("Reading files…");
  else {
    if (speed !== null) parts.push(speedLabel(speed));
    if (eta !== null) parts.push(etaLabel(eta));
  }
  return parts.join(" · ");
}

/** The notice for an upload that is not moving; null when there is nothing to say. */
export function stallNotice(offline: boolean, idleMs: number | null, thresholdMs = 15_000): string | null {
  if (offline) return "You're offline";
  if (idleMs === null || idleMs < thresholdMs) return null;
  return `Nothing sent for ${Math.floor(idleMs / 1000)} s · check your connection`;
}

/** "8.4 GB in 33 min · average 4.2 MB/s"; null when nothing went over the network (every file was already there). */
export function finishLine(bytesSent: number, elapsedMs: number): string | null {
  if (bytesSent <= 0) return null;
  const line = `${bytesLabel(bytesSent)} in ${durationLabel(elapsedMs)}`;
  return elapsedMs >= 1000 ? `${line} · average ${speedLabel((bytesSent * 1000) / elapsedMs)}` : line;
}

/** "37% · Uploading · Cyanotype". */
export const tabTitle = (percent: number, base: string): string => `${percent}% · Uploading · ${base}`;

/** What a row says on the right; a percent while a file is sending (the bar under it shows the same). */
export function rowLabel(i: Pick<UploadItem, "status" | "progress" | "error">): string {
  switch (i.status) {
    case "queued":
      return "Waiting";
    case "hashing":
      return `Reading ${Math.round(i.progress * 100)}%`;
    case "precheck":
    case "checking":
      return "Checking";
    case "ready":
      return "Up next";
    case "uploading":
      return `${Math.round(i.progress * 100)}%`;
    case "done":
      return "Added";
    case "duplicate":
      return "Already in library";
    case "known":
      return "Already in library (not re-read)";
    case "failed":
      return `Failed: ${i.error ?? "upload error"}`;
    case "stopped":
      return "Not started";
    case "canceled":
      return "Canceled";
  }
}

/** Cancelling more files than this asks first (a stray tap should not drop a big batch); fewer are cancelled at once. */
export const CANCEL_ALL_CONFIRM_ABOVE = 5;
export const needsCancelConfirm = (remaining: number): boolean => remaining > CANCEL_ALL_CONFIRM_ABOVE;

/** The ✕ button's name: "Cancel upload of DSC_0001.JPG". */
export const cancelLabel = (name: string): string => `Cancel upload of ${name}`;

/** The confirm step of "Cancel all": what it says it will do, and what stays. */
export const cancelAllPrompt = (remaining: number): string =>
  `Cancel the ${remaining} uploads that have not finished? Files already added stay in your library.`;

/** "Verify 380 skipped files": reads them and checks their content against the library. */
export const verifyLabel = (n: number): string => `Verify ${n} skipped ${n === 1 ? "file" : "files"}`;

/** One row's button: its name says which file. */
export const verifyOneLabel = (name: string): string => `Verify ${name} by reading it`;

/** What the tray says about skipped files, once there are any: the trade-off in one sentence. */
export const skippedNote = "Matched by name, size and date, without reading the files. Verify reads them to be sure.";

/** "Retry 3 canceled". */
export const retryCanceledLabel = (n: number): string => `Retry ${n} canceled`;

/** Where a targeted batch is going: "Adding to Trip", "Adding to Trip and Garden", "Adding to 3 albums"; "Album: Trip" once it is over. */
export function albumDestination(titles: readonly string[], active: boolean): string {
  const names = titles.length <= 2 ? titles.map((t) => t || "Untitled").join(" and ") : `${titles.length} albums`;
  return active ? `Adding to ${names}` : `Album: ${names}`;
}

/** The overlay while files are dragged over an album page. */
export const dropToAlbumLabel = (title: string): string => `Drop photos or folders to add them to ${title}`;

/** "3 photos could not be added to the album Trip." (or why: the album is gone). */
export function albumProblemLine(p: { count: number; title: string; gone: boolean }): string {
  const photos = `${p.count} ${p.count === 1 ? "photo" : "photos"}`;
  return p.gone
    ? `${photos} could not be added to the album ${p.title}: it no longer exists. They are in your library.`
    : `${photos} could not be added to the album ${p.title}. They are in your library.`;
}
