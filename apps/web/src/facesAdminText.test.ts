import { describe, expect, it } from "vitest";
import type { FacesHealth } from "./api";
import { ENV_MBF, ENV_R50, advice, downloadProblem, memoryLimitLine, mismatch, recognizerLine, scanLine, settingValue, weightsLine } from "./facesAdminText";

const base = (over: Partial<FacesHealth> = {}, setting = "sface"): FacesHealth => ({
  enabled: true,
  recognizer: {
    setting,
    label: setting === "sface" ? "SFace (default)" : "ArcFace ResNet-50",
    model: "m",
    dimension: setting === "sface" ? 128 : 512,
    licence: "x",
    insightface: setting !== "sface",
    resident_mb: setting === "sface" ? 113 : 311,
  },
  settings: [],
  progress: null,
  worker: null,
  ...over,
});
const worker = (o: Partial<NonNullable<FacesHealth["worker"]>> = {}): NonNullable<FacesHealth["worker"]> => ({
  host: "w",
  reporting: true,
  recognizer: "sface",
  threads: 1,
  weights_present: true,
  last_download_error: null,
  last_download_error_at: null,
  memory_limit_bytes: null,
  ...o,
});

describe("faces admin text", () => {
  it("recommends a change only for SFace, notes it for MobileFaceNet, and says nothing for ResNet-50 or when faces are off", () => {
    expect(advice(base())).toBe("recommend");
    expect(advice(base({}, "arcface-mbf"))).toBe("note");
    expect(advice(base({}, "arcface-r50"))).toBe("none");
    expect(advice(base({ enabled: false }))).toBe("off");
  });

  it("gives the exact lines to put in the env file", () => {
    expect(ENV_R50.split("\n")).toEqual(["FACES_RECOGNIZER=arcface-r50", "FACES_ACCEPT_INSIGHTFACE_LICENSE=1", "WORKER_MEM_LIMIT=1536m"]);
    expect(ENV_MBF.split("\n")).toEqual(["FACES_RECOGNIZER=arcface-mbf", "FACES_ACCEPT_INSIGHTFACE_LICENSE=1"]);
  });

  it("describes the model, its weights and the scan", () => {
    expect(recognizerLine(base().recognizer)).toBe("128 numbers per face · about 113 MB of the worker's memory");
    expect(weightsLine(base())).toMatch(/not said anything/);
    expect(weightsLine(base({ worker: worker({ weights_present: true }) }))).toBe("In place on the worker.");
    expect(weightsLine(base({ worker: worker({ weights_present: false }) }, "arcface-r50"))).toMatch(/Not downloaded yet/);
    expect(weightsLine(base({ worker: worker({ weights_present: false }) }))).toMatch(/Missing from the worker's image/);
    const p = { scanned: 1200, total: 3000, found: 2100, queued: 1800, running: 1, failed: 2, model: "m", recognizer: "r", percent: 40 };
    expect(scanLine(p)).toBe("1,200 of 3,000 photos scanned (40%) · 2,100 faces found · 1,800 waiting, 2 failed");
    expect(scanLine({ ...p, total: 0, scanned: 0 })).toBe("No photos to scan yet.");
  });

  it("puts a failed download in words with its age, and a disagreeing worker as a warning", () => {
    const now = Date.parse("2026-12-06T12:00:00Z");
    const f = base({ worker: worker({ last_download_error: "connection refused", last_download_error_at: "2026-12-06T11:30:00Z" }) }, "arcface-mbf");
    expect(downloadProblem(f, now)).toBe("Could not get the model: connection refused (30 minutes ago). The worker is trying again; faces are not scanned until it works.");
    expect(downloadProblem(base({ worker: worker() }))).toBeNull();
    expect(mismatch(base({ worker: worker({ recognizer: "arcface-r50" }) }))).toMatch(/running arcface-r50 but .* reads sface/);
    expect(mismatch(base({ worker: worker() }))).toBeNull();
    expect(mismatch(base({ worker: worker({ reporting: false, recognizer: "arcface-r50" }) }))).toBeNull();
  });

  it("shows the memory limit only when it is known", () => {
    expect(memoryLimitLine(1280 * 1024 * 1024)).toBe("Worker memory limit 1.3 GB");
    expect(memoryLimitLine(null)).toBeNull();
    expect(settingValue(null)).toBe("—");
    expect(settingValue(2)).toBe("2");
  });
});
