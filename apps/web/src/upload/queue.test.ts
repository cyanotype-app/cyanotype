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
});
