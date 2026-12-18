import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { FacesHealth } from "../../api";
import { ENV_MBF, ENV_R50 } from "../../facesAdminText";
import { FacesCard } from "./FacesCard";

const faces = (over: Partial<FacesHealth> = {}, setting = "sface"): FacesHealth => ({
  enabled: true,
  recognizer: {
    setting,
    label: { sface: "SFace (default)", "arcface-mbf": "ArcFace MobileFaceNet", "arcface-r50": "ArcFace ResNet-50" }[setting] ?? setting,
    model: `yunet2026may-${setting}`,
    dimension: setting === "sface" ? 128 : 512,
    licence: setting === "sface" ? "Apache-2.0" : "InsightFace, non-commercial research only",
    insightface: setting !== "sface",
    resident_mb: setting === "sface" ? 113 : 311,
  },
  settings: [
    { name: "FACES_ENABLED", value: "1" },
    { name: "FACES_RECOGNIZER", value: setting },
    { name: "FACES_ACCEPT_INSIGHTFACE_LICENSE", value: setting === "sface" ? "0" : "1" },
    { name: "WORKER_FACES_THREADS", value: 1 },
  ],
  progress: { scanned: 1200, total: 3000, found: 2100, queued: 1800, running: 1, failed: 0, model: "m", percent: 40 },
  worker: {
    host: "w1",
    reporting: true,
    recognizer: setting,
    threads: 1,
    weights_present: true,
    last_download_error: null,
    last_download_error_at: null,
    memory_limit_bytes: 1342177280,
  },
  ...over,
});

afterEach(() => vi.restoreAllMocks());

describe("Face recognition card", () => {
  it("shows the active recognizer, the scan and the settings in effect, read only", () => {
    render(<FacesCard faces={faces()} />);
    const card = screen.getByRole("region", { name: "Face recognition" });
    expect(within(card).getByText("SFace (default)")).toBeInTheDocument();
    expect(within(card).getByText(/128 numbers per face · about 113 MB/)).toBeInTheDocument();
    expect(within(card).getByText("In place on the worker.")).toBeInTheDocument();
    expect(within(card).getByText(/1,200 of 3,000 photos scanned \(40%\)/)).toBeInTheDocument();
    expect(within(card).getByRole("progressbar", { name: "Photos scanned by this model" })).toHaveValue(40);
    expect(within(card).getByText("Worker memory limit 1.3 GB")).toBeInTheDocument();
    expect(within(card).getByText("FACES_ACCEPT_INSIGHTFACE_LICENSE")).toBeInTheDocument();
    // Nothing to change here: no inputs but the buttons that copy.
    expect(within(card).queryByRole("textbox")).toBeNull();
    expect(within(card).queryByRole("radio")).toBeNull();
    expect(within(card).queryByRole("checkbox")).toBeNull();
  });

  it("shows the setting for small faces and, when it is on, how far the pass over the originals has got", () => {
    const { rerender } = render(<FacesCard faces={faces()} />);
    expect(screen.queryByText(/searched for small faces/)).toBeNull();
    rerender(
      <FacesCard
        faces={faces({
          settings: [{ name: "FACES_SMALL_FACES", value: "1" }],
          small_progress: { scanned: 300, total: 1200, skipped: 120, faces: 41 },
        })}
      />,
    );
    const card = screen.getByRole("region", { name: "Face recognition" });
    expect(within(card).getByText(/300 of 1,200 photos searched for small faces \(25%\) · 41 faces added · 120 skipped/)).toBeInTheDocument();
    expect(within(card).getByRole("progressbar", { name: "Photos searched for small faces" })).toHaveValue(300);
    expect(within(card).getByText("FACES_SMALL_FACES")).toBeInTheDocument();
  });

  it("recommends the better model while SFace is active: licence, the exact lines, what happens after the restart", () => {
    render(<FacesCard faces={faces()} />);
    expect(screen.getByRole("heading", { name: "A more accurate face model is available" })).toBeInTheDocument();
    expect(screen.getByText(/non-commercial research only/)).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "InsightFace licence" })).toHaveAttribute("href", "https://github.com/deepinsight/insightface#license");
    expect(screen.getByLabelText(/Most accurate: ResNet-50/).textContent).toBe(ENV_R50);
    expect(screen.getByLabelText(/Lighter: MobileFaceNet/).textContent).toBe(ENV_MBF);
    expect(screen.getByText(/dc up -d assets worker/)).toBeInTheDocument();
    expect(screen.getByText(/Names, answers and corrections are kept/)).toBeInTheDocument();
  });

  it("copies a block with the clipboard and says so", async () => {
    const user = userEvent.setup();
    const writeText = vi.spyOn(navigator.clipboard, "writeText").mockResolvedValue();
    render(<FacesCard faces={faces()} />);
    await user.click(screen.getAllByRole("button", { name: "Copy lines" })[0]!);
    expect(writeText).toHaveBeenCalledWith(ENV_R50);
    expect(await screen.findByRole("button", { name: "Copied" })).toBeInTheDocument();
  });

  it("selects the text and says how to copy it by hand when the browser refuses", async () => {
    const user = userEvent.setup();
    vi.spyOn(navigator.clipboard, "writeText").mockRejectedValue(new Error("denied"));
    render(<FacesCard faces={faces()} />);
    await user.click(screen.getAllByRole("button", { name: "Copy lines" })[1]!);
    expect(await screen.findByText(/Could not copy automatically/)).toBeInTheDocument();
    expect(window.getSelection()?.toString()).toBe(ENV_MBF);
  });

  it("makes no recommendation once an ArcFace model is active, only a line for MobileFaceNet", () => {
    const { rerender } = render(<FacesCard faces={faces({}, "arcface-mbf")} />);
    expect(screen.queryByRole("heading", { name: /more accurate/ })).toBeNull();
    expect(screen.getByText(/ArcFace ResNet-50 is more accurate and needs about 200 MB more memory/)).toBeInTheDocument();
    rerender(<FacesCard faces={faces({}, "arcface-r50")} />);
    expect(screen.queryByText(/is more accurate/)).toBeNull();
    expect(screen.queryByRole("button", { name: "Copy lines" })).toBeNull();
  });

  it("shows a failed download in words, and a worker that disagrees", () => {
    const f = faces(
      {
        worker: {
          host: "w1",
          reporting: true,
          recognizer: "sface",
          threads: 1,
          weights_present: false,
          last_download_error: "download https://example.invalid: connection refused",
          last_download_error_at: new Date(Date.now() - 5 * 60_000).toISOString(),
          memory_limit_bytes: null,
        },
      },
      "arcface-mbf",
    );
    render(<FacesCard faces={f} />);
    const alerts = screen.getAllByRole("alert").map((a) => a.textContent);
    expect(alerts[0]).toMatch(/Could not get the model: download https:\/\/example.invalid: connection refused \(5 minutes ago\)\. The worker is trying again/);
    expect(alerts[1]).toMatch(/worker is running sface but the assets service reads arcface-mbf/);
    expect(screen.getByText(/Not downloaded yet/)).toBeInTheDocument();
  });

  it("says faces are off, and recommends nothing", () => {
    render(<FacesCard faces={faces({ enabled: false, progress: null, worker: null })} />);
    expect(screen.getByText(/Face recognition is/)).toHaveTextContent("off");
    expect(screen.getByText("FACES_ENABLED=1")).toBeInTheDocument();
    expect(screen.queryByRole("heading", { name: /more accurate/ })).toBeNull();
    expect(screen.queryByRole("progressbar")).toBeNull();
  });
});
