import { createContext, useContext, useEffect, useMemo, useState, useSyncExternalStore, type ReactNode } from "react";
import { api } from "../api";
import { hashFile } from "./hash";
import { loadSkipKnown } from "./precheckPref";
import { UploadQueue, summarize, type AlbumProblem, type QueueDeps, type Summary, type UploadItem } from "./queue";

interface UploadContextValue {
  queue: UploadQueue;
  items: readonly UploadItem[];
  summary: Summary;
  /** Photos that are in the library but could not be put into their album. */
  albumProblems: readonly AlbumProblem[];
}

const UploadContext = createContext<UploadContextValue | null>(null);

/**
 * Owns the upload queue. Mounted in the authenticated shell, so uploads keep running while the user moves
 * between pages of the SPA, and a tab close is guarded while anything is in flight.
 */
export function UploadProvider({ children, deps }: { children: ReactNode; deps?: QueueDeps }) {
  const [queue] = useState(() => new UploadQueue(deps ?? { api, hash: hashFile, abortUpload: api.abortUpload, addToAlbum: (id, ids) => api.addToAlbum(id, ids), precheckEnabled: loadSkipKnown }));
  const items = useSyncExternalStore(queue.subscribe, queue.getSnapshot);
  const albumProblems = useSyncExternalStore(queue.subscribe, queue.getAlbumProblems);
  const summary = useMemo(() => ({ ...summarize(items), elapsedMs: queue.elapsedMs() }), [queue, items]);

  useEffect(() => {
    if (!summary.active) return;
    const guard = (e: BeforeUnloadEvent) => {
      e.preventDefault();
      e.returnValue = ""; // legacy browsers need a value to show the prompt
    };
    window.addEventListener("beforeunload", guard);
    return () => window.removeEventListener("beforeunload", guard);
  }, [summary.active]);

  const value = useMemo(() => ({ queue, items, summary, albumProblems }), [queue, items, summary, albumProblems]);
  return <UploadContext.Provider value={value}>{children}</UploadContext.Provider>;
}

export function useUploads(): UploadContextValue {
  const v = useContext(UploadContext);
  if (!v) throw new Error("useUploads must be used inside <UploadProvider>");
  return v;
}
