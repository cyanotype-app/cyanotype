// Admin > Health > Face recognition at phone and desktop widths, light and dark: the default SFace state with the recommendation and its copyable
// lines, an ArcFace model active with the library being scanned again, and a model download that failed. Set SHOT_DIR to save screenshots
// (of the page, and of the card itself).
import { expect, test } from "@playwright/test";
import { join } from "node:path";
import { SHOT_DIR, json, makeCheck, setupApp, shotPrefix, viewportOf, type Handler } from "./kit";

const health = (faces: unknown) => ({
  version: { assets: "sha-abc1234", workers: [] },
  queue: [],
  stalled_seconds: 0,
  failed_jobs: [],
  workers: [],
  backup: { prefix: "backups/postgres", count: 0, last_at: null, last_size_bytes: null },
  storage: { database_bytes: 1, stored_bytes: 1, derived_bytes: 1, bucket_check: null },
  faces,
});

const recognizers = {
  sface: { setting: "sface", label: "SFace (default)", model: "yunet2026may-sface2021dec", dimension: 128, licence: "Apache-2.0", insightface: false, resident_mb: 113 },
  mbf: { setting: "arcface-mbf", label: "ArcFace MobileFaceNet", model: "yunet2026may-arcface-mbf-w600k", dimension: 512, licence: "InsightFace, non-commercial research only", insightface: true, resident_mb: 105 },
  r50: { setting: "arcface-r50", label: "ArcFace ResNet-50", model: "yunet2026may-arcface-r50-w600k", dimension: 512, licence: "InsightFace, non-commercial research only", insightface: true, resident_mb: 311 },
};
const worker = (recognizer: string, over: Record<string, unknown> = {}) => ({
  host: "worker-1",
  reporting: true,
  recognizer,
  threads: 1,
  weights_present: true,
  last_download_error: null,
  last_download_error_at: null,
  memory_limit_bytes: 1610612736,
  ...over,
});
const settings = (rec: string, threads: number | null = 1) => [
  { name: "FACES_ENABLED", value: "1" },
  { name: "FACES_RECOGNIZER", value: rec },
  { name: "FACES_ACCEPT_INSIGHTFACE_LICENSE", value: rec === "sface" ? "0" : "1" },
  { name: "WORKER_FACES_THREADS", value: threads },
];
const progress = (scanned: number, total: number, model: string) => ({
  scanned,
  total,
  found: Math.round(scanned * 0.7),
  queued: total - scanned,
  running: 1,
  failed: 0,
  model,
  percent: Math.floor((scanned * 100) / total),
});

const states: { name: string; faces: unknown }[] = [
  {
    name: "default-recommendation",
    faces: { enabled: true, recognizer: recognizers.sface, settings: settings("sface"), progress: progress(2400, 2400, recognizers.sface.model), worker: worker("sface") },
  },
  {
    name: "arcface-rescanning",
    faces: { enabled: true, recognizer: recognizers.r50, settings: settings("arcface-r50"), progress: progress(1200, 3000, recognizers.r50.model), worker: worker("arcface-r50") },
  },
  {
    name: "download-error",
    faces: {
      enabled: true,
      recognizer: recognizers.mbf,
      settings: settings("arcface-mbf"),
      progress: progress(0, 3000, recognizers.mbf.model),
      worker: worker("arcface-mbf", {
        weights_present: false,
        last_download_error: "download https://huggingface.co/immich-app/buffalo_s/resolve/0ff1751885575e62e084dff70549ce24a11fa5dc/recognition/model.onnx: connection refused",
        last_download_error_at: new Date(Date.now() - 12 * 60_000).toISOString(),
      }),
    },
  },
];

for (const width of [320, 375, 1280]) {
  for (const scheme of ["light", "dark"] as const) {
    test.describe(`faces admin ${width}px ${scheme}`, () => {
      test.use({ colorScheme: scheme, viewport: viewportOf(width), hasTouch: width < 600, deviceScaleFactor: 2 });

      for (const state of states) {
        test(`${state.name} fits the width`, async ({ page }) => {
          const problems: string[] = [];
          const check = makeCheck(page, shotPrefix(`faces-${state.name}`, width, scheme), problems);
          const handlers: Handler[] = [
            (route, url) => {
              if (url.pathname !== "/assets/admin/health") return false;
              void route.fulfill(json(health(state.faces)));
              return true;
            },
          ];
          await setupApp(page, { handlers, role: "admin" });
          await page.goto("/admin/health");
          const card = page.getByRole("region", { name: "Face recognition" });
          await card.waitFor();
          await card.scrollIntoViewIfNeeded();
          if (state.name === "default-recommendation") {
            await expect(page.getByRole("heading", { name: "A more accurate face model is available" })).toBeVisible();
            await expect(page.getByRole("button", { name: "Copy lines" })).toHaveCount(2);
            // The copy buttons are real tap targets.
            const box = await page.getByRole("button", { name: "Copy lines" }).first().boundingBox();
            expect(box!.height).toBeGreaterThanOrEqual(32);
          } else {
            await expect(page.getByRole("heading", { name: /more accurate/ })).toHaveCount(0);
          }
          if (state.name === "download-error") await expect(card.getByRole("alert").first()).toContainText("Could not get the model");
          await check("card");
          if (SHOT_DIR) await page.evaluate(() => document.querySelectorAll<HTMLElement>("header, nav").forEach((e) => (e.style.visibility = "hidden")));
          if (SHOT_DIR) await card.screenshot({ path: join(SHOT_DIR, `${shotPrefix(`faces-${state.name}`, width, scheme)}-section.png`) });
          expect(problems, problems.join("\n")).toEqual([]);
        });
      }
    });
  }
}
