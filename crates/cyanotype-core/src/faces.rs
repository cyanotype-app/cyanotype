//! Faces found in photos (`faces`, `face_scans`) and the jobs that find them (docs/faces.md). The models live in the `cyanotype-faces`
//! crate (this crate must not link ONNX Runtime), so the worker passes what it found in.
//!
//! Everything here is owner-scoped data, read only by the owner's own People pages (`crate::people` groups the faces into people).
//! The feature is off unless `FACES_ENABLED` says otherwise ([`enabled`]): the worker neither queues nor runs the job, and the
//! assets service answers as if People did not exist.
use anyhow::{Result, bail};
use sqlx::{PgExecutor, PgPool};
use uuid::Uuid;

use crate::{
    embeddings::pg_literal,
    jobs, people,
    people_math::{self, Thresholds},
};

/// How a recognizer wants its aligned 112 x 112 RGB crop (docs/faces.md, "Models").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// Channel-first floats 0..255, nothing subtracted (SFace).
    Raw255,
    /// Channel-first `(x - 127.5) / 127.5` (the ArcFace family).
    Signed,
}

/// What a recognizer is, for the database and the grouping: YuNet (always the one in the image) plus one of these. A model gets its own
/// id (rows of different models are never compared), its own HNSW index (a migration: the index is partial on `model`) and its own
/// thresholds, because a cosine of 0.5 means something different to each network. A change of how faces are made (a different
/// threshold, a fixed bug) is a higher [`VERSION`]: either scans the library again, at low priority, and the old rows answer until their
/// photo's new ones replace them. The `faces` job's version is [`VERSION`], so a model's next version must be higher than every version before it.
#[derive(Debug, PartialEq)]
pub struct Model {
    /// The value of `FACES_RECOGNIZER`.
    pub setting: &'static str,
    /// `faces.model` and `face_scans.model`.
    pub name: &'static str,
    /// Length of a face's fingerprint (fixed by the network, and by its `halfvec(N)` index).
    pub dim: usize,
    /// This model's HNSW index (migrations 0029 and 0039).
    pub index_name: &'static str,
    /// File name of the weights: in the models directory for SFace, in `FACES_DOWNLOAD_DIR` for the opt-in ones.
    pub recognizer_file: &'static str,
    pub input: Input,
    pub thresholds: Thresholds,
    /// InsightFace weights: non-commercial licence accepted with `FACES_ACCEPT_INSIGHTFACE_LICENSE`, downloaded at run time.
    pub insightface: bool,
    /// For the admin page: a plain name, the licence of the weights, and the worker's resident memory with the model loaded and used (MB,
    /// measured, docs/faces.md "Cost: time and memory").
    pub label: &'static str,
    pub licence: &'static str,
    pub resident_mb: u32,
}

/// YuNet (2026-05 export) and SFace (2021-12), `models/faces.lock`: the default, baked into the worker image.
pub const SFACE: Model = Model {
    setting: "sface",
    name: "yunet2026may-sface2021dec",
    dim: 128,
    index_name: "faces_yunet2026may_sface2021dec_hnsw",
    recognizer_file: "sface.onnx",
    input: Input::Raw255,
    thresholds: Thresholds::SFACE,
    insightface: false,
    label: "SFace (default)",
    licence: "Apache-2.0",
    resident_mb: 113,
};
/// YuNet and InsightFace's `w600k_mbf` (buffalo_s), opt-in.
pub const ARCFACE_MBF: Model = Model {
    setting: "arcface-mbf",
    name: "yunet2026may-arcface-mbf-w600k",
    dim: 512,
    index_name: "faces_yunet2026may_arcface_mbf_w600k_hnsw",
    recognizer_file: "arcface-mbf.onnx",
    input: Input::Signed,
    thresholds: Thresholds::ARCFACE_MBF,
    insightface: true,
    label: "ArcFace MobileFaceNet",
    licence: "InsightFace, non-commercial research only",
    resident_mb: 105,
};
/// YuNet and InsightFace's `w600k_r50` (buffalo_l), opt-in.
pub const ARCFACE_R50: Model = Model {
    setting: "arcface-r50",
    name: "yunet2026may-arcface-r50-w600k",
    dim: 512,
    index_name: "faces_yunet2026may_arcface_r50_w600k_hnsw",
    recognizer_file: "arcface-r50.onnx",
    input: Input::Signed,
    thresholds: Thresholds::ARCFACE_R50,
    insightface: true,
    label: "ArcFace ResNet-50",
    licence: "InsightFace, non-commercial research only",
    resident_mb: 311,
};
pub const MODELS: [&Model; 3] = [&SFACE, &ARCFACE_MBF, &ARCFACE_R50];

pub const VERSION: i32 = 1;

/// The settings that pick the recognizer and accept the InsightFace licence.
pub const RECOGNIZER_VAR: &str = "FACES_RECOGNIZER";
pub const LICENSE_VAR: &str = "FACES_ACCEPT_INSIGHTFACE_LICENSE";

impl Model {
    /// The model a setting names (`sface`, `arcface-mbf`, `arcface-r50`; any case).
    pub fn by_setting(v: &str) -> Option<&'static Model> {
        let v = v.trim().to_ascii_lowercase();
        MODELS.into_iter().find(|m| m.setting == v)
    }

    /// The model of a stored `faces.model` id, if it is one of ours.
    pub fn by_name(name: &str) -> Option<&'static Model> {
        MODELS.into_iter().find(|m| m.name == name)
    }

    /// Resolve the two settings. Unset or empty `recognizer` is SFace. An unknown value is an error, and so is an InsightFace model
    /// without the licence accepted: the weights are for non-commercial research only, so choosing them is a decision made out loud.
    pub fn resolve(recognizer: Option<&str>, accepted: Option<&str>) -> Result<&'static Model> {
        let Some(v) = recognizer.map(str::trim).filter(|v| !v.is_empty()) else {
            return Ok(&SFACE);
        };
        let Some(m) = Self::by_setting(v) else {
            let all: Vec<&str> = MODELS.iter().map(|m| m.setting).collect();
            bail!(
                "{RECOGNIZER_VAR}={v:?} is not a face recognizer; use one of: {}",
                all.join(", ")
            );
        };
        if m.insightface && !parse_enabled(accepted) {
            bail!(
                "{RECOGNIZER_VAR}={} uses InsightFace weights, which are licensed for non-commercial research purposes only \
                 (https://github.com/deepinsight/insightface#license). Set {LICENSE_VAR}=1 to confirm that is how you will use them, \
                 or unset {RECOGNIZER_VAR} to use the default (sface, Apache 2.0)",
                m.setting
            );
        }
        Ok(m)
    }

    /// [`Self::resolve`] from the environment. Each service calls it once at start, also with the feature off: a typo is an error now, not a surprise later.
    pub fn from_env() -> Result<&'static Model> {
        Self::resolve(
            std::env::var(RECOGNIZER_VAR).ok().as_deref(),
            std::env::var(LICENSE_VAR).ok().as_deref(),
        )
    }

    /// `halfvec(N)`: the cast of this model's index expression, which every query on it must repeat.
    pub fn halfvec(&self) -> String {
        format!("halfvec({})", self.dim)
    }
}

/// Is the feature on? `FACES_ENABLED` is `1`, `true`, `yes` or `on` (any case). Unset, empty or anything else: off.
pub fn enabled() -> bool {
    parse_enabled(std::env::var("FACES_ENABLED").ok().as_deref())
}

pub fn parse_enabled(v: Option<&str>) -> bool {
    matches!(
        v.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

/// One face to store. Coordinates are fractions (0..1) of the photo's preview image.
#[derive(Debug, Clone, PartialEq)]
pub struct NewFace {
    /// Left, top, width, height.
    pub bbox: [f32; 4],
    /// Right eye, left eye, nose, right mouth corner, left mouth corner: x0, y0, ..., x4, y4.
    pub landmarks: [f32; 10],
    pub score: f32,
    /// The model's `dim` values, unit length; `None` for a face too small to fingerprint.
    pub embedding: Option<Vec<f32>>,
}

/// Store the faces found in a photo for `(model, version)`, replacing that model's previous rows for it (so running the job
/// again never duplicates a face), and note that the photo has been looked at, also when it has no faces. Nothing is stored
/// for a photo that is gone or being deleted. Returns whether anything was stored.
///
/// What the owner decided about the photo's earlier faces is carried over to the new ones ([`people_math::match_faces`]): the person
/// a face was put in and who put it there, the people it was rejected from, being a person's chosen cover, and being marked "not a face". The earlier faces
/// are those of every model, so a new scan after a rotate or crop, a new version of the model and a new model all keep their people.
/// Faces of another model stay (the sweep removes them once the library is covered) but give up what moved to the new ones, and their scan
/// record of this photo goes (nothing reads their rows any more, and a switch back before the library is covered scans the photo again).
pub async fn store(db: &PgPool, asset_id: Uuid, model: &str, version: i32, faces: &[NewFace]) -> Result<bool> {
    let mut tx = db.begin().await?;
    // The scan row first: its lock serialises two workers that scan the same photo.
    let scanned = sqlx::query(
        "INSERT INTO face_scans (asset_id, model, version, faces)
         SELECT id, $2, $3, $4 FROM assets WHERE id = $1 AND purging_at IS NULL
         ON CONFLICT (asset_id, model) DO UPDATE SET version = EXCLUDED.version, faces = EXCLUDED.faces, scanned_at = now()",
    )
    .bind(asset_id)
    .bind(model)
    .bind(version)
    .bind(faces.len() as i32)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if scanned == 0 {
        return Ok(false);
    }
    let earlier = Earlier::load(&mut tx, asset_id).await?;
    sqlx::query("DELETE FROM faces WHERE asset_id = $1 AND model = $2")
        .bind(asset_id)
        .bind(model)
        .execute(&mut *tx)
        .await?;
    let mut ids: Vec<Uuid> = Vec::with_capacity(faces.len());
    for (i, f) in faces.iter().enumerate() {
        let (id,): (Uuid,) = sqlx::query_as(
            "INSERT INTO faces (asset_id, owner_id, model, version, idx, box_x, box_y, box_w, box_h, landmarks, score, embedding)
             SELECT id, owner_id, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11::text::halfvec FROM assets WHERE id = $1
             RETURNING id",
        )
        .bind(asset_id)
        .bind(model)
        .bind(version)
        .bind(i as i16)
        .bind(f.bbox[0])
        .bind(f.bbox[1])
        .bind(f.bbox[2])
        .bind(f.bbox[3])
        .bind(f.landmarks.to_vec())
        .bind(f.score)
        .bind(f.embedding.as_deref().map(pg_literal))
        .fetch_one(&mut *tx)
        .await?;
        ids.push(id);
    }
    // An id that is not one of ours (a test's "older model") is read on SFace's scale: it is only the same-face cosine, among one model's own faces.
    let same_face = Model::by_name(model).map_or(people_math::SAME_FACE, |m| m.thresholds.same_face);
    earlier.carry(&mut tx, model, faces, &ids, same_face).await?;
    // The photo belongs to this model now. The scan records of the others go, so that for them it is unscanned again: if the owner
    // switches back before the library is covered, the sweep scans this photo again (and the decisions come back by box) instead of
    // finding a record, queueing nothing and pruning the rows that hold the decisions. Without a record their rows are not read by anything.
    sqlx::query("DELETE FROM face_scans WHERE asset_id = $1 AND model <> $2")
        .bind(asset_id)
        .bind(model)
        .execute(&mut *tx)
        .await?;
    // Grouping into people follows once the owner's faces have stopped arriving.
    if faces.iter().any(|f| f.embedding.is_some()) || earlier.carries() {
        people::request_for_asset(&mut tx, asset_id).await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// A photo's faces before a new scan replaces them, and what was decided about them.
struct Earlier {
    rows: Vec<EarlierFace>,
    /// `(face, person)`: the people each face was rejected from.
    rejections: Vec<(Uuid, Uuid)>,
    /// `(person, face)`: people whose chosen cover is one of these faces.
    covers: Vec<(Uuid, Uuid)>,
}

#[derive(sqlx::FromRow)]
struct EarlierFace {
    id: Uuid,
    model: String,
    box_x: f32,
    box_y: f32,
    box_w: f32,
    box_h: f32,
    embedding: Option<String>,
    person_id: Option<Uuid>,
    assigned_by: String,
    not_face: bool,
}

impl Earlier {
    async fn load(db: &mut sqlx::PgConnection, asset_id: Uuid) -> Result<Self> {
        let rows: Vec<EarlierFace> = sqlx::query_as(
            "SELECT id, model, box_x, box_y, box_w, box_h, embedding::text AS embedding, person_id, assigned_by, not_face
             FROM faces WHERE asset_id = $1 ORDER BY model, idx",
        )
        .bind(asset_id)
        .fetch_all(&mut *db)
        .await?;
        let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
        let rejections = sqlx::query_as("SELECT face_id, person_id FROM face_rejections WHERE face_id = ANY($1)")
            .bind(&ids)
            .fetch_all(&mut *db)
            .await?;
        let covers = sqlx::query_as("SELECT id, cover_face_id FROM people WHERE cover_face_id = ANY($1)")
            .bind(&ids)
            .fetch_all(&mut *db)
            .await?;
        Ok(Self {
            rows,
            rejections,
            covers,
        })
    }

    /// Is there anything the owner decided?
    fn carries(&self) -> bool {
        !self.rejections.is_empty()
            || !self.covers.is_empty()
            || self.rows.iter().any(|r| r.person_id.is_some() || r.not_face)
    }

    /// Hand the decisions on to the new faces `ids` (stored from `new`, in order).
    async fn carry(
        &self,
        db: &mut sqlx::PgConnection,
        model: &str,
        new: &[NewFace],
        ids: &[Uuid],
        same_face: f32,
    ) -> Result<()> {
        if !self.carries() || new.is_empty() {
            // Nothing to hand on, or nothing to hand it to: the person stays, the face is gone.
            return Ok(());
        }
        // Only faces somebody decided about are candidates. Otherwise an undecided row of the model being scanned (the one this scan
        // replaces) matches its own new face first, by fingerprint, and the decided row of another model (a switch half way, or back)
        // never gets its turn.
        let decided: Vec<&EarlierFace> = self
            .rows
            .iter()
            .filter(|r| {
                r.person_id.is_some()
                    || r.not_face
                    || self.rejections.iter().any(|(f, _)| *f == r.id)
                    || self.covers.iter().any(|(_, f)| *f == r.id)
            })
            .collect();
        let vectors: Vec<Option<Vec<f32>>> = decided
            .iter()
            .map(|r| r.embedding.as_deref().and_then(people_math::parse_literal))
            .collect();
        let old: Vec<people_math::Seen> = decided
            .iter()
            .zip(&vectors)
            .map(|(r, v)| people_math::Seen {
                bbox: [r.box_x, r.box_y, r.box_w, r.box_h],
                embedding: v.as_deref().map(|v| (r.model.as_str(), v)),
            })
            .collect();
        let fresh: Vec<people_math::Seen> = new
            .iter()
            .map(|f| people_math::Seen {
                bbox: f.bbox,
                embedding: f.embedding.as_deref().map(|v| (model, v)),
            })
            .collect();
        for (i, from) in people_math::match_faces(&old, &fresh, same_face)
            .into_iter()
            .enumerate()
        {
            let Some(j) = from else { continue };
            let (was, to) = (decided[j], ids[i]);
            if let Some(person) = was.person_id {
                sqlx::query("UPDATE faces SET person_id = $2, assigned_by = $3 WHERE id = $1")
                    .bind(to)
                    .bind(person)
                    .bind(&was.assigned_by)
                    .execute(&mut *db)
                    .await?;
            }
            if was.not_face {
                sqlx::query("UPDATE faces SET not_face = true WHERE id = $1")
                    .bind(to)
                    .execute(&mut *db)
                    .await?;
            }
            for (_, person) in self.rejections.iter().filter(|(f, _)| *f == was.id) {
                sqlx::query("INSERT INTO face_rejections (face_id, person_id) VALUES ($1, $2) ON CONFLICT DO NOTHING")
                    .bind(to)
                    .bind(person)
                    .execute(&mut *db)
                    .await?;
            }
            for (person, _) in self.covers.iter().filter(|(_, f)| *f == was.id) {
                sqlx::query("UPDATE people SET cover_face_id = $2 WHERE id = $1")
                    .bind(person)
                    .bind(to)
                    .execute(&mut *db)
                    .await?;
            }
            if was.model != model {
                // The earlier face of another model stays until the sweep removes it, without the decisions that moved on.
                sqlx::query("DELETE FROM face_rejections WHERE face_id = $1")
                    .bind(was.id)
                    .execute(&mut *db)
                    .await?;
                sqlx::query("UPDATE faces SET person_id = NULL, assigned_by = 'auto', not_face = false WHERE id = $1")
                    .bind(was.id)
                    .execute(&mut *db)
                    .await?;
            }
        }
        Ok(())
    }
}

/// Queue a `faces` job at backfill priority for every visible photo that has a preview and has not been scanned by
/// `(model, version)`: the backfill of an existing library, the catch-up after a model switch, and jobs that were lost. A job
/// already queued, running or failed is left alone; one that finished without a scan is requeued. Returns how many were queued.
pub async fn enqueue_missing(db: impl PgExecutor<'_>, model: &str, version: i32) -> Result<u64> {
    let done = sqlx::query(
        "INSERT INTO jobs (kind, asset_id, version, priority)
         SELECT 'faces', a.id, $2, $3 FROM assets a
         WHERE a.thumbhash IS NOT NULL AND a.primary_id IS NULL AND a.purging_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM face_scans s WHERE s.asset_id = a.id AND s.model = $1 AND s.version = $2)
         ON CONFLICT (kind, asset_id, version) DO UPDATE
             SET state = 'queued', attempts = 0, run_after = now(), locked_at = NULL, finished_at = NULL,
                 last_error = NULL, priority = EXCLUDED.priority
             WHERE jobs.state = 'done'",
    )
    .bind(model)
    .bind(version)
    .bind(jobs::PRIORITY_BACKFILL)
    .execute(db)
    .await?;
    Ok(done.rows_affected())
}

/// Queue the `faces` job of one photo (after its embedding, at backfill priority: faces are the least urgent thing to know).
pub async fn enqueue_for_asset(db: impl PgExecutor<'_>, asset_id: Uuid, version: i32) -> Result<()> {
    jobs::enqueue_with_priority(db, jobs::KIND_FACES, asset_id, version, jobs::PRIORITY_BACKFILL).await
}

/// A photo's picture changed (a rotate or crop): the faces found in the old one, and where they were, are wrong now. Forget
/// the scan and the faces nobody decided anything about; the faces the owner put in a person, took out of one, marked "not a face" or chose as a
/// cover stay, unread (every reader asks for a photo with a scan) until the new scan hands what was decided over to its faces
/// ([`store`]). With `requeue` (the feature is on), scan the new preview again (queued again even if the photo was scanned
/// before). Nothing is queued for a photo that was never scanned (the ordinary sweep will, if the feature is on). Returns whether
/// there was anything to forget.
pub async fn forget_and_requeue(db: &PgPool, asset_id: Uuid, version: i32, requeue: bool) -> Result<bool> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "DELETE FROM faces f WHERE f.asset_id = $1 AND f.person_id IS NULL AND NOT f.not_face
           AND NOT EXISTS (SELECT 1 FROM face_rejections r WHERE r.face_id = f.id)
           AND NOT EXISTS (SELECT 1 FROM people p WHERE p.cover_face_id = f.id)",
    )
    .bind(asset_id)
    .execute(&mut *tx)
    .await?;
    let forgot = sqlx::query("DELETE FROM face_scans WHERE asset_id = $1")
        .bind(asset_id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        > 0;
    tx.commit().await?;
    if forgot && requeue {
        sqlx::query(
            "INSERT INTO jobs (kind, asset_id, version, priority) VALUES ($1, $2, $3, $4)
             ON CONFLICT (kind, asset_id, version) DO UPDATE
                 SET state = 'queued', attempts = 0, run_after = now(), locked_at = NULL, finished_at = NULL,
                     last_error = NULL, priority = EXCLUDED.priority
                 WHERE jobs.state IN ('done', 'failed')",
        )
        .bind(jobs::KIND_FACES)
        .bind(asset_id)
        .bind(version)
        .bind(jobs::PRIORITY_BACKFILL)
        .execute(db)
        .await?;
    }
    Ok(forgot)
}

/// How many visible photos with a preview have not been scanned by `(model, version)`.
pub async fn missing_count(db: impl PgExecutor<'_>, model: &str, version: i32) -> Result<i64> {
    let (n,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM assets a
         WHERE a.thumbhash IS NOT NULL AND a.primary_id IS NULL AND a.purging_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM face_scans s WHERE s.asset_id = a.id AND s.model = $1 AND s.version = $2)",
    )
    .bind(model)
    .bind(version)
    .fetch_one(db)
    .await?;
    Ok(n)
}

/// Delete the faces and scans of every model other than `keep`, and older versions of `keep` itself. Called once every photo has
/// been scanned by `(keep, version)`, so nothing is left to serve from the old ones. Returns the face rows removed.
pub async fn prune_superseded(db: &PgPool, keep: &str, version: i32) -> Result<u64> {
    let mut tx = db.begin().await?;
    let n = sqlx::query("DELETE FROM faces WHERE model <> $1 OR version <> $2")
        .bind(keep)
        .bind(version)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    sqlx::query("DELETE FROM face_scans WHERE model <> $1 OR version <> $2")
        .bind(keep)
        .bind(version)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(n)
}

/// Scanning progress of one owner's library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// Photos scanned by the current model, and photos that can be (they have a preview).
    pub scanned: i64,
    pub total: i64,
    /// Faces found in the scanned photos.
    pub faces: i64,
}

pub async fn progress(db: impl PgExecutor<'_>, owner: Uuid, model: &str, version: i32) -> Result<Progress> {
    progress_of(db, Some(owner), model, version).await
}

/// [`progress`] of one owner's library, or of everyone's (`None`: the admin page).
pub async fn progress_of(db: impl PgExecutor<'_>, owner: Option<Uuid>, model: &str, version: i32) -> Result<Progress> {
    let (scanned, total, faces): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(s.asset_id), count(*), coalesce(sum(s.faces), 0)::bigint FROM assets a
         LEFT JOIN face_scans s ON s.asset_id = a.id AND s.model = $2 AND s.version = $3
         WHERE ($1::uuid IS NULL OR a.owner_id = $1) AND a.deleted_at IS NULL AND a.primary_id IS NULL AND a.thumbhash IS NOT NULL",
    )
    .bind(owner)
    .bind(model)
    .bind(version)
    .fetch_one(db)
    .await?;
    Ok(Progress { scanned, total, faces })
}

/// What [`delete_all`] removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Deleted {
    pub faces: u64,
    pub scans: u64,
    pub jobs: u64,
    /// The people (with their names) and the "not this person" decisions.
    pub people: u64,
    pub rejections: u64,
}

/// Delete all face data: every face, every scan record, every person (names included) and rejection, and every queued, running or
/// finished `faces` job, of one owner or of everyone. With `dry_run` it only counts. Nothing else is touched (the photos, the search
/// index and the rest of the queue are not). With the feature still on the sweep would start scanning again, so switch
/// `FACES_ENABLED` off first.
pub async fn delete_all(db: &PgPool, owner: Option<Uuid>, dry_run: bool) -> Result<Deleted> {
    let mut tx = db.begin().await?;
    let scope = " WHERE ($1::uuid IS NULL OR owner_id = $1)";
    let asset_scope = " WHERE ($1::uuid IS NULL OR asset_id IN (SELECT id FROM assets WHERE owner_id = $1))";
    let count = |table: &'static str, scope: &'static str| format!("SELECT count(*) FROM {table}{scope}");
    let (faces,): (i64,) = sqlx::query_as(&count("faces", scope))
        .bind(owner)
        .fetch_one(&mut *tx)
        .await?;
    let (scans,): (i64,) = sqlx::query_as(&count("face_scans", asset_scope))
        .bind(owner)
        .fetch_one(&mut *tx)
        .await?;
    let (jobs_n,): (i64,) = sqlx::query_as(&format!("SELECT count(*) FROM jobs{asset_scope} AND kind = 'faces'"))
        .bind(owner)
        .fetch_one(&mut *tx)
        .await?;
    let (people,): (i64,) = sqlx::query_as(&count("people", scope))
        .bind(owner)
        .fetch_one(&mut *tx)
        .await?;
    let (rejections,): (i64,) = sqlx::query_as(&format!(
        "SELECT count(*) FROM face_rejections WHERE face_id IN (SELECT id FROM faces{scope})"
    ))
    .bind(owner)
    .fetch_one(&mut *tx)
    .await?;
    if !dry_run {
        // People first: their faces are set free, and every rejection goes with a person or a face.
        sqlx::query(&format!("DELETE FROM people{scope}"))
            .bind(owner)
            .execute(&mut *tx)
            .await?;
        sqlx::query(&format!("DELETE FROM people_runs{scope}"))
            .bind(owner)
            .execute(&mut *tx)
            .await?;
        sqlx::query(&format!("DELETE FROM faces{scope}"))
            .bind(owner)
            .execute(&mut *tx)
            .await?;
        sqlx::query(&format!("DELETE FROM face_scans{asset_scope}"))
            .bind(owner)
            .execute(&mut *tx)
            .await?;
        sqlx::query(&format!("DELETE FROM jobs{asset_scope} AND kind = 'faces'"))
            .bind(owner)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(Deleted {
        faces: faces as u64,
        scans: scans as u64,
        jobs: jobs_n as u64,
        people: people as u64,
        rejections: rejections as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_yes_values_switch_it_on() {
        for on in ["1", "true", "TRUE", " yes ", "On"] {
            assert!(parse_enabled(Some(on)), "{on:?}");
        }
        for off in ["", "0", "false", "no", "off", "2", "enabled", "y"] {
            assert!(!parse_enabled(Some(off)), "{off:?}");
        }
        assert!(!parse_enabled(None));
    }

    #[test]
    fn the_model_id_matches_its_index_in_the_migration() {
        let sql = [
            include_str!("../migrations/0029_faces.sql"),
            include_str!("../migrations/0039_faces_arcface.sql"),
        ]
        .join("\n");
        for m in MODELS {
            assert!(sql.contains(&format!("WHERE model = '{}'", m.name)), "{}", m.name);
            assert!(sql.contains(m.index_name), "{}", m.name);
            assert!(sql.contains(&format!("(embedding::{})", m.halfvec())), "{}", m.name);
        }
    }

    #[test]
    fn the_recognizer_setting_is_read_strictly() {
        assert_eq!(Model::resolve(None, None).unwrap(), &SFACE);
        assert_eq!(Model::resolve(Some(" "), None).unwrap(), &SFACE);
        assert_eq!(Model::resolve(Some("SFace"), None).unwrap(), &SFACE);
        assert_eq!(Model::resolve(Some("arcface-mbf"), Some("1")).unwrap(), &ARCFACE_MBF);
        assert_eq!(
            Model::resolve(Some(" arcface-r50 "), Some("yes")).unwrap(),
            &ARCFACE_R50
        );
        let e = Model::resolve(Some("arcface-r100"), Some("1")).unwrap_err().to_string();
        assert!(e.contains("FACES_RECOGNIZER") && e.contains("arcface-r50"), "{e}");
        for accepted in [None, Some(""), Some("0"), Some("no")] {
            let e = Model::resolve(Some("arcface-r50"), accepted).unwrap_err().to_string();
            assert!(
                e.contains("FACES_ACCEPT_INSIGHTFACE_LICENSE") && e.contains("non-commercial research"),
                "{e}"
            );
        }
        // SFace needs no licence setting.
        assert!(Model::resolve(Some("sface"), Some("0")).is_ok());
    }

    #[test]
    fn model_ids_and_indexes_are_distinct() {
        for (i, a) in MODELS.iter().enumerate() {
            for b in &MODELS[i + 1..] {
                assert!(a.name != b.name && a.index_name != b.index_name && a.setting != b.setting);
                assert!(a.insightface || a.recognizer_file != b.recognizer_file);
            }
            assert_eq!(Model::by_name(a.name), Some(*a));
        }
    }
}
