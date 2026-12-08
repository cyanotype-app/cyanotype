import type { FacesHealth } from "./api";
import { bytesLabel } from "./adminText";
import { ago } from "./storageText";

/** The lines to put in `.env.prod` for the most accurate recognizer (docs/faces.md, "Better recognizers, opt in"). */
export const ENV_R50 = "FACES_RECOGNIZER=arcface-r50\nFACES_ACCEPT_INSIGHTFACE_LICENSE=1\nWORKER_MEM_LIMIT=1536m";
/** ... and for the lighter one: no memory change. */
export const ENV_MBF = "FACES_RECOGNIZER=arcface-mbf\nFACES_ACCEPT_INSIGHTFACE_LICENSE=1";
/** Recreate the services that read the settings (docs/deploy.md; `dc` is the compose alias defined there). */
export const RESTART = "dc up -d assets worker";
export const LICENCE_URL = "https://github.com/deepinsight/insightface#license";

/** What the card says about a suggested change: the full recommendation (SFace), a one-line note (MobileFaceNet), nothing (ResNet-50). */
export type Advice = "recommend" | "note" | "none" | "off";

export function advice(f: FacesHealth): Advice {
  if (!f.enabled) return "off";
  if (f.recognizer.setting === "sface") return "recommend";
  if (f.recognizer.setting === "arcface-mbf") return "note";
  return "none";
}

/** "512 numbers per face · about 311 MB of the worker's memory". */
export function recognizerLine(r: FacesHealth["recognizer"]): string {
  return `${r.dimension} numbers per face · about ${r.resident_mb} MB of the worker's memory`;
}

/** Whether the model's weights are there, from what the worker says. */
export function weightsLine(f: FacesHealth): string {
  const w = f.worker;
  if (!w) return "The worker has not said anything about faces yet.";
  if (w.weights_present === null) return "Not known yet.";
  if (w.weights_present) return "In place on the worker.";
  return f.recognizer.insightface ? "Not downloaded yet: the worker fetches them the first time it needs them." : "Missing from the worker's image.";
}

/** The worker's last trouble getting the weights, in words; null when there is none. */
export function downloadProblem(f: FacesHealth, now: number = Date.now()): string | null {
  const w = f.worker;
  if (!w?.last_download_error) return null;
  const when = w.last_download_error_at ? ` (${ago(w.last_download_error_at, now)})` : "";
  return `Could not get the model: ${w.last_download_error}${when}. The worker is trying again; faces are not scanned until it works.`;
}

/** The worker runs another recognizer than this service reads: the two were not restarted together. */
export function mismatch(f: FacesHealth): string | null {
  const w = f.worker;
  if (!w || !w.reporting || !w.recognizer || w.recognizer === f.recognizer.setting) return null;
  return `The worker is running ${w.recognizer} but the assets service reads ${f.recognizer.setting}. Recreate both (${RESTART}).`;
}

/** "1,200 of 3,000 photos scanned (40%) · 2,100 faces found". */
export function scanLine(p: NonNullable<FacesHealth["progress"]>): string {
  if (p.total === 0) return "No photos to scan yet.";
  const base = `${p.scanned.toLocaleString("en-US")} of ${p.total.toLocaleString("en-US")} photos scanned (${p.percent}%) · ${p.found.toLocaleString("en-US")} faces found`;
  const extra = [p.queued > 0 ? `${p.queued.toLocaleString("en-US")} waiting` : "", p.failed > 0 ? `${p.failed.toLocaleString("en-US")} failed` : ""].filter(Boolean);
  return extra.length ? `${base} · ${extra.join(", ")}` : base;
}

/** "300 of 1,200 photos searched for small faces (25%) · 41 faces added · 120 skipped (edited or no larger than the preview)". */
export function smallScanLine(p: NonNullable<FacesHealth["small_progress"]>): string {
  if (p.total === 0) return "No scanned photos to search yet.";
  const n = (v: number) => v.toLocaleString("en-US");
  const base = `${n(p.scanned)} of ${n(p.total)} photos searched for small faces (${Math.floor((p.scanned * 100) / p.total)}%) · ${n(p.faces)} faces added`;
  return p.skipped > 0 ? `${base} · ${n(p.skipped)} skipped (edited, or no larger than the preview)` : base;
}

/** The worker's memory limit from its cgroup, or null when it does not know. */
export function memoryLimitLine(bytes: number | null | undefined): string | null {
  return bytes ? `Worker memory limit ${bytesLabel(bytes)}` : null;
}

/** A setting's value as shown: the unknown ones (the worker has not reported) as a dash. */
export const settingValue = (v: string | number | null): string => (v === null || v === "" ? "—" : String(v));
