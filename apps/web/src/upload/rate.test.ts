import { describe, expect, it } from "vitest";
import { etaMs, MIN_SPEED, RateMeter } from "./rate";

const MB = 1024 * 1024;

describe("RateMeter", () => {
  it("shows nothing until the samples span a few seconds", () => {
    const m = new RateMeter();
    m.sample(0, 0);
    expect(m.speed()).toBeNull();
    m.sample(MB, 1000);
    m.sample(2 * MB, 2000);
    expect(m.speed()).toBeNull();
    m.sample(3 * MB, 3000);
    expect(m.speed()).toBe(MB);
  });

  it("averages over the last 10 s, so an old burst drops out", () => {
    const m = new RateMeter();
    for (let s = 0; s <= 5; s++) m.sample(s * 10 * MB, s * 1000); // 10 MB/s
    for (let s = 6; s <= 20; s++) m.sample(50 * MB + (s - 5) * MB, s * 1000); // then 1 MB/s
    expect(m.speed()).toBeCloseTo(MB, -3);
  });

  it("smooths a stutter: one stalled second inside the window does not zero the speed", () => {
    const m = new RateMeter();
    const sent = [0, 2, 4, 4, 6, 8, 10].map((n) => n * MB);
    sent.forEach((b, s) => m.sample(b, s * 1000));
    expect(m.speed()).toBeCloseTo((10 / 6) * MB, -3);
  });

  it("never goes negative when the counter drops (a part retry resets its bytes), and counts the resend as traffic", () => {
    const m = new RateMeter();
    m.sample(0, 0);
    m.sample(4 * MB, 1000);
    m.sample(0, 2000); // the part failed: its 4 MB go back to 0
    m.sample(2 * MB, 3000);
    m.sample(4 * MB, 4000);
    expect(m.speed()).toBe(2 * MB); // 8 MB over 4 s
    const flat = new RateMeter();
    flat.sample(5 * MB, 0);
    flat.sample(1 * MB, 4000);
    expect(flat.speed()).toBe(0);
  });

  it("tracks the time since bytes last went up, for the stall notice", () => {
    const m = new RateMeter();
    m.sample(0, 0);
    m.sample(MB, 1000);
    m.sample(MB, 5000);
    m.sample(MB, 16_000);
    expect(m.idleMs(16_000)).toBe(15_000);
    m.sample(MB + 1, 17_000);
    expect(m.idleMs(17_500)).toBe(500);
  });

  it("pause() restarts the idle clock and keeps the window", () => {
    const m = new RateMeter();
    for (let s = 0; s <= 5; s++) m.sample(s * MB, s * 1000);
    m.sample(5 * MB, 6000);
    m.pause(6000);
    expect(m.speed()).toBeCloseTo((5 * MB) / 6); // a short gap between files dilutes the speed, it does not hide it
    expect(m.idleMs(7000)).toBe(1000);
    m.sample(5 * MB, 30_000);
    expect(m.speed()).toBe(0); // a long gap ages out of the window
  });

  it("uses the injected clock when no time is given", () => {
    let t = 0;
    const m = new RateMeter({}, () => t);
    m.sample(0);
    t = 4000;
    m.sample(8 * MB);
    expect(m.speed()).toBe(2 * MB);
    expect(m.idleMs()).toBe(0);
  });

  it("honours a custom window and span", () => {
    const m = new RateMeter({ windowMs: 2000, minSpanMs: 1000 });
    m.sample(0, 0);
    m.sample(MB, 1000);
    expect(m.speed()).toBe(MB);
  });
});

describe("etaMs", () => {
  it("is remaining over speed", () => {
    expect(etaMs(100 * MB, 2 * MB)).toBe(50_000);
  });
  it("is null while the speed is unknown, ~0, or nothing is left", () => {
    expect(etaMs(MB, null)).toBeNull();
    expect(etaMs(MB, 0)).toBeNull();
    expect(etaMs(MB, MIN_SPEED - 1)).toBeNull();
    expect(etaMs(0, MB)).toBeNull();
    expect(etaMs(-5, MB)).toBeNull();
  });
});
