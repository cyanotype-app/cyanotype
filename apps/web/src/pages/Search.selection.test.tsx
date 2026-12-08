import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { api, ApiError, type Processing, type SearchItem, type SearchResult } from "../api";
import { AuthProvider } from "../auth";
import { UploadProvider } from "../upload/UploadProvider";
import { detail, item } from "../test/fixtures";
import { barDisabled, pressBar } from "../test/bar";
import { SearchPage } from "./Search";

// WebGL is not available: the picker is a stand-in that "picks" a point when clicked.
vi.mock("../map/LocationPicker", () => ({
  default: (p: { onPick: (x: { latitude: number; longitude: number }) => void }) => (
    <button type="button" data-testid="picker" onClick={() => p.onPick({ latitude: 10.5, longitude: 20.25 })}>
      pick
    </button>
  ),
}));

const hit = (n: number, over: Partial<SearchItem> = {}): SearchItem => ({ ...item(n), score: null, ...over });
const page = (items: SearchItem[], over: Partial<SearchResult> = {}): SearchResult => ({ items, next_cursor: null, ranked: false, total: items.length, ...over });
const idle: Processing = { active: false, queued: 0, running: 0, failed: 0, by_kind: [], total_photos: 10, without_thumbnail: 0, failures: [] };
const edited = { updated: 2, unchanged: 0, missing: 0, failed: [] };

beforeEach(() => {
  localStorage.clear();
  vi.spyOn(api, "me").mockResolvedValue({ id: "u", email: "a@b.co" });
  vi.spyOn(api, "processing").mockResolvedValue(idle);
  vi.spyOn(api, "getAsset").mockImplementation(async (id) => detail(Number(id.split("-")[1])));
  vi.spyOn(api, "getAlbum").mockRejectedValue(new ApiError(404, "not found"));
  vi.spyOn(api, "tiles").mockResolvedValue({ world: false, detail: false });
  vi.spyOn(api, "places").mockResolvedValue([]);
});
afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

const renderAt = (url: string) =>
  render(
    <MemoryRouter initialEntries={[url]}>
      <AuthProvider>
        <UploadProvider deps={{ api, hash: async () => "0".repeat(64) }}>
          <Routes>
            <Route path="/search" element={<SearchPage />} />
          </Routes>
        </UploadProvider>
      </AuthProvider>
    </MemoryRouter>,
  );

const desktop = () =>
  vi.stubGlobal("matchMedia", (q: string) => ({ matches: q === "(min-width: 48rem)", addEventListener: () => {}, removeEventListener: () => {} }));

async function select(user: ReturnType<typeof userEvent.setup>, ...names: string[]) {
  await screen.findByRole("list", { name: "Photos" });
  await user.click(screen.getByRole("button", { name: "Select" }));
  for (const n of names) await user.click(screen.getByRole("button", { name: n }));
}

describe("Search selection actions", () => {
  it("offers the Library's whole set, in the Library's order, with Trash pinned last", async () => {
    desktop();
    vi.spyOn(api, "search").mockResolvedValue(page([hit(1), hit(2)]));
    const user = userEvent.setup();
    renderAt("/search?has_location=false");
    await select(user, "Select photo-1.jpg");
    const bar = screen.getByRole("toolbar", { name: "Selection" });
    const names = within(bar)
      .getAllByRole("button")
      .map((b) => b.getAttribute("aria-label") ?? b.textContent)
      .filter((n) => !["Select all", "Clear", "Done"].includes(n ?? ""));
    // Eight slots: six actions, "More" for the rest, and Trash pinned last (as in the Library).
    expect(names).toEqual(["Favorite", "Add to album", "Share", "Download", "Tag", "Rate", "More actions", "Move to trash"]);
    await user.click(within(bar).getByRole("button", { name: "More actions" }));
    expect((await screen.findAllByRole("menuitem")).map((m) => m.textContent)).toEqual(["Archive", "Hide", "Edit"]);
  });

  it("on a phone puts the rest behind More, and Edit is in it", async () => {
    vi.spyOn(api, "search").mockResolvedValue(page([hit(1)]));
    const user = userEvent.setup();
    renderAt("/search?has_location=false");
    await select(user, "Select photo-1.jpg");
    const bar = screen.getByRole("toolbar", { name: "Selection" });
    expect(within(bar).queryByRole("button", { name: "Edit" })).not.toBeInTheDocument();
    await user.click(within(bar).getByRole("button", { name: "More actions" }));
    expect(await screen.findByRole("menuitem", { name: "Edit" })).toBeInTheDocument();
    expect(screen.getByRole("menuitem", { name: "Hide" })).toBeInTheDocument();
    expect(within(bar).getByRole("button", { name: "Move to trash" })).toBeInTheDocument();
  });

  it("turns Favorite into Unfavorite when every selected photo is a favorite", async () => {
    vi.spyOn(api, "search").mockResolvedValue(page([hit(1, { favorite: true }), hit(2)]));
    const fav = vi.spyOn(api, "favoriteAssets").mockResolvedValue({ count: 1 });
    const user = userEvent.setup();
    renderAt("/search?has_location=false");
    await select(user, "Select photo-1.jpg");
    await user.click(screen.getByRole("button", { name: "Unfavorite" }));
    await waitFor(() => expect(fav).toHaveBeenCalledWith(["id-1"], false));
  });

  it("edits the location of the selected photos with the Library's call, and the list starts over without them", async () => {
    const search = vi
      .spyOn(api, "search")
      .mockResolvedValueOnce(page([hit(1), hit(2), hit(3)]))
      .mockResolvedValue(page([hit(3)]));
    const edit = vi.spyOn(api, "editAssets").mockResolvedValue(edited);
    const user = userEvent.setup();
    renderAt("/search?has_location=false");
    await select(user, "Select photo-1.jpg", "Select photo-2.jpg");
    await pressBar(user, "Edit");
    await user.click(await screen.findByRole("button", { name: "Set location" }));
    await user.click(await screen.findByTestId("picker"));
    await user.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(edit).toHaveBeenCalledWith(["id-1", "id-2"], { location: { latitude: 10.5, longitude: 20.25 } }));
    // The photos no longer match "without a location": the search is asked again from the first page.
    await waitFor(() => expect(search).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(screen.queryByRole("button", { name: "Open photo-1.jpg" })).not.toBeInTheDocument());
    expect(screen.getByRole("button", { name: "Open photo-3.jpg" })).toBeInTheDocument();
    expect(await screen.findByText("2 photos updated")).toBeInTheDocument();
  });

  it("disables Edit for more photos than one edit takes, with the Library's title", async () => {
    vi.spyOn(api, "search").mockResolvedValue(page([hit(1), hit(2)], { total: 1200 }));
    const user = userEvent.setup();
    renderAt("/search?has_location=false");
    await select(user);
    await user.click(screen.getByRole("button", { name: "Select all" }));
    expect(await barDisabled(user, "Edit")).toBe(true);
  });

  it("edits a whole search of up to the limit by its scope", async () => {
    vi.spyOn(api, "search").mockResolvedValue(page([hit(1), hit(2)], { total: 50 }));
    const edit = vi.spyOn(api, "editAssets").mockResolvedValue({ ...edited, updated: 49 });
    const user = userEvent.setup();
    renderAt("/search?has_location=false");
    await select(user);
    await user.click(screen.getByRole("button", { name: "Select all" }));
    await user.click(screen.getByRole("button", { name: "Select photo-1.jpg" })); // not this one
    await pressBar(user, "Edit");
    await user.click(await screen.findByRole("button", { name: "Add a caption" }));
    await user.type(await screen.findByRole("textbox"), "Lisbon");
    await user.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(edit).toHaveBeenCalledWith({ scope: { search: { has_location: false } }, except: ["id-1"] }, { caption: { text: "Lisbon" } }),
    );
  });

  it("archives in place: the photos stay, flagged, and Undo restores them", async () => {
    vi.spyOn(api, "search").mockResolvedValue(page([hit(1), hit(2)]));
    const archive = vi.spyOn(api, "archiveAssets").mockResolvedValue({ count: 2 });
    const user = userEvent.setup();
    renderAt("/search?has_location=false");
    await select(user, "Select photo-1.jpg", "Select photo-2.jpg");
    await pressBar(user, "Archive");
    await waitFor(() => expect(archive).toHaveBeenCalledWith(["id-1", "id-2"], true));
    expect(screen.getByRole("button", { name: "Open photo-1.jpg" })).toBeInTheDocument();
    await user.click(await screen.findByRole("button", { name: "Undo" }));
    await waitFor(() => expect(archive).toHaveBeenLastCalledWith(["id-1", "id-2"], false));
  });

  it("offers Restore for archived photos", async () => {
    vi.spyOn(api, "search").mockResolvedValue(page([hit(1, { archived: true })]));
    const archive = vi.spyOn(api, "archiveAssets").mockResolvedValue({ count: 1 });
    const user = userEvent.setup();
    renderAt("/search?has_location=false");
    await select(user, "Select photo-1.jpg");
    await pressBar(user, "Restore");
    await waitFor(() => expect(archive).toHaveBeenCalledWith(["id-1"], false));
  });

  it("takes archived photos out of a search that leaves archived photos out", async () => {
    vi.spyOn(api, "search").mockResolvedValue(page([hit(1), hit(2)]));
    vi.spyOn(api, "archiveAssets").mockResolvedValue({ count: 1 });
    const user = userEvent.setup();
    renderAt("/search?has_location=false&include_archived=false");
    await select(user, "Select photo-1.jpg");
    await pressBar(user, "Archive");
    await waitFor(() => expect(screen.queryByRole("button", { name: "Open photo-1.jpg" })).not.toBeInTheDocument());
    expect(screen.getByRole("button", { name: "Open photo-2.jpg" })).toBeInTheDocument();
  });

  it("hides the selected photos: they leave the list at once", async () => {
    vi.spyOn(api, "search").mockResolvedValue(page([hit(1), hit(2)]));
    const hide = vi.spyOn(api, "hideAssets").mockResolvedValue({ count: 1 });
    const user = userEvent.setup();
    renderAt("/search?has_location=false");
    await select(user, "Select photo-1.jpg");
    await pressBar(user, "Hide");
    await waitFor(() => expect(hide).toHaveBeenCalledWith(["id-1"], true));
    expect(screen.queryByRole("button", { name: "Open photo-1.jpg" })).not.toBeInTheDocument();
    expect(await screen.findByText(/1 hidden. Find it under More, Hidden./)).toBeInTheDocument();
  });

  it("archives and hides every match of a filter-only search by its scope, and starts over", async () => {
    const search = vi.spyOn(api, "search").mockResolvedValue(page([hit(1), hit(2)], { total: 900 }));
    const archive = vi.spyOn(api, "archiveAssets").mockResolvedValue({ count: 899, batch: "b1" });
    const hide = vi.spyOn(api, "hideAssets").mockResolvedValue({ count: 899 });
    const user = userEvent.setup();
    renderAt("/search?has_location=false");
    await select(user);
    await user.click(screen.getByRole("button", { name: "Select all" }));
    await user.click(screen.getByRole("button", { name: "Select photo-1.jpg" }));
    await pressBar(user, "Archive");
    await waitFor(() => expect(archive).toHaveBeenCalledWith({ scope: { search: { has_location: false } }, except: ["id-1"] }, true));
    await waitFor(() => expect(search).toHaveBeenCalledTimes(2));
    expect(await screen.findByRole("button", { name: "Undo" })).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Select" }));
    await user.click(screen.getByRole("button", { name: "Select all" }));
    await pressBar(user, "Hide");
    await waitFor(() => expect(hide).toHaveBeenCalledWith({ scope: { search: { has_location: false } }, except: [] }, true));
    await waitFor(() => expect(search).toHaveBeenCalledTimes(3));
  });

  it("downloads, tags and rates every match by the search's scope", async () => {
    vi.spyOn(api, "search").mockResolvedValue(page([hit(1), hit(2)], { total: 900 }));
    const rate = vi.spyOn(api, "rateAssets").mockResolvedValue({ count: 900 });
    const user = userEvent.setup();
    renderAt("/search?has_location=false");
    await select(user);
    await user.click(screen.getByRole("button", { name: "Select all" }));
    expect(await barDisabled(user, "Download")).toBe(false);
    await user.keyboard("{Escape}"); // closes the More menu; the selection stays
    expect(screen.getByText("900 selected")).toBeInTheDocument();
    await pressBar(user, "Rate");
    await user.click(await screen.findByRole("button", { name: /5 stars/ }));
    await waitFor(() => expect(rate).toHaveBeenCalledWith({ scope: { search: { has_location: false } }, except: [] }, 5));
  });

  it("opens the viewer's archive and hide for a photo of the results", async () => {
    vi.spyOn(api, "search").mockResolvedValue(page([hit(1), hit(2)]));
    const hide = vi.spyOn(api, "hideAssets").mockResolvedValue({ count: 1 });
    const user = userEvent.setup();
    renderAt("/search?has_location=false");
    await user.click(await screen.findByRole("button", { name: "Open photo-1.jpg" }));
    await user.click(await screen.findByRole("button", { name: "More" }));
    await user.click(await screen.findByRole("menuitem", { name: /^Hide/ }));
    await waitFor(() => expect(hide).toHaveBeenCalledWith(["id-1"], true));
  });

  describe("Delete and Backspace", () => {
    const trashSpy = () => vi.spyOn(api, "trashAssets").mockResolvedValue({ count: 1, batch: "b1" });
    const results = () => vi.spyOn(api, "search").mockResolvedValue(page([hit(1), hit(2), hit(3)]));

    it("ask first, then trash the selection (Delete and Backspace alike)", async () => {
      results();
      const trash = trashSpy();
      const user = userEvent.setup();
      renderAt("/search?has_location=false");
      await select(user);
      await user.keyboard("{Delete}"); // nothing selected: nothing to ask
      expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
      await user.click(screen.getByRole("button", { name: "Select photo-3.jpg" }));
      await user.keyboard("{Delete}");
      expect(screen.getByRole("alertdialog", { name: "Move 1 photo to trash?" })).toBeInTheDocument();
      await user.keyboard("{Escape}"); // cancels the question, keeps the selection
      expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
      expect(trash).not.toHaveBeenCalled();
      await user.keyboard("{Backspace}");
      await user.click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "Move to trash" }));
      await waitFor(() => expect(trash).toHaveBeenCalledWith(["id-3"]));
      await waitFor(() => expect(screen.queryByRole("button", { name: "Select photo-3.jpg" })).not.toBeInTheDocument());
    });

    it("do nothing while the search box has focus: Backspace edits the query", async () => {
      results();
      trashSpy();
      const user = userEvent.setup();
      renderAt("/search?has_location=false");
      await select(user, "Select photo-1.jpg");
      const box = screen.getByLabelText("Search photos");
      await user.click(box);
      await user.keyboard("cat{Backspace}{Delete}");
      expect(box).toHaveValue("ca");
      expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
      expect(screen.getByText("1 selected")).toBeInTheDocument();
    });

    it("do nothing while another input, textarea or editable element has focus", async () => {
      results();
      trashSpy();
      const user = userEvent.setup();
      renderAt("/search?has_location=false");
      await select(user, "Select photo-1.jpg");
      for (const tag of ["input", "textarea", "div"]) {
        const el = document.body.appendChild(document.createElement(tag));
        if (tag === "div") el.setAttribute("contenteditable", "true");
        el.tabIndex = 0;
        el.focus();
        await user.keyboard("{Delete}{Backspace}");
        expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
        el.remove();
      }
    });

    it("do nothing while a menu is open", async () => {
      results();
      trashSpy();
      const user = userEvent.setup();
      renderAt("/search?has_location=false");
      await select(user, "Select photo-1.jpg");
      await user.click(within(screen.getByRole("toolbar", { name: "Selection" })).getByRole("button", { name: "More actions" }));
      await screen.findAllByRole("menuitem");
      await user.keyboard("{Delete}");
      expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
    });

    it("leave the viewer's own Delete alone: it trashes its photo at once, with no page question", async () => {
      results();
      const trash = trashSpy();
      const user = userEvent.setup();
      renderAt("/search?has_location=false");
      await user.click(await screen.findByRole("button", { name: "Open photo-1.jpg" }));
      await screen.findByRole("button", { name: "More" });
      await user.keyboard("{Delete}");
      await waitFor(() => expect(trash).toHaveBeenCalledTimes(1));
      expect(trash).toHaveBeenCalledWith(["id-1"]);
      expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
    });

    it("do nothing while the question is already open: no second one stacks", async () => {
      results();
      const trash = trashSpy();
      const user = userEvent.setup();
      renderAt("/search?has_location=false");
      await select(user, "Select photo-1.jpg");
      await user.keyboard("{Delete}");
      await user.keyboard("{Delete}{Backspace}");
      expect(screen.getAllByRole("alertdialog")).toHaveLength(1);
      expect(trash).not.toHaveBeenCalled();
    });
  });
});
