import { describe, expect, it, vi } from "vitest";
import { ApiError, type CheckResponse, type KnownRequest, type KnownResponse } from "../api";
import { UploadQueue, type AlbumTarget, type QueueDeps } from "./queue";

const MTIME = Date.UTC(2020, 0, 2, 3, 4, 5);
const file = (name: string) => new File([new Uint8Array(5)], name, { lastModified: MTIME });
const trip: AlbumTarget = { id: "album-trip", title: "Trip" };
const garden: AlbumTarget = { id: "album-garden", title: "Garden" };

/** Files named `dup-*` are exact duplicates, `known-*` match by name and date, `bad-*` fail to upload; the rest are new. */
function setup(deps: Partial<QueueDeps> = {}, over: Partial<QueueDeps["api"]> = {}) {
  let n = 0;
  const addToAlbum = vi.fn<NonNullable<QueueDeps["addToAlbum"]>>(async () => ({ count: 1 }));
  const base = {
    checkKnown: vi.fn(async (req: KnownRequest): Promise<KnownResponse> => ({
      files: req.files.map((f) => (f.filename.startsWith("known-") ? { known: true, asset_id: `id-${f.filename}` } : { known: false })),
    })),
    checkUpload: vi.fn(async (r: { filename: string }): Promise<CheckResponse> =>
      r.filename.startsWith("dup-")
        ? { status: "exists", asset_id: `id-${r.filename}` }
        : { status: "upload", upload_id: "up", part_size: 10, parts: [{ number: 1, url: "/p/1" }], uploaded: [] },
    ),
    putPart: vi.fn(async () => ({ etag: '"e"' })),
    completeUpload: vi.fn(async () => ({ asset_id: `new-${++n}` })),
  };
  const q = new UploadQueue({ api: { ...base, ...over }, hash: async () => "ab".repeat(32), delay: async () => {}, addToAlbum, albumFlushMs: 5, ...deps });
  return { q, api: base, addToAlbum };
}
const settle = async (q: UploadQueue) => {
  await vi.waitFor(() => expect(q.active).toBe(false));
  return q.getSnapshot();
};
const idsOf = (c: unknown[]) => [...(c[1] as string[])].sort();

describe("uploads into an album", () => {
  it("adds new, duplicate and pre-checked files in one request, and says so", async () => {
    const { q, addToAlbum } = setup();
    const told = vi.fn();
    q.onAlbumAdded(told);
    q.add([file("new-1.jpg"), file("dup-1.jpg"), file("known-1.jpg"), file("new-2.jpg")], undefined, trip);
    await settle(q);
    await vi.waitFor(() => expect(addToAlbum).toHaveBeenCalled());
    expect(addToAlbum).toHaveBeenCalledTimes(1);
    expect(addToAlbum.mock.calls[0]?.[0]).toBe("album-trip");
    expect(idsOf(addToAlbum.mock.calls[0]!)).toEqual(["id-dup-1.jpg", "id-known-1.jpg", "new-1", "new-2"]);
    await vi.waitFor(() => expect(told).toHaveBeenCalledWith("album-trip", 4));
    expect(q.getAlbumProblems()).toEqual([]);
  });

  it("does not add failed or canceled files", async () => {
    const checkUpload = vi.fn(async (r: { filename: string }): Promise<CheckResponse> => {
      if (r.filename.startsWith("bad-")) throw new ApiError(400, "Not a photo");
      return { status: "upload", upload_id: "up", part_size: 10, parts: [{ number: 1, url: "/p/1" }], uploaded: [] };
    });
    const { q, addToAlbum } = setup({}, { checkUpload });
    q.add([file("a.jpg"), file("bad-1.jpg"), file("c.jpg")], undefined, trip);
    q.cancel(q.getSnapshot()[2]!.id);
    await settle(q);
    await vi.waitFor(() => expect(addToAlbum).toHaveBeenCalled());
    expect(q.getSnapshot().map((i) => i.status)).toEqual(["done", "failed", "canceled"]);
    expect(addToAlbum).toHaveBeenCalledTimes(1);
    expect(addToAlbum.mock.calls[0]?.[1]).toHaveLength(1);
  });

  it("sends a request per album when two batches finish together, and the same file twice goes to both albums", async () => {
    const { q, addToAlbum } = setup();
    q.add([file("dup-same.jpg"), file("new-1.jpg")], undefined, trip);
    q.add([file("dup-same.jpg")], undefined, garden);
    await settle(q);
    await vi.waitFor(() => expect(addToAlbum).toHaveBeenCalledTimes(2));
    const by = Object.fromEntries(addToAlbum.mock.calls.map((c) => [c[0], idsOf(c)]));
    expect(by["album-trip"]).toEqual(["id-dup-same.jpg", "new-1"]);
    expect(by["album-garden"]).toEqual(["id-dup-same.jpg"]);
  });

  it("an untargeted batch adds nothing, and a Takeout batch never takes an album", async () => {
    const { q, addToAlbum } = setup();
    q.add([file("a.jpg")]);
    q.add([file("b.jpg")], async () => undefined, trip);
    await settle(q);
    await new Promise((r) => setTimeout(r, 30));
    expect(addToAlbum).not.toHaveBeenCalled();
    expect(q.getSnapshot().every((i) => i.album === undefined)).toBe(true);
  });

  it("flushes at the size threshold without waiting for the timer", async () => {
    const { q, addToAlbum } = setup({ albumFlushMs: 60_000, albumBatchSize: 2 });
    q.add([file("dup-1.jpg"), file("dup-2.jpg"), file("dup-3.jpg")], undefined, trip);
    await settle(q);
    await vi.waitFor(() => expect(addToAlbum).toHaveBeenCalledTimes(1));
    expect(addToAlbum.mock.calls[0]?.[1].length).toBeGreaterThanOrEqual(2);
    q.dismissAlbumProblems();
  });

  it("tries a failing add a few times with backoff, then succeeds", async () => {
    const delay = vi.fn(async () => {});
    const { q, addToAlbum } = setup({ delay });
    addToAlbum.mockRejectedValueOnce(new ApiError(503, "busy")).mockRejectedValueOnce(new TypeError("network")).mockResolvedValue({ count: 1 });
    q.add([file("dup-1.jpg")], undefined, trip);
    await vi.waitFor(() => expect(addToAlbum).toHaveBeenCalledTimes(3));
    expect(delay).toHaveBeenCalledWith(1);
    expect(delay).toHaveBeenCalledWith(2);
    expect(q.getAlbumProblems()).toEqual([]);
  });

  it("keeps a persistent failure for the tray and puts the photos in when retried", async () => {
    const { q, addToAlbum } = setup();
    addToAlbum.mockRejectedValue(new ApiError(500, "Server error"));
    q.add([file("dup-1.jpg"), file("dup-2.jpg")], undefined, trip);
    await vi.waitFor(() => expect(q.getAlbumProblems()).toHaveLength(1));
    expect(addToAlbum).toHaveBeenCalledTimes(3);
    expect(q.getAlbumProblems()[0]).toMatchObject({ albumId: "album-trip", title: "Trip", count: 2, gone: false, message: "Server error" });
    addToAlbum.mockReset();
    addToAlbum.mockResolvedValue({ count: 2 });
    q.retryAlbumAdds();
    await vi.waitFor(() => expect(addToAlbum).toHaveBeenCalledTimes(1));
    expect(idsOf(addToAlbum.mock.calls[0]!)).toEqual(["id-dup-1.jpg", "id-dup-2.jpg"]);
    expect(q.getAlbumProblems()).toEqual([]);
  });

  it("does not retry a refusal that will not change", async () => {
    const { q, addToAlbum } = setup();
    addToAlbum.mockRejectedValue(new ApiError(403, "No"));
    q.add([file("dup-1.jpg")], undefined, trip);
    await vi.waitFor(() => expect(q.getAlbumProblems()).toHaveLength(1));
    expect(addToAlbum).toHaveBeenCalledTimes(1);
  });

  it("reports a deleted album (404) once and sends nothing more to it", async () => {
    const { q, addToAlbum } = setup();
    addToAlbum.mockRejectedValue(new ApiError(404, "Not found"));
    q.add([file("dup-1.jpg")], undefined, trip);
    await vi.waitFor(() => expect(q.getAlbumProblems()).toHaveLength(1));
    expect(addToAlbum).toHaveBeenCalledTimes(1);
    expect(q.getAlbumProblems()[0]).toMatchObject({ gone: true, count: 1 });
    q.add([file("dup-2.jpg"), file("dup-3.jpg")], undefined, trip); // files still running when the album went
    await settle(q);
    await vi.waitFor(() => expect(q.getAlbumProblems()[0]?.count).toBe(3));
    expect(addToAlbum).toHaveBeenCalledTimes(1);
    expect(q.getAlbumProblems()).toHaveLength(1);
    q.retryAlbumAdds(); // nothing to retry for a gone album
    expect(addToAlbum).toHaveBeenCalledTimes(1);
    q.dismissAlbumProblems();
    expect(q.getAlbumProblems()).toEqual([]);
  });

  it("a file retried later keeps its album", async () => {
    let fail = true;
    const { q, addToAlbum, api } = setup();
    api.completeUpload.mockImplementation(async () => {
      if (fail) throw new ApiError(400, "Rejected");
      return { asset_id: "late" };
    });
    q.add([file("a.jpg")], undefined, trip);
    await settle(q);
    expect(q.getSnapshot()[0]?.status).toBe("failed");
    await new Promise((r) => setTimeout(r, 30));
    expect(addToAlbum).not.toHaveBeenCalled();
    fail = false;
    q.retryFailed();
    await settle(q);
    await vi.waitFor(() => expect(addToAlbum).toHaveBeenCalledWith("album-trip", ["late"]));
  });

  it("a canceled file retried later keeps its album, and so does one verified after a pre-check match", async () => {
    const { q, addToAlbum } = setup();
    q.add([file("known-1.jpg"), file("new-1.jpg")], undefined, garden);
    q.cancel(q.getSnapshot()[1]!.id);
    await settle(q);
    await vi.waitFor(() => expect(addToAlbum).toHaveBeenCalledTimes(1));
    q.retryCanceled();
    q.verifyKnown();
    await settle(q);
    await vi.waitFor(() => expect(addToAlbum.mock.calls.length).toBeGreaterThanOrEqual(2));
    expect(addToAlbum.mock.calls.every((c) => c[0] === "album-garden")).toBe(true);
    expect(addToAlbum.mock.calls.flatMap((c) => c[1] as string[])).toContain("new-1");
  });

  it("ignores the target when there is no addToAlbum dependency", async () => {
    const { q } = setup({ addToAlbum: undefined });
    q.add([file("dup-1.jpg")], undefined, trip);
    await settle(q);
    expect(q.getAlbumProblems()).toEqual([]);
  });
});
