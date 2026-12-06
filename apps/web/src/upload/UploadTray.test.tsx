import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { api, ApiError, type CheckResponse } from "../api";
import type { QueueDeps } from "./queue";
import { UploadProvider, useUploads } from "./UploadProvider";
import { UploadTray } from "./UploadTray";

const MB = 1024 * 1024;
const file = (name: string, size: number) => new File([new Uint8Array(size)], name, { lastModified: 0 });
const sha = "ef".repeat(32);
const upload = (part_size: number): CheckResponse => ({ status: "upload", upload_id: "u", part_size, parts: [{ number: 1, url: "/p/1" }], uploaded: [] });

function Adder({ files }: { files: File[] }) {
  const { queue } = useUploads();
  return (
    <button type="button" onClick={() => queue.add(files)}>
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
});
