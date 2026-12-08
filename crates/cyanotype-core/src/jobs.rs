//! Postgres job queue. Enqueue is idempotent per (kind, asset, version);
//! claiming uses `FOR UPDATE SKIP LOCKED` so any number of workers can run.
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
use sqlx::{PgExecutor, PgPool, postgres::PgListener};
use tokio::sync::Notify;

use crate::metrics;
use uuid::Uuid;

/// The NOTIFY channel a trigger on `jobs` (migration 0007) signals whenever a job becomes queued.
pub const NOTIFY_CHANNEL: &str = "jobs_queued";

pub const KIND_METADATA: &str = "metadata";
pub const KIND_THUMBNAIL: &str = "thumbnail";
pub const KIND_GEOCODE: &str = "geocode";
pub const KIND_EMBED: &str = "embed";
/// Regroup the burst neighbourhood of one photo (`bursts`). Database only; queued by the worker after an embed, by a trigger
/// when a photo is trashed, restored, paired or unpaired (migration 0014), and by the worker's sweep. Every row has its own
/// version (a sequence), so a new one can be queued while an earlier one runs.
pub const KIND_BURST: &str = "burst";
/// Backfill: try to pair an existing asset with its RAW/JPEG counterpart (`pairing`). New uploads pair inline when
/// their metadata job finishes, so this is never in `DEFAULT_PIPELINE`.
pub const KIND_PAIR: &str = "pair";
/// Write the location-free JPEG that share links serve for downloads (`derived/{user}/{asset}/share.jpg`).
/// Enqueued when a share that allows downloads is created or viewed, never for every upload.
pub const KIND_SHARE_COPY: &str = "share_copy";
/// Apply the Google Takeout metadata held for an asset (`takeout`): an edit, a favourite, an album. Database and one small
/// bucket write, no download. Queued by the metadata job when it finishes, by the check call for a photo that already exists,
/// and by the worker's sweep; one row per held revision.
pub const KIND_TAKEOUT: &str = "takeout";
/// Read the text (and QR codes) off a photo's preview (`ocr`, `cyanotype_core::ocr`). Queued by the worker after a photo's
/// `embed` and by its sweep, at backfill priority; one row per model version.
pub const KIND_OCR: &str = "ocr";
/// Find the faces in a photo's preview and fingerprint each (`faces`, `cyanotype_core::faces`). Only when `FACES_ENABLED` is on:
/// queued by the worker after a photo's `embed` and by its sweep, at backfill priority; one row per model version.
pub const KIND_FACES: &str = "faces";
/// Find the dogs and cats in a photo's preview (`pets`, `cyanotype_core::pets`). On unless `PETS_ENABLED` turns it off: queued by the
/// worker after a photo's `embed` and by its sweep, at backfill priority; one row per model version.
pub const KIND_PETS: &str = "pets";

/// Write the full-size JPEG of a photo's edited picture (`derived/{user}/{asset}/edited.jpg`, `cyanotype_core::recipe`).
/// Queued when someone asks to download it or opens a share link that offers downloads of an edited photo, never for
/// every edit; the row is unique per photo and re-queued by [`requeue`] after each new recipe.
pub const KIND_EDITED_COPY: &str = "edited_copy";
/// The version of the `thumbnail` job that re-renders a photo after its recipe changed (the upload's job is version 1).
/// It is the only one that queues the embedding again, because the picture the embedding describes changed.
pub const RERENDER_VERSION: i32 = 2;

/// Jobs enqueued for every new asset. Later pipeline stages are enqueued by earlier ones
/// or by the milestones that implement them.
pub const DEFAULT_PIPELINE: &[&str] = &[KIND_METADATA, KIND_THUMBNAIL];

/// A running job older than this is assumed to belong to a dead worker.
const STALE_AFTER_SECS: i64 = 600;
pub const MAX_ATTEMPTS: i32 = 5;

#[derive(Debug, sqlx::FromRow)]
pub struct Job {
    pub id: i64,
    pub kind: String,
    pub asset_id: Uuid,
    pub version: i32,
    pub attempts: i32,
}

pub async fn enqueue(db: impl PgExecutor<'_>, kind: &str, asset_id: Uuid, version: i32) -> Result<()> {
    enqueue_with_priority(db, kind, asset_id, version, 0).await
}

/// Lower `priority` is claimed first within a kind (the default is 0). Background work such as the embedding
/// backfill uses [`PRIORITY_BACKFILL`] so photos uploaded meanwhile are embedded before it.
pub async fn enqueue_with_priority(
    db: impl PgExecutor<'_>,
    kind: &str,
    asset_id: Uuid,
    version: i32,
    priority: i16,
) -> Result<()> {
    sqlx::query("INSERT INTO jobs (kind, asset_id, version, priority) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING")
        .bind(kind)
        .bind(asset_id)
        .bind(version)
        .bind(priority)
        .execute(db)
        .await?;
    Ok(())
}

/// Queue a job again: insert it, or when the same (kind, photo, version) job has finished or failed, put it back in the
/// queue with fresh attempts. A job that is queued or running is left alone (the worker rereads the photo when it runs,
/// and a result that no longer matches is retried, so the newer request is not lost).
pub async fn requeue(db: impl PgExecutor<'_>, kind: &str, asset_id: Uuid, version: i32) -> Result<()> {
    sqlx::query(
        "INSERT INTO jobs (kind, asset_id, version) VALUES ($1, $2, $3)
         ON CONFLICT (kind, asset_id, version) DO UPDATE
             SET state = 'queued', attempts = 0, run_after = now(), locked_at = NULL, finished_at = NULL, last_error = NULL
             WHERE jobs.state IN ('done', 'failed')",
    )
    .bind(kind)
    .bind(asset_id)
    .bind(version)
    .execute(db)
    .await?;
    Ok(())
}

/// Priority of backfill jobs (migrations, the model-swap sweep): after everything enqueued by a new upload.
pub const PRIORITY_BACKFILL: i16 = 10;

/// Mark jobs whose worker died on their final attempt as failed. Without this they would
/// sit in 'running' forever: `claim` refuses them (attempts exhausted) and nobody calls `fail`.
async fn reap_exhausted(pool: &PgPool, kind: &str) -> Result<()> {
    sqlx::query(
        "UPDATE jobs SET state = 'failed', finished_at = now(), locked_at = NULL,
             last_error = coalesce(last_error, 'worker died on final attempt')
         WHERE kind = $1 AND state = 'running' AND attempts >= $3
           AND locked_at < now() - make_interval(secs => $2)",
    )
    .bind(kind)
    .bind(STALE_AFTER_SECS as f64)
    .bind(MAX_ATTEMPTS)
    .execute(pool)
    .await?;
    Ok(())
}

/// Claim one job of `kind`, also reclaiming jobs whose worker died mid-run.
/// A job is claimed at most `MAX_ATTEMPTS` times.
pub async fn claim(pool: &PgPool, kind: &str) -> Result<Option<Job>> {
    Ok(claim_batch(pool, kind, 1).await?.pop())
}

/// Claim up to `limit` jobs of `kind` in one statement, best first: lowest `priority`, then the earliest due, then
/// oldest. Same rules as [`claim`].
pub async fn claim_batch(pool: &PgPool, kind: &str, limit: i64) -> Result<Vec<Job>> {
    reap_exhausted(pool, kind).await?;
    // Two index-friendly branches merged in the old order. An OR over state made the planner sort every runnable row of the kind
    // (150 ms at 100k queued); the queued branch walks `jobs_claim_idx` and stops after `limit`, the stale branch reads the few
    // running rows (`jobs_open_idx`). Each locks at most `limit` rows, the outer LIMIT picks the best `limit` of both, and the
    // surplus locks last only for this statement. `waited` is read before the update: how long the job was runnable (queued
    // and due) before this claim. A job reclaimed from a dead worker was never waiting, so it has none (NULL).
    let rows = sqlx::query_as::<_, ClaimRow>(
        "WITH picked AS (
             SELECT id, priority, waited FROM (
                 SELECT * FROM (SELECT id, priority, run_after, extract(epoch FROM now() - run_after)::float8 AS waited
                                FROM jobs
                                WHERE kind = $1 AND state = 'queued' AND attempts < $3 AND run_after <= now()
                                ORDER BY priority, run_after, id
                                FOR UPDATE SKIP LOCKED
                                LIMIT $4) queued
                 UNION ALL
                 SELECT * FROM (SELECT id, priority, run_after, NULL::float8
                                FROM jobs
                                WHERE kind = $1 AND state = 'running' AND attempts < $3 AND run_after <= now()
                                  AND locked_at < now() - make_interval(secs => $2)
                                ORDER BY priority, run_after, id
                                FOR UPDATE SKIP LOCKED
                                LIMIT $4) stale
             ) merged
             ORDER BY priority, run_after, id
             LIMIT $4)
         UPDATE jobs SET state = 'running', locked_at = now(), attempts = attempts + 1
         FROM picked WHERE jobs.id = picked.id
         RETURNING jobs.id, jobs.kind, jobs.asset_id, jobs.version, jobs.attempts, picked.priority, picked.waited",
    )
    .bind(kind)
    .bind(STALE_AFTER_SECS as f64)
    .bind(MAX_ATTEMPTS)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let m = metrics::global();
    let mut jobs: Vec<Job> = rows
        .into_iter()
        .map(|r| {
            if let Some(w) = r.waited {
                m.histogram(
                    "jobs.queue_wait",
                    w.max(0.0) * 1000.0,
                    &[("kind", kind), ("class", class_of(r.priority))],
                );
            }
            r.job
        })
        .collect();
    // RETURNING has no order; hand them back in id order so a batch is processed predictably.
    jobs.sort_by_key(|j| j.id);
    Ok(jobs)
}

#[derive(sqlx::FromRow)]
struct ClaimRow {
    #[sqlx(flatten)]
    job: Job,
    priority: i16,
    waited: Option<f64>,
}

/// The `class` tag of the queue-wait metric: backfills (migrations, model swaps, sweeps) queue behind everything and wait for hours by
/// design, so they must not drown the foreground's wait in one histogram.
fn class_of(priority: i16) -> &'static str {
    if priority >= PRIORITY_BACKFILL {
        "backfill"
    } else {
        "normal"
    }
}

/// Is any job of `kinds` runnable right now? Background work (embedding) checks this before taking a job, so a
/// burst of uploads has its thumbnails made before the backfill continues.
pub async fn runnable_waiting(pool: &PgPool, kinds: &[&str]) -> Result<bool> {
    let kinds: Vec<String> = kinds.iter().map(|k| (*k).to_string()).collect();
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM jobs WHERE kind = ANY($1) AND state = 'queued' AND attempts < $2 AND run_after <= now())",
    )
    .bind(&kinds)
    .bind(MAX_ATTEMPTS)
    .fetch_one(pool)
    .await?)
}

pub async fn complete(pool: &PgPool, id: i64) -> Result<()> {
    sqlx::query("UPDATE jobs SET state = 'done', finished_at = now(), last_error = NULL WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Requeue with exponential backoff, or mark failed once attempts are exhausted.
pub async fn fail(pool: &PgPool, job: &Job, error: &str) -> Result<()> {
    let exhausted = job.attempts >= MAX_ATTEMPTS;
    sqlx::query(
        "UPDATE jobs SET state = CASE WHEN $2 THEN 'failed' ELSE 'queued' END,
             last_error = $3, locked_at = NULL,
             run_after = now() + make_interval(secs => $4)
         WHERE id = $1",
    )
    .bind(job.id)
    .bind(exhausted)
    .bind(error)
    .bind(f64::from(2_i32.pow(job.attempts.clamp(1, 10) as u32)) * 5.0)
    .execute(pool)
    .await?;
    Ok(())
}

/// Mark failed immediately, without retries. For errors that retrying cannot fix
/// (corrupt file, checksum mismatch, over the size limit).
pub async fn fail_permanent(pool: &PgPool, id: i64, error: &str) -> Result<()> {
    sqlx::query(
        "UPDATE jobs SET state = 'failed', finished_at = now(), locked_at = NULL, last_error = $2 WHERE id = $1",
    )
    .bind(id)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

/// How long until the earliest delayed job (a retry waiting out its backoff) among `kinds` becomes due.
/// `None` when nothing is waiting. Used to sleep exactly as long as needed instead of polling.
pub async fn next_due_in(pool: &PgPool, kinds: &[&str]) -> Result<Option<Duration>> {
    let kinds: Vec<String> = kinds.iter().map(|k| (*k).to_string()).collect();
    let secs: Option<f64> = sqlx::query_scalar(
        "SELECT extract(epoch FROM min(run_after) - now())::float8 FROM jobs
         WHERE state = 'queued' AND attempts < $2 AND kind = ANY($1) AND run_after > now()",
    )
    .bind(&kinds)
    .bind(MAX_ATTEMPTS)
    .fetch_one(pool)
    .await?;
    Ok(secs.map(|s| Duration::from_secs_f64(s.max(0.0))))
}

/// Why [`wait_for_work`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    /// A job of one of the loop's kinds was queued (or the listener reconnected, which may have lost messages).
    Notify,
    /// The earliest delayed retry among the kinds came due.
    Due,
    /// The fallback interval elapsed with nothing heard: the safety net (missed notification, stale-job reclaim).
    Poll,
}

impl Wake {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Notify => "notify",
            Self::Due => "due",
            Self::Poll => "poll",
        }
    }
}

/// The worker's idle wait: returns when a job of the waker's kinds was queued (notification), when the earliest delayed retry among
/// `kinds` comes due, or after `fallback` (the safety net for a missed notification and for stale-job reclaim),
/// whichever is first. Callers claim again afterwards. Counts `queue.wakeups{loop, source}`.
pub async fn wait_for_work(pool: &PgPool, waker: &JobWaker, kinds: &[&str], fallback: Duration) -> Wake {
    let (nap, due_first) = match next_due_in(pool, kinds).await {
        // A tiny floor so a due-now job (or clock skew) cannot spin the loop.
        Ok(Some(due)) => (due.max(Duration::from_millis(50)).min(fallback), due < fallback),
        Ok(None) => (fallback, false),
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "could not look up the next due job");
            (Duration::from_secs(5).min(fallback), false)
        }
    };
    let wake = tokio::select! {
        () = waker.woken() => Wake::Notify,
        () = tokio::time::sleep(nap) => if due_first { Wake::Due } else { Wake::Poll },
    };
    metrics::global().count("queue.wakeups", 1, &[("loop", waker.name()), ("source", wake.as_str())]);
    wake
}

/// One dedicated Postgres connection that LISTENs on [`NOTIFY_CHANNEL`] for the whole process and fans each notification out to the
/// loops that care. The payload is the job kind (the trigger of migration 0007), so an `embed` job wakes the embed loop and not the
/// foreground one, and the worker holds one listening session instead of one per loop. It is not taken from the pool, so it can never
/// starve it.
///
/// Wake-ups coalesce: a loop's [`JobWaker`] holds at most one pending permit, however many notifications arrive while it is busy (a
/// 2,000-photo upload commits 2,000 transactions and leaves each loop one wake-up to find them all), and it claims until its queue is
/// empty.
///
/// Notifications are a latency optimisation, never the source of truth: loops also poll on a fallback interval, and every waker is
/// signalled after each (re)connect because notifications sent while the listener was disconnected are lost.
#[derive(Clone)]
pub struct JobHub {
    subs: Arc<Mutex<Vec<Sub>>>,
}

struct Sub {
    /// Empty: every kind.
    kinds: Vec<String>,
    notify: Arc<Notify>,
}

impl JobHub {
    /// Start listening. Returns immediately; the connection (and any reconnection) happens in the background.
    pub fn spawn(database_url: &str) -> Self {
        let hub = Self {
            subs: Arc::new(Mutex::new(Vec::new())),
        };
        tokio::spawn(listen_forever(database_url.to_string(), hub.subs.clone()));
        hub
    }

    /// A waker for the loop `name` (a metric tag) that is signalled when a job of one of `kinds` is queued; no kinds means all of them.
    pub fn waker(&self, name: &'static str, kinds: &[&str]) -> JobWaker {
        let notify = Arc::new(Notify::new());
        self.subs.lock().unwrap_or_else(|e| e.into_inner()).push(Sub {
            kinds: kinds.iter().map(|k| (*k).to_string()).collect(),
            notify: notify.clone(),
        });
        JobWaker { name, notify }
    }
}

/// What one loop waits on (see [`JobHub`]).
#[derive(Clone)]
pub struct JobWaker {
    name: &'static str,
    notify: Arc<Notify>,
}

impl JobWaker {
    /// A waker nothing signals (tests, or a caller that only wants the fallback poll).
    pub fn inert() -> Self {
        Self {
            name: "inert",
            notify: Arc::new(Notify::new()),
        }
    }

    /// The loop's name, as tagged on `queue.wakeups`.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Completes when a job of this waker's kinds was queued since the last call (or the listener (re)connected).
    pub async fn woken(&self) {
        self.notify.notified().await;
    }
}

fn wake_all(subs: &Mutex<Vec<Sub>>) {
    for s in subs.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        s.notify.notify_one();
    }
}

fn wake_kind(subs: &Mutex<Vec<Sub>>, kind: &str) {
    for s in subs.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        if s.kinds.is_empty() || s.kinds.iter().any(|k| k == kind) {
            s.notify.notify_one();
        }
    }
}

async fn listen_forever(url: String, subs: Arc<Mutex<Vec<Sub>>>) {
    let mut backoff = Duration::from_millis(500);
    loop {
        // (Re)connect. `PgListener` also reconnects by itself after a dropped connection; this loop covers
        // the initial connect and a listener that could not recover.
        let mut listener = match connect_listener(&url).await {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), retry_in_ms = backoff.as_millis() as u64, "job listener could not connect");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(30));
                continue;
            }
        };
        let up_since = std::time::Instant::now();
        tracing::info!(channel = NOTIFY_CHANNEL, "listening for new jobs");
        // Anything queued while we were not listening produced no message we can see.
        wake_all(&subs);
        loop {
            match listener.try_recv().await {
                Ok(Some(n)) => wake_kind(&subs, n.payload()),
                // The connection dropped and sqlx re-established it (and re-LISTENed): messages may have been lost.
                Ok(None) => {
                    tracing::warn!("job listener reconnected");
                    metrics::global().count("queue.listener_reconnects", 1, &[]);
                    wake_all(&subs);
                }
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "job listener failed; reconnecting");
                    metrics::global().count("queue.listener_reconnects", 1, &[]);
                    // A connection that held for a while starts the backoff over; one that keeps dropping backs off up to 30 s.
                    if up_since.elapsed() > Duration::from_secs(60) {
                        backoff = Duration::from_millis(500);
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                    wake_all(&subs);
                    break;
                }
            }
        }
    }
}

async fn connect_listener(url: &str) -> Result<PgListener> {
    let mut l = PgListener::connect(url).await?;
    l.listen(NOTIFY_CHANNEL).await?;
    Ok(l)
}

/// Unfinished (and failed) job counts per kind and state, for the queue gauges.
#[derive(Debug, Clone, PartialEq)]
pub struct QueueStats {
    pub kind: String,
    pub queued: i64,
    pub running: i64,
    pub failed: i64,
    /// Seconds the oldest *runnable* queued job has been waiting (0 when none; delayed retries do not count).
    pub oldest_queued_age_secs: f64,
}

pub async fn queue_stats(pool: &PgPool) -> Result<Vec<QueueStats>> {
    let rows: Vec<(String, i64, i64, i64, f64)> = sqlx::query_as(
        "SELECT kind,
                count(*) FILTER (WHERE state = 'queued'),
                count(*) FILTER (WHERE state = 'running'),
                count(*) FILTER (WHERE state = 'failed'),
                coalesce(extract(epoch FROM now() - min(run_after) FILTER (WHERE state = 'queued' AND run_after <= now())), 0)::float8
         FROM jobs WHERE state <> 'done' GROUP BY kind ORDER BY kind",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(kind, queued, running, failed, oldest)| QueueStats {
            kind,
            queued,
            running,
            failed,
            oldest_queued_age_secs: oldest.max(0.0),
        })
        .collect())
}

/// Seconds the queue has had runnable work and made no progress: the lesser of "how long the oldest runnable job
/// has waited" and "how long since any job finished successfully". 0 when nothing is waiting. A healthy busy
/// queue stays near 0; a dead or wedged worker makes it grow, which is what the "no jobs completed" monitor watches.
pub async fn stalled_seconds(pool: &PgPool) -> Result<f64> {
    let secs: Option<f64> = sqlx::query_scalar(
        "SELECT CASE WHEN w.oldest IS NULL THEN 0
                     ELSE least(w.oldest, coalesce(d.last_done, w.oldest)) END::float8
         FROM (SELECT extract(epoch FROM now() - min(run_after)) AS oldest
               FROM jobs WHERE state = 'queued' AND attempts < $1 AND run_after <= now()) w,
              (SELECT extract(epoch FROM now() - max(finished_at)) AS last_done
               FROM jobs WHERE state = 'done') d",
    )
    .bind(MAX_ATTEMPTS)
    .fetch_one(pool)
    .await?;
    Ok(secs.unwrap_or(0.0).max(0.0))
}
