import { Archive, ArchiveRestore, BookImage, Download, Eye, EyeOff, Heart, Pencil, PawPrint, Share2, Star, Tag, Trash2 } from "lucide-react";
import { MAX_BULK_IDS } from "../api";
import type { BarAction } from "./SelectionBar";

interface Options {
  count: number;
  /** A bulk call is running (or nothing is selected): the actions that need a selection wait. */
  none: boolean;
  /** Everything selected is a favorite: the button takes hearts away. */
  allFavorite: boolean;
  onFavorite: () => void;
  onAlbum: () => void;
  onShare: () => void;
  zip: { busy: boolean; start: () => Promise<void> };
  onTag: () => void;
  onRate: () => void;
  /** Name pet…: only while Pets is on; it takes photos one by one, so "select all" cannot use it. */
  pet: { on: boolean; all: boolean; onSelect: () => void };
  /** The page's own action between the pet and the archive (the library's Stack). */
  extra?: BarAction | null;
  /** Archive (or Restore); null where the view has no such action (the Hidden view). */
  archive: { restore: boolean; onSelect: () => void } | null;
  hide: { unhide: boolean; onSelect: () => void };
  onEdit: () => void;
  onTrash: () => void;
}

/**
 * The selection bar's actions, in one order with one set of labels, icons and disabled rules for every page that selects photos
 * (Library, Search), so a page cannot fall behind the others. What the page does for each is its own.
 */
export function selectionActions(o: Options): BarAction[] {
  const { none, count } = o;
  const list: BarAction[] = [
    {
      id: "favorite",
      label: o.allFavorite ? "Unfavorite" : "Favorite",
      icon: <Heart className={o.allFavorite ? "fill-current" : undefined} />,
      onSelect: o.onFavorite,
      disabled: none,
    },
    { id: "album", label: "Album", ariaLabel: "Add to album", icon: <BookImage />, onSelect: o.onAlbum, disabled: none },
    { id: "share", label: "Share", icon: <Share2 />, onSelect: o.onShare, disabled: none },
    {
      id: "download",
      label: o.zip.busy ? "Preparing…" : "Download",
      title: "Download the originals as one ZIP",
      icon: <Download />,
      onSelect: () => void o.zip.start(),
      disabled: count === 0 || o.zip.busy,
    },
    { id: "tag", label: "Tag", icon: <Tag />, onSelect: o.onTag, disabled: none },
    { id: "rate", label: "Rate", icon: <Star />, onSelect: o.onRate, disabled: none },
  ];
  if (o.pet.on) {
    list.push({
      id: "pet",
      label: "Name pet…",
      icon: <PawPrint />,
      title: o.pet.all ? "Choose the photos one by one to name a pet" : undefined,
      onSelect: o.pet.onSelect,
      disabled: none || o.pet.all,
    });
  }
  if (o.extra) list.push(o.extra);
  if (o.archive) {
    list.push({
      id: "archive",
      label: o.archive.restore ? "Restore" : "Archive",
      icon: o.archive.restore ? <ArchiveRestore /> : <Archive />,
      onSelect: o.archive.onSelect,
      disabled: none,
    });
  }
  list.push(
    { id: "hide", label: o.hide.unhide ? "Unhide" : "Hide", icon: o.hide.unhide ? <Eye /> : <EyeOff />, onSelect: o.hide.onSelect, disabled: none },
    {
      id: "edit",
      label: "Edit",
      icon: <Pencil />,
      title: count > MAX_BULK_IDS ? `Edit at most ${MAX_BULK_IDS} photos at a time` : undefined,
      onSelect: o.onEdit,
      disabled: none || count > MAX_BULK_IDS,
    },
    { id: "trash", label: "Trash", ariaLabel: "Move to trash", icon: <Trash2 />, onSelect: o.onTrash, disabled: none, danger: true, pinned: true },
  );
  return list;
}
