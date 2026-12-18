import { useEffect } from "react";
import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { UploadProvider, useUploads } from "../upload/UploadProvider";
import type { AlbumTarget, UploadQueue } from "../upload/queue";
import { UploadPickerProvider, useUploadPicker } from "./UploadPicker";

const album: AlbumTarget = { id: "album-a", title: "Alpha" };

let queue: UploadQueue;
function Harness() {
  const uploads = useUploads();
  useEffect(() => {
    queue = uploads.queue;
  }, [uploads.queue]);
  const { pick, add } = useUploadPicker();
  return (
    <>
      <button type="button" onClick={() => pick("files", album)}>
        pick for album
      </button>
      <button type="button" onClick={() => pick("folder", album)}>
        pick folder for album
      </button>
      <button type="button" onClick={() => pick("files")}>
        pick
      </button>
      <button type="button" onClick={() => add([new File(["x"], "drop.jpg", { type: "image/jpeg" })])}>
        drop
      </button>
    </>
  );
}

const renderHarness = () =>
  render(
    <UploadProvider deps={{ api: { checkUpload: vi.fn(), putPart: vi.fn(), completeUpload: vi.fn() }, hash: async () => "0".repeat(64) }}>
      <UploadPickerProvider>
        <Harness />
      </UploadPickerProvider>
    </UploadProvider>,
  );
const photo = (name: string) => new File(["x"], name, { type: "image/jpeg" });

describe("upload picker album target", () => {
  it("hands the album of the pick to the queue, once", async () => {
    renderHarness();
    const add = vi.spyOn(queue, "add").mockImplementation(() => {});
    const user = userEvent.setup({ applyAccept: false });
    await user.click(screen.getByRole("button", { name: "pick for album" }));
    await user.upload(screen.getByLabelText("Choose photos"), photo("a.jpg"));
    expect(add).toHaveBeenLastCalledWith([expect.objectContaining({ name: "a.jpg" })], undefined, album);
    // The same input again, no pick() in between (the browser's own re-open is not a thing, but nothing may linger).
    await user.upload(screen.getByLabelText("Choose photos"), photo("b.jpg"));
    expect(add).toHaveBeenLastCalledWith([expect.objectContaining({ name: "b.jpg" })]);
  });

  it("a cancelled album pick does not leak into the next, untargeted pick", async () => {
    renderHarness();
    const add = vi.spyOn(queue, "add").mockImplementation(() => {});
    const user = userEvent.setup({ applyAccept: false });
    await user.click(screen.getByRole("button", { name: "pick for album" })); // picker dismissed: no change event ever comes
    await user.click(screen.getByRole("button", { name: "pick" }));
    await user.upload(screen.getByLabelText("Choose photos"), photo("c.jpg"));
    expect(add).toHaveBeenCalledTimes(1);
    expect(add).toHaveBeenLastCalledWith([expect.objectContaining({ name: "c.jpg" })]);
  });

  it("the folder input carries the album too, and a drop with no album carries none", async () => {
    renderHarness();
    const add = vi.spyOn(queue, "add").mockImplementation(() => {});
    const user = userEvent.setup({ applyAccept: false });
    await user.click(screen.getByRole("button", { name: "pick folder for album" }));
    await user.upload(screen.getByLabelText("Choose a folder"), photo("d.jpg"));
    expect(add).toHaveBeenLastCalledWith([expect.objectContaining({ name: "d.jpg" })], undefined, album);
    await user.click(screen.getByRole("button", { name: "pick for album" }));
    act(() => screen.getByRole("button", { name: "drop" }).click());
    await waitFor(() => expect(add).toHaveBeenCalledTimes(2));
    expect(add).toHaveBeenLastCalledWith([expect.objectContaining({ name: "drop.jpg" })]);
  });
});
