import { motion, useReducedMotion } from "motion/react";
import { Upload } from "lucide-react";
import { useRef, useState } from "react";
import { filesFromDrop } from "./files";

const isFileDrag = (e: React.DragEvent) => Array.from(e.dataTransfer.types).includes("Files");

/**
 * Drag-and-drop of files onto a page: the handlers to spread on its root and whether files are over it now (for the overlay).
 * Without `onFiles` a drop is still swallowed, so the browser does not leave the app to open the file.
 */
export function useFileDrop(onFiles?: (files: File[]) => void) {
  const [dragging, setDragging] = useState(false);
  const depth = useRef(0);
  const dropProps = {
    onDragEnter: (e: React.DragEvent) => {
      if (!isFileDrag(e)) return;
      e.preventDefault();
      if (!onFiles) return;
      depth.current++;
      setDragging(true);
    },
    onDragOver: (e: React.DragEvent) => {
      if (isFileDrag(e)) e.preventDefault();
    },
    onDragLeave: (e: React.DragEvent) => {
      if (!isFileDrag(e) || !onFiles) return;
      depth.current = Math.max(0, depth.current - 1);
      if (depth.current === 0) setDragging(false);
    },
    onDrop: (e: React.DragEvent) => {
      if (!isFileDrag(e)) return;
      e.preventDefault();
      depth.current = 0;
      setDragging(false);
      if (onFiles) void filesFromDrop(e.dataTransfer).then(onFiles);
    },
  };
  return { dragging, dropProps };
}

/** Shown while files are dragged over the page; `label` says where they will go. */
export function DropOverlay({ label = "Drop photos or folders to upload" }: { label?: string }) {
  const reduce = useReducedMotion();
  return (
    <motion.div
      className="pointer-events-none fixed inset-0 z-50 grid grid-cols-1 place-items-center bg-scrim backdrop-blur-sm"
      aria-hidden="true"
      initial={{ opacity: 0 }}
      animate={{ opacity: 1 }}
      exit={{ opacity: 0 }}
      transition={{ duration: reduce ? 0 : 0.15 }}
      data-drop-overlay=""
    >
      <div className="flex max-w-[calc(100vw-3rem)] flex-col items-center gap-3 rounded-sheet border-2 border-dashed border-white/70 px-10 py-9 text-center text-white">
        <Upload className="size-8" />
        <p className="text-lg font-medium [overflow-wrap:anywhere]">{label}</p>
      </div>
    </motion.div>
  );
}
