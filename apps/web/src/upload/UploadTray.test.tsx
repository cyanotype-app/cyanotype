import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { api, ApiError, type CheckResponse, type KnownRequest } from "../api";
import type { AlbumTarget, QueueDeps } from "./queue";
import { UploadProvider, useUploads } from "./UploadProvider";
import { UploadTray } from "./UploadTray";

const MB = 1024 * 1024;
const file = (name: string, size: number) => new File([new Uint8Array(size)], name, { lastModified: 0 });
const sha = "ef".repeat(32);
const upload = (part_size: number): CheckResponse => ({ status: "upload", upload_id: "u", part_size, parts: [{ number: 1, url: "/p/1" }], uploaded: [] });

function Adder({ files, album }: { files: File[]; album?: AlbumTarget }) {
  const { queue } = useUploads();
  return (
    <button type="button" onClick={() => (album ? queue.add(files, undefined, album) : queue.add(files))}>
      add
    </button>
  );
}

/** A tray whose single file sends `loaded` bytes through `report` and then waits until `finish` is called. */
function slowDeps() {
  let report: (n: number) => void = () => {};
  let finish: () => void = () => {};
  const deps: QueueDeps = {
    api: {
      checkUpload: vi.fn(async () => upload(100 * MB)),
      putPart: vi.fn(async (_url: string, _blob: Blob, o?: { onProgress?: (n: number) => void }) => {
        report = (n) => o?.onProgress?.(n);
        await new Promise<void>((r) => (finish = r));
        return { etag: '"e"' };
      }),
      completeUpload: vi.fn(async () => ({ asset_id: "a" })),
    },
    hash: async () => sha,
    delay: async () => {},
  };
  return { deps, report: (n: number) => report(n), finish: () => finish() };
}

const tick = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms));

describe("UploadTray details", () => {
  beforeEach(() => {
    vi.spyOn(api, "usage").mockRejectedValue(new Error("no limits here"));
    document.title = "Cyanotype";
  });
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("shows speed and time left after a few seconds, a stall notice after 15 s of silence, and clears it when bytes flow", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval", "Date"], now: 0 });
    const s = slowDeps();
    render(
      <UploadProvider deps={s.deps}>
        <Adder files={[file("DSC_0001.JPG", 100 * MB)]} />
        <UploadTray />
      </UploadProvider>,
    );
    act(() => screen.getByRole("button", { name: "add" }).click());
    await tick(0);
    await waitFor(() => expect(s.deps.api.putPart).toHaveBeenCalled());
    expect(screen.getByText("Uploading 0 of 1")).toBeInTheDocument();
    expect(screen.getByText("0 B of 100 MB")).toBeInTheDocument(); // nothing known yet: no speed, no time left
    for (const sent of [10, 20, 29, 40, 50]) {
      s.report(sent * MB);
      await tick(1000);
      if (sent === 29) expect(document.title).toBe("29% · Uploading · Cyanotype"); // 0.29 * 100 is 28.999…: the title must not read 28
    }
    expect(screen.getByText(/50 MB of 100 MB · 10 MB\/s · less than a minute left/)).toBeInTheDocument();
    expect(screen.getByRole("progressbar", { name: "DSC_0001.JPG progress" })).toHaveAttribute("value", "0.5");
    expect(document.title).toBe("50% · Uploading · Cyanotype");
    expect(screen.queryByText(/Nothing sent/)).not.toBeInTheDocument();

    await tick(16_000);
    expect(screen.getByText(/Nothing sent for 1[67] s · check your connection/)).toBeInTheDocument();
    expect(screen.getByText("Uploads appear to be stalled")).toBeInTheDocument();
    s.report(60 * MB);
    await tick(1000);
    expect(screen.queryByText(/Nothing sent/)).not.toBeInTheDocument();

    await act(async () => s.finish());
    await tick(1000);
    expect(document.title).toBe("Cyanotype"); // restored when the batch is done
    expect(screen.getByText("Uploads finished")).toBeInTheDocument();
    expect(screen.getByText(/100 MB in \d+ s · average/)).toBeInTheDocument();
  });

  it("says the user is offline instead of a speed", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval", "Date"], now: 0 });
    const s = slowDeps();
    render(
      <UploadProvider deps={s.deps}>
        <Adder files={[file("DSC_0001.JPG", 100 * MB)]} />
        <UploadTray />
      </UploadProvider>,
    );
    act(() => screen.getByRole("button", { name: "add" }).click());
    await tick(0);
    vi.stubGlobal("navigator", { ...navigator, onLine: false });
    act(() => void window.dispatchEvent(new Event("offline")));
    expect(screen.getByText("You're offline")).toBeInTheDocument();
    vi.stubGlobal("navigator", { ...navigator, onLine: true });
    act(() => void window.dispatchEvent(new Event("online")));
    expect(screen.queryByText("You're offline")).not.toBeInTheDocument();
  });

  it("keeps the per-second line out of the live regions", async () => {
    const s = slowDeps();
    render(
      <UploadProvider deps={s.deps}>
        <Adder files={[file("DSC_0001.JPG", 10 * MB)]} />
        <UploadTray />
      </UploadProvider>,
    );
    await userEvent.setup().click(screen.getByRole("button", { name: "add" }));
    const line = await screen.findByText(/of 10 MB/);
    expect(line.closest("[role=status]")).toBeNull();
    expect(screen.getAllByRole("status").some((r) => within(r).queryByText("Uploading 0 of 1"))).toBe(true);
  });

  it("lists failed files first after the batch, with the failure count on a button that retries them", async () => {
    let attempt = 0;
    const deps: QueueDeps = {
      api: {
        checkUpload: vi.fn(async (req) => {
          if (req.filename.startsWith("bad") && ++attempt <= 1) throw new ApiError(400, "rejected");
          return { status: "exists" as const, asset_id: "a" };
        }),
        putPart: vi.fn(),
        completeUpload: vi.fn(),
      },
      hash: async () => sha,
      delay: async () => {},
      fileConcurrency: 1,
    };
    const user = userEvent.setup();
    render(
      <UploadProvider deps={deps}>
        <Adder files={[file("alpha.jpg", 5), file("bad-bravo.jpg", 5), file("charlie.jpg", 5)]} />
        <UploadTray />
      </UploadProvider>,
    );
    await user.click(screen.getByRole("button", { name: "add" }));
    const button = await screen.findByRole("button", { name: "Retry 1 failed" });
    const names = screen.getAllByRole("listitem").map((li) => li.textContent);
    expect(names[0]).toContain("bad-bravo.jpg");
    expect(screen.getByText("2 already in library · 1 failed")).toBeInTheDocument();
    expect(screen.queryByText(/ in \d+ s/)).not.toBeInTheDocument(); // nothing was sent: no summary line
    await user.click(button);
    await waitFor(() => expect(screen.queryByRole("button", { name: /Retry \d+ failed/ })).not.toBeInTheDocument());
    expect(screen.getByText("3 already in library")).toBeInTheDocument();
  });

  /** Every check says "upload" and every part waits for its signal, so a file stays in flight until it is canceled. */
  function cancelDeps(fileConcurrency = 1) {
    const deps: QueueDeps = {
      api: {
        checkUpload: vi.fn(async (): Promise<CheckResponse> => upload(10 * MB)),
        putPart: vi.fn(async (_u: string, _b: Blob, o?: { signal?: AbortSignal }) => {
          await new Promise<void>((_, reject) => o?.signal?.addEventListener("abort", () => reject(new ApiError(0, "Upload canceled."))));
          return { etag: '"e"' };
        }),
        completeUpload: vi.fn(async () => ({ asset_id: "a" })),
      },
      hash: async () => sha,
      delay: async () => {},
      fileConcurrency,
    };
    return deps;
  }
  const manyFiles = (n: number) => Array.from({ length: n }, (_, i) => file(`DSC_${String(i + 1).padStart(4, "0")}.JPG`, MB));

  it("has a labelled cancel button on each running or waiting row; canceling one frees the slot, shows Canceled, and Retry brings it back", async () => {
    const deps = cancelDeps();
    const user = userEvent.setup();
    render(
      <UploadProvider deps={deps}>
        <Adder files={manyFiles(2)} />
        <UploadTray />
      </UploadProvider>,
    );
    await user.click(screen.getByRole("button", { name: "add" }));
    await waitFor(() => expect(deps.api.putPart).toHaveBeenCalledTimes(1));
    await user.click(screen.getByRole("button", { name: "Cancel upload of DSC_0001.JPG" }));
    expect(screen.getByText("Canceled")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Cancel upload of DSC_0001.JPG" })).not.toBeInTheDocument();
    await waitFor(() => expect(deps.api.putPart).toHaveBeenCalledTimes(2)); // the next file took the slot
    await user.click(screen.getByRole("button", { name: "Cancel upload of DSC_0002.JPG" }));
    await waitFor(() => expect(screen.getByText("Uploads finished")).toBeInTheDocument());
    expect(screen.getByText("2 canceled")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /^Retry \d+ failed$/ })).not.toBeInTheDocument(); // a cancel is not a failure
    await user.click(screen.getByRole("button", { name: "Retry 2 canceled" }));
    await waitFor(() => expect(deps.api.putPart).toHaveBeenCalledTimes(3));
    expect(screen.queryByText("Uploads finished")).not.toBeInTheDocument();
  });

  it("cancels a handful of files at once from the header, with no confirm step", async () => {
    const deps = cancelDeps(2);
    const user = userEvent.setup();
    render(
      <UploadProvider deps={deps}>
        <Adder files={manyFiles(5)} />
        <UploadTray />
      </UploadProvider>,
    );
    await user.click(screen.getByRole("button", { name: "add" }));
    await user.click(await screen.findByRole("button", { name: "Cancel all" }));
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(screen.getByText("Uploads finished")).toBeInTheDocument();
    expect(screen.getByText("5 canceled")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Cancel all" })).not.toBeInTheDocument();
  });

  it("asks before cancelling many files: Keep uploading changes nothing, confirming cancels what has not finished", async () => {
    const deps = cancelDeps(2);
    const user = userEvent.setup();
    render(
      <UploadProvider deps={deps}>
        <Adder files={manyFiles(8)} />
        <UploadTray />
      </UploadProvider>,
    );
    await user.click(screen.getByRole("button", { name: "add" }));
    await user.click(await screen.findByRole("button", { name: "Cancel all" }));
    expect(screen.getByRole("alert")).toHaveTextContent("Cancel the 8 uploads that have not finished? Files already added stay in your library.");
    expect(screen.queryByRole("button", { name: "Cancel all" })).not.toBeInTheDocument(); // the prompt replaces it
    await user.click(screen.getByRole("button", { name: "Keep uploading" }));
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(screen.queryByText("Canceled")).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Cancel all" }));
    await user.click(screen.getByRole("button", { name: "Cancel 8 uploads" }));
    expect(screen.getByText("Uploads finished")).toBeInTheDocument();
    expect(screen.getByText("8 canceled")).toBeInTheDocument();
  });

  it("a batch that is only canceled files has no stall notice, the beforeunload guard and the tab title are released, and Clear empties the tray", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval", "Date"], now: 0 });
    const deps = cancelDeps();
    const add = vi.spyOn(window, "addEventListener");
    const remove = vi.spyOn(window, "removeEventListener");
    render(
      <UploadProvider deps={deps}>
        <Adder files={manyFiles(1)} />
        <UploadTray />
      </UploadProvider>,
    );
    act(() => screen.getByRole("button", { name: "add" }).click());
    await tick(0);
    await waitFor(() => expect(deps.api.putPart).toHaveBeenCalled());
    await tick(1000);
    expect(document.title).toMatch(/Uploading/);
    expect(add.mock.calls.some((c) => c[0] === "beforeunload")).toBe(true);
    act(() => screen.getByRole("button", { name: "Cancel upload of DSC_0001.JPG" }).click());
    await tick(20_000); // well past the stall threshold
    expect(screen.queryByText(/Nothing sent/)).not.toBeInTheDocument();
    expect(screen.queryByText("Uploads appear to be stalled")).not.toBeInTheDocument();
    expect(document.title).toBe("Cyanotype");
    expect(remove.mock.calls.some((c) => c[0] === "beforeunload")).toBe(true);
    act(() => screen.getByRole("button", { name: "Clear" }).click());
    expect(screen.queryByRole("region", { name: "Uploads" })).not.toBeInTheDocument();
  });
});

describe("UploadTray skipped files", () => {
  beforeEach(() => {
    vi.spyOn(api, "usage").mockRejectedValue(new Error("no limits here"));
  });
  afterEach(() => vi.restoreAllMocks());

  const mtime = (name: string, size: number) => new File([new Uint8Array(size)], name, { lastModified: Date.UTC(2021, 1, 3) });
  const skipDeps = (): QueueDeps => ({
    api: {
      checkKnown: vi.fn(async (req: KnownRequest) => ({ files: req.files.map((f) => (f.filename === "NEW.CR3" ? { known: false } : { known: true, asset_id: "lib" })) })),
      checkUpload: vi.fn(async (r) => (r.filename === "A.CR3" ? ({ status: "exists", asset_id: "lib" } as const) : upload(10))),
      putPart: vi.fn(async () => ({ etag: '"e"' })),
      completeUpload: vi.fn(async () => ({ asset_id: "a" })),
    },
    hash: async () => sha,
    delay: async () => {},
  });

  it("says which files were not re-read, counts them apart, and Verify reads them", async () => {
    const deps = skipDeps();
    render(
      <UploadProvider deps={deps}>
        <Adder files={[mtime("A.CR3", 5), mtime("B.CR3", 5), mtime("NEW.CR3", 5)]} />
        <UploadTray />
      </UploadProvider>,
    );
    act(() => screen.getByRole("button", { name: "add" }).click());
    expect(await screen.findByText("Uploads finished")).toBeInTheDocument();
    expect(screen.getByText("1 added · 2 already in library · 2 of them not re-read")).toBeInTheDocument();
    expect(screen.getAllByText("Already in library (not re-read)")).toHaveLength(2);
    expect(screen.getByText(/without reading the files/)).toBeInTheDocument();
    expect(deps.api.checkUpload).toHaveBeenCalledTimes(1); // NEW.CR3 only
    // One row's Verify reads just that file; its content says the library has it.
    await userEvent.click(screen.getByRole("button", { name: "Verify A.CR3 by reading it" }));
    await waitFor(() => expect(screen.getByText("1 added · 2 already in library · 1 of them not re-read")).toBeInTheDocument());
    expect(screen.getByText("Already in library")).toBeInTheDocument();
    // The batch control reads the rest.
    await userEvent.click(screen.getByRole("button", { name: "Verify 1 skipped file" }));
    await waitFor(() => expect(screen.getByText("2 added · 1 already in library")).toBeInTheDocument()); // B.CR3 differed (the fake says so) and was uploaded
    expect(screen.queryByRole("button", { name: /Verify/ })).not.toBeInTheDocument();
    expect(deps.api.checkUpload).toHaveBeenCalledTimes(3);
  });
});

describe("UploadTray album target", () => {
  beforeEach(() => {
    vi.spyOn(api, "usage").mockRejectedValue(new Error("no limits here"));
  });
  afterEach(() => vi.restoreAllMocks());

  const trip: AlbumTarget = { id: "album-trip", title: "Trip" };
  const albumDeps = (addToAlbum: QueueDeps["addToAlbum"]): QueueDeps => ({
    api: {
      checkUpload: vi.fn(async (r) => ({ status: "exists", asset_id: `lib-${r.filename}` }) as const),
      putPart: vi.fn(async () => ({ etag: '"e"' })),
      completeUpload: vi.fn(async () => ({ asset_id: "a" })),
    },
    hash: async () => sha,
    delay: async () => {},
    addToAlbum,
    albumFlushMs: 1,
  });

  it("names the destination of a targeted batch while it runs and after, and says nothing for an untargeted one", async () => {
    const s = slowDeps();
    render(
      <UploadProvider deps={{ ...s.deps, addToAlbum: async () => ({}) }}>
        <Adder files={[file("a.jpg", 5)]} album={trip} />
        <UploadTray />
      </UploadProvider>,
    );
    act(() => screen.getByRole("button", { name: "add" }).click());
    expect(await screen.findByText("Adding to Trip")).toBeInTheDocument();
    await waitFor(() => expect(s.deps.api.putPart).toHaveBeenCalled());
    s.finish();
    expect(await screen.findByText("Album: Trip")).toBeInTheDocument();
  });

  it("shows no destination for an untargeted batch", async () => {
    const s = slowDeps();
    render(
      <UploadProvider deps={s.deps}>
        <Adder files={[file("a.jpg", 5)]} />
        <UploadTray />
      </UploadProvider>,
    );
    act(() => screen.getByRole("button", { name: "add" }).click());
    await screen.findByText("Uploading 0 of 1");
    expect(screen.queryByText(/Adding to|Album:/)).not.toBeInTheDocument();
    s.finish();
  });

  it("keeps a failed album add in the tray with a Retry, and the photos go in when it is clicked", async () => {
    const add = vi.fn<NonNullable<QueueDeps["addToAlbum"]>>(async () => {
      throw new ApiError(500, "Server error");
    });
    render(
      <UploadProvider deps={albumDeps(add)}>
        <Adder files={[file("a.jpg", 5), file("b.jpg", 5)]} album={trip} />
        <UploadTray />
      </UploadProvider>,
    );
    act(() => screen.getByRole("button", { name: "add" }).click());
    expect(await screen.findByText(/2 photos could not be added to the album Trip/)).toBeInTheDocument();
    add.mockReset();
    add.mockResolvedValue({});
    await userEvent.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() => expect(add).toHaveBeenCalledWith("album-trip", expect.any(Array)));
    await waitFor(() => expect(screen.queryByText(/could not be added/)).not.toBeInTheDocument());
  });

  it("says once that a deleted album is gone, offers no Retry, and the notice outlives Clear until dismissed", async () => {
    const add = vi.fn<NonNullable<QueueDeps["addToAlbum"]>>(async () => {
      throw new ApiError(404, "Not found");
    });
    render(
      <UploadProvider deps={albumDeps(add)}>
        <Adder files={[file("a.jpg", 5)]} album={trip} />
        <UploadTray />
      </UploadProvider>,
    );
    act(() => screen.getByRole("button", { name: "add" }).click());
    expect(await screen.findByText(/1 photo could not be added to the album Trip: it no longer exists/)).toBeInTheDocument();
    expect(add).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("button", { name: "Retry" })).not.toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "Clear" }));
    expect(screen.getByText(/no longer exists/)).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "Dismiss" }));
    expect(screen.queryByRole("region", { name: "Uploads" })).not.toBeInTheDocument();
  });
});
