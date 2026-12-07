import { useState, type ReactNode } from "react";
import type { EditResult, Target } from "../api";
import { Button } from "../ui/Button";
import { Sheet } from "../ui/Sheet";
import { EditDialog, type EditKind } from "./EditDialog";
import { RateDialog } from "./RateTools";
import { TagDialog } from "./TagDialog";

interface Options {
  /** Which photos: the selection (ids, or a whole view). Read when a dialog is open, so it may change between renders. */
  target: Target;
  count: number;
  /** The server rated them: the page leaves selection mode, brings its list up to date and tells the owner. */
  onRated: (rating: number, message: string) => void;
  onRateError: (error: unknown) => void;
  onTagged: (message: string) => void;
  onEdited: (result: EditResult) => void;
}

const EDITS = [["date", "Adjust date and time"], ["location", "Set location"], ["caption", "Add a caption"]] as const;

/**
 * The sheets behind the selection bar's Rate, Tag and Edit, shared by the pages that select photos (Library, Search): `node`
 * goes anywhere in the page, `openRate` / `openTag` / `openEdit` are the actions' `onSelect`, and `active` is true while one of
 * them is open (the page's keyboard shortcuts stand down). Edit asks what to change, then opens the editor.
 */
export function useBulkTools({ target, count, onRated, onRateError, onTagged, onEdited }: Options) {
  const [rateOpen, setRateOpen] = useState(false);
  const [tagOpen, setTagOpen] = useState(false);
  const [editMenu, setEditMenu] = useState(false);
  const [editKind, setEditKind] = useState<EditKind | null>(null);
  const node: ReactNode = (
    <>
      <Sheet
        open={editMenu}
        onOpenChange={setEditMenu}
        size="sm"
        title="Edit photos"
        description={`${count.toLocaleString("en-US")} photo${count === 1 ? "" : "s"}`}
        footer={
          <Button variant="secondary" onClick={() => setEditMenu(false)}>
            Cancel
          </Button>
        }
      >
        <div className="flex flex-col gap-1">
          {EDITS.map(([k, l]) => (
            <button
              key={k}
              type="button"
              className="flex min-h-12 items-center rounded-xl px-3 text-left text-[0.9375rem] hover:bg-surface"
              onClick={() => {
                setEditMenu(false);
                setEditKind(k);
              }}
            >
              {l}
            </button>
          ))}
        </div>
      </Sheet>
      {editKind !== null && (
        <EditDialog
          kind={editKind}
          target={target}
          count={count}
          onClose={() => setEditKind(null)}
          onDone={(r) => {
            setEditKind(null);
            onEdited(r);
          }}
        />
      )}
      <RateDialog
        open={rateOpen}
        onOpenChange={setRateOpen}
        target={target}
        count={count}
        onDone={(rating, _n, message) => onRated(rating, message)}
        onError={onRateError}
      />
      {tagOpen && (
        <TagDialog
          target={target}
          count={count}
          onClose={() => setTagOpen(false)}
          onDone={(r) => {
            setTagOpen(false);
            onTagged(r.message);
          }}
        />
      )}
    </>
  );
  return {
    node,
    active: rateOpen || tagOpen || editMenu || editKind !== null,
    openRate: () => setRateOpen(true),
    openTag: () => setTagOpen(true),
    openEdit: () => setEditMenu(true),
  };
}
