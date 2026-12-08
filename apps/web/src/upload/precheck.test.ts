import { describe, expect, it, vi } from "vitest";
import { ApiError, type CheckResponse, type KnownRequest, type KnownResponse } from "../api";
import { UploadQueue, orderItems, summarize, type QueueDeps, type UploadItem, type UploadStatus } from "./queue";
import { PRECHECK_KEY, loadSkipKnown, saveSkipKnown } from "./precheckPref";

const MTIME = Date.UTC(2020, 0, 2, 3, 4, 5);
const file = (name: string, size: number, lastModified = MTIME) => new File([new Uint8Array(size)], name, { lastModified });
const sha = "ab".repeat(32);

/** A server that knows the files whose names are in `known` (by name only: the tests give every file the same size and date). */
function setup(known: (name: string) => boolean, deps: Partial<QueueDeps> = {}, over: Partial<QueueDeps["api"]> = {}) {
  const calls: string[] = []; // the order of requests to the server
  const checkKnown = vi.fn(async (req: KnownRequest): Promise<KnownResponse> => {
    calls.push(`known:${req.files.length}`);
    return { files: req.files.map((f) => (known(f.filename) ? { known: true, asset_id: `id-${f.filename}` } : { known: false })) };
  });
  const base = {
    checkKnown,
    checkUpload: vi.fn(async (r: { filename: string }): Promise<CheckResponse> => {
      calls.push(`check:${r.filename}`);
      return { status: "upload", upload_id: "up1", part_size: 10, parts: [{ number: 1, url: "/p/1" }], uploaded: [] };
    }),
    putPart: vi.fn(async () => ({ etag: '"e"' })),
    completeUpload: vi.fn(async () => ({ asset_id: "new" })),
  };
  const hash = vi.fn(async (f: File) => {
    calls.push(`hash:${f.name}`);
    return sha;
  });
  const q = new UploadQueue({ api: { ...base, ...over }, hash, delay: async () => {}, ...deps });
  return { q, api: base, hash, calls, checkKnown };
}
const settle = async (q: UploadQueue) => {
  await vi.waitFor(() => expect(q.active).toBe(false));
  return q.getSnapshot();
};
const statuses = (q: UploadQueue) => q.getSnapshot().map((i) => i.status);

describe("upload pre-check", () => {
  it("skips a file the server knows without reading it: finished, settled, never sent, no added event", async () => {
    const { q, api, hash } = setup((n) => n === "a.jpg");
    const added = vi.fn();
    q.onAssetAdded(added);
    q.add([file("a.jpg", 5), file("b.jpg", 5)]);
    const items = await settle(q);
    expect(items.map((i) => i.status)).toEqual(["known", "done"]);
    expect(items[0]?.assetId).toBe("id-a.jpg");
    expect(hash).toHaveBeenCalledTimes(1);
    expect(hash).toHaveBeenCalledWith(expect.objectContaining({ name: "b.jpg" }), expect.anything(), expect.anything());
    expect(api.checkUpload).toHaveBeenCalledTimes(1);
    expect(added).toHaveBeenCalledTimes(1); // b.jpg only
    expect(added.mock.calls[0]?.[0].file.name).toBe("b.jpg");
    const s = q.summary();
    expect(s).toMatchObject({ known: 1, duplicate: 0, done: 1, finished: 2, active: false, bytesSettled: 10, bytesTotal: 10, bytesSent: 5 }); // b.jpg's 5 bytes went over the network, a.jpg's did not
    expect(items[0]?.sent).toBeUndefined();
    expect(items[1]?.sent).toBe(5);
  });

  it("asks with the same name, size and date the check call sends", async () => {
    const { q, checkKnown, api } = setup(() => false);
    q.add([file("IMG 1.CR3", 7)]);
    await settle(q);
    expect(checkKnown).toHaveBeenCalledWith({ files: [{ filename: "IMG 1.CR3", size_bytes: 7, file_modified_at: "2020-01-02T03:04:05.000Z" }] });
    expect(api.checkUpload).toHaveBeenCalledWith(expect.objectContaining({ filename: "IMG 1.CR3", size_bytes: 7, file_modified_at: "2020-01-02T03:04:05.000Z" }));
  });

  it("asks in batches in the order added (a small first one), never one request per file", async () => {
    const { q, checkKnown } = setup(() => true);
    q.add(Array.from({ length: 250 }, (_, n) => file(`f${String(n).padStart(3, "0")}.jpg`, 3)));
    const items = await settle(q);
    expect(items.every((i) => i.status === "known")).toBe(true);
    const sizes = checkKnown.mock.calls.map((c) => c[0].files.length);
    expect(sizes[0]).toBe(20);
    expect(Math.max(...sizes)).toBeLessThanOrEqual(100);
    expect(sizes.reduce((a, b) => a + b, 0)).toBe(250);
    expect(sizes.length).toBeLessThan(10);
    const asked = checkKnown.mock.calls.flatMap((c) => c[0].files.map((f) => f.filename));
    expect(asked).toEqual([...asked].sort());
  });

  it("does not hold up the first reads for the later batches, and still reads files in the order added", async () => {
    const { q, calls } = setup((n) => n >= "f100");
    q.add(Array.from({ length: 150 }, (_, n) => file(`f${String(n).padStart(3, "0")}.jpg`, 3)));
    await settle(q);
    expect(calls[0]).toBe("known:20");
    const hashed = calls.filter((c) => c.startsWith("hash:"));
    expect(hashed).toEqual([...hashed].sort());
    expect(hashed).toHaveLength(100);
    expect(calls.indexOf("hash:f000.jpg")).toBeGreaterThan(0); // asked about before it was read
  });

  it("falls back to the normal path when the request fails: every file is read and checked, and the upload succeeds", async () => {
    const { q, hash } = setup(() => true, {}, { checkKnown: vi.fn(async () => { throw new ApiError(0, "Network error"); }) });
    q.add([file("a.jpg", 5), file("b.jpg", 5)]);
    expect((await settle(q)).map((i) => i.status)).toEqual(["done", "done"]);
    expect(hash).toHaveBeenCalledTimes(2);
  });

  it("falls back on a 429 and on a malformed answer, one batch at a time", async () => {
    const answers: (() => Promise<KnownResponse>)[] = [
      async () => { throw new ApiError(429, "Slow down"); },
      async () => ({ files: [] }),
      async () => ({ files: [{ known: true, asset_id: "x" }] }),
    ];
    const checkKnown = vi.fn(async () => answers.shift()!());
    const { q, hash } = setup(() => false, { precheckTimeoutMs: 1000 }, { checkKnown });
    q.add([file("a.jpg", 5)]);
    await settle(q);
    q.clearFinished();
    q.add([file("b.jpg", 5)]);
    await settle(q);
    q.clearFinished();
    q.add([file("c.jpg", 5)]);
    expect((await settle(q)).map((i) => i.status)).toEqual(["known"]); // the third answer is good and was still asked
    expect(hash).toHaveBeenCalledTimes(2);
  });

  it("falls back when the request never answers", async () => {
    const { q, hash } = setup(() => false, { precheckTimeoutMs: 20 }, { checkKnown: vi.fn(() => new Promise<KnownResponse>(() => {})) });
    q.add([file("a.jpg", 5)]);
    expect((await settle(q)).map((i) => i.status)).toEqual(["done"]);
    expect(hash).toHaveBeenCalledTimes(1);
  });

  it("stops asking for the rest of the session after a 404 (an older server)", async () => {
    const checkKnown = vi.fn(async () => { throw new ApiError(404, "Not found"); });
    const { q, hash } = setup(() => false, {}, { checkKnown });
    q.add(Array.from({ length: 30 }, (_, n) => file(`a${n}.jpg`, 3)));
    await settle(q);
    expect(checkKnown).toHaveBeenCalledTimes(1);
    expect(hash).toHaveBeenCalledTimes(30);
    q.clearFinished();
    q.add([file("later.jpg", 3)]);
    expect((await settle(q)).map((i) => i.status)).toEqual(["done"]);
    expect(checkKnown).toHaveBeenCalledTimes(1);
  });

  it("stops asking after three failures in a row, but not after scattered ones", async () => {
    let n = 0;
    const checkKnown = vi.fn(async (): Promise<KnownResponse> => {
      n++;
      if (n % 2 === 1) throw new ApiError(500, "boom");
      return { files: [{ known: false }] };
    });
    const { q } = setup(() => false, {}, { checkKnown });
    for (let k = 0; k < 6; k++) {
      q.add([file(`s${k}.jpg`, 3)]);
      await settle(q);
      q.clearFinished();
    }
    expect(checkKnown).toHaveBeenCalledTimes(6);
    const always = vi.fn(async () => { throw new ApiError(500, "boom"); });
    const two = setup(() => false, {}, { checkKnown: always });
    for (let k = 0; k < 6; k++) {
      two.q.add([file(`t${k}.jpg`, 3)]);
      await settle(two.q);
      two.q.clearFinished();
    }
    expect(always).toHaveBeenCalledTimes(3);
  });

  it("with the setting off the request sequence is exactly the old one: no pre-check call at all", async () => {
    const off = setup(() => true, { precheckEnabled: () => false });
    off.q.add([file("a.jpg", 5), file("b.jpg", 5)]);
    await settle(off.q);
    expect(off.checkKnown).not.toHaveBeenCalled();
    expect(off.calls.filter((c) => c.startsWith("known"))).toEqual([]);
    expect(statuses(off.q)).toEqual(["done", "done"]);
    // The same files without checkKnown in the api behave the same.
    const bare = setup(() => true, {}, { checkKnown: undefined });
    bare.q.add([file("a.jpg", 5), file("b.jpg", 5)]);
    await settle(bare.q);
    expect(bare.calls).toEqual(off.calls);
  });

  it("never asks about Takeout files (their check call carries metadata an existing photo still needs), empty files or files with no date", async () => {
    const { q, checkKnown, api } = setup(() => true);
    q.add([file("t.jpg", 5)], async () => ({ album: "Trip", favorites: false }));
    await settle(q);
    expect(checkKnown).not.toHaveBeenCalled();
    expect(api.checkUpload).toHaveBeenCalledWith(expect.objectContaining({ takeout: { album: "Trip", favorites: false } }));
    q.clearFinished();
    q.add([file("empty.jpg", 0), file("nodate.jpg", 5, 0)]);
    const items = await settle(q);
    expect(items.map((i) => i.status)).toEqual(["failed", "done"]);
    expect(checkKnown).not.toHaveBeenCalled();
  });

  it("verify() reads a skipped file in full: a file that differs is uploaded, the same one is a hash-verified duplicate", async () => {
    let differs = true;
    const { q, api, hash } = setup((n) => n !== "new.jpg", {}, {
      checkUpload: vi.fn(async (r: { filename: string }): Promise<CheckResponse> =>
        r.filename === "same.jpg" || !differs
          ? { status: "exists", asset_id: "lib" }
          : { status: "upload", upload_id: "u", part_size: 10, parts: [{ number: 1, url: "/p/1" }], uploaded: [] }),
    });
    const added = vi.fn();
    q.onAssetAdded(added);
    q.add([file("same.jpg", 5), file("changed.jpg", 5)]);
    await settle(q);
    expect(statuses(q)).toEqual(["known", "known"]);
    expect(hash).not.toHaveBeenCalled();
    q.verifyKnown();
    expect(statuses(q).every((s) => s === "queued" || s === "hashing")).toBe(true);
    const items = await settle(q);
    expect(items.map((i) => i.status)).toEqual(["duplicate", "done"]);
    expect(items[0]?.assetId).toBe("lib");
    expect(hash).toHaveBeenCalledTimes(2);
    expect(api.putPart).toHaveBeenCalledTimes(1);
    expect(added).toHaveBeenCalledTimes(1);
    expect(api.completeUpload).toHaveBeenCalledTimes(1);
    expect(q.summary()).toMatchObject({ known: 0, duplicate: 1, done: 1 });
    differs = false;
  });

  it("verify(id) re-queues one skipped file and leaves the others; it is not asked about again", async () => {
    const { q, checkKnown } = setup(() => true);
    q.add([file("a.jpg", 5), file("b.jpg", 5)]);
    await settle(q);
    const [a] = q.getSnapshot();
    q.verify(a!.id);
    q.verify(999); // unknown: nothing
    const items = await settle(q);
    expect(items.map((i) => i.status)).toEqual(["done", "known"]);
    expect(checkKnown).toHaveBeenCalledTimes(1);
  });

  it("cancel works while files are in the pre-check: they stay canceled when the answer arrives, the rest go on", async () => {
    let release: (r: KnownResponse) => void = () => {};
    const checkKnown = vi.fn(() => new Promise<KnownResponse>((r) => (release = r)));
    const { q, hash } = setup(() => false, {}, { checkKnown });
    q.add([file("a.jpg", 5), file("b.jpg", 5), file("c.jpg", 5)]);
    await vi.waitFor(() => expect(statuses(q)).toEqual(["precheck", "precheck", "precheck"]));
    expect(q.active).toBe(true);
    const [a] = q.getSnapshot();
    q.cancel(a!.id);
    expect(statuses(q)).toEqual(["canceled", "precheck", "precheck"]);
    release({ files: [{ known: true, asset_id: "x" }, { known: true, asset_id: "y" }, { known: false }] });
    const items = await settle(q);
    expect(items.map((i) => i.status)).toEqual(["canceled", "known", "done"]);
    expect(hash).toHaveBeenCalledTimes(1);
  });

  it("cancelAll during the pre-check ends the batch and nothing is read", async () => {
    let release: (r: KnownResponse) => void = () => {};
    const { q, hash } = setup(() => false, {}, { checkKnown: vi.fn(() => new Promise<KnownResponse>((r) => (release = r))) });
    q.add([file("a.jpg", 5), file("b.jpg", 5)]);
    await vi.waitFor(() => expect(statuses(q)).toEqual(["precheck", "precheck"]));
    q.cancelAll();
    expect(q.active).toBe(false);
    release({ files: [{ known: false }, { known: true, asset_id: "x" }] });
    await Promise.resolve();
    expect(statuses(q)).toEqual(["canceled", "canceled"]);
    expect(hash).not.toHaveBeenCalled();
  });

  it("a canceled file retried before its answer lands is asked about again and is not disturbed by the old answer", async () => {
    const releases: ((r: KnownResponse) => void)[] = [];
    const { q } = setup(() => false, {}, { checkKnown: vi.fn(() => new Promise<KnownResponse>((r) => releases.push(r))) });
    q.add([file("a.jpg", 5)]);
    await vi.waitFor(() => expect(statuses(q)).toEqual(["precheck"]));
    const [a] = q.getSnapshot();
    q.cancel(a!.id);
    q.retry(a!.id);
    expect(releases).toHaveLength(1); // still waiting on the first request: one at a time
    releases[0]!({ files: [{ known: true, asset_id: "x" }] }); // the old answer: the file is queued again, so it is not applied
    await vi.waitFor(() => expect(releases).toHaveLength(2)); // asked about again
    expect(statuses(q)).toEqual(["precheck"]);
    releases[1]!({ files: [{ known: true, asset_id: "y" }] });
    await vi.waitFor(() => expect(statuses(q)).toEqual(["known"]));
    expect(q.getSnapshot()[0]?.assetId).toBe("y");
  });

  it("a quota refusal stops the files still waiting for their answer, like the ones not yet read; their late answer changes nothing", async () => {
    let on = false;
    let refuse: (e: unknown) => void = () => {};
    let release: (r: KnownResponse) => void = () => {};
    const checkUpload = vi.fn(() => new Promise<CheckResponse>((_, reject) => (refuse = reject)));
    const { q } = setup(() => false, { precheckEnabled: () => on }, { checkKnown: vi.fn(() => new Promise<KnownResponse>((r) => (release = r))), checkUpload });
    q.add([file("x.jpg", 5)]); // read in full (no pre-check): its check call is the one the quota refuses
    on = true;
    q.add([file("y.jpg", 5)]);
    await vi.waitFor(() => expect(statuses(q)).toEqual(["checking", "precheck"]));
    refuse(new ApiError(413, "Over quota", "quota_exceeded"));
    await vi.waitFor(() => expect(statuses(q)).toEqual(["failed", "stopped"]));
    release({ files: [{ known: true, asset_id: "z" }] });
    await Promise.resolve();
    await vi.waitFor(() => expect(q.active).toBe(false));
    expect(statuses(q)).toEqual(["failed", "stopped"]);
    expect(q.summary().blocked).not.toBeNull();
  });
});

describe("pre-check statuses in the summary, order and tray groups", () => {
  const items = (l: UploadStatus[]): UploadItem[] => l.map((status, id) => ({ id, file: file(`${id}.jpg`, 10), status, progress: status === "uploading" ? 0.5 : 0 }));
  it("counts known files as finished and settled in full, apart from hash-verified duplicates", () => {
    const s = summarize(items(["known", "known", "duplicate", "done", "uploading", "precheck"]));
    expect(s).toMatchObject({ known: 2, duplicate: 1, done: 1, finished: 4, active: true, bytesTotal: 60, bytesSettled: 45, bytesSent: 0 });
    expect(summarize(items(["known"])).active).toBe(false);
  });
  it("lists files being asked about with the ones in flight, and known files with the finished", () => {
    const l = items(["known", "queued", "precheck", "uploading", "done", "ready"]);
    expect(orderItems(l, true).map((i) => i.id)).toEqual([3, 2, 5, 1, 0, 4]);
    expect(orderItems(items(["known", "failed", "done"]), false).map((i) => i.id)).toEqual([1, 0, 2]);
  });
});

describe("skip-known preference", () => {
  it("is on unless turned off, and survives storage that throws", () => {
    localStorage.removeItem(PRECHECK_KEY);
    expect(loadSkipKnown()).toBe(true);
    saveSkipKnown(false);
    expect(loadSkipKnown()).toBe(false);
    saveSkipKnown(true);
    expect(loadSkipKnown()).toBe(true);
    const get = vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => { throw new Error("blocked"); });
    const set = vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => { throw new Error("blocked"); });
    expect(loadSkipKnown()).toBe(true);
    expect(() => saveSkipKnown(false)).not.toThrow();
    get.mockRestore();
    set.mockRestore();
  });
});
