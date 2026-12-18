import { describe, expect, it } from "vitest";
import { CANCEL_ALL_CONFIRM_ABOVE, cancelAllPrompt, cancelLabel, countsLine, durationLabel, etaLabel, finishLine, processed, progressLine, needsCancelConfirm, retryCanceledLabel, rowLabel, skippedNote, speedLabel, stallNotice, tabTitle, uploadingTitle, verifyLabel, verifyOneLabel } from "./uploadText";

const MB = 1024 ** 2;
const GB = 1024 ** 3;
const MIN = 60_000;

describe("uploadText", () => {
  it("formats speed with the shared byte units, GB tier included", () => {
    expect(speedLabel(4.2 * MB)).toBe("4.2 MB/s");
    expect(speedLabel(300 * 1024)).toBe("300 KB/s");
    expect(speedLabel(1.5 * GB)).toBe("1.5 GB/s");
  });

  it("says how long is left", () => {
    expect(etaLabel(10_000)).toBe("less than a minute left");
    expect(etaLabel(29_000)).toBe("less than a minute left");
    expect(etaLabel(31_000)).toBe("about 1 min left");
    expect(etaLabel(21 * MIN)).toBe("about 21 min left");
    expect(etaLabel(59 * MIN)).toBe("about 59 min left");
    expect(etaLabel(60 * MIN)).toBe("about 1 h left");
    expect(etaLabel(125 * MIN)).toBe("about 2 h 5 min left");
    expect(etaLabel(119.7 * MIN)).toBe("about 2 h left"); // rounds up across the hour
  });

  it("says how long a batch took", () => {
    expect(durationLabel(400)).toBe("1 s");
    expect(durationLabel(45_000)).toBe("45 s");
    expect(durationLabel(33 * MIN)).toBe("33 min");
    expect(durationLabel(60 * MIN)).toBe("1 h");
    expect(durationLabel(125 * MIN)).toBe("2 h 5 min");
  });

  it("titles the batch by files processed, not counting those a quota left unstarted", () => {
    expect(uploadingTitle({ finished: 128, stopped: 0, total: 340 })).toBe("Uploading 128 of 340");
    expect(processed({ finished: 10, stopped: 4 })).toBe(6);
  });

  it("lists what is not obvious from the title, and the added count once the batch ends", () => {
    const s = { active: true, done: 9, duplicate: 26, known: 0, failed: 2, stopped: 3, canceled: 0 };
    expect(countsLine(s)).toBe("26 already in library · 2 failed · 3 not started");
    expect(countsLine({ ...s, active: false })).toBe("9 added · 26 already in library · 2 failed · 3 not started");
    expect(countsLine({ ...s, canceled: 3 })).toBe("26 already in library · 2 failed · 3 canceled · 3 not started");
    expect(countsLine({ active: false, done: 4, duplicate: 0, known: 0, failed: 0, stopped: 0, canceled: 3 })).toBe("4 added · 3 canceled");
    expect(countsLine({ active: true, done: 5, duplicate: 0, known: 0, failed: 0, stopped: 0, canceled: 0 })).toBe("");
    expect(countsLine({ active: false, done: 0, duplicate: 3, known: 0, failed: 0, stopped: 0, canceled: 0 })).toBe("3 already in library");
  });

  it("shows bytes, then speed and time left once known, or says files are being read", () => {
    const s = { bytesSettled: 3.1 * GB, bytesTotal: 8.4 * GB };
    expect(progressLine(s, 4.2 * MB, 21 * MIN, false)).toBe("3.1 GB of 8.4 GB · 4.2 MB/s · about 21 min left");
    expect(progressLine(s, null, null, false)).toBe("3.1 GB of 8.4 GB");
    expect(progressLine(s, 0, null, false)).toBe("3.1 GB of 8.4 GB · 0 B/s"); // speed known but ~0: no time left
    expect(progressLine({ bytesSettled: 0, bytesTotal: 8.4 * GB }, null, null, true)).toBe("0 B of 8.4 GB · Reading files…");
  });

  it("warns after 15 s without bytes, or when offline", () => {
    expect(stallNotice(false, null)).toBeNull();
    expect(stallNotice(false, 14_999)).toBeNull();
    expect(stallNotice(false, 20_400)).toBe("Nothing sent for 20 s · check your connection");
    expect(stallNotice(true, null)).toBe("You're offline");
    expect(stallNotice(true, 30_000)).toBe("You're offline");
  });

  it("summarises a finished batch, or nothing when nothing was sent", () => {
    expect(finishLine(8.4 * GB, 33 * MIN)).toBe("8.4 GB in 33 min · average 4.3 MB/s");
    expect(finishLine(5 * MB, 500)).toBe("5.0 MB in 1 s");
    expect(finishLine(0, 33 * MIN)).toBeNull();
  });

  it("puts the progress in the tab title", () => {
    expect(tabTitle(37, "Cyanotype")).toBe("37% · Uploading · Cyanotype");
    expect(tabTitle(100, "Library")).toBe("100% · Uploading · Library");
  });

  it("labels rows: a percent while sending", () => {
    expect(rowLabel({ status: "uploading", progress: 0.62, error: undefined })).toBe("62%");
    expect(rowLabel({ status: "hashing", progress: 0.4, error: undefined })).toBe("Reading 40%");
    expect(rowLabel({ status: "failed", progress: 0, error: "timed out" })).toBe("Failed: timed out");
    expect(rowLabel({ status: "failed", progress: 0, error: undefined })).toBe("Failed: upload error");
    expect(rowLabel({ status: "queued", progress: 0, error: undefined })).toBe("Waiting");
    expect(rowLabel({ status: "done", progress: 1, error: undefined })).toBe("Added");
    expect(rowLabel({ status: "canceled", progress: 0.3, error: undefined })).toBe("Canceled");
  });

  it("counts files skipped by name, size and date as already in the library, and says how many were not re-read", () => {
    const s = { active: false, done: 0, duplicate: 32, known: 380, failed: 0, stopped: 0, canceled: 0 };
    expect(countsLine(s)).toBe("412 already in library · 380 of them not re-read");
    expect(countsLine({ ...s, duplicate: 0, done: 5, failed: 1 })).toBe("5 added · 380 already in library · 380 of them not re-read · 1 failed");
    expect(countsLine({ ...s, known: 0 })).toBe("32 already in library");
    expect(rowLabel({ status: "known", progress: 1, error: undefined })).toBe("Already in library (not re-read)");
    expect(rowLabel({ status: "duplicate", progress: 1, error: undefined })).toBe("Already in library");
    expect(rowLabel({ status: "precheck", progress: 0, error: undefined })).toBe("Checking");
    expect(verifyLabel(380)).toBe("Verify 380 skipped files");
    expect(verifyLabel(1)).toBe("Verify 1 skipped file");
    expect(verifyOneLabel("a.jpg")).toBe("Verify a.jpg by reading it");
    expect(skippedNote).toMatch(/without reading/);
  });

  it("words the cancel controls, and asks before cancelling more than a handful", () => {
    expect(cancelLabel("DSC_0001.JPG")).toBe("Cancel upload of DSC_0001.JPG");
    expect(needsCancelConfirm(CANCEL_ALL_CONFIRM_ABOVE)).toBe(false);
    expect(needsCancelConfirm(CANCEL_ALL_CONFIRM_ABOVE + 1)).toBe(true);
    expect(needsCancelConfirm(1)).toBe(false);
    expect(cancelAllPrompt(12)).toBe("Cancel the 12 uploads that have not finished? Files already added stay in your library.");
    expect(retryCanceledLabel(3)).toBe("Retry 3 canceled");
  });
});
