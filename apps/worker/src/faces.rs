//! The `faces` job: the faces in each photo and a fingerprint of each, found in the photo's `preview.webp` (never the original, so
//! there is no big decode; the opt-in small-face pass, `faces_small`, is the one exception), stored in `faces` for the People feature to group (`docs/faces.md`). Switched on by `FACES_ENABLED`; off, none of
//! this runs and no job is queued.
//!
//! Like text reading it is background work in a loop of its own, and the *least* urgent kind: it takes a job only when no
//! thumbnail, metadata, embed, text or other foreground job is runnable, and it shares the embed loop's one-at-a-time permit, so
//! the ONNX models of the three never work at the same time. A photo's job is queued when its embedding is stored; the sweep
//! queues the rest (a library that existed before, a model switch, a rotate or crop). The models load on the first job and
//! are dropped again after a quiet spell (`IDLE_UNLOAD`), so a library that is fully scanned does not keep them resident.
//! While a job runs it holds `TRANSIENT_BYTES` of the shared byte budget (`WORKER_MEMORY_BUDGET_MB`): the decoded preview, the
//! detector's input and the networks' activations, measured in docs/faces.md.
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use cyanotype_core::{
    faces::{self as store, Model, NewFace},
    jobs, keys, metrics,
};
use cyanotype_faces::{Engine, EngineConfig, Face, RecognizerSpec};
use tokio::sync::Semaphore;
use tracing::Instrument;
use uuid::Uuid;

use crate::{
    face_download, finish,
    handlers::{Ctx, Outcome, Permanent},
};

/// A preview is at most 1440 px on the long edge; anything bigger than this is not ours.
const MAX_PREVIEW_BYTES: u64 = 16 << 20;
/// Budget held while a photo is scanned. A 1440 x 1080 preview decodes to 6 MB (RGBA) and is copied to 4.7 MB of RGB; the
/// detector's input at that size is 3 x 1440 x 1088 floats (19 MB) and its activations a few times that; each face adds a
/// 112 x 112 crop. The highest process peak measured over the bake-off photos, with the models loaded (docs/faces.md), is
/// what the figure is read from.
pub const TRANSIENT_BYTES: u64 = 96 << 20;
/// ArcFace ResNet-50 keeps about 200 MB more resident than SFace once it has scanned (311 MB against 113 MB, 174 MB of weights: docs/faces.md,
/// "Cost: time and memory"), and the worker's limit was sized for SFace's. The models are outside the byte budget, so a job holds that
/// difference on top of [`TRANSIENT_BYTES`] while it runs, and the model is dropped sooner when idle (`R50_IDLE_UNLOAD`).
const R50_TRANSIENT_BYTES: u64 = (96 + 200) << 20;
/// The same, for the same reason: 285 MB resident for nothing is too much to keep for five quiet minutes next to the search models.
const R50_IDLE_UNLOAD: Duration = Duration::from_secs(60);
/// How long the faces loop waits after a failed download of the model, doubling up to the maximum.
const DOWNLOAD_PAUSE: Duration = Duration::from_secs(60);
const DOWNLOAD_PAUSE_MAX: Duration = Duration::from_secs(900);
/// How long the models stay loaded with nothing to scan.
const IDLE_UNLOAD: Duration = Duration::from_secs(300);
/// How often the sweep that queues unscanned photos runs.
const SWEEP_EVERY: Duration = Duration::from_secs(900);
const FALLBACK_POLL: Duration = Duration::from_secs(30);
const FOREGROUND_RECHECK: Duration = Duration::from_secs(1);

/// Where the model files are: `FACES_MODEL_DIR`, else `<SEARCH_MODEL_DIR>/faces` (the images install them there).
pub fn model_dir() -> PathBuf {
    cyanotype_faces::model_dir()
}

/// Is what the model needs in the image installed? The detector always, SFace's weights too; the opt-in recognizers are downloaded on first
/// use, so there is nothing to look for. A dev checkout that skipped `scripts/fetch-models.sh` runs without scanning faces, and its `faces`
/// jobs stay queued.
pub fn model_installed(m: &Model) -> bool {
    let dir = model_dir();
    dir.join(cyanotype_faces::DETECTOR_FILE).exists() && (m.insightface || dir.join(m.recognizer_file).exists())
}

fn spec(m: &Model) -> RecognizerSpec {
    RecognizerSpec {
        input: match m.input {
            store::Input::Raw255 => cyanotype_faces::Input::Raw255,
            store::Input::Signed => cyanotype_faces::Input::Signed,
        },
        dim: m.dim,
    }
}

/// What a face job holds of the byte budget, by model: the decoded preview and the detector's input are the same for all of them, the
/// recognizer's activations are not (docs/faces.md, "Cost: time and memory").
pub fn transient_bytes(m: &Model) -> u64 {
    if m.setting == "arcface-r50" {
        R50_TRANSIENT_BYTES
    } else {
        TRANSIENT_BYTES
    }
}

/// The settings the bake-off chose (docs/faces.md, "Settings").
pub fn config(threads: usize) -> EngineConfig {
    EngineConfig {
        threads,
        ..EngineConfig::default()
    }
}

/// What the faces loop tells the admin page, published with the worker's heartbeat (`admin::publish`): the recognizer and threads it runs,
/// whether the weights are on disk, and the last time they could not be had (a failed download, a missing file).
struct Status {
    model: Option<&'static Model>,
    threads: usize,
    small_faces: bool,
    error: Option<(String, time::OffsetDateTime)>,
}
static STATUS: Mutex<Status> = Mutex::new(Status {
    model: None,
    threads: 0,
    small_faces: false,
    error: None,
});

/// Say which recognizer and how many threads this worker runs, for the heartbeat (also when its model files are missing).
pub fn announce(model: &'static Model, threads: usize, small_faces: bool) {
    let mut st = STATUS.lock().unwrap_or_else(|p| p.into_inner());
    st.model = Some(model);
    st.threads = threads;
    st.small_faces = small_faces;
}

fn note_unavailable(e: &anyhow::Error) {
    let msg: String = format!("{e:#}").chars().take(300).collect();
    STATUS.lock().unwrap_or_else(|p| p.into_inner()).error = Some((msg, time::OffsetDateTime::now_utc()));
}

fn note_available() {
    STATUS.lock().unwrap_or_else(|p| p.into_inner()).error = None;
}

/// The `faces` part of the worker's heartbeat; `None` while this worker does not scan faces.
pub fn heartbeat() -> Option<serde_json::Value> {
    let st = STATUS.lock().unwrap_or_else(|p| p.into_inner());
    let m = st.model?;
    let dir = if m.insightface {
        face_download::download_dir()
    } else {
        model_dir()
    };
    let rfc = |t: time::OffsetDateTime| t.format(&time::format_description::well_known::Rfc3339).ok();
    Some(serde_json::json!({
        "recognizer": m.setting,
        "threads": st.threads,
        "small_faces": st.small_faces,
        "weights_present": dir.join(m.recognizer_file).exists(),
        "last_download_error": st.error.as_ref().map(|(e, _)| e),
        "last_download_error_at": st.error.as_ref().and_then(|(_, t)| rfc(*t)),
    }))
}

/// The (lazily loaded) networks.
pub struct Finder {
    /// The recognizer this worker runs (`FACES_RECOGNIZER`, resolved once at start).
    pub model: &'static Model,
    threads: usize,
    /// `FACES_SMALL_FACES`: after the normal jobs, search the originals for faces too small for the preview (`faces_small`).
    small_faces: bool,
    engine: Mutex<Option<(Arc<Engine>, Instant)>>,
    /// The downloaded weights were checked this run (an opt-in model only): hashed once per process, not per load.
    verified: std::sync::atomic::AtomicBool,
    /// Where an opt-in model's weights are kept, when not `FACES_DOWNLOAD_DIR` (tests).
    download_dir: Option<PathBuf>,
}

impl Finder {
    pub fn new(threads: usize, model: &'static Model, small_faces: bool) -> Self {
        announce(model, threads, small_faces);
        Self {
            model,
            threads,
            small_faces,
            engine: Mutex::new(None),
            verified: std::sync::atomic::AtomicBool::new(false),
            download_dir: None,
        }
    }

    /// The recognizer's weights, there and verified: SFace's are in the image, an opt-in model's are downloaded (first use) and checked.
    /// An error is for the caller to log and try again later; it never panics.
    async fn weights(&self) -> Result<PathBuf> {
        let m = self.model;
        let Some(pin) = face_download::pin(m) else {
            return Ok(model_dir().join(m.recognizer_file));
        };
        let path = self
            .download_dir
            .clone()
            .unwrap_or_else(face_download::download_dir)
            .join(m.recognizer_file);
        if !self.verified.load(std::sync::atomic::Ordering::Acquire) {
            face_download::ensure(&pin, &path).await?;
            self.verified.store(true, std::sync::atomic::Ordering::Release);
        }
        Ok(path)
    }

    /// Are the weights ready to load? Before a job is claimed, so that a failed download costs the jobs no attempts.
    async fn ready(&self) -> Result<()> {
        if self.loaded() {
            return Ok(());
        }
        self.weights().await.map(|_| ())
    }

    pub(crate) async fn engine(&self) -> Result<Arc<Engine>> {
        if let Some((e, used)) = self.engine.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            *used = Instant::now();
            return Ok(e.clone());
        }
        let recognizer = self.weights().await?;
        let (threads, spec) = (self.threads, spec(self.model));
        let started = Instant::now();
        let e = tokio::task::spawn_blocking(move || {
            Engine::load_with(
                &model_dir().join(cyanotype_faces::DETECTOR_FILE),
                &recognizer,
                spec,
                config(threads),
            )
        })
        .await
        .context("face model load task panicked")??;
        let load_ms = started.elapsed().as_millis() as u64;
        let model = self.model.name;
        tracing::info!(model, threads, load_ms, "face models loaded");
        metrics::global().histogram("faces.model_load_ms", load_ms as f64, &[("model", model)]);
        let e = Arc::new(e);
        *self.engine.lock().unwrap_or_else(|p| p.into_inner()) = Some((e.clone(), Instant::now()));
        Ok(e)
    }

    fn unload_if_idle(&self) {
        let mut guard = self.engine.lock().unwrap_or_else(|p| p.into_inner());
        let idle = if self.model.setting == "arcface-r50" {
            R50_IDLE_UNLOAD
        } else {
            IDLE_UNLOAD
        };
        if guard.as_ref().is_some_and(|(_, used)| used.elapsed() >= idle) {
            *guard = None;
            tracing::info!("face models unloaded after a quiet spell");
            drop(guard);
            crate::memory::release_freed("faces");
        }
    }

    fn loaded(&self) -> bool {
        self.engine.lock().unwrap_or_else(|p| p.into_inner()).is_some()
    }
}

/// Kinds that must not wait behind scanning faces: everything else, embedding and text included.
pub(crate) fn foreground_kinds() -> impl Iterator<Item = &'static str> {
    jobs::DEFAULT_PIPELINE.iter().copied().chain([
        jobs::KIND_EMBED,
        jobs::KIND_OCR,
        jobs::KIND_PAIR,
        jobs::KIND_GEOCODE,
        jobs::KIND_SHARE_COPY,
        jobs::KIND_EDITED_COPY,
        jobs::KIND_TAKEOUT,
    ])
}

/// The faces loop. `busy` is the embed loop's permit: held for each job, so shutdown can wait for it and the models never work at
/// the same time.
pub async fn run_loop(ctx: Arc<Ctx>, finder: Arc<Finder>, waker: jobs::JobWaker, busy: Arc<Semaphore>) {
    let foreground: Vec<&str> = foreground_kinds().collect();
    let mut last_sweep: Option<Instant> = None;
    let mut download_pause = DOWNLOAD_PAUSE;
    // Photos whose small-face pass failed (storage, database) in this process: not tried again until it restarts, so one bad object does not stop the others.
    let mut small_failed: Vec<Uuid> = Vec::new();
    loop {
        metrics::global().gauge(
            "faces.model_loaded",
            if finder.loaded() { 1.0 } else { 0.0 },
            &[("model", finder.model.name)],
        );
        if last_sweep.is_none_or(|t| t.elapsed() >= SWEEP_EVERY) {
            last_sweep = Some(Instant::now());
            sweep(&ctx, finder.model).await;
        }
        match jobs::runnable_waiting(&ctx.db, &foreground).await {
            Ok(true) => {
                tokio::time::sleep(FOREGROUND_RECHECK).await;
                continue;
            }
            Ok(false) => {}
            Err(e) => {
                tracing::error!(error = %format!("{e:#}"), "could not check for foreground jobs");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        }
        // The weights of an opt-in model are downloaded when there is something to scan, before a job is claimed: a download that fails (no
        // network, a bad file) is logged here and tried again later with a growing pause, and costs no job an attempt. Only this loop waits.
        if !finder.loaded() && matches!(jobs::runnable_waiting(&ctx.db, &[jobs::KIND_FACES]).await, Ok(true)) {
            if let Err(e) = finder.ready().await {
                note_unavailable(&e);
                tracing::error!(
                    error = %format!("{e:#}"),
                    model = finder.model.name,
                    retry_in_s = download_pause.as_secs(),
                    "face model is not available; faces are not scanned until it is"
                );
                metrics::global().count("faces.model_unavailable", 1, &[("model", finder.model.name)]);
                tokio::time::sleep(download_pause).await;
                download_pause = (download_pause * 2).min(DOWNLOAD_PAUSE_MAX);
                continue;
            }
            note_available();
            download_pause = DOWNLOAD_PAUSE;
        }
        let permit = busy.clone().acquire_owned().await;
        let job = match jobs::claim(&ctx.db, jobs::KIND_FACES).await {
            Ok(j) => j,
            Err(e) => {
                drop(permit);
                tracing::error!(error = %format!("{e:#}"), "claim failed");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        let Some(job) = job else {
            // Nothing to scan: the small-face pass, if it is on, takes one photo under the same permit and the loop looks for foreground work and normal jobs again.
            if finder.small_faces && small_pass(&ctx, &finder, &mut small_failed).await {
                drop(permit);
                continue;
            }
            drop(permit);
            if finder.loaded() {
                finder.unload_if_idle();
            }
            jobs::wait_for_work(&ctx.db, &waker, &[jobs::KIND_FACES], SWEEP_EVERY.min(FALLBACK_POLL)).await;
            continue;
        };
        let started = Instant::now();
        let span = tracing::info_span!(
            "job",
            job.id = job.id,
            job.kind = %job.kind,
            job.attempts = job.attempts,
            asset.id = %job.asset_id
        );
        let result = process(&ctx, &finder, &job).instrument(span.clone()).await;
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        if let Ok(Outcome::Done) = result {
            metrics::global().histogram("faces.duration", elapsed, &[("model", finder.model.name)]);
        }
        finish::record(&ctx, &job, "image", result, elapsed)
            .instrument(span)
            .await;
        drop(permit);
    }
}

/// One step of the small-face pass: the next photo that has not been through it, if any. Returns whether a photo was visited (the loop then looks for
/// other work before the next), `false` when everything is covered or the pass cannot go on for now.
async fn small_pass(ctx: &Arc<Ctx>, finder: &Arc<Finder>, failed: &mut Vec<Uuid>) -> bool {
    let m = finder.model;
    // Weights first, as for the normal job: a model that cannot be had is the normal job's trouble to report.
    if finder.ready().await.is_err() {
        return false;
    }
    let c = match store::next_small_candidate(&ctx.db, m.name, store::VERSION, store::SMALL_VERSION, failed).await {
        Ok(Some(c)) => c,
        Ok(None) => return false,
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "small faces: could not find the next photo");
            tokio::time::sleep(Duration::from_secs(5)).await;
            return false;
        }
    };
    let span = tracing::info_span!("small_faces", asset.id = %c.asset_id);
    match crate::faces_small::run_one(ctx, finder, &c).instrument(span).await {
        Ok(crate::faces_small::Done::Searched(n)) => {
            tracing::debug!(asset.id = %c.asset_id, faces = n, "small faces: searched")
        }
        Ok(crate::faces_small::Done::Skipped(note)) => {
            tracing::info!(asset.id = %c.asset_id, note, "small faces: not searched")
        }
        Ok(crate::faces_small::Done::Moved) => {
            tracing::debug!(asset.id = %c.asset_id, "small faces: the photo moved on while it was searched")
        }
        Err(e) => {
            tracing::error!(asset.id = %c.asset_id, error = %format!("{e:#}"), "small faces failed; not tried again until the worker restarts");
            metrics::global().count("faces.small.failed", 1, &[("model", m.name)]);
            failed.push(c.asset_id);
        }
    }
    true
}

/// Queue what has not been scanned by the current model (a library that existed before, a model switch, lost jobs); once
/// nothing is missing, drop the rows of the models it replaced.
async fn sweep(ctx: &Ctx, m: &Model) {
    match store::enqueue_missing(&ctx.db, m.name, store::VERSION).await {
        Ok(0) => {}
        Ok(n) => tracing::info!(
            queued = n,
            model = m.name,
            "queued photos whose faces have not been scanned"
        ),
        Err(e) => tracing::warn!(error = %format!("{e:#}"), "faces sweep failed"),
    }
    match store::missing_count(&ctx.db, m.name, store::VERSION).await {
        Ok(0) => match store::prune_superseded(&ctx.db, m.name, store::VERSION).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(removed = n, model = m.name, "removed faces found by replaced models"),
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "pruning replaced faces failed"),
        },
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %format!("{e:#}"), "counting unscanned photos failed"),
    }
}

#[derive(sqlx::FromRow)]
struct Row {
    owner_id: Uuid,
    hidden: bool,
    purging: bool,
    has_preview: bool,
}

async fn process(ctx: &Arc<Ctx>, finder: &Arc<Finder>, job: &jobs::Job) -> Result<Outcome> {
    let Some(r): Option<Row> = sqlx::query_as(
        "SELECT owner_id, primary_id IS NOT NULL AS hidden, purging_at IS NOT NULL AS purging,
                thumbhash IS NOT NULL AS has_preview
         FROM assets WHERE id = $1",
    )
    .bind(job.asset_id)
    .fetch_optional(&ctx.db)
    .await
    .context("load asset")?
    else {
        return Ok(Outcome::Skipped("asset deleted"));
    };
    if r.purging {
        return Ok(Outcome::Skipped("asset is being deleted"));
    }
    if r.hidden {
        return Ok(Outcome::Skipped("hidden RAW: the visible photo is the one scanned"));
    }
    if !r.has_preview {
        return Ok(Outcome::Skipped("no preview yet"));
    }
    let bytes = ctx
        .storage
        .get_bytes_limited(&keys::preview(r.owner_id, job.asset_id), MAX_PREVIEW_BYTES)
        .await
        .context("download preview")?;
    let _held = ctx.budget.reserve(transient_bytes(finder.model)).await?;
    let engine = finder.engine().await?;
    let found = tokio::task::spawn_blocking(move || scan(&engine, &bytes))
        .await
        .context("faces task panicked")??;
    metrics::global().histogram("faces.per_photo", found.len() as f64, &[("model", finder.model.name)]);
    let stored = store::store(&ctx.db, job.asset_id, finder.model.name, store::VERSION, &found)
        .await
        .context("store faces")?;
    if !stored {
        return Ok(Outcome::Skipped("asset deleted while scanning"));
    }
    Ok(Outcome::Done)
}

/// Decode a preview and find its faces. A preview that cannot be decoded is a permanent failure of that photo alone.
pub fn scan(engine: &Engine, webp: &[u8]) -> Result<Vec<NewFace>> {
    let img = webp::Decoder::new(webp)
        .decode()
        .ok_or_else(|| anyhow::Error::from(Permanent("preview is not a decodable WebP".into())))?;
    let (w, h) = (img.width(), img.height());
    let px: &[u8] = &img;
    let rgb: std::borrow::Cow<[u8]> = if img.is_alpha() {
        // Over white, like the other models read it.
        std::borrow::Cow::Owned(
            px.as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| {
                    let a = u32::from(p[3]);
                    [0, 1, 2].map(|c| ((u32::from(p[c]) * a + 255 * (255 - a)) / 255) as u8)
                })
                .collect(),
        )
    } else {
        std::borrow::Cow::Borrowed(px)
    };
    let faces = engine.analyse(&rgb, w, h)?;
    Ok(to_new_faces(&faces, w, h))
}

/// The stored shape of what was found: coordinates as fractions of the preview, strongest face first.
pub fn to_new_faces(faces: &[Face], w: u32, h: u32) -> Vec<NewFace> {
    let (fw, fh) = (w.max(1) as f32, h.max(1) as f32);
    let unit = |v: f32| v.clamp(0.0, 1.0);
    faces
        .iter()
        .map(|f| {
            let d = &f.detection;
            let mut landmarks = [0.0f32; 10];
            for (i, p) in d.landmarks.iter().enumerate() {
                landmarks[i * 2] = unit(p[0] / fw);
                landmarks[i * 2 + 1] = unit(p[1] / fh);
            }
            NewFace {
                bbox: [
                    unit(d.bbox[0] / fw),
                    unit(d.bbox[1] / fh),
                    unit(d.bbox[2] / fw),
                    unit(d.bbox[3] / fh),
                ],
                landmarks,
                score: d.score,
                embedding: f.embedding.clone(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use cyanotype_faces::Detection;

    use super::*;

    #[test]
    fn faces_are_stored_as_fractions_of_the_preview() {
        let f = Face {
            detection: Detection {
                score: 0.93,
                bbox: [144.0, 108.0, 288.0, 216.0],
                landmarks: [
                    [200.0, 150.0],
                    [300.0, 150.0],
                    [250.0, 200.0],
                    [210.0, 250.0],
                    [290.0, 250.0],
                ],
            },
            embedding: Some(vec![0.5; 4]),
        };
        let out = to_new_faces(&[f], 1440, 1080);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].bbox, [0.1, 0.1, 0.2, 0.2]);
        assert!(
            (out[0].landmarks[0] - 200.0 / 1440.0).abs() < 1e-6 && (out[0].landmarks[1] - 150.0 / 1080.0).abs() < 1e-6
        );
        assert_eq!(out[0].score, 0.93);
        assert_eq!(out[0].embedding.as_deref(), Some(&[0.5f32; 4][..]));
    }

    #[test]
    fn a_face_without_a_fingerprint_is_kept_without_one_and_coordinates_stay_in_range() {
        let f = Face {
            detection: Detection {
                score: 0.8,
                bbox: [-3.0, 0.0, 2000.0, 10.0],
                landmarks: [[-1.0, 5.0]; 5],
            },
            embedding: None,
        };
        let out = to_new_faces(&[f], 100, 100);
        assert!(out[0].embedding.is_none());
        assert!(
            out[0]
                .bbox
                .iter()
                .chain(&out[0].landmarks)
                .all(|v| (0.0..=1.0).contains(v))
        );
    }

    #[test]
    fn a_preview_that_is_not_a_webp_is_not_decodable() {
        assert!(webp::Decoder::new(b"GIF89a....").decode().is_none());
    }

    #[test]
    fn the_heartbeat_reports_the_recognizer_and_the_last_trouble_with_its_weights() {
        announce(&store::ARCFACE_MBF, 2, false);
        note_unavailable(&anyhow::anyhow!(
            "download https://example.invalid/m.onnx: connection refused"
        ));
        let h = heartbeat().unwrap();
        assert_eq!(
            (h["recognizer"].as_str(), h["threads"].as_u64()),
            (Some("arcface-mbf"), Some(2))
        );
        assert!(
            h["last_download_error"]
                .as_str()
                .unwrap()
                .contains("connection refused")
        );
        assert!(h["last_download_error_at"].is_string());
        note_available();
        assert!(heartbeat().unwrap()["last_download_error"].is_null());
        announce(&store::SFACE, 1, false);
    }

    #[test]
    fn faces_wait_behind_every_other_kind_of_job() {
        let kinds: Vec<&str> = foreground_kinds().collect();
        for k in [
            jobs::KIND_THUMBNAIL,
            jobs::KIND_EMBED,
            jobs::KIND_OCR,
            jobs::KIND_TAKEOUT,
        ] {
            assert!(kinds.contains(&k), "{k}");
        }
        assert!(!kinds.contains(&jobs::KIND_FACES));
    }

    // ---- the job against a real database, bucket and models -------------------------------------------------------------

    use cyanotype_core::{config::S3Config, db, storage::Storage};
    use sqlx::{Connection, Executor, PgConnection, PgPool};

    use crate::budget::MemoryBudget;

    fn fixtures() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../crates/cyanotype-clip/tests/fixtures/images")
    }

    /// A migrated scratch database, a real bucket (the S3_* variables CI sets) and the face models: or None, and the test skips.
    struct Env {
        pool: PgPool,
        ctx: Arc<Ctx>,
        admin_url: String,
        name: String,
    }

    impl Env {
        async fn new() -> Option<Self> {
            let admin_url = std::env::var("DATABASE_URL").ok().filter(|v| !v.is_empty())?;
            std::env::var("S3_ENDPOINT").ok().filter(|v| !v.is_empty())?;
            if !model_installed(&store::SFACE) {
                assert!(
                    std::env::var_os("CYANOTYPE_REQUIRE_MODEL").is_none(),
                    "CYANOTYPE_REQUIRE_MODEL is set but {} has no face models",
                    model_dir().display()
                );
                return None;
            }
            let name = format!("cyanotype_test_{}", Uuid::new_v4().simple());
            let mut admin = PgConnection::connect(&admin_url).await.unwrap();
            admin.execute(format!("CREATE DATABASE {name}").as_str()).await.unwrap();
            let (base, _) = admin_url.rsplit_once('/').unwrap();
            let pool = db::connect(&format!("{base}/{name}")).await.unwrap();
            db::migrate(&pool).await.unwrap();
            let ctx = Arc::new(Ctx {
                db: pool.clone(),
                storage: Storage::new(&S3Config::from_env().expect("S3_* env")),
                max_original_bytes: 64 << 20,
                budget: MemoryBudget::new(512 << 20),
                raw_develop: false,
                search_model: cyanotype_clip::Model::Siglip2B16,
            });
            Some(Self {
                pool,
                ctx,
                admin_url,
                name,
            })
        }

        async fn teardown(self) {
            self.pool.close().await;
            let mut admin = PgConnection::connect(&self.admin_url).await.unwrap();
            admin
                .execute(format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name).as_str())
                .await
                .unwrap();
        }

        /// An asset with a claimed `faces` job whose preview.webp is `preview` (None: nothing uploaded).
        async fn asset(&self, owner: Uuid, preview: Option<Vec<u8>>) -> (Uuid, jobs::Job) {
            let id: Uuid = sqlx::query_scalar(
                "INSERT INTO assets (owner_id, sha256, original_key, original_name, content_type, size_bytes, thumbhash)
                 VALUES ($1, sha256($2::bytea), 'k', 'p.jpg', 'image/jpeg', 1, '\\x01') RETURNING id",
            )
            .bind(owner)
            .bind(Uuid::new_v4().as_bytes().to_vec())
            .fetch_one(&self.pool)
            .await
            .unwrap();
            if let Some(bytes) = preview {
                self.ctx
                    .storage
                    .put_bytes(&keys::preview(owner, id), bytes, "image/webp")
                    .await
                    .unwrap();
            }
            store::enqueue_for_asset(&self.pool, id, store::VERSION).await.unwrap();
            let job = jobs::claim(&self.pool, jobs::KIND_FACES).await.unwrap().unwrap();
            assert_eq!(job.asset_id, id);
            (id, job)
        }
    }

    async fn owner(pool: &PgPool) -> Uuid {
        sqlx::query_scalar("INSERT INTO users (email, password_hash) VALUES ($1, 'x') RETURNING id")
            .bind(format!("{}@example.com", Uuid::new_v4()))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// A fixture photo as the worker's own preview encoder writes it (1440 px at most, WebP quality 80).
    fn preview_of(name: &str) -> Vec<u8> {
        let img = image::open(fixtures().join(format!("{name}.jpg"))).unwrap();
        crate::imaging::encode_webp(&img, 80.0).unwrap()
    }

    async fn scans(pool: &PgPool) -> Vec<(i32, i32)> {
        sqlx::query_as("SELECT version, faces FROM face_scans ORDER BY scanned_at")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_photo_without_faces_is_scanned_and_recorded_and_scanning_again_changes_nothing() {
        let Some(env) = Env::new().await else { return };
        let owner = owner(&env.pool).await;
        let finder = Arc::new(Finder::new(1, &store::SFACE, false));
        let (id, job) = env.asset(owner, Some(preview_of("beach"))).await;
        assert!(!finder.loaded());
        assert!(matches!(process(&env.ctx, &finder, &job).await.unwrap(), Outcome::Done));
        assert!(finder.loaded(), "the models load on the first job");
        assert_eq!(scans(&env.pool).await, vec![(store::VERSION, 0)]);
        // The same job again (a retry, a duplicate delivery): still one scan row, no faces.
        assert!(matches!(process(&env.ctx, &finder, &job).await.unwrap(), Outcome::Done));
        assert_eq!(scans(&env.pool).await, vec![(store::VERSION, 0)]);
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM faces WHERE asset_id = $1")
            .bind(id)
            .fetch_one(&env.pool)
            .await
            .unwrap();
        assert_eq!(n, 0);
        env.teardown().await;
    }

    #[tokio::test]
    async fn a_portrait_gets_one_face_with_a_fingerprint_and_running_again_replaces_it() {
        let Some(env) = Env::new().await else { return };
        let owner = owner(&env.pool).await;
        let finder = Arc::new(Finder::new(1, &store::SFACE, false));
        let img = image::open(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../crates/cyanotype-faces/tests/fixtures/person_b2.jpg"),
        )
        .unwrap();
        let (id, job) = env
            .asset(owner, Some(crate::imaging::encode_webp(&img, 80.0).unwrap()))
            .await;
        for _ in 0..2 {
            assert!(matches!(process(&env.ctx, &finder, &job).await.unwrap(), Outcome::Done));
            assert_eq!(scans(&env.pool).await, vec![(store::VERSION, 1)]);
            #[allow(clippy::type_complexity)]
            let rows: Vec<(Uuid, String, f32, f32, f32, f32, f32, Option<i32>)> = sqlx::query_as(
                "SELECT owner_id, model, box_x, box_y, box_w, box_h, score, vector_dims(embedding) FROM faces WHERE asset_id = $1",
            )
            .bind(id)
            .fetch_all(&env.pool)
            .await
            .unwrap();
            assert_eq!(rows.len(), 1, "one face, however often the job runs");
            let (o, model, x, y, w, h, score, dims) = rows[0].clone();
            assert_eq!(
                (o, model.as_str(), dims),
                (owner, store::SFACE.name, Some(store::SFACE.dim as i32))
            );
            assert!(
                x > 0.0 && y >= 0.0 && x + w <= 1.0 && y + h <= 1.0 && w > 0.1 && h > 0.05,
                "{x} {y} {w} {h}"
            );
            assert!(score > 0.7);
        }
        // The owner names the person; scanning the photo again (a new version, or the same job) keeps the person and who decided.
        let person: Uuid =
            sqlx::query_scalar("INSERT INTO people (owner_id, name) VALUES ($1, 'Person A') RETURNING id")
                .bind(owner)
                .fetch_one(&env.pool)
                .await
                .unwrap();
        sqlx::query("UPDATE faces SET person_id = $1, assigned_by = 'user' WHERE asset_id = $2")
            .bind(person)
            .bind(id)
            .execute(&env.pool)
            .await
            .unwrap();
        assert!(matches!(process(&env.ctx, &finder, &job).await.unwrap(), Outcome::Done));
        let kept: Vec<(Option<Uuid>, String)> =
            sqlx::query_as("SELECT person_id, assigned_by FROM faces WHERE asset_id = $1")
                .bind(id)
                .fetch_all(&env.pool)
                .await
                .unwrap();
        assert_eq!(kept, vec![(Some(person), "user".to_string())]);
        jobs::complete(&env.pool, job.id).await.unwrap();
        // The picture changes (a rotate or crop): the scan is forgotten and the photo queued again. The face in a person waits, unread,
        // and the new scan hands the person over to the face it finds.
        assert!(
            store::forget_and_requeue(&env.pool, id, store::VERSION, true)
                .await
                .unwrap()
        );
        assert_eq!(scans(&env.pool).await, vec![]);
        let job = jobs::claim(&env.pool, jobs::KIND_FACES).await.unwrap().unwrap();
        assert!(matches!(process(&env.ctx, &finder, &job).await.unwrap(), Outcome::Done));
        let kept: Vec<(Option<Uuid>, String)> =
            sqlx::query_as("SELECT person_id, assigned_by FROM faces WHERE asset_id = $1")
                .bind(id)
                .fetch_all(&env.pool)
                .await
                .unwrap();
        assert_eq!(
            kept,
            vec![(Some(person), "user".to_string())],
            "a rescan after an edit keeps the person"
        );
        env.teardown().await;
    }

    /// A 6000 x 4000 JPEG original (smooth coloured background) with a portrait of `person_b2` pasted in so that its face is `face_px` px on the shorter side
    /// there, and the 1440 px WebP preview the thumbnail job would make of it. Returns both and the pasted face's box as fractions of the picture.
    async fn small_face_original(finder: &Finder, face_px: f32) -> (Vec<u8>, Vec<u8>, [f32; 4]) {
        let portrait = image::open(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../crates/cyanotype-faces/tests/fixtures/person_b2.jpg"),
        )
        .unwrap()
        .to_rgb8();
        let engine = finder.engine().await.unwrap();
        let (pw, ph) = portrait.dimensions();
        let det = engine.detector().detect(portrait.as_raw(), pw, ph).unwrap()[0];
        let s = face_px / det.bbox[2].min(det.bbox[3]);
        let small = image::imageops::resize(
            &portrait,
            (pw as f32 * s) as u32,
            (ph as f32 * s) as u32,
            image::imageops::FilterType::Triangle,
        );
        let (w, h) = (6000u32, 4000u32);
        let mut canvas = image::RgbImage::from_fn(w, h, |x, y| {
            let n = (x.wrapping_mul(2654435761) ^ y.wrapping_mul(40503)) >> 27;
            image::Rgb([
                (70 + x * 90 / w + n) as u8,
                (90 + y * 80 / h + n) as u8,
                (130 + (x + y) * 40 / (w + h) + n) as u8,
            ])
        });
        let (ox, oy) = (2400u32, 1300u32);
        image::imageops::replace(&mut canvas, &small, i64::from(ox), i64::from(oy));
        let b = [
            (ox as f32 + det.bbox[0] * s) / w as f32,
            (oy as f32 + det.bbox[1] * s) / h as f32,
            det.bbox[2] * s / w as f32,
            det.bbox[3] * s / h as f32,
        ];
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
            .encode_image(&canvas)
            .unwrap();
        let img = image::DynamicImage::ImageRgb8(canvas);
        let (pw, ph) = crate::imaging::fit_within(w, h, crate::imaging::PREVIEW_EDGE);
        let preview = crate::imaging::encode_webp(&crate::imaging::resize(&img, pw, ph).unwrap(), 80.0).unwrap();
        (jpeg, preview, b)
    }

    #[tokio::test]
    async fn the_small_face_pass_fingerprints_a_face_the_preview_could_not_and_keeps_the_owners_decisions() {
        let Some(env) = Env::new().await else { return };
        let owner = owner(&env.pool).await;
        let finder = Arc::new(Finder::new(1, &store::SFACE, true));
        // A face of about 26 px in the preview: found there, but under the 32 px a fingerprint needs.
        let (jpeg, preview, want) = small_face_original(&finder, 26.0 * 6000.0 / 1440.0).await;
        use sha2::Digest as _;
        let sha: [u8; 32] = sha2::Sha256::digest(&jpeg).into();
        let key = keys::original(owner, &sha, "jpg");
        env.ctx
            .storage
            .put_bytes(&key, jpeg.clone(), "image/jpeg")
            .await
            .unwrap();
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO assets (owner_id, sha256, original_key, original_name, content_type, size_bytes, thumbhash, width, height)
             VALUES ($1, $2, $3, 'p.jpg', 'image/jpeg', $4, '\\x01', 6000, 4000) RETURNING id",
        )
        .bind(owner)
        .bind(&sha[..])
        .bind(&key)
        .bind(jpeg.len() as i64)
        .fetch_one(&env.pool)
        .await
        .unwrap();
        env.ctx
            .storage
            .put_bytes(&keys::preview(owner, id), preview, "image/webp")
            .await
            .unwrap();
        store::enqueue_for_asset(&env.pool, id, store::VERSION).await.unwrap();
        let job = jobs::claim(&env.pool, jobs::KIND_FACES).await.unwrap().unwrap();
        assert!(matches!(process(&env.ctx, &finder, &job).await.unwrap(), Outcome::Done));
        let before: Vec<(Uuid, bool, bool)> =
            sqlx::query_as("SELECT id, embedding IS NOT NULL, small FROM faces WHERE asset_id = $1")
                .bind(id)
                .fetch_all(&env.pool)
                .await
                .unwrap();
        assert_eq!(before.len(), 1, "the preview pass finds the face");
        assert!(!before[0].1 && !before[0].2, "but cannot fingerprint it: {before:?}");
        // The owner has already put it in a person.
        let person: Uuid =
            sqlx::query_scalar("INSERT INTO people (owner_id, name) VALUES ($1, 'Person A') RETURNING id")
                .bind(owner)
                .fetch_one(&env.pool)
                .await
                .unwrap();
        sqlx::query("UPDATE faces SET person_id = $1, assigned_by = 'user' WHERE asset_id = $2")
            .bind(person)
            .bind(id)
            .execute(&env.pool)
            .await
            .unwrap();
        // The pass: the photo is the next candidate, and its result is the same row with a fingerprint.
        let cand = store::next_small_candidate(&env.pool, store::SFACE.name, store::VERSION, store::SMALL_VERSION, &[])
            .await
            .unwrap()
            .expect("a scanned photo that the pass has not seen");
        assert_eq!(cand.asset_id, id);
        let done = crate::faces_small::run_one(&env.ctx, &finder, &cand).await.unwrap();
        assert!(matches!(done, crate::faces_small::Done::Searched(1)));
        #[allow(clippy::type_complexity)]
        let after: Vec<(Uuid, bool, bool, Option<Uuid>, String, f32, f32, f32, f32)> = sqlx::query_as(
            "SELECT id, embedding IS NOT NULL, small, person_id, assigned_by, box_x, box_y, box_w, box_h FROM faces WHERE asset_id = $1",
        )
        .bind(id)
        .fetch_all(&env.pool)
        .await
        .unwrap();
        assert_eq!(after.len(), 1, "no duplicate: {after:?}");
        let (fid, fp, small, who, by, x, y, w, h) = after[0].clone();
        assert_eq!(fid, before[0].0, "the row, and so what was decided about it, stays");
        assert!(fp && small, "fingerprinted by the small pass");
        assert_eq!((who, by.as_str()), (Some(person), "user"));
        // The box is where the face was pasted, as fractions of the picture (the preview's frame too).
        assert!(
            (x - want[0]).abs() < 0.01
                && (y - want[1]).abs() < 0.01
                && (w - want[2]).abs() < 0.01
                && (h - want[3]).abs() < 0.015,
            "{:?} against {want:?}",
            (x, y, w, h)
        );
        let (version, n, note): (Option<i32>, Option<i32>, Option<String>) =
            sqlx::query_as("SELECT small_version, small_faces, small_note FROM face_scans WHERE asset_id = $1")
                .bind(id)
                .fetch_one(&env.pool)
                .await
                .unwrap();
        assert_eq!((version, n, note), (Some(store::SMALL_VERSION), Some(1), None));
        let p = store::small_progress(&env.pool, None, store::SFACE.name, store::VERSION, store::SMALL_VERSION)
            .await
            .unwrap();
        assert_eq!((p.scanned, p.total, p.skipped, p.faces), (1, 1, 0, 1));
        // Nothing left to do; and a photo is not searched twice.
        assert!(
            store::next_small_candidate(&env.pool, store::SFACE.name, store::VERSION, store::SMALL_VERSION, &[])
                .await
                .unwrap()
                .is_none()
        );
        // A normal rescan (a new preview, a model switch) replaces the faces, carries the person to the new one by its fingerprint or box, and
        // clears the small pass, which then runs again: switching the setting never rescans the preview, a rescan always redoes the pass.
        assert!(matches!(process(&env.ctx, &finder, &job).await.unwrap(), Outcome::Done));
        assert!(
            store::next_small_candidate(&env.pool, store::SFACE.name, store::VERSION, store::SMALL_VERSION, &[])
                .await
                .unwrap()
                .is_some()
        );
        let kept: Vec<(Option<Uuid>, String)> =
            sqlx::query_as("SELECT person_id, assigned_by FROM faces WHERE asset_id = $1")
                .bind(id)
                .fetch_all(&env.pool)
                .await
                .unwrap();
        assert_eq!(kept, vec![(Some(person), "user".to_string())]);
        // An edited photo is not searched: its preview is of the edited picture. The note says so.
        sqlx::query("UPDATE assets SET recipe = '{\"rotate\":90}' WHERE id = $1")
            .bind(id)
            .execute(&env.pool)
            .await
            .unwrap();
        let cand = store::next_small_candidate(&env.pool, store::SFACE.name, store::VERSION, store::SMALL_VERSION, &[])
            .await
            .unwrap()
            .unwrap();
        assert!(cand.edited);
        let done = crate::faces_small::run_one(&env.ctx, &finder, &cand).await.unwrap();
        assert!(matches!(done, crate::faces_small::Done::Skipped(n) if n == store::NOTE_EDITED));
        let note: Option<String> = sqlx::query_scalar("SELECT small_note FROM face_scans WHERE asset_id = $1")
            .bind(id)
            .fetch_one(&env.pool)
            .await
            .unwrap();
        assert_eq!(note.as_deref(), Some(store::NOTE_EDITED));
        env.teardown().await;
    }

    /// An opt-in recognizer and a switch to it, end to end with the real networks, when the weights are at hand: `FACES_TEST_WEIGHTS_DIR`
    /// holds `arcface_mbf_w600k.onnx` (the bake-off's file name; nothing fetches it, so CI skips this). The file is placed under the name
    /// the worker keeps it as, which also runs the "a verified file is reused" path (the sha256 is the pinned one, or this fails).
    #[tokio::test]
    async fn switching_to_an_opt_in_recognizer_rescans_and_keeps_the_owners_decisions() {
        let Some(weights) = std::env::var_os("FACES_TEST_WEIGHTS_DIR")
            .map(|d| PathBuf::from(d).join("arcface_mbf_w600k.onnx"))
            .filter(|p| p.exists())
        else {
            return;
        };
        let Some(env) = Env::new().await else { return };
        let owner = owner(&env.pool).await;
        let dir = std::env::temp_dir().join(format!("cyanotype-face-weights-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&weights, dir.join(store::ARCFACE_MBF.recognizer_file)).unwrap();
        let mut mbf = Finder::new(1, &store::ARCFACE_MBF, false);
        mbf.download_dir = Some(dir.clone());
        let (mbf, sface) = (Arc::new(mbf), Arc::new(Finder::new(1, &store::SFACE, false)));
        let img = image::open(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../crates/cyanotype-faces/tests/fixtures/person_b2.jpg"),
        )
        .unwrap();
        let (id, job) = env
            .asset(owner, Some(crate::imaging::encode_webp(&img, 80.0).unwrap()))
            .await;
        // SFace first; the owner names the face and says it is not somebody else's.
        assert!(matches!(process(&env.ctx, &sface, &job).await.unwrap(), Outcome::Done));
        let (person, other): (Uuid, Uuid) = (
            sqlx::query_scalar("INSERT INTO people (owner_id, name) VALUES ($1, 'Person A') RETURNING id")
                .bind(owner)
                .fetch_one(&env.pool)
                .await
                .unwrap(),
            sqlx::query_scalar("INSERT INTO people (owner_id) VALUES ($1) RETURNING id")
                .bind(owner)
                .fetch_one(&env.pool)
                .await
                .unwrap(),
        );
        let face: Uuid = sqlx::query_scalar("SELECT id FROM faces WHERE asset_id = $1")
            .bind(id)
            .fetch_one(&env.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE faces SET person_id = $2, assigned_by = 'user' WHERE id = $1")
            .bind(face)
            .bind(person)
            .execute(&env.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO face_rejections (face_id, person_id) VALUES ($1, $2)")
            .bind(face)
            .bind(other)
            .execute(&env.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE people SET cover_face_id = $2 WHERE id = $1")
            .bind(person)
            .bind(face)
            .execute(&env.pool)
            .await
            .unwrap();
        // The switch: the sweep sees a photo the new model has not scanned, the job runs with MobileFaceNet (loaded from the verified file).
        mbf.ready().await.unwrap();
        assert_eq!(
            store::missing_count(&env.pool, store::ARCFACE_MBF.name, store::VERSION)
                .await
                .unwrap(),
            1
        );
        assert!(matches!(process(&env.ctx, &mbf, &job).await.unwrap(), Outcome::Done));
        let rows: Vec<(String, Option<i32>, Option<Uuid>, String)> = sqlx::query_as(
            "SELECT model, vector_dims(embedding), person_id, assigned_by FROM faces WHERE asset_id = $1 ORDER BY model",
        )
        .bind(id)
        .fetch_all(&env.pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                (
                    store::ARCFACE_MBF.name.to_string(),
                    Some(512),
                    Some(person),
                    "user".to_string()
                ),
                (store::SFACE.name.to_string(), Some(128), None, "auto".to_string()),
            ],
            "the decision moved to the new model's face; the old row is left for the sweep to prune"
        );
        let new_face: Uuid = sqlx::query_scalar("SELECT id FROM faces WHERE model = $1")
            .bind(store::ARCFACE_MBF.name)
            .fetch_one(&env.pool)
            .await
            .unwrap();
        let rejected: Vec<(Uuid, Uuid)> = sqlx::query_as("SELECT face_id, person_id FROM face_rejections")
            .fetch_all(&env.pool)
            .await
            .unwrap();
        assert_eq!(rejected, vec![(new_face, other)]);
        let cover: Option<Uuid> = sqlx::query_scalar("SELECT cover_face_id FROM people WHERE id = $1")
            .bind(person)
            .fetch_one(&env.pool)
            .await
            .unwrap();
        assert_eq!(cover, Some(new_face));
        assert_eq!(
            scans(&env.pool).await,
            vec![(store::VERSION, 1)],
            "only the new model's scan record is left"
        );
        jobs::complete(&env.pool, job.id).await.unwrap();
        sweep(&env.ctx, &store::ARCFACE_MBF).await;
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM faces WHERE model = $1")
                .bind(store::SFACE.name)
                .fetch_one(&env.pool)
                .await
                .unwrap(),
            0,
            "the replaced model's rows are pruned"
        );
        std::fs::remove_dir_all(dir).unwrap();
        env.teardown().await;
    }

    #[tokio::test]
    async fn photos_that_are_not_scanned_are_skipped_and_failures_are_sorted() {
        let Some(env) = Env::new().await else { return };
        let owner = owner(&env.pool).await;
        let finder = Arc::new(Finder::new(1, &store::SFACE, false));
        let (purging, j_purging) = env.asset(owner, Some(preview_of("car"))).await;
        let (hidden, j_hidden) = env.asset(owner, Some(preview_of("cat"))).await;
        let (gone, j_gone) = env.asset(owner, Some(preview_of("dog"))).await;
        let (no_preview, j_no_preview) = env.asset(owner, None).await;
        let (_, j_corrupt) = env.asset(owner, Some(b"not a webp at all".to_vec())).await;
        let (_, j_missing) = env.asset(owner, None).await;
        sqlx::query("UPDATE assets SET deleted_at = now(), purging_at = now() WHERE id = $1")
            .bind(purging)
            .execute(&env.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE assets SET primary_id = $2 WHERE id = $1")
            .bind(hidden)
            .bind(j_corrupt.asset_id)
            .execute(&env.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE assets SET thumbhash = NULL WHERE id = $1")
            .bind(no_preview)
            .execute(&env.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM assets WHERE id = $1")
            .bind(gone)
            .execute(&env.pool)
            .await
            .unwrap();
        for j in [&j_purging, &j_hidden, &j_gone, &j_no_preview] {
            assert!(matches!(
                process(&env.ctx, &finder, j).await.unwrap(),
                Outcome::Skipped(_)
            ));
        }
        // A preview that is not a WebP will not become one by retrying; a preview that cannot be fetched is retried.
        assert!(
            process(&env.ctx, &finder, &j_corrupt)
                .await
                .err()
                .unwrap()
                .is::<Permanent>()
        );
        let err = process(&env.ctx, &finder, &j_missing).await.err().unwrap();
        assert!(!err.is::<Permanent>() && format!("{err:#}").contains("download preview"));
        assert_eq!(scans(&env.pool).await, vec![], "nothing was recorded for any of them");
        env.teardown().await;
    }

    #[tokio::test]
    async fn the_sweep_queues_what_is_missing_and_only_then_prunes_older_scans() {
        let Some(env) = Env::new().await else { return };
        let owner = owner(&env.pool).await;
        let a = env.asset(owner, Some(preview_of("dog"))).await.0;
        let b = env.asset(owner, Some(preview_of("cat"))).await.0;
        sqlx::query("DELETE FROM jobs").execute(&env.pool).await.unwrap();
        // An older model's records for both photos.
        for id in [a, b] {
            store::store(&env.pool, id, "an-older-model", 1, &[]).await.unwrap();
        }
        sweep(&env.ctx, &store::SFACE).await;
        let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE kind = 'faces' AND state = 'queued'")
            .fetch_one(&env.pool)
            .await
            .unwrap();
        assert_eq!(queued, 2);
        let old = || async {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM face_scans WHERE model = 'an-older-model'")
                .fetch_one(&env.pool)
                .await
                .unwrap()
        };
        assert_eq!(
            old().await,
            2,
            "the older model's records stay while the new one has not covered the library"
        );
        // Scan both; the next sweep finds nothing missing and drops the older model's records.
        let finder = Arc::new(Finder::new(1, &store::SFACE, false));
        while let Some(job) = jobs::claim(&env.pool, jobs::KIND_FACES).await.unwrap() {
            assert!(matches!(process(&env.ctx, &finder, &job).await.unwrap(), Outcome::Done));
            jobs::complete(&env.pool, job.id).await.unwrap();
        }
        sweep(&env.ctx, &store::SFACE).await;
        assert_eq!(scans(&env.pool).await.len(), 2);
        assert_eq!(old().await, 0);
        env.teardown().await;
    }
}
