import type { HashMessage } from "./hash.worker";

/** SHA-256 (lowercase hex) of a file, computed in a Web Worker. `onProgress` gets bytes hashed so far; aborting `signal` terminates the worker. */
export function hashFile(file: Blob, onProgress?: (done: number) => void, signal?: AbortSignal): Promise<string> {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) return reject(new Error("Upload canceled."));
    const worker = new Worker(new URL("./hash.worker.ts", import.meta.url), { type: "module" });
    const finish = () => worker.terminate();
    worker.onmessage = (e: MessageEvent<HashMessage>) => {
      const m = e.data;
      if (m.type === "progress") onProgress?.(m.done);
      else if (m.type === "done") {
        finish();
        resolve(m.hex);
      } else {
        finish();
        reject(new Error(m.message));
      }
    };
    worker.onerror = () => {
      finish();
      reject(new Error("Could not read the file."));
    };
    signal?.addEventListener(
      "abort",
      () => {
        finish();
        reject(new Error("Upload canceled."));
      },
      { once: true },
    );
    worker.postMessage({ file });
  });
}
