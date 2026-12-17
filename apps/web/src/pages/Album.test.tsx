import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { api, ApiError, zipApi } from "../api";
import { AuthProvider } from "../auth";
import { shareApi } from "../shareApi";
import { album, detail, item, withRaw } from "../test/fixtures";
import { link } from "../test/shareFixtures";
import { WithUploads } from "../test/WithUploads";
import { AlbumPage } from "./Album";
import { Albums } from "./Albums";

beforeEach(() => {
  vi.stubGlobal(
    "IntersectionObserver",
    class {
      observe() {}
      disconnect() {}
      unobserve() {}
    },
  );
  vi.spyOn(api, "me").mockResolvedValue({ id: "u", email: "a@b.co" });
  vi.spyOn(api, "getAsset").mockImplementation(async (id) => detail(Number(id.split("-")[1])));
});
afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

const renderAt = (path: string) =>
  render(
    <MemoryRouter initialEntries={[path]}>
      <AuthProvider>
        <WithUploads>
<Routes>
          <Route path="/albums" element={<Albums />} />
          <Route path="/albums/:id" element={<AlbumPage />} />
        </Routes>
</WithUploads>
      </AuthProvider>
    </MemoryRouter>,
  );

const tile = (n: number) => screen.getByRole("button", { name: new RegExp(`^(Open|Select) photo-${n}\\.jpg$`) });

describe("Albums page", () => {
  it("shows cards with count and date range, and creates an album", async () => {
    vi.spyOn(api, "listAlbums").mockResolvedValue({ items: [album(3, { title: "Trip" }), album(0, { title: "Empty", cover: null, first_at: null, last_at: null })] });
    const create = vi.spyOn(api, "createAlbum").mockResolvedValue(album(7, { title: "Made" }));
    vi.spyOn(api, "getAlbum").mockResolvedValue(album(7, { title: "Made" }));
    vi.spyOn(api, "listAlbumAssets").mockResolvedValue({ items: [], next_cursor: null, next_before: null });
    const user = userEvent.setup();
    renderAt("/albums");

    const card = await screen.findByRole("link", { name: /Trip/ });
    expect(card).toHaveAttribute("href", "/albums/album-3");
    expect(card).toHaveTextContent("3 photos");
    expect(screen.getByRole("link", { name: /Empty/ })).toHaveTextContent("0 photos");

    await user.click(screen.getByRole("button", { name: "New" }));
    await user.click(await screen.findByRole("menuitem", { name: "New album" }));
    await user.type(screen.getByLabelText("Album title"), "Made");
    await user.click(screen.getByRole("button", { name: "Create" }));
    await waitFor(() => expect(create).toHaveBeenCalledWith({ title: "Made" }));
    expect(await screen.findByRole("heading", { name: "Made" })).toBeInTheDocument();
  }, 15_000);

  it("badges smart albums and the ones with a live link, and keeps the order the server gave (latest first)", async () => {
    vi.spyOn(api, "listAlbums").mockResolvedValue({
      items: [album(2, { title: "Newest" }), album(1, { title: "Linked" }), album(3, { title: "Rules", smart: true, rules: { match: "all", archived: "exclude", rules: [{ field: "favorite", value: true }] } })],
    });
    vi.spyOn(shareApi, "list").mockResolvedValue({
      items: [link(1, { kind: "album", album: { id: "album-1", title: "Linked" } }), link(2, { kind: "album", album: { id: "album-2", title: "Newest" }, expired: true })],
    });
    renderAt("/albums");
    const cards = within(await screen.findByRole("list", { name: "Albums" })).getAllByRole("link");
    expect(cards.map((c) => c.getAttribute("href"))).toEqual(["/albums/album-2", "/albums/album-1", "/albums/album-3"]);
    await waitFor(() => expect(within(cards[1]!).getByText("Shared")).toBeInTheDocument());
    expect(within(cards[0]!).queryByText("Shared")).not.toBeInTheDocument(); // an expired link is no link
    expect(within(cards[2]!).getByText("Smart")).toBeInTheDocument();
  });

  it("invites you to make the first album", async () => {
    vi.spyOn(api, "listAlbums").mockResolvedValue({ items: [] });
    renderAt("/albums");
    expect(await screen.findByText("No albums yet")).toBeInTheDocument();
  });
});

describe("Album page", () => {
  const setup = (photos = [item(1), item(2), item(3)]) => {
    vi.spyOn(api, "getAlbum").mockResolvedValue(album(3, { title: "Trip", description: "Sunny" }));
    const list = vi.spyOn(api, "listAlbumAssets").mockResolvedValue({ items: photos, next_cursor: null, next_before: null });
    renderAt("/albums/album-3");
    return list;
  };

  it("shows the title, description and photos", async () => {
    const list = setup();
    expect(await screen.findByRole("heading", { name: "Trip" })).toBeInTheDocument();
    expect(screen.getByText("Sunny")).toBeInTheDocument();
    expect(await screen.findByAltText("photo-2.jpg")).toBeInTheDocument();
    expect(list).toHaveBeenCalledWith("album-3", { cursor: null, limit: 60 });
  });

  it("shows a not-found message for an unknown album", async () => {
    vi.spyOn(api, "getAlbum").mockRejectedValue(new ApiError(404, "not found"));
    vi.spyOn(api, "listAlbumAssets").mockRejectedValue(new ApiError(404, "not found"));
    renderAt("/albums/nope");
    expect(await screen.findByRole("heading", { name: "Album not found" })).toBeInTheDocument();
  });

  it("edits the title and description", async () => {
    setup();
    const save = vi.spyOn(api, "updateAlbum").mockResolvedValue(album(3, { title: "Holiday", description: null }));
    const user = userEvent.setup();
    await screen.findByRole("heading", { name: "Trip" });
    await user.click(screen.getByRole("button", { name: "More" }));
    await user.click(await screen.findByRole("menuitem", { name: "Edit details" }));
    const title = screen.getByLabelText("Title");
    await user.clear(title);
    await user.type(title, "Holiday");
    await user.clear(screen.getByLabelText("Description"));
    await user.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(save).toHaveBeenCalledWith("album-3", { title: "Holiday", description: null }));
    expect(await screen.findByRole("heading", { name: "Holiday" })).toBeInTheDocument();
  });

  it("removes the selected photos from the album", async () => {
    setup();
    const remove = vi.spyOn(api, "removeFromAlbum").mockResolvedValue({ count: 2 });
    const user = userEvent.setup();
    await screen.findByAltText("photo-1.jpg");
    await user.click(screen.getByRole("button", { name: "Select" }));
    expect(screen.getByRole("button", { name: "Remove from album" })).toBeDisabled();
    await user.click(tile(1));
    await user.click(tile(3));
    await user.click(screen.getByRole("button", { name: "Remove from album" }));
    await waitFor(() => expect(remove).toHaveBeenCalledWith("album-3", ["id-1", "id-3"]));
    await waitFor(() => expect(screen.queryByAltText("photo-1.jpg")).not.toBeInTheDocument());
    expect(screen.getByAltText("photo-2.jpg")).toBeInTheDocument();
    expect(screen.getByText("Removed 2 from the album")).toBeInTheDocument();
  });

  it("downloads the whole album as a ZIP from the header, with no ids", async () => {
    setup();
    const plan = vi.spyOn(zipApi, "plan").mockResolvedValue({ files: 3, bytes: 3000, name: "Trip.zip" });
    const posted: string[] = [];
    vi.spyOn(HTMLFormElement.prototype, "submit").mockImplementation(function (this: HTMLFormElement) {
      posted.push((this.elements.namedItem("selection") as HTMLInputElement).value);
    });
    const user = userEvent.setup();
    await screen.findByAltText("photo-1.jpg");
    await user.click(screen.getByRole("button", { name: "Download" }));
    const body = { scope: { album: "album-3" }, except: [], name: "Trip" };
    await waitFor(() => expect(posted).toEqual([JSON.stringify(body)]));
    expect(plan).toHaveBeenCalledWith(body);
    expect(await screen.findByText(/Downloading 3 files/)).toBeInTheDocument();
  });

  it("downloads the selected photos from the selection bar, and not with nothing selected", async () => {
    setup();
    const plan = vi.spyOn(zipApi, "plan").mockResolvedValue({ files: 2, bytes: 2000, name: "Trip.zip" });
    vi.spyOn(HTMLFormElement.prototype, "submit").mockImplementation(() => undefined);
    const user = userEvent.setup();
    await screen.findByAltText("photo-1.jpg");
    await user.click(screen.getByRole("button", { name: "Select" }));
    const bar = within(screen.getByRole("toolbar", { name: "Selection" }));
    expect(bar.getByRole("button", { name: "Download" })).toBeDisabled();
    await user.click(tile(1));
    await user.click(tile(3));
    await user.click(bar.getByRole("button", { name: "Download" }));
    await waitFor(() => expect(plan).toHaveBeenCalledWith({ ids: ["id-1", "id-3"], name: "Trip" }));
  });

  it("tells the owner when there is nothing to download", async () => {
    setup();
    vi.spyOn(zipApi, "plan").mockRejectedValue(new ApiError(404, "not found"));
    const submit = vi.spyOn(HTMLFormElement.prototype, "submit").mockImplementation(() => undefined);
    const user = userEvent.setup();
    await screen.findByAltText("photo-1.jpg");
    await user.click(screen.getByRole("button", { name: "Download" }));
    expect(await screen.findByText(/Couldn’t download\. not found/)).toBeInTheDocument();
    expect(submit).not.toHaveBeenCalled();
  });

  it("Select all removes the whole album, not only the loaded photos", async () => {
    setup();
    const remove = vi.spyOn(api, "removeFromAlbum").mockResolvedValue({ count: 3 });
    const user = userEvent.setup();
    await screen.findByAltText("photo-1.jpg");
    await user.click(screen.getByRole("button", { name: "Select" }));
    await user.click(screen.getByRole("button", { name: "Select all" }));
    expect(screen.getByText("3 selected")).toBeInTheDocument();
    await user.click(tile(2));
    await user.click(screen.getByRole("button", { name: "Remove from album" }));
    await waitFor(() => expect(remove).toHaveBeenCalledWith("album-3", { scope: { album: "album-3" }, except: ["id-2"] }));
    expect(await screen.findByText("Removed 2 from the album")).toBeInTheDocument();
  });

  it("unpairs from the album's lightbox", async () => {
    setup([withRaw(1), item(2)]);
    const unpair = vi.spyOn(api, "unpair").mockResolvedValue(undefined);
    const user = userEvent.setup();
    const t = await screen.findByRole("button", { name: "Open photo-1.jpg" });
    expect(t).toHaveTextContent("RAW");
    await user.click(t);
    await user.click(await screen.findByRole("button", { name: "Unpair" }));
    expect(unpair).toHaveBeenCalledWith("id-1");
    expect(await screen.findByText(/Unpaired/)).toBeInTheDocument();
    await waitFor(() => expect(screen.queryByRole("button", { name: "Unpair" })).not.toBeInTheDocument());
    await user.click(screen.getByRole("button", { name: "Close" }));
    expect(screen.getByRole("button", { name: "Open photo-1.jpg" })).not.toHaveTextContent("RAW");
  });

  it("sets exactly one selected photo as the cover", async () => {
    setup();
    const patch = vi.spyOn(api, "updateAlbum").mockResolvedValue(album(3));
    const user = userEvent.setup();
    await screen.findByAltText("photo-1.jpg");
    await user.click(screen.getByRole("button", { name: "Select" }));
    await user.click(tile(1));
    await user.click(tile(2));
    expect(screen.getByRole("button", { name: "Set as cover" })).toBeDisabled();
    await user.click(tile(1));
    await user.click(screen.getByRole("button", { name: "Set as cover" }));
    await waitFor(() => expect(patch).toHaveBeenCalledWith("album-3", { cover_asset_id: "id-2" }));
    expect(await screen.findByText("Cover updated")).toBeInTheDocument();
  });

  it("deletes the album after confirming that the photos stay", async () => {
    setup();
    const del = vi.spyOn(api, "deleteAlbum").mockResolvedValue(undefined);
    vi.spyOn(api, "listAlbums").mockResolvedValue({ items: [] });
    const user = userEvent.setup();
    await screen.findByRole("heading", { name: "Trip" });
    await user.click(screen.getByRole("button", { name: "More" }));
    await user.click(await screen.findByRole("menuitem", { name: "Delete album" }));
    const dlg = await screen.findByRole("dialog", { name: "Delete this album?" });
    expect(dlg).toHaveTextContent("The photos stay in your library");
    expect(del).not.toHaveBeenCalled();
    await user.click(within(dlg).getByRole("button", { name: "Delete album" }));
    await waitFor(() => expect(del).toHaveBeenCalledWith("album-3"));
    expect(await screen.findByRole("heading", { name: "Albums" })).toBeInTheDocument();
  });

  it("adds photos picked from the library, then reloads the album", async () => {
    const list = setup([item(1)]);
    const library = vi
      .spyOn(api, "listAssets")
      .mockResolvedValue({ items: [item(1), item(4), item(5)], next_cursor: null, next_before: null });
    const add = vi.spyOn(api, "addToAlbum").mockResolvedValue({ count: 2 });
    const user = userEvent.setup();
    await screen.findByAltText("photo-1.jpg");
    await user.click(screen.getByRole("button", { name: "Add photos" }));

    const picker = await screen.findByRole("dialog", { name: "Add photos" });
    expect(library).toHaveBeenCalledWith({ cursor: null, limit: 60, stacks: "expanded" });
    expect(within(picker).getByRole("button", { name: "Add" })).toBeDisabled();
    await user.click(await within(picker).findByRole("button", { name: "Select photo-4.jpg" }));
    await user.click(within(picker).getByRole("button", { name: "Select photo-5.jpg" }));
    await user.click(within(picker).getByRole("button", { name: "Add 2" }));

    await waitFor(() => expect(add).toHaveBeenCalledWith("album-3", ["id-4", "id-5"]));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Add photos" })).not.toBeInTheDocument());
    expect(await screen.findByText("Added 2 to the album")).toBeInTheDocument();
    await waitFor(() => expect(list.mock.calls.length).toBeGreaterThan(1)); // list re-read from the top
  });

  it("hearts photos on the grid and in the lightbox, and takes the heart back when the server refuses", async () => {
    vi.spyOn(api, "getAlbum").mockResolvedValue(album(2));
    vi.spyOn(api, "listAlbumAssets").mockResolvedValue({ items: [item(1), item(2, { favorite: true })], next_cursor: null, next_before: null });
    const fav = vi.spyOn(api, "favoriteAssets").mockResolvedValue({ count: 1 });
    const user = userEvent.setup();
    renderAt("/albums/album-2");
    await user.click(await screen.findByRole("button", { name: "Add photo-1.jpg to favorites" }));
    expect(fav).toHaveBeenCalledWith(["id-1"], true);
    expect(await screen.findByRole("button", { name: "Remove photo-1.jpg from favorites" })).toBeInTheDocument();

    fav.mockRejectedValueOnce(new ApiError(500, "nope"));
    await user.click(screen.getByRole("button", { name: "Remove photo-2.jpg from favorites" }));
    expect(await screen.findByText(/Couldn’t remove from favorites\. nope/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Remove photo-2.jpg from favorites" })).toBeInTheDocument();

    await user.click(tile(1));
    const box = screen.getByRole("dialog", { name: "photo-1.jpg" });
    await user.click(within(box).getByRole("button", { name: "Remove from favorites" }));
    expect(fav).toHaveBeenLastCalledWith(["id-1"], false);
  });
});

describe("Album page: uploading into the album", () => {
  const photo = () => new File(["x"], "new.jpg", { type: "image/jpeg", lastModified: 1_600_000_000_000 });
  /** A server that takes any upload as a new photo, `listed` photos in the album, and records the album adds. */
  const setup = (over: Parameters<typeof album>[1] = {}, photos = [item(1), item(2)]) => {
    vi.spyOn(api, "getAlbum").mockResolvedValue(album(3, { title: "Trip", ...over }));
    const list = vi.spyOn(api, "listAlbumAssets").mockResolvedValue({ items: photos, next_cursor: null, next_before: null });
    vi.spyOn(api, "checkUpload").mockResolvedValue({ status: "upload", upload_id: "u", part_size: 100, parts: [{ number: 1, url: "/p/1" }], uploaded: [] });
    vi.spyOn(api, "putPart").mockResolvedValue({ etag: '"e"' });
    vi.spyOn(api, "completeUpload").mockResolvedValue({ asset_id: "id-new" });
    const add = vi.spyOn(api, "addToAlbum").mockResolvedValue({ count: 1 });
    renderAt("/albums/album-3");
    return { list, add };
  };

  it("uploads from the Upload menu into this album, then shows the new photo without a reload", async () => {
    const { list, add } = setup();
    const user = userEvent.setup({ applyAccept: false });
    await screen.findByAltText("photo-1.jpg");
    const before = list.mock.calls.length;
    await user.click(screen.getByRole("button", { name: "Upload to this album" }));
    await user.click(await screen.findByRole("menuitem", { name: "Photos and videos" }));
    await user.upload(screen.getByLabelText("Choose photos"), photo());
    await waitFor(() => expect(add).toHaveBeenCalledWith("album-3", ["id-new"]));
    await waitFor(() => expect(list.mock.calls.length).toBeGreaterThan(before));
  });

  it("does not offer it on a smart album, and swallows a drop there without uploading", async () => {
    const { add } = setup({ smart: true, rules: { match: "all", archived: "exclude", rules: [{ field: "favorite", value: true }] } });
    await screen.findByAltText("photo-1.jpg");
    expect(screen.queryByRole("button", { name: "Upload to this album" })).not.toBeInTheDocument();
    const drop = { types: ["Files"], files: [photo()] };
    const page = document.querySelector("[data-album-drop]")!;
    fireEvent.dragEnter(page, { dataTransfer: drop });
    expect(document.querySelector("[data-drop-overlay]")).toBeNull();
    fireEvent.drop(page, { dataTransfer: drop });
    await new Promise((r) => setTimeout(r, 30));
    expect(add).not.toHaveBeenCalled();
  });

  it("names the album in the drop overlay and adds dropped files to it", async () => {
    const { add } = setup();
    await screen.findByAltText("photo-1.jpg");
    const page = document.querySelector("[data-album-drop]")!;
    const drop = { types: ["Files"], files: [photo()], items: [] };
    fireEvent.dragEnter(page, { dataTransfer: drop });
    expect(document.querySelector("[data-drop-overlay]")).toHaveTextContent("Drop photos or folders to add them to Trip");
    fireEvent.drop(page, { dataTransfer: drop });
    await waitFor(() => expect(add).toHaveBeenCalledWith("album-3", ["id-new"]));
    await waitFor(() => expect(document.querySelector("[data-drop-overlay]")).toBeNull());
  });

  it("offers Upload next to Add photos on an empty album", async () => {
    setup({}, []);
    expect(await screen.findByText("This album is empty")).toBeInTheDocument();
    const empty = within(screen.getByText("This album is empty").parentElement!);
    expect(empty.getByRole("button", { name: "Add photos" })).toBeInTheDocument();
    expect(empty.getByRole("button", { name: "Upload" })).toBeInTheDocument();
  });
});
