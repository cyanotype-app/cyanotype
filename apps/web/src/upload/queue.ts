// Browser upload queue: hash -> check (proxy transport) -> PUT missing parts -> complete.
// Two stages with their own limits: files are read and checked ahead of the uploads, so a sending slot never waits on a disk read and a
// run of files the library already has does not hold the uploads up.
// Framework-free so it can be tested without React; UploadProvider adapts it to the UI.
import { ApiError, type Api, type CheckRequest, type CheckResponse, type DonePart, type KnownResponse } from "../api";
import { contentTypeOf } from "./files";
import type { UploadBlock } from "../limitsText";

/** `stopped`: not started because the account's quota or daily cap refused an earlier file (see `UploadItem.block`). */
/** `canceled`: the user cancelled it from the tray; finished, not in the library, and `retry` / `retryCanceled` queue it again. */
/** `ready`: read and checked, the library does not have it, waiting for a sending slot. */
/** `precheck`: being asked about by name, size and modified time, before any read (see `QueueDeps.api.checkKnown`). */
/** `known`: the library has a file with this name, size and modified time; finished without reading it. "Verify" queues it for a full read and check. */
export type UploadStatus = "queued" | "precheck" | "hashing" | "checking" | "ready" | "uploading" | "done" | "duplicate" | "known" | "failed" | "stopped" | "canceled";

export interface UploadItem {
  id: number;
  file: File;
  status: UploadStatus;
  /** 0..1 within the current phase (hashing or uploading). */
  progress: number;
  error?: string;
  assetId?: string;
  /** Bytes of this file sent over the network in this run: stored parts (a resume) and duplicates don't count, a part retry takes its bytes back. */
  sent?: number;
  /** Set on the file a quota or daily cap refused and on every file stopped behind it. */
  block?: UploadBlock;
  /** The name / size / date pre-check: `todo` until the server has been asked, `done` once answered (or given up on), `never` when this file is read in full (the setting is off, a Takeout file, a file with no usable date, or one the user asked to verify). */
  precheck?: "todo" | "done" | "never";
  /** Google Takeout: builds the metadata sent with this file's check call (read when the file is reached, not up front). */
  takeout?: () => Promise<CheckRequest["takeout"]>;
  /** The album this file goes into once it is in the library (new, a duplicate, or skipped by the pre-check). Kept through every retry. */
  album?: AlbumTarget;
}

/** An album a batch of uploads is for: the title is only for showing. */
export interface AlbumTarget {
  id: string;
  title: string;
}

/** Photos that are in the library but could not be put into their album: kept until retried or dismissed. */
export interface AlbumProblem {
  albumId: string;
  title: string;
  /** How many photos. */
  count: number;
  /** The album is gone (404): retrying cannot help. */
  gone: boolean;
  /** The server's words, for a failure other than a missing album. */
  message?: string;
}

export interface QueueDeps {
  api: Pick<Api, "checkUpload" | "putPart" | "completeUpload"> & Partial<Pick<Api, "checkKnown">>;
  /** The "skip files that match by name, size and date" setting, read when files are added. Without `api.checkKnown` there is no pre-check at all. */
  precheckEnabled?: () => boolean;
  /** Puts photos (asset ids) into an album; adding one that is already there is harmless. Without it, an album target is ignored. */
  addToAlbum?: (albumId: string, ids: string[]) => Promise<unknown>;
  /** How long finished photos of an album are collected before they are added together. */
  albumFlushMs?: number;
  /** Photos of one album that are added at once without waiting for the timer. */
  albumBatchSize?: number;
  /** Best effort, fire and forget: tells the server to drop the unfinished upload of a file cancelled after its check returned an `upload_id`. Failures are ignored. */
  abortUpload?: (uploadId: string) => Promise<unknown>;
  /** `signal` aborts the read (the hash worker is terminated). */
  hash: (file: File, onProgress: (done: number) => void, signal?: AbortSignal) => Promise<string>;
  /** Backoff before retry `attempt` (1-based); tests pass 0. */
  delay?: (attempt: number) => Promise<void>;
  /** Files sending at once. */
  fileConcurrency?: number;
  /** Files being read and checked at once, ahead of the sending ones. */
  readConcurrency?: number;
  /** Stop reading ahead while this many files are checked and waiting to send: their upload sessions are open on the server and count towards the daily cap. */
  readAhead?: number;
  partConcurrency?: number;
  maxAttempts?: number;
  /** How long a pre-check request may take before the files in it go through the normal path. */
  precheckTimeoutMs?: number;
  /** Clock for the batch's elapsed time; tests pass a fake. */
  now?: () => number;
}

const wait = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));
const defaultDelay = (attempt: number) => wait(500 * 2 ** (attempt - 1));

const canceledError = () => new ApiError(0, "Upload canceled.");

/** Settles with `p`, or rejects as soon as `signal` aborts: the slot is freed even while `p` (a request that cannot be aborted) is still out. */
function until<T>(signal: AbortSignal, p: Promise<T>): Promise<T> {
  if (signal.aborted) return Promise.reject(canceledError());
  return new Promise<T>((resolve, reject) => {
    const abort = () => reject(canceledError());
    signal.addEventListener("abort", abort, { once: true });
    void p.then(resolve, reject).finally(() => signal.removeEventListener("abort", abort));
  });
}

/** Server-side status codes that will not get better by retrying the same bytes (callers check for an abort first: its status 0 would look retryable). */
const retryable = (e: unknown) => !(e instanceof ApiError) || e.status === 0 || e.status === 408 || e.status === 429 || e.status >= 500;

class Semaphore {
  private waiters: (() => void)[] = [];
  private free: number;
  constructor(n: number) {
    this.free = n;
  }
  async run<T>(fn: () => Promise<T>): Promise<T> {
    if (this.free > 0) this.free--;
    else await new Promise<void>((r) => this.waiters.push(r));
    try {
      return await fn();
    } finally {
      const next = this.waiters.shift();
      if (next) next();
      else this.free++;
    }
  }
}

export interface Summary {
  total: number;
  finished: number; // done + duplicate + known + failed + stopped + canceled
  done: number;
  /** Already in the library, confirmed by reading the file (its hash). */
  duplicate: number;
  /** Already in the library by name, size and modified time, without reading the file: "Verify" re-checks these in full. */
  known: number;
  failed: number;
  /** Files not started because a quota or daily cap refused an earlier one. */
  stopped: number;
  /** Files the user cancelled from the tray. */
  canceled: number;
  /** The quota or daily cap refusal that stopped the batch, if any. */
  blocked: UploadBlock | null;
  active: boolean;
  /** 0..1 over all files, by bytes. */
  progress: number;
  /** Bytes over all files, and how many of them are settled (what `progress` counts: finished files in full, uploading ones by progress). */
  bytesTotal: number;
  bytesSettled: number;
  /** Bytes actually sent over the network by the files in the list (duplicates and resumed parts excluded). */
  bytesSent: number;
  /** Failed files a quota or daily cap did not cause: the ones "Retry failed" queues again. */
  retryable: number;
  /** Time the batch spent active, up to its end: only final once `active` is false. Zero when the clock is unknown. */
  elapsedMs: number;
}

export class UploadQueue {
  private items: UploadItem[] = [];
  private nextId = 1;
  private reading = 0;
  private sending = 0;
  /** What the server said about a file that is `ready`: which parts to send where. */
  private plans = new Map<number, UploadPlan>();
  /** Aborts the read or the send of a file that is in flight. */
  private runs = new Map<number, AbortController>();
  /** The server-side upload session of a file between its check and its completion (ready or uploading), for a cancel to give up. */
  private sessions = new Map<number, string>();
  /** An abort call still out for a file, so a retry of the same file does not check (and resume the session) before it lands. */
  private aborting = new Map<number, Promise<void>>();
  /** Files whose upload is being completed: that call cannot be taken back, so a cancel leaves them alone and they end up added. */
  private completing = new Set<number>();
  /** A pre-check request is out (one at a time), and what has happened to them so far. */
  private prechecking = false;
  private precheckAnswered = false;
  private precheckFailures = 0;
  /** Set for the rest of the session once the server has no such endpoint (404) or keeps failing: nothing more is asked. */
  private precheckOff = false;
  private listeners = new Set<() => void>();
  private doneListeners = new Set<(item: UploadItem) => void>();
  private albumListeners = new Set<(albumId: string, count: number) => void>();
  /** Finished photos waiting to be added to their album, per album (a set: the same asset twice is one add). */
  private albumPending = new Map<string, { title: string; ids: Set<string> }>();
  private albumTimer: ReturnType<typeof setTimeout> | undefined;
  /** Albums the server said do not exist (404): reported once, nothing more is sent to them. */
  private albumGone = new Set<string>();
  private problems = new Map<string, AlbumProblem & { ids: Set<string> }>();
  private problemSnapshot: readonly AlbumProblem[] = [];
  private snapshot: readonly UploadItem[] = [];
  private readonly parts: Semaphore;
  private readonly fileLimit: number;
  private readonly readLimit: number;
  private readonly readAhead: number;
  private readonly maxAttempts: number;
  private readonly precheckTimeout: number;
  private readonly delay: (attempt: number) => Promise<void>;
  private readonly now: () => number;
  // Active time of the batch: summed over its active stretches so a retry from idle neither loses the earlier time nor counts the idle gap.
  private activeMs = 0;
  private activeSince: number | null = null;

  constructor(private deps: QueueDeps) {
    this.fileLimit = deps.fileConcurrency ?? 2;
    this.readLimit = deps.readConcurrency ?? 2;
    this.readAhead = deps.readAhead ?? 4;
    this.parts = new Semaphore(deps.partConcurrency ?? 3);
    this.maxAttempts = deps.maxAttempts ?? 4;
    this.precheckTimeout = deps.precheckTimeoutMs ?? 15_000;
    this.delay = deps.delay ?? defaultDelay;
    this.now = deps.now ?? Date.now;
  }

  // useSyncExternalStore contract: subscribe + a stable snapshot between changes.
  subscribe = (l: () => void) => {
    this.listeners.add(l);
    return () => void this.listeners.delete(l);
  };
  getSnapshot = () => this.snapshot;

  /** Called once for every file that ends up in the library (new upload; not for duplicates). */
  onAssetAdded(l: (item: UploadItem) => void) {
    this.doneListeners.add(l);
    return () => void this.doneListeners.delete(l);
  }

  /** Called after photos were added to an album (`count` of them, new to it or not), so a page showing it can look again. */
  onAlbumAdded(l: (albumId: string, count: number) => void) {
    this.albumListeners.add(l);
    return () => void this.albumListeners.delete(l);
  }

  /** What could not be added to an album (a stable array between changes, for `useSyncExternalStore`). */
  getAlbumProblems = () => this.problemSnapshot;

  /**
   * `takeoutOf`: for a Google Takeout import, how to build the metadata that travels with each file (see `takeout.ts`).
   * `album`: every file that ends up in the library is also added to this album. Takeout has its own album handling and takes none.
   */
  add(files: File[], takeoutOf?: (f: File) => Promise<CheckRequest["takeout"]>, album?: AlbumTarget) {
    if (this.items.length === 0) {
      this.activeMs = 0; // a new batch from an empty tray; files added mid-batch extend the same one
      this.precheckAnswered = false;
    }
    // Google Takeout files are never skipped: their check call carries the sidecar's metadata and album, which an already-present photo still needs applied.
    const ask = !takeoutOf && !!this.deps.api.checkKnown && (this.deps.precheckEnabled?.() ?? true);
    for (const file of files) {
      this.items.push({
        id: this.nextId++,
        file,
        status: "queued",
        progress: 0,
        // An empty file fails at its read, and a zero date is a browser that does not know it: neither can match anything.
        precheck: ask && file.size > 0 && file.lastModified > 0 ? "todo" : "never",
        ...(takeoutOf ? { takeout: () => takeoutOf(file) } : {}),
        ...(album && !takeoutOf ? { album } : {}),
      });
    }
    this.emit();
    this.pump();
  }

  retry(id: number) {
    const it = this.items.find((i) => i.id === id);
    if (!it || (it.status !== "failed" && it.status !== "stopped" && it.status !== "canceled")) return;
    this.patch(it, { status: "queued", progress: 0, error: undefined, block: undefined });
    this.pump();
  }

  /** Queue one skipped file for the full read and check (its content decides: a different file is uploaded). */
  verify(id: number) {
    this.verifyMany((i) => i.id === id);
  }

  /** Queue every skipped file for the full read and check. */
  verifyKnown() {
    this.verifyMany(() => true);
  }

  private verifyMany(pick: (i: UploadItem) => boolean) {
    let any = false;
    this.items = this.items.map((i) => {
      if (i.status !== "known" || !pick(i)) return i;
      any = true;
      return { ...i, status: "queued", progress: 0, assetId: undefined, precheck: "never" };
    });
    if (!any) return;
    this.emit();
    this.pump();
  }

  /** Queue every file a quota or daily cap stopped again (after space was freed or the day rolled over). */
  retryBlocked() {
    this.items = this.items.map((i) =>
      i.block && (i.status === "failed" || i.status === "stopped")
        ? { ...i, status: "queued", progress: 0, error: undefined, block: undefined }
        : i,
    );
    this.emit();
    this.pump();
  }

  /** Queue every canceled file again (a deliberate cancel is not a failure, so `retryFailed` leaves these alone). */
  retryCanceled() {
    this.items = this.items.map((i) => (i.status === "canceled" ? { ...i, status: "queued", progress: 0, error: undefined } : i));
    this.emit();
    this.pump();
  }

  /**
   * Stop one file that is waiting, being read or checked, ready or sending. Work in flight is aborted (part PUTs, the hash worker) and the
   * slot freed. A file whose upload is being completed is left alone: it is in the library by the time the call returns.
   */
  cancel(id: number) {
    this.cancelMany((i) => i.id === id);
  }

  /** Stop every file that has not finished (except those being completed, see `cancel`). */
  cancelAll() {
    this.cancelMany(() => true);
  }

  private cancelMany(pick: (i: UploadItem) => boolean) {
    let any = false;
    this.items = this.items.map((i) => {
      if (!pick(i) || !CANCELABLE.includes(i.status) || this.completing.has(i.id)) return i;
      any = true;
      this.plans.delete(i.id);
      this.abortSession(i.id);
      this.runs.get(i.id)?.abort();
      this.runs.delete(i.id);
      return { ...i, status: "canceled", error: undefined };
    });
    if (!any) return;
    this.emit();
    this.pump();
  }

  /** Fire and forget: the server drops the cancelled file's open upload session (its parts, and the bytes it counts towards the daily cap). A failure is ignored: the janitor's 7-day sweep is the backstop. */
  private abortSession(id: number, uploadId = this.sessions.get(id)) {
    this.sessions.delete(id);
    const abort = this.deps.abortUpload;
    if (!uploadId || !abort) return;
    let sent: Promise<unknown>;
    try {
      sent = Promise.resolve(abort(uploadId));
    } catch (e) {
      sent = Promise.reject(e);
    }
    const p: Promise<void> = sent
      .then(() => {}, () => {})
      .finally(() => {
        if (this.aborting.get(id) === p) this.aborting.delete(id);
      });
    this.aborting.set(id, p);
  }

  /** Queue every failed file again except the ones a quota or daily cap refused (`retryBlocked` owns those). */
  retryFailed() {
    this.items = this.items.map((i) =>
      i.status === "failed" && !i.block ? { ...i, status: "queued", progress: 0, error: undefined } : i,
    );
    this.emit();
    this.pump();
  }

  /** Try again the photos that could not be added to an album (not those of a deleted album). */
  retryAlbumAdds() {
    for (const [albumId, p] of [...this.problems]) {
      if (p.gone) continue;
      this.problems.delete(albumId);
      for (const id of p.ids) this.queueAlbumAdd(albumId, p.title, id);
    }
    this.publishProblems();
    this.flushAlbums();
  }

  /** Forget what could not be added to albums. */
  dismissAlbumProblems() {
    this.problems.clear();
    this.publishProblems();
  }

  /** Drop finished entries (done, duplicate, known, failed, stopped, canceled) from the list. */
  clearFinished() {
    this.items = this.items.filter((i) => !FINISHED.includes(i.status));
    this.emit();
  }

  get active() {
    return this.items.some((i) => ["queued", "precheck", "hashing", "checking", "ready", "uploading"].includes(i.status));
  }

  summary(): Summary {
    return { ...summarize(this.items), elapsedMs: this.elapsedMs() };
  }

  /** Active time of the batch so far (final once it ends). */
  elapsedMs() {
    return this.activeMs + (this.activeSince === null ? 0 : this.now() - this.activeSince);
  }

  private emit() {
    const active = this.active;
    if (active && this.activeSince === null) this.activeSince = this.now();
    else if (!active && this.activeSince !== null) {
      this.activeMs += this.now() - this.activeSince;
      this.activeSince = null;
    }
    // Items are mutated copy-on-write in patch(), so a shallow copy is a valid new snapshot.
    this.snapshot = [...this.items];
    this.listeners.forEach((l) => l());
  }

  private patch(it: UploadItem, p: Partial<UploadItem>) {
    const next = { ...it, ...p };
    this.items = this.items.map((i) => (i.id === it.id ? next : i));
    this.emit();
    return next;
  }

  private current(id: number) {
    return this.items.find((i) => i.id === id);
  }

  private pump() {
    // Sending first: a file that is ready never waits behind a read.
    while (this.sending < this.fileLimit) {
      const next = this.items.find((i) => i.status === "ready");
      if (!next) break;
      const plan = this.plans.get(next.id);
      this.plans.delete(next.id);
      if (!plan) {
        this.patch(next, { status: "failed", error: "Upload failed." }); // cannot happen: a ready file always has its plan
        continue;
      }
      this.sending++;
      const run = new AbortController();
      this.runs.set(next.id, run);
      this.patch(next, { status: "uploading", progress: 0 });
      void this.send(next.id, plan, run).finally(() => {
        if (this.runs.get(next.id) === run) this.runs.delete(next.id);
        this.completing.delete(next.id);
        this.sessions.delete(next.id); // finished (a cancel already took it): a failed file's session stays on the server for the retry to resume
        this.sending--;
        this.pump();
      });
    }
    // Then read ahead, in the order the files were added, until enough are waiting to send. Sending slots with nothing to send read too:
    // through a run of files the library already has, every slot is checking.
    while (this.reading < this.readLimit + Math.max(0, this.fileLimit - this.sending)) {
      const waiting = this.items.reduce((n, i) => n + (i.status === "ready" ? 1 : 0), 0);
      if (waiting >= this.readAhead) break;
      const next = this.items.find((i) => i.status === "queued");
      if (!next) break;
      if (this.needsPrecheck(next)) break; // not asked about yet: it is read only if the server does not know it
      this.reading++;
      const run = new AbortController();
      this.runs.set(next.id, run);
      this.patch(next, { status: "hashing", progress: 0 });
      void this.read(next.id, run).finally(() => {
        this.reading--;
        this.pump();
      });
    }
    this.startPrecheck();
  }

  private needsPrecheck(i: UploadItem) {
    return i.precheck === "todo" && !this.precheckOff;
  }

  /**
   * Ask about the next files, in the order they were added, one request at a time and a good way ahead of the reads: a small first
   * request so the first uploads do not wait for a big one, then larger ones. Whatever goes wrong, the files go on to the normal path.
   */
  private startPrecheck() {
    if (this.prechecking || this.precheckOff || !this.deps.api.checkKnown) return;
    let readable = 0; // queued files that can be read right now: the reads must not run dry while a request is out
    const batch: UploadItem[] = [];
    const size = this.precheckAnswered ? PRECHECK_BATCH : PRECHECK_FIRST_BATCH;
    for (const i of this.items) {
      if (i.status !== "queued") continue;
      if (!this.needsPrecheck(i)) readable++;
      else if (batch.length < size) batch.push(i);
    }
    if (batch.length === 0 || readable >= PRECHECK_AHEAD) return;
    void this.precheck(batch);
  }

  private async precheck(batch: UploadItem[]) {
    this.prechecking = true;
    const ids = new Set(batch.map((i) => i.id));
    this.items = this.items.map((i) => (ids.has(i.id) ? { ...i, status: "precheck" } : i));
    this.emit();
    let answers: KnownResponse["files"] | null = null;
    try {
      const asked = this.deps.api.checkKnown!({
        files: batch.map((i) => ({ filename: i.file.name, size_bytes: i.file.size, file_modified_at: new Date(i.file.lastModified).toISOString() })),
      });
      let timer: ReturnType<typeof setTimeout> | undefined;
      const late = new Promise<never>((_, reject) => (timer = setTimeout(() => reject(new Error("The pre-check took too long.")), this.precheckTimeout)));
      const got = await Promise.race([asked, late]).finally(() => clearTimeout(timer));
      if (!Array.isArray(got?.files) || got.files.length !== batch.length) throw new Error("Unexpected pre-check answer.");
      answers = got.files;
      this.precheckFailures = 0;
      this.precheckAnswered = true;
    } catch (e) {
      // An older server has no such endpoint: stop asking for the rest of the session. Other failures only skip this request, three in a row stop it too.
      if ((e instanceof ApiError && e.status === 404) || ++this.precheckFailures >= 3) this.precheckOff = true;
    }
    const at = new Map(batch.map((i, n) => [i.id, n]));
    this.items = this.items.map((i) => {
      const n = at.get(i.id);
      if (n === undefined || i.status !== "precheck") return i; // cancelled (or stopped) while the question was out
      const a = answers?.[n];
      if (a && a.known === true && typeof a.asset_id === "string") return { ...i, status: "known", progress: 1, assetId: a.asset_id, precheck: "done" };
      return { ...i, status: "queued", precheck: "done" };
    });
    this.prechecking = false;
    this.emit();
    for (const i of this.items) if (at.has(i.id) && i.status === "known") this.toAlbum(i);
    this.pump();
  }

  private set(id: number, p: Partial<UploadItem>) {
    const cur = this.current(id);
    if (cur) this.patch(cur, p);
  }

  /** A file that is in the library and has an album target: its photo is added to that album, in a batch with the others finishing about now. */
  private toAlbum(item: UploadItem | undefined) {
    if (!item?.album || !item.assetId || !this.deps.addToAlbum) return;
    this.queueAlbumAdd(item.album.id, item.album.title, item.assetId);
    const waiting = this.albumPending.get(item.album.id);
    if (waiting && waiting.ids.size >= (this.deps.albumBatchSize ?? ALBUM_BATCH)) void this.addBatch(item.album.id);
    else this.albumTimer ??= setTimeout(() => this.flushAlbums(), this.deps.albumFlushMs ?? ALBUM_FLUSH_MS);
  }

  private queueAlbumAdd(albumId: string, title: string, assetId: string) {
    if (this.albumGone.has(albumId)) {
      this.noteProblem(albumId, title, [assetId], true); // already known to be gone: counted, not sent
      return;
    }
    const waiting = this.albumPending.get(albumId) ?? { title, ids: new Set<string>() };
    waiting.ids.add(assetId);
    this.albumPending.set(albumId, waiting);
  }

  private flushAlbums() {
    clearTimeout(this.albumTimer);
    this.albumTimer = undefined;
    for (const albumId of [...this.albumPending.keys()]) void this.addBatch(albumId);
  }

  /** One request for what has collected for an album, tried a few times; a missing album (404) or another refusal is not retried. */
  private async addBatch(albumId: string) {
    const waiting = this.albumPending.get(albumId);
    const add = this.deps.addToAlbum;
    if (!waiting || !add) return;
    this.albumPending.delete(albumId);
    const ids = [...waiting.ids];
    for (let attempt = 1; ; attempt++) {
      try {
        await add(albumId, ids);
        this.albumListeners.forEach((l) => l(albumId, ids.length));
        return;
      } catch (e) {
        if (e instanceof ApiError && e.status === 404) {
          this.albumGone.add(albumId);
          this.noteProblem(albumId, waiting.title, ids, true);
          return;
        }
        if (attempt >= ALBUM_ATTEMPTS || !retryable(e)) {
          this.noteProblem(albumId, waiting.title, ids, false, e instanceof Error ? e.message : undefined);
          return;
        }
        await this.delay(attempt);
      }
    }
  }

  private noteProblem(albumId: string, title: string, ids: string[], gone: boolean, message?: string) {
    const p = this.problems.get(albumId) ?? { albumId, title, count: 0, gone, ids: new Set<string>() };
    for (const id of ids) p.ids.add(id);
    p.count = p.ids.size;
    p.gone = p.gone || gone;
    if (message) p.message = message;
    this.problems.set(albumId, p);
    this.publishProblems();
  }

  private publishProblems() {
    this.problemSnapshot = [...this.problems.values()].map(({ albumId, title, count, gone, message }) => ({ albumId, title, count, gone, ...(message ? { message } : {}) }));
    this.listeners.forEach((l) => l());
  }

  private fail(id: number, e: unknown) {
    const block = blockOf(e);
    if (block) {
      // Every further file would be refused too: stop the ones not started and say why, once. Files already checked were accepted and go on.
      this.items = this.items.map((i) => (i.status === "queued" || i.status === "precheck" ? { ...i, status: "stopped", error: block.message, block } : i));
      // Files read alongside this one are refused for the same reason: one says so, the others count as not started.
      const told = this.items.some((i) => i.id !== id && i.status === "failed" && i.block);
      this.set(id, { status: told ? "stopped" : "failed", error: block.message, block });
      return;
    }
    this.set(id, { status: "failed", error: e instanceof Error ? e.message : "Upload failed." });
  }

  /** Stage one: read the file (its sha256) and ask the server about it. It ends as a duplicate, as `ready` with a plan, or failed. */
  private async read(id: number, run: AbortController) {
    const { signal } = run;
    const file = this.current(id)!.file;
    const takeoutOf = this.current(id)!.takeout;
    // A cancel patches the item at once; everything this read does afterwards must leave it canceled.
    try {
      if (file.size === 0) throw new Error("The file is empty.");
      const sha256 = await until(signal, this.deps.hash(file, (d) => signal.aborted || this.set(id, { progress: d / file.size }), signal));
      if (signal.aborted) return;
      this.set(id, { status: "checking", progress: 1 });
      const takeout = await until(signal, Promise.resolve(takeoutOf?.()));
      await until(signal, this.aborting.get(id) ?? Promise.resolve()); // a retry after a cancel waits for that cancel's abort to land
      const asked = this.deps.api.checkUpload({
        sha256,
        size_bytes: file.size,
        filename: file.name,
        content_type: contentTypeOf(file),
        file_modified_at: new Date(file.lastModified).toISOString(),
        transport: "proxy",
        ...(takeout ? { takeout } : {}),
      });
      // `until` stops waiting at a cancel, but the server may still answer with an upload session nobody will use: give that up too.
      void asked.then((c) => signal.aborted && c.status === "upload" && this.abortSession(id, c.upload_id), () => {});
      const check = await until(signal, asked);
      if (signal.aborted) return; // canceled while the server was answering: never ready, never a duplicate row
      if (check.status === "exists") {
        this.set(id, { status: "duplicate", progress: 1, assetId: check.asset_id });
        this.toAlbum(this.current(id));
        return;
      }
      if (!this.current(id)) return; // cleared meanwhile
      this.plans.set(id, check);
      this.sessions.set(id, check.upload_id);
      this.set(id, { status: "ready", progress: 0 });
    } catch (e) {
      if (!signal.aborted) this.fail(id, e);
    } finally {
      if (this.runs.get(id) === run) this.runs.delete(id);
    }
  }

  /** Stage two: send the parts the server does not have and complete the upload. */
  private async send(id: number, check: UploadPlan, run: AbortController) {
    const { signal } = run;
    const set = (p: Partial<UploadItem>) => {
      if (!signal.aborted) this.set(id, p); // a late progress event must not bring a canceled file back
    };
    const file = this.current(id)!.file;
    try {
      const have = new Map<number, number>(); // bytes sent per part, for the progress bar
      const partLen = (n: number) => Math.min(check.part_size, file.size - (n - 1) * check.part_size);
      let resumed = 0;
      for (const d of check.uploaded) {
        have.set(d.number, partLen(d.number));
        resumed += partLen(d.number);
      }
      const report = () => {
        let held = 0;
        have.forEach((v) => (held += v));
        set({ status: "uploading", progress: Math.min(1, held / file.size), sent: Math.max(0, held - resumed) });
      };
      report();
      const etags: DonePart[] = [...check.uploaded];
      await until(signal, Promise.all(
        check.parts.map((p) =>
          this.parts.run(async () => {
            const start = (p.number - 1) * check.part_size;
            const blob = file.slice(start, start + partLen(p.number));
            for (let attempt = 1; ; attempt++) {
              if (signal.aborted) throw canceledError();
              try {
                const { etag } = await this.deps.api.putPart(p.url, blob, {
                  signal,
                  onProgress: (loaded) => {
                    have.set(p.number, Math.min(loaded, blob.size));
                    report();
                  },
                });
                have.set(p.number, blob.size);
                report();
                etags.push({ number: p.number, etag });
                return;
              } catch (e) {
                have.set(p.number, 0);
                if (signal.aborted || attempt >= this.maxAttempts || !retryable(e)) throw e;
                await this.delay(attempt);
              }
            }
          }),
        ),
      ));
      if (signal.aborted) return;
      this.completing.add(id); // from here a cancel is too late: the file ends up in the library
      const { asset_id } = await this.deps.api.completeUpload(
        check.upload_id,
        etags.sort((a, b) => a.number - b.number),
      );
      this.sessions.delete(id);
      const done = this.current(id);
      if (done) {
        const item = this.patch(done, { status: "done", progress: 1, assetId: asset_id });
        this.doneListeners.forEach((l) => l(item));
        this.toAlbum(item);
      }
    } catch (e) {
      if (!signal.aborted) this.fail(id, e);
    }
  }
}

const ALBUM_ATTEMPTS = 3;
const ALBUM_FLUSH_MS = 500;
const ALBUM_BATCH = 200;

type UploadPlan = Extract<CheckResponse, { status: "upload" }>;

const FINISHED: UploadStatus[] = ["done", "duplicate", "known", "failed", "stopped", "canceled"];
const CANCELABLE: UploadStatus[] = ["queued", "precheck", "hashing", "checking", "ready", "uploading"];

/** Files per pre-check request: a small first one so the first reads start at once, then bigger ones (the server takes up to 200). */
const PRECHECK_FIRST_BATCH = 20;
const PRECHECK_BATCH = 100;
/** Ask about the next files again once fewer than this many are left to read. */
const PRECHECK_AHEAD = 50;

/** A refusal by the account's storage quota or daily cap (not a single file that is too big: that fails alone). */
function blockOf(e: unknown): UploadBlock | null {
  if (!(e instanceof ApiError) || (e.code !== "quota_exceeded" && e.code !== "daily_cap_exceeded")) return null;
  const at = e.details?.retry_at;
  return { code: e.code, message: e.message, retryAt: typeof at === "string" ? at : null };
}

export function summarize(items: readonly UploadItem[]): Summary {
  let done = 0, duplicate = 0, known = 0, failed = 0, stopped = 0, canceled = 0, retryable = 0, bytes = 0, got = 0, sent = 0;
  let blocked: UploadBlock | null = null;
  for (const i of items) {
    if (i.status === "done") done++;
    else if (i.status === "duplicate") duplicate++;
    else if (i.status === "known") known++;
    else if (i.status === "failed") {
      failed++;
      if (!i.block) retryable++;
    }
    else if (i.status === "stopped") stopped++;
    else if (i.status === "canceled") canceled++;
    if (i.block && (i.status === "failed" || i.status === "stopped")) blocked ??= i.block;
    bytes += i.file.size;
    got += i.file.size * (FINISHED.includes(i.status) ? 1 : i.status === "uploading" ? i.progress : 0);
    sent += i.sent ?? 0;
  }
  const finished = done + duplicate + known + failed + stopped + canceled;
  return {
    total: items.length,
    finished,
    done,
    duplicate,
    known,
    failed,
    stopped,
    canceled,
    blocked,
    active: finished < items.length,
    progress: bytes ? got / bytes : 1,
    bytesTotal: bytes,
    bytesSettled: got,
    bytesSent: sent,
    retryable,
    elapsedMs: 0,
  };
}

/**
 * The tray's order: while the batch runs, files in flight first (sending before reading), then the ones up next, then queued, then finished;
 * once it is over, failed files first so they are the first thing seen. Stable within each group, one pass.
 */
export function orderItems(items: readonly UploadItem[], active: boolean): UploadItem[] {
  const groups: UploadItem[][] = [[], [], [], [], [], []];
  for (const i of items) {
    let g: number;
    if (active) g = i.status === "uploading" ? 0 : i.status === "precheck" || i.status === "hashing" || i.status === "checking" ? 1 : i.status === "ready" ? 2 : i.status === "queued" ? 3 : 4;
    else g = i.status === "failed" ? 0 : i.status === "stopped" ? 1 : i.status === "canceled" ? 2 : 4;
    groups[g]!.push(i);
  }
  return groups.flat();
}
