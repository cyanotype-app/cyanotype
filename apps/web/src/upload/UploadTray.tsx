import { AnimatePresence, motion, useReducedMotion } from "motion/react";
import { Check, ChevronDown, ChevronUp, CircleAlert, X } from "lucide-react";
import { memo, useCallback, useEffect, useMemo, useState } from "react";
import { api, type MyUsage } from "../api";
import { blockText, limitsLine, meters, warningFor } from "../limitsText";
import { cn } from "../ui/cn";
import { useUploads } from "./UploadProvider";
import { orderItems, type AlbumProblem, type UploadItem, type UploadQueue } from "./queue";
import { useUploadStats } from "./useUploadStats";
import { bytesLabel } from "../adminText";
import { albumDestination, albumProblemLine, cancelAllPrompt, cancelLabel, countsLine, finishLine, needsCancelConfirm, progressLine, retryCanceledLabel, rowLabel, skippedNote, stallNotice, tabTitle, uploadingTitle, verifyLabel, verifyOneLabel } from "../uploadText";

const small = "h-8 rounded-full px-3 text-[0.8125rem] font-medium text-muted hover:bg-surface hover:text-fg";

const barClass =
  "block w-full appearance-none overflow-hidden rounded-full bg-surface [&::-moz-progress-bar]:bg-accent [&::-webkit-progress-bar]:bg-surface [&::-webkit-progress-value]:bg-accent [&::-webkit-progress-value]:transition-[width] [&::-webkit-progress-value]:duration-300";

/** One file. Memoized: items are copy-on-write, so with ~2,000 rows only the ones whose progress changed render again. */
const Row = memo(function Row({ item: i, onRetry, onCancel, onVerify }: { item: UploadItem; onRetry: (id: number) => void; onCancel: (id: number) => void; onVerify: (id: number) => void }) {
  const cancelable = i.status === "queued" || i.status === "precheck" || i.status === "hashing" || i.status === "checking" || i.status === "ready" || i.status === "uploading";
  const running = i.status === "hashing" || i.status === "uploading";
  return (
    <li className="flex flex-wrap items-center gap-x-2 gap-y-1 border-b border-line px-4 py-2 text-[0.8125rem] last:border-b-0">
      <span className={cn("min-w-0 flex-1 truncate", i.status === "known" && "basis-full sm:basis-0")} title={i.file.name}>
        {i.file.name}
      </span>
      <span className="shrink-0 text-muted tabular-nums">{bytesLabel(i.file.size)}</span>
      <span
        className={cn(
          "inline-flex min-w-0 items-center gap-1 text-muted tabular-nums",
          // "Already in library (not re-read)" is long: let it wrap onto its own line on a phone rather than cut the file name short.
          i.status === "known" ? "max-w-full" : "max-w-[45%] truncate",
          i.status === "failed" && "text-danger",
          i.status === "done" && "text-accent",
        )}
      >
        {i.status === "done" && <Check className="size-3.5" aria-hidden="true" />}
        {i.status === "failed" && <CircleAlert className="size-3.5" aria-hidden="true" />}
        {rowLabel(i)}
      </span>
      {((i.status === "failed" && !i.block) || i.status === "canceled") && (
        <button type="button" className={small} onClick={() => onRetry(i.id)}>
          Retry
        </button>
      )}
      {i.status === "known" && (
        <button type="button" className={small} onClick={() => onVerify(i.id)} aria-label={verifyOneLabel(i.file.name)} title="Read this file and check its content">
          Verify
        </button>
      )}
      {cancelable && (
        // Icon-only and tight so a 320 px row keeps room for the name; the 32 px target is the same height as the other row buttons.
        <button
          type="button"
          className="-mr-1.5 inline-flex size-8 shrink-0 items-center justify-center rounded-full text-muted hover:bg-surface hover:text-fg"
          aria-label={cancelLabel(i.file.name)}
          title="Cancel"
          onClick={() => onCancel(i.id)}
        >
          <X className="size-4" aria-hidden="true" />
        </button>
      )}
      {running && <progress className={cn(barClass, "h-[3px]")} max={1} value={i.progress} aria-label={`${i.file.name} progress`} />}
    </li>
  );
});

/** While a batch runs the tab title carries its progress, so it can be watched from another tab. */
function useTabTitle(active: boolean, progress: number) {
  const pct = Math.floor(progress * 100 + 1e-6); // 0.29 * 100 is 28.999…
  useEffect(() => {
    if (!active) return;
    const base = document.title;
    const mine = tabTitle(pct, base);
    document.title = mine;
    return () => {
      if (document.title === mine) document.title = base; // not if a page set its own title meanwhile
    };
  }, [active, pct]);
}

/** The account's limits while a batch runs, read when it starts and again when it finishes. Null without limits. */
function useUsage(active: boolean, hasItems: boolean): MyUsage | null {
  const [usage, setUsage] = useState<MyUsage | null>(null);
  useEffect(() => {
    if (!hasItems) return;
    let live = true;
    api
      .usage()
      .then((u) => live && setUsage(u))
      .catch(() => undefined); // the tray works without it
    return () => {
      live = false;
    };
  }, [active, hasItems]);
  return usage;
}

/** Photos that are in the library but did not make it into their album: said once per album, with a retry unless the album is gone. */
function AlbumProblems({ problems, queue }: { problems: readonly AlbumProblem[]; queue: UploadQueue }) {
  if (problems.length === 0) return null;
  const retryable = problems.some((p) => !p.gone);
  return (
    <div className="mx-4 my-3 rounded-xl bg-surface p-3 text-sm" role="alert">
      {problems.map((p) => (
        <p key={p.albumId} className="[overflow-wrap:anywhere]">
          <strong>{albumProblemLine(p)}</strong>
          {p.message && !p.gone && <span className="block text-muted">{p.message}</span>}
        </p>
      ))}
      <div className="mt-2 flex flex-wrap gap-2">
        {retryable && (
          <button type="button" className="h-8 rounded-full bg-accent px-3 text-[0.8125rem] font-medium text-on-accent" onClick={() => queue.retryAlbumAdds()}>
            Retry
          </button>
        )}
        <button type="button" className={small} onClick={() => queue.dismissAlbumProblems()}>
          Dismiss
        </button>
      </div>
    </div>
  );
}

/** Bottom-corner list of the current upload batch with an overall summary: a card above the tab bar on a phone. */
export function UploadTray() {
  const { items, summary, queue, albumProblems } = useUploads();
  const [open, setOpen] = useState(true);
  const [confirming, setConfirming] = useState(false);
  const reduce = useReducedMotion();
  const usage = useUsage(summary.active, items.length > 0);
  const stats = useUploadStats(queue, summary.active);
  const ordered = useMemo(() => orderItems(items, summary.active), [items, summary.active]);
  useTabTitle(summary.active, summary.progress);
  const retryOne = useCallback((id: number) => queue.retry(id), [queue]);
  const cancelOne = useCallback((id: number) => queue.cancel(id), [queue]);
  const verifyOne = useCallback((id: number) => queue.verify(id), [queue]);
  useEffect(() => {
    if (!summary.active) setConfirming(false); // a prompt left over from a batch that ended must not greet the next one
  }, [summary.active]);
  const destinations = useMemo(() => {
    const byId = new Map<string, string>();
    for (const i of items) if (i.album) byId.set(i.album.id, i.album.title);
    return [...byId.values()];
  }, [items]);
  if (items.length === 0 && albumProblems.length === 0) return null;
  if (items.length === 0) {
    // Everything was cleared but photos still could not be added to an album: that stays until it is retried or dismissed.
    return (
      <section
        aria-label="Uploads"
        className="fixed right-3 left-3 z-30 overflow-hidden rounded-card border border-line bg-card shadow-float md:right-4 md:left-auto md:w-[24rem]"
        style={{ bottom: "calc(max(var(--tabbar-h, 0px), var(--selbar-h, 0px)) + 4.5rem)" }}
      >
        <AlbumProblems problems={albumProblems} queue={queue} />
      </section>
    );
  }

  // Files are being read but none is sending yet.
  const reading = !items.some((i) => i.status === "uploading") && items.some((i) => i.status === "hashing");
  const counts = countsLine(summary);
  const remaining = summary.total - summary.finished;
  const cancelAll = () => {
    if (needsCancelConfirm(remaining)) setConfirming(true);
    else queue.cancelAll();
  };
  const stall = summary.active ? stallNotice(stats.offline, stats.idleMs) : null;
  const finish = summary.active ? null : finishLine(summary.bytesSent, summary.elapsedMs);
  const m = usage ? meters(usage) : null;
  const line = usage ? limitsLine(usage) : null;
  const warnings = [warningFor(m?.quota ?? null, "storage"), warningFor(m?.daily ?? null, "daily upload limit")].filter(
    (w): w is string => w !== null,
  );

  return (
    <motion.section
      aria-label="Uploads"
      initial={reduce ? false : { opacity: 0, y: 16 }}
      animate={{ opacity: 1, y: 0 }}
      transition={{ duration: 0.22, ease: [0.2, 0.8, 0.2, 1] }}
      className="fixed right-3 left-3 z-30 flex max-h-[60dvh] flex-col overflow-hidden rounded-card border border-line bg-card shadow-float md:right-4 md:left-auto md:w-[24rem]"
      style={{ bottom: "calc(max(var(--tabbar-h, 0px), var(--selbar-h, 0px)) + 4.5rem)" }}
    >
      <header className="flex items-center gap-2 px-4 pt-3 pb-2">
        <div className="min-w-0 flex-1">
          {/* The live region holds what changes per file; the per-second speed line below stays out of it. */}
          <div role="status">
            <strong className="block text-[0.9375rem] font-semibold">
              {summary.active ? uploadingTitle(summary) : summary.blocked ? "Uploads stopped" : "Uploads finished"}
            </strong>
            {counts && !summary.active && <div className="text-[0.8125rem] text-muted">{counts}</div>}
          </div>
          {destinations.length > 0 && <div className="truncate text-[0.8125rem] text-muted">{albumDestination(destinations, summary.active)}</div>}
          {summary.active && (
            <div className={cn("text-[0.8125rem] tabular-nums", stall ? "text-danger" : "text-muted")}>
              {stall ?? progressLine(summary, stats.speed, stats.eta, reading)}
            </div>
          )}
          {summary.active && counts && <div className="text-[0.8125rem] text-muted">{counts}</div>}
          <span className="sr-only" role="status">
            {stall ? "Uploads appear to be stalled" : ""}
          </span>
        </div>
        {summary.active && !confirming && (
          <button type="button" className={small} onClick={cancelAll}>
            Cancel all
          </button>
        )}
        <button type="button" className={small} onClick={() => setOpen((o) => !o)} aria-expanded={open}>
          {open ? <ChevronDown className="inline size-4" aria-hidden="true" /> : <ChevronUp className="inline size-4" aria-hidden="true" />}
          <span className="sr-only">{open ? "Hide" : "Show"}</span>
        </button>
        {!summary.active && (
          <button type="button" className={small} onClick={() => queue.clearFinished()}>
            Clear
          </button>
        )}
      </header>
      <div className="px-4 pb-3">
        <progress
          className={cn(barClass, "h-1")}
          max={1}
          value={summary.progress}
          aria-label="Overall upload progress"
        />
      </div>
      {summary.active && confirming && (
        <div className="mx-4 mb-3 rounded-xl bg-surface p-3 text-sm" role="alert">
          <strong>{cancelAllPrompt(remaining)}</strong>
          <div className="mt-2 flex flex-wrap gap-2">
            <button
              type="button"
              className="h-8 rounded-full bg-danger px-3 text-[0.8125rem] font-medium text-on-danger"
              onClick={() => {
                setConfirming(false);
                queue.cancelAll();
              }}
            >
              Cancel {remaining} uploads
            </button>
            <button type="button" className={small} onClick={() => setConfirming(false)}>
              Keep uploading
            </button>
          </div>
        </div>
      )}
      {(finish || summary.known > 0 || (!summary.active && (summary.retryable > 0 || summary.canceled > 0))) && (
        <div className="mx-4 mb-3 flex flex-wrap items-center gap-2 text-[0.8125rem]">
          <span className="min-w-40 flex-1 text-muted tabular-nums">{finish}</span>
          {summary.retryable > 0 && !summary.active && (
            <button type="button" className="h-8 rounded-full bg-accent px-3 text-[0.8125rem] font-medium text-on-accent" onClick={() => queue.retryFailed()}>
              Retry {summary.retryable} failed
            </button>
          )}
          {summary.canceled > 0 && !summary.active && (
            <button type="button" className="h-8 rounded-full bg-surface px-3 text-[0.8125rem] font-medium text-fg" onClick={() => queue.retryCanceled()}>
              {retryCanceledLabel(summary.canceled)}
            </button>
          )}
          {summary.known > 0 && (
            <button type="button" className="h-8 rounded-full bg-surface px-3 text-[0.8125rem] font-medium text-fg" onClick={() => queue.verifyKnown()}>
              {verifyLabel(summary.known)}
            </button>
          )}
        </div>
      )}
      {summary.known > 0 && (
        <p className="mx-4 mb-2 text-[0.8125rem] text-muted">{skippedNote}</p>
      )}
      <AlbumProblems problems={albumProblems} queue={queue} />
      {summary.blocked && (
        <div className="mx-4 mb-3 rounded-xl bg-surface p-3 text-sm" role="alert">
          <strong>{blockText(summary.blocked)}</strong>
          <div className="mt-0.5 text-muted">{summary.blocked.message}</div>
          <button type="button" className="mt-2 h-8 rounded-full bg-accent px-3 text-[0.8125rem] font-medium text-on-accent" onClick={() => queue.retryBlocked()}>
            Try again
          </button>
        </div>
      )}
      {line && (
        <p className="mx-4 mb-2 text-[0.8125rem] text-muted" aria-label="Your limits">
          {line}
        </p>
      )}
      {!summary.blocked &&
        warnings.map((w) => (
          <p key={w} className="mx-4 mb-2 text-[0.8125rem] text-danger" role="status">
            {w}
          </p>
        ))}
      <AnimatePresence initial={false}>
        {open && (
          <motion.ul
            key="list"
            initial={reduce ? false : { height: 0, opacity: 0 }}
            animate={{ height: "auto", opacity: 1 }}
            exit={{ height: 0, opacity: 0 }}
            transition={{ duration: 0.2 }}
            className="m-0 min-h-0 list-none overflow-y-auto border-t border-line p-0"
          >
            {ordered.map((i) => (
              <Row key={i.id} item={i} onRetry={retryOne} onCancel={cancelOne} onVerify={verifyOne} />
            ))}
          </motion.ul>
        )}
      </AnimatePresence>
    </motion.section>
  );
}
