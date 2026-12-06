import { useEffect, useState } from "react";
import { etaMs, MIN_SPEED, RateMeter } from "./rate";
import type { UploadQueue } from "./queue";

export interface UploadStats {
  /** Bytes per second over the last ~10 s; null until there is a few seconds of data. */
  speed: number | null;
  /** Milliseconds left at that speed; null while the speed is unknown or ~0. */
  eta: number | null;
  /** Milliseconds since a byte last went out while a file is sending; null when nothing is sending. */
  idleMs: number | null;
  offline: boolean;
}

const NONE: UploadStats = { speed: null, eta: null, idleMs: null, offline: false };

/**
 * Speed, time left and stall state of the running batch, sampled once a second. Lives in the tray (not the provider), so the
 * tick re-renders the tray alone; progress events themselves only feed the queue.
 */
export function useUploadStats(queue: UploadQueue, active: boolean): UploadStats {
  const [tick, setTick] = useState<Omit<UploadStats, "offline">>(NONE);
  const [offline, setOffline] = useState(() => navigator.onLine === false);

  useEffect(() => {
    const sync = () => setOffline(navigator.onLine === false);
    window.addEventListener("online", sync);
    window.addEventListener("offline", sync);
    return () => {
      window.removeEventListener("online", sync);
      window.removeEventListener("offline", sync);
    };
  }, []);

  useEffect(() => {
    if (!active) {
      setTick(NONE);
      return;
    }
    const meter = new RateMeter();
    const sample = () => {
      const at = Date.now();
      const s = queue.summary();
      const items = queue.getSnapshot();
      const sending = items.some((i) => i.status === "uploading");
      meter.sample(s.bytesSent, at); // also between files, so a file sent whole between two ticks still counts
      if (!sending) meter.pause(at); // the stall clock only runs while something is sending
      const measured = meter.speed();
      const speed = !sending && measured !== null && measured < MIN_SPEED ? null : measured; // no "0 B/s" while only reading
      setTick({
        speed,
        eta: etaMs(s.bytesTotal - s.bytesSettled, speed),
        idleMs: sending ? meter.idleMs(at) : null,
      });
    };
    sample();
    const id = setInterval(sample, 1000);
    return () => clearInterval(id);
  }, [queue, active]);

  return { ...tick, offline: active && offline };
}
