// Upload speed and time left, from timestamped samples of "bytes sent so far". Pure (the clock is a parameter), so it is
// testable without timers; useUploadStats drives it once a second.

/** Below this the upload counts as not moving: no time left is shown (it would be hours of noise). */
export const MIN_SPEED = 1024; // bytes per second

export interface RateOptions {
  /** How far back the speed looks. */
  windowMs?: number;
  /** No speed until the samples span this long, so the first seconds don't show a wild number. */
  minSpanMs?: number;
}

export class RateMeter {
  private readonly windowMs: number;
  private readonly minSpanMs: number;
  private samples: { t: number; gained: number }[] = [];
  private last: number | null = null; // the previous counter value
  private gained = 0; // total bytes the counter went up by
  private lastGainAt = 0;

  constructor(
    o: RateOptions = {},
    private now: () => number = Date.now,
  ) {
    this.windowMs = o.windowMs ?? 10_000;
    this.minSpanMs = o.minSpanMs ?? 3_000;
  }

  /**
   * `sent` is the batch's bytes-sent counter. It can drop (a failed part retry takes its bytes back, a cleared file leaves);
   * only rises count, so the speed is never negative and a resent part counts as the traffic it is.
   */
  sample(sent: number, at: number = this.now()) {
    if (this.last === null) this.lastGainAt = at; // measuring starts now
    else if (sent > this.last) {
      this.gained += sent - this.last;
      this.lastGainAt = at;
    }
    this.last = sent;
    this.samples.push({ t: at, gained: this.gained });
    const from = at - this.windowMs;
    let drop = 0;
    while (drop < this.samples.length - 1 && this.samples[drop + 1]!.t <= from) drop++; // keep the newest sample at or before the window start
    if (drop) this.samples.splice(0, drop);
  }

  /**
   * Nothing is in flight right now (reading files, between files): restart the stall clock. The window is kept, so the
   * speed doesn't blink away in the gap between two small files; a long gap ages out of it on its own.
   */
  pause(at: number = this.now()) {
    this.lastGainAt = at;
  }

  /** Bytes per second over the window, or null until the samples span `minSpanMs`. */
  speed(): number | null {
    const a = this.samples[0];
    const b = this.samples[this.samples.length - 1];
    if (!a || !b || b.t - a.t < this.minSpanMs) return null;
    return ((b.gained - a.gained) * 1000) / (b.t - a.t);
  }

  /** Milliseconds since bytes last went up (or since measuring/pausing began). */
  idleMs(at: number = this.now()): number {
    return Math.max(0, at - this.lastGainAt);
  }
}

/** Milliseconds left at `speed` bytes per second; null while the speed is unknown or too low to say. */
export function etaMs(remaining: number, speed: number | null): number | null {
  if (speed === null || speed < MIN_SPEED || remaining <= 0) return null;
  return (remaining / speed) * 1000;
}
