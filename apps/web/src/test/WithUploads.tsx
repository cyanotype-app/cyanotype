import type { ReactNode } from "react";
import { api } from "../api";
import { UploadPickerProvider } from "../shell/UploadPicker";
import type { QueueDeps } from "../upload/queue";
import { UploadProvider } from "../upload/UploadProvider";

/** The upload queue and picker a page needs, with a hash that never reads anything and (by default) the real api for the rest. */
export function WithUploads({ children, deps }: { children: ReactNode; deps?: Partial<QueueDeps> }) {
  return (
    <UploadProvider deps={{ api, hash: async () => "0".repeat(64), delay: async () => {}, precheckEnabled: () => false, addToAlbum: (id, ids) => api.addToAlbum(id, ids), albumFlushMs: 5, ...deps }}>
      <UploadPickerProvider>{children}</UploadPickerProvider>
    </UploadProvider>
  );
}
