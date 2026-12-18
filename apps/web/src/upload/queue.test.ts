import { describe, expect, it, vi } from "vitest";
import { ApiError, type CheckResponse } from "../api";
import { UploadQueue, orderItems, summarize, type QueueDeps, type UploadItem, type UploadStatus } from "./queue";

const file = (name: string, size: number, type = "") => {
  const f = new File([new Uint8Array(size)], name, { type, lastModified: Date.UTC(2020, 0, 2, 3, 4, 5) });
  return f;
};
const onePart = vi.fn(
  async (): Promise<CheckResponse> => ({
    status: "upload",
    upload_id: "up1",
    part_size: 10,
    parts: [{ number: 1, url: "/p/1" }],
    uploaded: [],
  }),
);
const sha = "ab".repeat(32);

function setup(over: Partial<QueueDeps["api"]> = {}, deps: Partial<QueueDeps> = {}) {
  const base = {
    checkUpload: vi.fn(
      async (): Promise<CheckResponse> => ({
        status: "upload",
        upload_id: "up1",
        part_size: 10,
        parts: [
          { number: 1, url: "/p/1" },
          { number: 2, url: "/p/2" },
          { number: 3, url: "/p/3" },
        ],
        uploaded: [],
      }),
    ),
    putPart: vi.fn(async (url: string) => ({ etag: `"etag${url.slice(-1)}"` })),
    completeUpload: vi.fn(async () => ({ asset_id: "asset-1" })),
  };
  const api = { ...base, ...over };
  const q = new UploadQueue({ api, hash: async () => sha, delay: async () => {}, ...deps });
  return { api: base, q };
}
const settle = async (q: UploadQueue) => {
  await vi.waitFor(() => expect(q.active).toBe(false));
  return q.getSnapshot();
};

describe("UploadQueue", () => {
  it("hashes, checks with the proxy transport and metadata, uploads slices, completes", async () => {
    const { api, q } = setup();
    const added: UploadItem[] = [];
    q.onAssetAdded((i) => added.push(i));
    q.add([file("IMG.CR2", 25)]);
    const [it] = await settle(q);
    expect(it?.status).toBe("done");
    expect(it?.assetId).toBe("asset-1");
    expect(api.checkUpload).toHaveBeenCalledWith({
      sha256: sha,
      size_bytes: 25,
      filename: "IMG.CR2",
      content_type: "application/octet-stream",
      file_modified_at: "2020-01-02T03:04:05.000Z",
      transport: "proxy",
    });
    const sizes = api.putPart.mock.calls.map((c) => (c as unknown as [string, Blob])[1].size).sort((a, b) => a - b);
    expect(sizes).toEqual([5, 10, 10]);
    expect(api.completeUpload).toHaveBeenCalledWith("up1", [
      { number: 1, etag: '"etag1"' },
      { number: 2, etag: '"etag2"' },
      { number: 3, etag: '"etag3"' },
    ]);
    expect(added).toHaveLength(1);
  });

  it("marks existing content as a duplicate without uploading", async () => {
    const { api, q } = setup({ checkUpload: vi.fn(async () => ({ status: "exists" as const, asset_id: "a9" })) });
    const added = vi.fn();
    q.onAssetAdded(added);
    q.add([file("a.jpg", 5, "image/jpeg")]);
    expect((await settle(q))[0]?.status).toBe("duplicate");
    expect(api.putPart).not.toHaveBeenCalled();
    expect(added).not.toHaveBeenCalled();
  });

  it("resumes: only missing parts are sent, stored parts are passed to complete", async () => {
    const { api, q } = setup({
      checkUpload: vi.fn(async () => ({
        status: "upload" as const,
        upload_id: "up1",
        part_size: 10,
        parts: [{ number: 2, url: "/p/2" }],
        uploaded: [{ number: 1, etag: '"old"' }],
      })),
    });
    q.add([file("a.jpg", 15)]);
    expect((await settle(q))[0]?.status).toBe("done");
    expect(api.putPart).toHaveBeenCalledTimes(1);
    expect(api.completeUpload).toHaveBeenCalledWith("up1", [
      { number: 1, etag: '"old"' },
      { number: 2, etag: '"etag2"' },
    ]);
  });

  it("retries a part on network errors and 5xx, then succeeds", async () => {
    let n = 0;
    const putPart = vi.fn(async () => {
      if (++n === 1) throw new ApiError(0, "net");
      if (n === 2) throw new ApiError(502, "bad gateway");
      return { etag: '"ok"' };
    });
    const { q } = setup({ putPart, checkUpload: onePart }, {});
    q.add([file("a.jpg", 5)]);
    expect((await settle(q))[0]?.status).toBe("done");
    expect(putPart).toHaveBeenCalledTimes(3);
  });

  it("does not retry a 4xx, and reports the reason; retry() runs it again", async () => {
    const putPart = vi.fn().mockRejectedValueOnce(new ApiError(400, "part 1 must be exactly 5 bytes"));
    putPart.mockResolvedValue({ etag: '"ok"' });
    const { q } = setup({ putPart, checkUpload: onePart });
    q.add([file("a.jpg", 5)]);
    const [failed] = await settle(q);
    expect(failed?.status).toBe("failed");
    expect(failed?.error).toBe("part 1 must be exactly 5 bytes");
    expect(putPart).toHaveBeenCalledTimes(1);
    q.retry(failed!.id);
    expect((await settle(q))[0]?.status).toBe("done");
  });

  it("gives up after the attempt limit", async () => {
    const putPart = vi.fn().mockRejectedValue(new ApiError(503, "unavailable"));
    const { q } = setup({ putPart, checkUpload: onePart }, { maxAttempts: 3 });
    q.add([file("a.jpg", 5)]);
    expect((await settle(q))[0]?.status).toBe("failed");
    expect(putPart).toHaveBeenCalledTimes(3);
  });

  it("fails empty files without calling the server", async () => {
    const { api, q } = setup();
    q.add([file("empty.jpg", 0)]);
    const [it] = await settle(q);
    expect(it?.status).toBe("failed");
    expect(api.checkUpload).not.toHaveBeenCalled();
  });

  it("limits files sending to 2 and parts in flight to 3, and reads the next file meanwhile", async () => {
    let hashing = 0, maxHashing = 0, parts = 0, maxParts = 0;
    const gate: (() => void)[] = [];
    const { q } = setup(
      {
        checkUpload: vi.fn(async () => ({
          status: "upload" as const,
          upload_id: "u",
          part_size: 1,
          parts: [1, 2, 3, 4, 5, 6].map((number) => ({ number, url: `/p/${number}` })),
          uploaded: [],
        })),
        putPart: vi.fn(async () => {
          maxParts = Math.max(maxParts, ++parts);
          await new Promise<void>((r) => gate.push(r));
          parts--;
          return { etag: '"e"' };
        }),
      },
      {
        hash: async () => {
          maxHashing = Math.max(maxHashing, ++hashing);
          await Promise.resolve();
          hashing--;
          return sha;
        },
      },
    );
    q.add([file("a.jpg", 6), file("b.jpg", 6), file("c.jpg", 6)]);
    const statuses = () => q.getSnapshot().map((i) => i.status);
    await vi.waitFor(() => expect(maxParts).toBe(3));
    await vi.waitFor(() => expect(statuses()).toEqual(["uploading", "uploading", "ready"])); // the third is read and checked while it waits for a slot
    while (q.active) {
      gate.splice(0).forEach((r) => r());
      await new Promise((r) => setTimeout(r, 0));
    }
    expect(maxParts).toBe(3);
    expect(maxHashing).toBeLessThanOrEqual(4); // 2 readers, plus the sending slots while they have nothing to send
    expect(q.getSnapshot().every((i) => i.status === "done")).toBe(true);
  });

  it("reads ahead of the uploads: files the library has are settled while another is still sending", async () => {
    const gate: (() => void)[] = [];
    let n = 0;
    const checkUpload = vi.fn(async (): Promise<CheckResponse> =>
      n++ === 0 ? { status: "upload", upload_id: "u", part_size: 10, parts: [{ number: 1, url: "/p/1" }], uploaded: [] } : { status: "exists", asset_id: "old" },
    );
    const putPart = vi.fn(async () => {
      await new Promise<void>((r) => gate.push(r));
      return { etag: '"e"' };
    });
    const { q } = setup({ checkUpload, putPart }, { fileConcurrency: 1, readConcurrency: 1 });
    q.add([file("a.jpg", 5), file("b.jpg", 5), file("c.jpg", 5), file("d.jpg", 5)]);
    // The first file is still sending and the three behind it have already been read, checked and found in the library.
    await vi.waitFor(() => expect(q.getSnapshot().map((i) => i.status)).toEqual(["uploading", "duplicate", "duplicate", "duplicate"]));
    gate.splice(0).forEach((r) => r());
    await settle(q);
    expect(q.summary()).toMatchObject({ done: 1, duplicate: 3 });
  });

  it("stops reading ahead once enough files are waiting to send, and goes on as they leave", async () => {
    const gate: (() => void)[] = [];
    const putPart = vi.fn(async () => {
      await new Promise<void>((r) => gate.push(r));
      return { etag: '"e"' };
    });
    const { q } = setup({ checkUpload: onePart, putPart }, { fileConcurrency: 1, readConcurrency: 1, readAhead: 2 });
    q.add([1, 2, 3, 4, 5, 6].map((i) => file(`${i}.jpg`, 5)));
    const statuses = () => q.getSnapshot().map((i) => i.status);
    await vi.waitFor(() => expect(statuses()).toEqual(["uploading", "ready", "ready", "queued", "queued", "queued"]));
    await new Promise((r) => setTimeout(r, 5));
    expect(statuses().filter((s) => s === "queued")).toHaveLength(3); // no session is opened for a file that is far from its turn
    gate.splice(0).forEach((r) => r());
    await vi.waitFor(() => expect(statuses()).toEqual(["done", "uploading", "ready", "ready", "queued", "queued"]));
    while (q.active) {
      gate.splice(0).forEach((r) => r());
      await new Promise((r) => setTimeout(r, 0));
    }
    expect(statuses().every((s) => s === "done")).toBe(true);
  });

  it("a quota refusal stops the files not yet read; the ones read alongside count as not started, and checked ones still send", async () => {
    let n = 0;
    const checkUpload = vi.fn(async (): Promise<CheckResponse> => {
      if (n++ === 0) return { status: "upload", upload_id: "u", part_size: 10, parts: [{ number: 1, url: "/p/1" }], uploaded: [] };
      throw new ApiError(429, "full", "quota_exceeded");
    });
    const { q } = setup({ checkUpload });
    q.add([1, 2, 3, 4, 5, 6, 7, 8].map((i) => file(`${i}.jpg`, 5)));
    const items = await settle(q);
    expect(items[0]?.status).toBe("done");
    expect(q.summary()).toMatchObject({ done: 1, failed: 1, stopped: 6 });
    expect(q.summary().blocked?.code).toBe("quota_exceeded");
  });

  it("summarises progress and clears finished entries", async () => {
    const { q } = setup({ checkUpload: vi.fn(async () => ({ status: "exists" as const, asset_id: "a" })) });
    q.add([file("a.jpg", 5), file("b.jpg", 5)]);
    await settle(q);
    expect(q.summary()).toMatchObject({ total: 2, finished: 2, duplicate: 2, active: false, progress: 1 });
    q.clearFinished();
    expect(q.getSnapshot()).toHaveLength(0);
  });

  it("counts bytes: settled like the bar, sent only what went over the network", async () => {
    const checkUpload = vi
      .fn<QueueDeps["api"]["checkUpload"]>()
      .mockResolvedValueOnce({ status: "exists", asset_id: "x" }) // a duplicate: settled, never sent
      .mockResolvedValueOnce({ status: "upload", upload_id: "u", part_size: 10, parts: [{ number: 2, url: "/p/2" }], uploaded: [{ number: 1, etag: '"e1"' }] }); // part 1 was stored already
    const { q } = setup({ checkUpload }, { fileConcurrency: 1 });
    q.add([file("dup.jpg", 50), file("resumed.jpg", 15)]);
    await settle(q);
    expect(q.summary()).toMatchObject({ bytesTotal: 65, bytesSettled: 65, bytesSent: 5, progress: 1 }); // 15 minus the stored 10
  });

  it("takes a failed part's bytes back, so a retry is not counted twice", async () => {
    let n = 0;
    const seen: number[] = [];
    const putPart = vi.fn(async (_url: string, _blob: Blob, o?: { onProgress?: (n: number) => void }) => {
      o?.onProgress?.(4);
      seen.push(q.summary().bytesSent);
      if (++n === 1) throw new ApiError(502, "bad gateway");
      return { etag: '"ok"' };
    });
    const { q } = setup({ putPart, checkUpload: onePart });
    q.add([file("a.jpg", 5)]);
    await settle(q);
    expect(seen).toEqual([4, 4]); // not 8: the retry started from 0
    expect(q.summary().bytesSent).toBe(5);
  });

  it("times the batch by its active stretches: files added mid-batch extend it, a new batch from an empty tray starts over", async () => {
    let t = 1000;
    const gate: (() => void)[] = [];
    const putPart = vi.fn(async () => {
      await new Promise<void>((r) => gate.push(r));
      return { etag: '"e"' };
    });
    const { q } = setup({ putPart, checkUpload: onePart }, { now: () => t, fileConcurrency: 1 });
    q.add([file("a.jpg", 5)]);
    await vi.waitFor(() => expect(gate).toHaveLength(1));
    t += 4000;
    q.add([file("b.jpg", 5)]);
    t += 6000;
    expect(q.summary().elapsedMs).toBe(10_000);
    while (q.active) {
      gate.splice(0).forEach((r) => r());
      await new Promise((r) => setTimeout(r, 0));
    }
    t += 60_000; // idle time does not count
    expect(q.summary().elapsedMs).toBe(10_000);
    q.clearFinished();
    q.add([file("c.jpg", 5)]);
    t += 2000;
    expect(q.summary().elapsedMs).toBe(2000);
  });

  it("retryFailed() queues every failed file again", async () => {
    let calls = 0;
    const checkUpload = vi.fn(async () => {
      if (++calls <= 2) throw new ApiError(400, "nope");
      return { status: "exists" as const, asset_id: "a" };
    });
    const { q } = setup({ checkUpload }, { fileConcurrency: 1 });
    q.add([file("a.jpg", 5), file("b.jpg", 5)]);
    await settle(q);
    expect(q.summary()).toMatchObject({ failed: 2, retryable: 2 });
    q.add([file("c.jpg", 5)]);
    await settle(q);
    q.retryFailed();
    expect(q.getSnapshot().filter((i) => i.status === "failed")).toHaveLength(0);
    await settle(q);
    expect(q.getSnapshot().map((i) => i.status)).toEqual(["duplicate", "duplicate", "duplicate"]);
    expect(checkUpload).toHaveBeenCalledTimes(5);
  });

  it("retryFailed() leaves quota-blocked files to retryBlocked()", async () => {
    const checkUpload = vi.fn(async (): Promise<CheckResponse> => {
      throw new ApiError(429, "full", "quota_exceeded");
    });
    const { q } = setup({ checkUpload }, { fileConcurrency: 1 });
    q.add([file("a.jpg", 5), file("b.jpg", 5)]);
    await settle(q);
    expect(q.summary()).toMatchObject({ failed: 1, stopped: 1, retryable: 0 });
    q.retryFailed();
    expect(q.getSnapshot().map((i) => i.status)).toEqual(["failed", "stopped"]);
  });
});

describe("UploadQueue cancel", () => {
  /** A part PUT that waits until released and rejects like the real one when its signal aborts. */
  const holdParts = () => {
    const open: (() => void)[] = [];
    const signals: AbortSignal[] = [];
    const putPart = vi.fn(async (_url: string, _blob: Blob, o?: { signal?: AbortSignal }) => {
      if (o?.signal) signals.push(o.signal);
      await new Promise<void>((resolve, reject) => {
        open.push(resolve);
        o?.signal?.addEventListener("abort", () => reject(new ApiError(0, "Upload canceled.")));
      });
      return { etag: '"e"' };
    });
    return { putPart, open, signals, release: () => open.splice(0).forEach((r) => r()) };
  };
  const statuses = (q: UploadQueue) => q.getSnapshot().map((i) => i.status);

  it("cancels a queued file: it never starts, and the others go on", async () => {
    const checkUpload = vi.fn(onePart);
    const { q } = setup({ checkUpload }, { fileConcurrency: 1, readConcurrency: 1, readAhead: 1 });
    q.add([file("a.jpg", 5), file("b.jpg", 5), file("c.jpg", 5)]);
    q.cancel(q.getSnapshot()[2]!.id);
    await settle(q);
    expect(statuses(q)).toEqual(["done", "done", "canceled"]);
    expect(checkUpload).toHaveBeenCalledTimes(2);
    expect(q.summary()).toMatchObject({ done: 2, canceled: 1, finished: 3, active: false });
  });

  it("cancels a file being read: the hash is aborted, the slot goes to the next file, and it is never checked", async () => {
    const signals: AbortSignal[] = [];
    let first = true;
    const hash = vi.fn(async (_f: File, _p: (n: number) => void, signal?: AbortSignal) => {
      if (!first) return sha;
      first = false;
      signals.push(signal!);
      await new Promise<never>((_, reject) => signal!.addEventListener("abort", () => reject(new Error("Upload canceled."))));
      return sha;
    });
    const checkUpload = vi.fn(onePart);
    const { q } = setup({ checkUpload }, { hash, readConcurrency: 1, fileConcurrency: 1 });
    q.add([file("a.jpg", 5), file("b.jpg", 5)]);
    await vi.waitFor(() => expect(statuses(q)[0]).toBe("hashing"));
    q.cancel(q.getSnapshot()[0]!.id);
    expect(signals[0]!.aborted).toBe(true);
    await settle(q);
    expect(statuses(q)).toEqual(["canceled", "done"]);
    expect(checkUpload).toHaveBeenCalledTimes(1); // only b
    expect(q.getSnapshot()[0]?.error).toBeUndefined();
  });

  it("cancels a file being checked: the answer arriving later does not make it ready, and a quota refusal for it stops nothing", async () => {
    const answers: { ok: (c: CheckResponse) => void; no: (e: unknown) => void }[] = [];
    const checkUpload = vi.fn(() => new Promise<CheckResponse>((ok, no) => answers.push({ ok, no })));
    const { api, q } = setup({ checkUpload }, { readConcurrency: 1, fileConcurrency: 1 });
    q.add([file("a.jpg", 5), file("b.jpg", 5)]);
    await vi.waitFor(() => expect(statuses(q)[0]).toBe("checking"));
    q.cancel(q.getSnapshot()[0]!.id);
    expect(statuses(q)[0]).toBe("canceled");
    await vi.waitFor(() => expect(checkUpload).toHaveBeenCalledTimes(2)); // the slot was freed at once: b is being checked while a's answer is out
    answers[0]!.no(new ApiError(429, "full", "quota_exceeded")); // late, for a file nobody wants any more
    answers[1]!.ok(await onePart());
    await settle(q);
    expect(statuses(q)).toEqual(["canceled", "done"]);
    expect(q.summary().blocked).toBeNull();
    expect(api.putPart).toHaveBeenCalledTimes(1);
  });

  it("a late 'upload' answer for a canceled file leaves no plan behind and sends nothing", async () => {
    let answer: (c: CheckResponse) => void = () => {};
    const checkUpload = vi.fn(() => new Promise<CheckResponse>((r) => (answer = r)));
    const { api, q } = setup({ checkUpload });
    q.add([file("a.jpg", 5)]);
    await vi.waitFor(() => expect(statuses(q)[0]).toBe("checking"));
    q.cancel(q.getSnapshot()[0]!.id);
    answer(await onePart());
    await new Promise((r) => setTimeout(r, 0));
    expect(statuses(q)).toEqual(["canceled"]);
    expect(api.putPart).not.toHaveBeenCalled();
    expect(q.active).toBe(false);
  });

  it("cancels a ready file: its plan is dropped and the sending slot it was waiting for goes to the next", async () => {
    const h = holdParts();
    const { q } = setup({ checkUpload: onePart, putPart: h.putPart }, { fileConcurrency: 1, readConcurrency: 1 });
    q.add([file("a.jpg", 5), file("b.jpg", 5), file("c.jpg", 5)]);
    await vi.waitFor(() => expect(statuses(q)).toEqual(["uploading", "ready", "ready"]));
    q.cancel(q.getSnapshot()[1]!.id);
    expect(statuses(q)).toEqual(["uploading", "canceled", "ready"]);
    h.release();
    await vi.waitFor(() => expect(statuses(q)).toEqual(["done", "canceled", "uploading"]));
    h.release();
    await settle(q);
    expect(h.putPart).toHaveBeenCalledTimes(2); // never b
  });

  it("cancels a file that is uploading: part PUTs are aborted without a retry, the next file starts", async () => {
    const h = holdParts();
    const delay = vi.fn(async () => {});
    const { api, q } = setup({ putPart: h.putPart }, { fileConcurrency: 1, readConcurrency: 1, delay });
    q.add([file("a.jpg", 25), file("b.jpg", 25)]);
    await vi.waitFor(() => expect(h.putPart).toHaveBeenCalledTimes(3));
    q.cancel(q.getSnapshot()[0]!.id);
    expect(h.signals.every((s) => s.aborted)).toBe(true);
    await vi.waitFor(() => expect(h.putPart.mock.calls.length).toBeGreaterThan(3)); // b is sending now
    expect(h.putPart.mock.calls.slice(0, 3).map((c) => c[0]).sort()).toEqual(["/p/1", "/p/2", "/p/3"]); // a's parts: each once, no retry
    expect(delay).not.toHaveBeenCalled();
    expect(statuses(q)).toEqual(["canceled", "uploading"]);
    expect(api.completeUpload).not.toHaveBeenCalled();
    h.release();
    await settle(q);
    expect(statuses(q)).toEqual(["canceled", "done"]);
  });

  it("keeps the bytes a canceled file already sent in bytesSent and settles the rest so the bar completes", async () => {
    const reports: ((n: number) => void)[] = [];
    const putPart = vi.fn(async (_u: string, _b: Blob, o?: { onProgress?: (n: number) => void; signal?: AbortSignal }) => {
      reports.push((n) => o?.onProgress?.(n));
      await new Promise<void>((_, reject) => o?.signal?.addEventListener("abort", () => reject(new ApiError(0, "Upload canceled."))));
      return { etag: '"e"' };
    });
    const { q } = setup({ putPart, checkUpload: onePart });
    q.add([file("a.jpg", 10)]);
    await vi.waitFor(() => expect(reports).toHaveLength(1));
    reports[0]!(6);
    expect(q.summary()).toMatchObject({ bytesSent: 6, bytesSettled: 6 });
    q.cancel(q.getSnapshot()[0]!.id);
    reports[0]!(8); // a progress event arriving after the abort is ignored
    await new Promise((r) => setTimeout(r, 0));
    const s = q.summary();
    expect(s).toMatchObject({ canceled: 1, bytesSent: 6, bytesSettled: 10, bytesTotal: 10, progress: 1, active: false });
    expect(statuses(q)).toEqual(["canceled"]);
  });

  it("does not cancel a file whose upload is being completed: it ends up added", async () => {
    let finish: (v: { asset_id: string }) => void = () => {};
    const completeUpload = vi.fn(() => new Promise<{ asset_id: string }>((r) => (finish = r)));
    const { q } = setup({ completeUpload, checkUpload: onePart, putPart: vi.fn(async () => ({ etag: '"e"' })) });
    const added = vi.fn();
    q.onAssetAdded(added);
    q.add([file("a.jpg", 5)]);
    await vi.waitFor(() => expect(completeUpload).toHaveBeenCalled());
    q.cancel(q.getSnapshot()[0]!.id);
    q.cancelAll();
    expect(statuses(q)).toEqual(["uploading"]);
    finish({ asset_id: "A" });
    await settle(q);
    expect(statuses(q)).toEqual(["done"]);
    expect(added).toHaveBeenCalledTimes(1);
    expect(q.summary().canceled).toBe(0);
  });

  it("ignores a cancel for a finished or unknown file", async () => {
    const { q } = setup({ checkUpload: onePart });
    q.add([file("a.jpg", 5)]);
    await settle(q);
    const listener = vi.fn();
    q.subscribe(listener);
    q.cancel(q.getSnapshot()[0]!.id);
    q.cancel(999);
    expect(listener).not.toHaveBeenCalled();
    expect(statuses(q)).toEqual(["done"]);
  });

  it("cancelAll() stops everything in flight and waiting, leaves finished files alone, and ends the batch", async () => {
    const h = holdParts();
    let n = 0;
    const checkUpload = vi.fn(async (): Promise<CheckResponse> => (n++ === 0 ? { status: "exists", asset_id: "old" } : onePart()));
    const { q } = setup({ checkUpload, putPart: h.putPart }, { fileConcurrency: 1, readConcurrency: 1, readAhead: 1 });
    q.add([file("a.jpg", 5), file("b.jpg", 5), file("c.jpg", 5), file("d.jpg", 5)]);
    await vi.waitFor(() => expect(statuses(q)).toEqual(["duplicate", "uploading", "ready", "queued"]));
    q.cancelAll();
    expect(statuses(q)).toEqual(["duplicate", "canceled", "canceled", "canceled"]);
    expect(h.signals[0]!.aborted).toBe(true);
    expect(q.active).toBe(false);
    await new Promise((r) => setTimeout(r, 0));
    expect(h.putPart).toHaveBeenCalledTimes(1);
    expect(q.summary()).toMatchObject({ duplicate: 1, canceled: 3, finished: 4, active: false });
  });

  it("retry() queues a canceled file again and it uploads; retryFailed() leaves canceled files, retryCanceled() queues them", async () => {
    const { q } = setup({ checkUpload: onePart }, { fileConcurrency: 1, readConcurrency: 1, readAhead: 1 });
    q.add([file("a.jpg", 5), file("b.jpg", 5), file("c.jpg", 5)]);
    q.cancel(q.getSnapshot()[1]!.id);
    q.cancel(q.getSnapshot()[2]!.id);
    await settle(q);
    expect(statuses(q)).toEqual(["done", "canceled", "canceled"]);
    q.retryFailed();
    expect(statuses(q)).toEqual(["done", "canceled", "canceled"]);
    q.retry(q.getSnapshot()[1]!.id);
    await settle(q);
    expect(statuses(q)).toEqual(["done", "done", "canceled"]);
    q.retryCanceled();
    expect(statuses(q)[2]).not.toBe("canceled");
    await settle(q);
    expect(statuses(q)).toEqual(["done", "done", "done"]);
  });

  it("a canceled file that is retried while its old read is still out is not disturbed by the old read", async () => {
    const answers: ((c: CheckResponse) => void)[] = [];
    const checkUpload = vi.fn(() => new Promise<CheckResponse>((r) => answers.push(r)));
    const { api, q } = setup({ checkUpload });
    q.add([file("a.jpg", 5)]);
    await vi.waitFor(() => expect(answers).toHaveLength(1));
    const id = q.getSnapshot()[0]!.id;
    q.cancel(id);
    q.retry(id);
    await vi.waitFor(() => expect(answers).toHaveLength(2));
    answers[0]!(await onePart()); // the stale answer
    answers[1]!(await onePart());
    await settle(q);
    expect(statuses(q)).toEqual(["done"]);
    expect(api.putPart).toHaveBeenCalledTimes(1);
  });

  it("clearFinished() drops canceled files", async () => {
    const { q } = setup({ checkUpload: onePart });
    q.add([file("a.jpg", 5)]);
    q.cancelAll();
    q.clearFinished();
    expect(q.getSnapshot()).toHaveLength(0);
  });
});

describe("orderItems", () => {
  const items = (statuses: UploadStatus[]): UploadItem[] => statuses.map((status, id) => ({ id, file: file(`${id}.jpg`, 1), status, progress: 0 }));
  const ids = (l: UploadItem[]) => l.map((i) => i.id);

  it("puts files in flight first (sending before reading), then queued, then finished, keeping the order within each", () => {
    const l = items(["done", "queued", "hashing", "failed", "uploading", "queued", "checking", "uploading", "duplicate"]);
    expect(ids(orderItems(l, true))).toEqual([4, 7, 2, 6, 1, 5, 0, 3, 8]);
  });

  it("puts failed files first once the batch is over, then the ones not started", () => {
    const l = items(["done", "stopped", "failed", "duplicate", "failed"]);
    expect(ids(orderItems(l, false))).toEqual([2, 4, 1, 0, 3]);
  });

  it("puts canceled files after failed and not started ones once the batch is over", () => {
    const l = items(["done", "canceled", "stopped", "failed"]);
    expect(ids(orderItems(l, false))).toEqual([3, 2, 1, 0]);
    expect(ids(orderItems(items(["canceled", "queued"]), true))).toEqual([1, 0]);
  });

  it("does not change its input", () => {
    const l = items(["done", "uploading"]);
    orderItems(l, true);
    expect(ids(l)).toEqual([0, 1]);
  });
});

describe("summarize bytes", () => {
  it("settles finished files in full and uploading ones by progress; sent sums the items", () => {
    const f = (size: number, status: UploadStatus, progress: number, sent?: number): UploadItem => ({
      id: size,
      file: file("x.jpg", size),
      status,
      progress,
      ...(sent === undefined ? {} : { sent }),
    });
    const s = summarize([f(100, "done", 1, 100), f(200, "uploading", 0.5, 100), f(300, "hashing", 0.9), f(400, "duplicate", 1)]);
    expect(s).toMatchObject({ bytesTotal: 1000, bytesSettled: 600, bytesSent: 200, progress: 0.6 });
  });

  it("counts canceled files as finished and settled in full, keeping the bytes they sent; a batch of only canceled files is over", () => {
    const f = (size: number, status: UploadStatus, progress: number, sent?: number): UploadItem => ({
      id: size,
      file: file("x.jpg", size),
      status,
      progress,
      ...(sent === undefined ? {} : { sent }),
    });
    const s = summarize([f(100, "done", 1, 100), f(200, "canceled", 0.5, 100), f(300, "canceled", 0)]);
    expect(s).toMatchObject({ canceled: 2, finished: 3, active: false, bytesTotal: 600, bytesSettled: 600, bytesSent: 200, progress: 1, retryable: 0 });
    expect(summarize([f(100, "canceled", 0)])).toMatchObject({ active: false, done: 0, failed: 0 });
  });
});

describe("UploadQueue cancel gives up the server upload", () => {
  const holdParts = () => {
    const open: (() => void)[] = [];
    const putPart = vi.fn(async (_url: string, _blob: Blob, o?: { signal?: AbortSignal }) => {
      await new Promise<void>((resolve, reject) => {
        open.push(resolve);
        o?.signal?.addEventListener("abort", () => reject(new ApiError(0, "Upload canceled.")));
      });
      return { etag: '"e"' };
    });
    return { putPart, release: () => open.splice(0).forEach((r) => r()) };
  };
  const statuses = (q: UploadQueue) => q.getSnapshot().map((i) => i.status);
  /** Each file gets its own upload id: up-<size>. */
  const perFile = vi.fn(async (r: { size_bytes: number }): Promise<CheckResponse> => ({
    status: "upload",
    upload_id: `up-${r.size_bytes}`,
    part_size: 10,
    parts: [{ number: 1, url: "/p/1" }],
    uploaded: [],
  }));

  it("aborts the upload of a ready file, and of an uploading one, each with its own id", async () => {
    const h = holdParts();
    const abortUpload = vi.fn(async () => {});
    const { q } = setup({ checkUpload: perFile, putPart: h.putPart }, { fileConcurrency: 1, readConcurrency: 2, abortUpload });
    q.add([file("a.jpg", 5), file("b.jpg", 6)]);
    await vi.waitFor(() => expect(statuses(q)).toEqual(["uploading", "ready"]));
    q.cancel(q.getSnapshot()[1]!.id);
    expect(abortUpload).toHaveBeenCalledTimes(1);
    expect(abortUpload).toHaveBeenLastCalledWith("up-6");
    q.cancel(q.getSnapshot()[0]!.id);
    expect(abortUpload).toHaveBeenCalledTimes(2);
    expect(abortUpload).toHaveBeenLastCalledWith("up-5");
    await settle(q);
    expect(abortUpload).toHaveBeenCalledTimes(2);
  });

  it("cancelAll aborts every open upload once, and a second cancel does nothing more", async () => {
    const h = holdParts();
    const abortUpload = vi.fn(async () => {});
    const { q } = setup({ checkUpload: perFile, putPart: h.putPart }, { fileConcurrency: 1, readConcurrency: 3, readAhead: 3, abortUpload });
    q.add([file("a.jpg", 5), file("b.jpg", 6), file("c.jpg", 7)]);
    await vi.waitFor(() => expect(statuses(q)).toEqual(["uploading", "ready", "ready"]));
    q.cancelAll();
    q.cancelAll();
    expect(abortUpload.mock.calls.map((c) => (c as unknown[])[0]).sort()).toEqual(["up-5", "up-6", "up-7"]);
  });

  it("does not call it for files that are queued or being read, nor for a duplicate", async () => {
    const abortUpload = vi.fn(async () => {});
    let release: () => void = () => {};
    const hash = vi.fn((_f: File, _p: (n: number) => void, signal?: AbortSignal) =>
      new Promise<string>((resolve, reject) => {
        release = () => resolve(sha);
        signal?.addEventListener("abort", () => reject(new Error("Upload canceled.")));
      }),
    );
    const { q } = setup({ checkUpload: vi.fn(async () => ({ status: "exists" as const, asset_id: "a1" })) }, { hash, readConcurrency: 1, fileConcurrency: 1, abortUpload });
    q.add([file("a.jpg", 5), file("b.jpg", 5), file("c.jpg", 5)]);
    await vi.waitFor(() => expect(statuses(q)).toEqual(["hashing", "hashing", "queued"]));
    q.cancelAll();
    release();
    await settle(q);
    expect(statuses(q)).toEqual(["canceled", "canceled", "canceled"]);
    expect(abortUpload).not.toHaveBeenCalled();
  });

  it("aborts the session a check opened just as the file was canceled, but not a duplicate answer", async () => {
    const abortUpload = vi.fn(async () => {});
    let answer: (c: CheckResponse) => void = () => {};
    const checkUpload = vi.fn(() => new Promise<CheckResponse>((r) => (answer = r)));
    const { q } = setup({ checkUpload }, { abortUpload });
    q.add([file("a.jpg", 5)]);
    await vi.waitFor(() => expect(statuses(q)[0]).toBe("checking"));
    q.cancel(q.getSnapshot()[0]!.id);
    expect(abortUpload).not.toHaveBeenCalled(); // no upload id known yet
    answer(await onePart());
    await vi.waitFor(() => expect(abortUpload).toHaveBeenCalledWith("up1"));
  });

  it("is not called once completion has started, and the file ends up added", async () => {
    const abortUpload = vi.fn(async () => {});
    let finish: (v: { asset_id: string }) => void = () => {};
    const completeUpload = vi.fn(() => new Promise<{ asset_id: string }>((r) => (finish = r)));
    const { q } = setup({ completeUpload, checkUpload: onePart, putPart: vi.fn(async () => ({ etag: '"e"' })) }, { abortUpload });
    q.add([file("a.jpg", 5)]);
    await vi.waitFor(() => expect(completeUpload).toHaveBeenCalled());
    q.cancel(q.getSnapshot()[0]!.id);
    q.cancelAll();
    finish({ asset_id: "A" });
    await settle(q);
    expect(statuses(q)).toEqual(["done"]);
    expect(abortUpload).not.toHaveBeenCalled();
  });

  it("is not called for a failed or finished file, and a cancel after done does nothing", async () => {
    const abortUpload = vi.fn(async () => {});
    const { q } = setup({ putPart: vi.fn(async () => { throw new ApiError(400, "bad part"); }), checkUpload: onePart }, { abortUpload });
    q.add([file("a.jpg", 5)]);
    await settle(q);
    expect(statuses(q)).toEqual(["failed"]);
    q.cancelAll();
    expect(abortUpload).not.toHaveBeenCalled();
  });

  it("ignores a failing or rejecting abort: the cancel stands, no upload error is shown, the queue goes on", async () => {
    const h = holdParts();
    for (const abortUpload of [vi.fn(async () => { throw new ApiError(500, "boom"); }), vi.fn(() => { throw new Error("sync"); })]) {
      const { q } = setup({ checkUpload: onePart, putPart: h.putPart }, { abortUpload });
      q.add([file("a.jpg", 5)]);
      await vi.waitFor(() => expect(statuses(q)).toEqual(["uploading"]));
      q.cancel(q.getSnapshot()[0]!.id);
      await settle(q);
      expect(q.getSnapshot()[0]).toMatchObject({ status: "canceled", error: undefined });
      expect(abortUpload).toHaveBeenCalledWith("up1");
    }
  });

  it("works without an abort function (older embedders)", async () => {
    const h = holdParts();
    const { q } = setup({ checkUpload: onePart, putPart: h.putPart });
    q.add([file("a.jpg", 5)]);
    await vi.waitFor(() => expect(statuses(q)).toEqual(["uploading"]));
    q.cancel(q.getSnapshot()[0]!.id);
    expect(statuses(q)).toEqual(["canceled"]);
  });

  it("a retry after a cancel waits for the abort to land before it checks, so it cannot resume the session being dropped", async () => {
    const h = holdParts();
    const order: string[] = [];
    let landed: () => void = () => {};
    const abortUpload = vi.fn(() => new Promise<void>((r) => (landed = () => { order.push("abort landed"); r(); })));
    const checkUpload = vi.fn(async (r: { size_bytes: number }) => { order.push("check"); return perFile(r); });
    const { q } = setup({ checkUpload, putPart: h.putPart }, { abortUpload });
    q.add([file("a.jpg", 5)]);
    await vi.waitFor(() => expect(statuses(q)).toEqual(["uploading"]));
    const id = q.getSnapshot()[0]!.id;
    q.cancel(id);
    q.retry(id);
    await new Promise((r) => setTimeout(r, 10));
    expect(checkUpload).toHaveBeenCalledTimes(1); // only the first check so far
    landed();
    await vi.waitFor(() => expect(checkUpload).toHaveBeenCalledTimes(2));
    expect(order).toEqual(["check", "abort landed", "check"]);
  });
});
