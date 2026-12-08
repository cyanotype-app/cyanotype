//! Job queue integration tests. Need a real Postgres: set `DATABASE_URL` (the role must be
//! able to CREATE DATABASE). Each test migrates a fresh throwaway database; without
//! `DATABASE_URL` the tests return early.
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use cyanotype_core::{db, jobs};
use sqlx::{Connection, Executor, PgConnection, PgPool};
use uuid::Uuid;

struct TestDb {
    pool: PgPool,
    url: String,
    admin_url: String,
    name: String,
}

impl TestDb {
    async fn new() -> Option<Self> {
        let admin_url = std::env::var("DATABASE_URL").ok().filter(|v| !v.is_empty())?;
        let name = format!("cyanotype_test_{}", Uuid::new_v4().simple());
        let mut admin = PgConnection::connect(&admin_url).await.unwrap();
        admin.execute(format!("CREATE DATABASE {name}").as_str()).await.unwrap();
        let (base, _) = admin_url.rsplit_once('/').unwrap();
        let url = format!("{base}/{name}");
        let pool = db::connect(&url).await.unwrap();
        db::migrate(&pool).await.unwrap();
        Some(Self {
            pool,
            url,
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
}

async fn make_asset(pool: &PgPool) -> Uuid {
    let (user,): (Uuid,) = sqlx::query_as("INSERT INTO users (email, password_hash) VALUES ($1, 'x') RETURNING id")
        .bind(format!("{}@example.com", Uuid::new_v4()))
        .fetch_one(pool)
        .await
        .unwrap();
    let (asset,): (Uuid,) = sqlx::query_as(
        "INSERT INTO assets (owner_id, sha256, original_key, original_name, content_type, size_bytes)
         VALUES ($1, $2, 'k', 'a.jpg', 'image/jpeg', 1) RETURNING id",
    )
    .bind(user)
    .bind(Uuid::new_v4().as_bytes().repeat(2))
    .fetch_one(pool)
    .await
    .unwrap();
    asset
}

async fn state(pool: &PgPool, id: i64) -> (String, i32) {
    sqlx::query_as("SELECT state, attempts FROM jobs WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn enqueue_is_idempotent_and_claim_is_exclusive() {
    let Some(t) = TestDb::new().await else { return };
    let asset = make_asset(&t.pool).await;
    jobs::enqueue(&t.pool, jobs::KIND_METADATA, asset, 1).await.unwrap();
    jobs::enqueue(&t.pool, jobs::KIND_METADATA, asset, 1).await.unwrap();
    let (n,): (i64,) = sqlx::query_as("SELECT count(*) FROM jobs")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert_eq!(n, 1);

    let job = jobs::claim(&t.pool, jobs::KIND_METADATA).await.unwrap().unwrap();
    assert_eq!(job.attempts, 1);
    assert!(jobs::claim(&t.pool, jobs::KIND_METADATA).await.unwrap().is_none());
    assert!(jobs::claim(&t.pool, jobs::KIND_THUMBNAIL).await.unwrap().is_none());
    jobs::complete(&t.pool, job.id).await.unwrap();
    assert_eq!(state(&t.pool, job.id).await.0, "done");
    assert!(jobs::claim(&t.pool, jobs::KIND_METADATA).await.unwrap().is_none());
    t.teardown().await;
}

#[tokio::test]
async fn always_failing_job_ends_failed_and_is_not_claimable() {
    let Some(t) = TestDb::new().await else { return };
    let asset = make_asset(&t.pool).await;
    jobs::enqueue(&t.pool, jobs::KIND_THUMBNAIL, asset, 1).await.unwrap();

    let mut id = 0;
    for attempt in 1..=jobs::MAX_ATTEMPTS {
        // Skip the backoff delay.
        sqlx::query("UPDATE jobs SET run_after = now()")
            .execute(&t.pool)
            .await
            .unwrap();
        let job = jobs::claim(&t.pool, jobs::KIND_THUMBNAIL)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("attempt {attempt} should be claimable"));
        assert_eq!(job.attempts, attempt);
        id = job.id;
        jobs::fail(&t.pool, &job, "boom").await.unwrap();
        let (st, _) = state(&t.pool, id).await;
        assert_eq!(
            st,
            if attempt == jobs::MAX_ATTEMPTS {
                "failed"
            } else {
                "queued"
            }
        );
    }
    sqlx::query("UPDATE jobs SET run_after = now()")
        .execute(&t.pool)
        .await
        .unwrap();
    assert!(jobs::claim(&t.pool, jobs::KIND_THUMBNAIL).await.unwrap().is_none());
    assert_eq!(state(&t.pool, id).await, ("failed".into(), jobs::MAX_ATTEMPTS));
    t.teardown().await;
}

#[tokio::test]
async fn failure_backs_off() {
    let Some(t) = TestDb::new().await else { return };
    let asset = make_asset(&t.pool).await;
    jobs::enqueue(&t.pool, jobs::KIND_METADATA, asset, 1).await.unwrap();
    let job = jobs::claim(&t.pool, jobs::KIND_METADATA).await.unwrap().unwrap();
    jobs::fail(&t.pool, &job, "boom").await.unwrap();
    // Requeued but not yet due.
    assert!(jobs::claim(&t.pool, jobs::KIND_METADATA).await.unwrap().is_none());
    assert_eq!(state(&t.pool, job.id).await.0, "queued");
    t.teardown().await;
}

#[tokio::test]
async fn stale_running_jobs_are_reclaimed_then_reaped() {
    let Some(t) = TestDb::new().await else { return };
    let asset = make_asset(&t.pool).await;
    jobs::enqueue(&t.pool, jobs::KIND_METADATA, asset, 1).await.unwrap();
    let job = jobs::claim(&t.pool, jobs::KIND_METADATA).await.unwrap().unwrap();

    // Fresh lock: not reclaimable.
    assert!(jobs::claim(&t.pool, jobs::KIND_METADATA).await.unwrap().is_none());

    // Worker "dies": lock goes stale, job is reclaimed with attempts incremented.
    sqlx::query("UPDATE jobs SET locked_at = now() - interval '1 hour'")
        .execute(&t.pool)
        .await
        .unwrap();
    let again = jobs::claim(&t.pool, jobs::KIND_METADATA).await.unwrap().unwrap();
    assert_eq!((again.id, again.attempts), (job.id, 2));

    // Dies on the final attempt: must end up failed instead of stuck in 'running'.
    sqlx::query("UPDATE jobs SET attempts = $1, locked_at = now() - interval '1 hour'")
        .bind(jobs::MAX_ATTEMPTS)
        .execute(&t.pool)
        .await
        .unwrap();
    assert!(jobs::claim(&t.pool, jobs::KIND_METADATA).await.unwrap().is_none());
    assert_eq!(state(&t.pool, job.id).await.0, "failed");
    t.teardown().await;
}

#[tokio::test]
async fn permanent_failure_is_not_retried() {
    let Some(t) = TestDb::new().await else { return };
    let asset = make_asset(&t.pool).await;
    jobs::enqueue(&t.pool, jobs::KIND_METADATA, asset, 1).await.unwrap();
    let job = jobs::claim(&t.pool, jobs::KIND_METADATA).await.unwrap().unwrap();
    jobs::fail_permanent(&t.pool, job.id, "corrupt").await.unwrap();
    assert_eq!(state(&t.pool, job.id).await, ("failed".into(), 1));
    sqlx::query("UPDATE jobs SET run_after = now()")
        .execute(&t.pool)
        .await
        .unwrap();
    assert!(jobs::claim(&t.pool, jobs::KIND_METADATA).await.unwrap().is_none());
    t.teardown().await;
}

const KINDS: &[&str] = &[jobs::KIND_METADATA, jobs::KIND_THUMBNAIL, jobs::KIND_PAIR];

/// Wait for the waker, failing the test if it takes longer than `within`. Returns how long it took.
async fn expect_wake(waker: &jobs::JobWaker, within: Duration) -> Duration {
    let start = Instant::now();
    tokio::time::timeout(within, waker.woken())
        .await
        .unwrap_or_else(|_| panic!("no wake-up within {within:?}"));
    start.elapsed()
}

/// A listening waker that has finished connecting (it signals once on connect), with that signal consumed.
async fn ready_waker(url: &str) -> jobs::JobWaker {
    let (_, waker) = ready_hub(url, &[]).await;
    waker
}

/// A hub and a waker on it for `kinds` (all when empty), connected, with the connect signal consumed.
async fn ready_hub(url: &str, kinds: &[&str]) -> (jobs::JobHub, jobs::JobWaker) {
    let hub = jobs::JobHub::spawn(url);
    let waker = hub.waker("test", kinds);
    expect_wake(&waker, Duration::from_secs(10)).await;
    (hub, waker)
}

/// How many sessions of this database are sitting in LISTEN.
async fn listeners(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND pid <> pg_backend_pid() AND query LIKE 'LISTEN%'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn notify_wakes_a_listening_worker_quickly_for_every_enqueue_path() {
    let Some(t) = TestDb::new().await else { return };
    let asset = make_asset(&t.pool).await;
    let waker = ready_waker(&t.url).await;

    // Plain enqueue (upload complete, pairing hand-off, reindex --rethumb all go through this INSERT).
    let wait = tokio::spawn({
        let w = waker.clone();
        async move { expect_wake(&w, Duration::from_secs(1)).await }
    });
    jobs::enqueue(&t.pool, jobs::KIND_METADATA, asset, 1).await.unwrap();
    let took = wait.await.unwrap();
    assert!(took < Duration::from_secs(1), "woke in {took:?}");

    // Ad-hoc SQL insert (a migration backfill, a manual requeue): the trigger catches it too.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let _ = tokio::time::timeout(Duration::from_millis(50), waker.woken()).await; // drain
    sqlx::query("INSERT INTO jobs (kind, asset_id) VALUES ('pair', $1)")
        .bind(asset)
        .execute(&t.pool)
        .await
        .unwrap();
    expect_wake(&waker, Duration::from_secs(1)).await;

    // A failed job coming back via the retry endpoint's UPDATE.
    let _ = tokio::time::timeout(Duration::from_millis(50), waker.woken()).await;
    sqlx::query("UPDATE jobs SET state = 'failed' WHERE kind = 'pair'")
        .execute(&t.pool)
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(300), waker.woken())
            .await
            .is_err(),
        "moving a job to failed must not wake workers"
    );
    sqlx::query("UPDATE jobs SET state = 'queued', attempts = 0, run_after = now() WHERE kind = 'pair'")
        .execute(&t.pool)
        .await
        .unwrap();
    expect_wake(&waker, Duration::from_secs(1)).await;

    // The worker's own claim/complete transitions do not wake anyone.
    let _ = tokio::time::timeout(Duration::from_millis(50), waker.woken()).await;
    let job = jobs::claim(&t.pool, jobs::KIND_PAIR).await.unwrap().unwrap();
    jobs::complete(&t.pool, job.id).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(300), waker.woken())
            .await
            .is_err()
    );
    t.teardown().await;
}

#[tokio::test]
async fn a_notification_is_only_delivered_after_the_enqueuing_transaction_commits() {
    let Some(t) = TestDb::new().await else { return };
    let asset = make_asset(&t.pool).await;
    let waker = ready_waker(&t.url).await;
    let mut tx = t.pool.begin().await.unwrap();
    jobs::enqueue(&mut *tx, jobs::KIND_THUMBNAIL, asset, 1).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(300), waker.woken())
            .await
            .is_err()
    );
    tx.commit().await.unwrap();
    expect_wake(&waker, Duration::from_secs(1)).await;
    t.teardown().await;
}

#[tokio::test]
async fn wait_for_work_returns_on_notify_on_a_due_retry_and_on_the_fallback() {
    let Some(t) = TestDb::new().await else { return };
    let asset = make_asset(&t.pool).await;
    let waker = ready_waker(&t.url).await;

    // Notify: far-away fallback, returns as soon as a job is queued.
    let waiter = tokio::spawn({
        let (pool, waker) = (t.pool.clone(), waker.clone());
        async move {
            let start = Instant::now();
            jobs::wait_for_work(&pool, &waker, KINDS, Duration::from_secs(30)).await;
            start.elapsed()
        }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    jobs::enqueue(&t.pool, jobs::KIND_METADATA, asset, 1).await.unwrap();
    assert!(waiter.await.unwrap() < Duration::from_secs(1));
    let job = jobs::claim(&t.pool, jobs::KIND_METADATA).await.unwrap().unwrap();

    // Delayed retry: the failure requeues with a backoff. Shorten it to ~1.5 s; the wait must end when it is due,
    // not at the 30 s fallback. (The requeue itself notifies once; the first wake finds nothing due and we wait again.)
    jobs::fail(&t.pool, &job, "boom").await.unwrap();
    sqlx::query("UPDATE jobs SET run_after = now() + interval '1500 milliseconds' WHERE id = $1")
        .bind(job.id)
        .execute(&t.pool)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = tokio::time::timeout(Duration::from_millis(50), waker.woken()).await; // drain the requeue notifications
    let started = Instant::now();
    loop {
        jobs::wait_for_work(&t.pool, &waker, KINDS, Duration::from_secs(30)).await;
        if jobs::claim(&t.pool, jobs::KIND_METADATA).await.unwrap().is_some() {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(5), "retry was never picked up");
    }
    let took = started.elapsed();
    assert!(
        took >= Duration::from_millis(1200),
        "claimed before it was due: {took:?}"
    );
    assert!(took < Duration::from_secs(4), "slept past the due time: {took:?}");

    // Fallback poll still works with no listener at all (an inert waker): a job that is already claimable is
    // found within the fallback interval.
    let inert = jobs::JobWaker::inert();
    let start = Instant::now();
    jobs::wait_for_work(&t.pool, &inert, KINDS, Duration::from_millis(400)).await;
    let took = start.elapsed();
    assert!(
        took >= Duration::from_millis(350) && took < Duration::from_secs(2),
        "{took:?}"
    );
    t.teardown().await;
}

#[tokio::test]
async fn next_due_in_reports_the_earliest_delayed_job_only() {
    let Some(t) = TestDb::new().await else { return };
    assert_eq!(jobs::next_due_in(&t.pool, KINDS).await.unwrap(), None);
    let asset = make_asset(&t.pool).await;
    jobs::enqueue(&t.pool, jobs::KIND_METADATA, asset, 1).await.unwrap();
    assert_eq!(
        jobs::next_due_in(&t.pool, KINDS).await.unwrap(),
        None,
        "a runnable job is not 'delayed'"
    );
    sqlx::query("UPDATE jobs SET run_after = now() + interval '40 seconds'")
        .execute(&t.pool)
        .await
        .unwrap();
    let d = jobs::next_due_in(&t.pool, KINDS).await.unwrap().unwrap();
    assert!(d > Duration::from_secs(30) && d <= Duration::from_secs(40), "{d:?}");
    assert_eq!(jobs::next_due_in(&t.pool, &[jobs::KIND_THUMBNAIL]).await.unwrap(), None);
    t.teardown().await;
}

#[tokio::test]
async fn the_listener_reconnects_after_its_connection_is_killed() {
    let Some(t) = TestDb::new().await else { return };
    let asset = make_asset(&t.pool).await;
    let waker = ready_waker(&t.url).await;

    // Kill the backend holding our LISTEN (the only session whose last statement is LISTEN).
    let (killed,): (i64,) = sqlx::query_as(
        "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity
         WHERE datname = current_database() AND pid <> pg_backend_pid() AND query LIKE 'LISTEN%'",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(killed, 1, "exactly one listening session");

    // Losing the connection means missed notifications are possible, so the waker signals a wake-up on reconnect.
    expect_wake(&waker, Duration::from_secs(10)).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let _ = tokio::time::timeout(Duration::from_millis(100), waker.woken()).await; // drain extra signals

    // And it is listening again: a new job wakes it promptly.
    jobs::enqueue(&t.pool, jobs::KIND_METADATA, asset, 1).await.unwrap();
    let took = expect_wake(&waker, Duration::from_secs(2)).await;
    assert!(took < Duration::from_secs(1), "{took:?}");
    t.teardown().await;
}

#[tokio::test]
async fn the_listener_does_not_use_the_application_pool() {
    let Some(t) = TestDb::new().await else { return };
    let (before,): (i64,) = sqlx::query_as("SELECT count(*) FROM pg_stat_activity WHERE datname = current_database()")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    let _waker = ready_waker(&t.url).await;
    // One extra dedicated session; the pool itself is untouched (its size and idle count do not change).
    let (after,): (i64,) = sqlx::query_as("SELECT count(*) FROM pg_stat_activity WHERE datname = current_database()")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert_eq!(after, before + 1);
    assert!(t.pool.size() <= 10);
    t.teardown().await;
}

#[tokio::test]
async fn a_notification_wakes_only_the_loops_that_handle_its_kind() {
    let Some(t) = TestDb::new().await else { return };
    let asset = make_asset(&t.pool).await;
    let (hub, embed) = ready_hub(&t.url, &[jobs::KIND_EMBED]).await;
    let foreground = hub.waker("foreground", KINDS);
    let everything = hub.waker("everything", &[]);
    tokio::time::sleep(Duration::from_millis(200)).await;
    for w in [&foreground, &everything] {
        let _ = tokio::time::timeout(Duration::from_millis(50), w.woken()).await; // the connect signal, if they saw it
    }
    let quiet = |w: &jobs::JobWaker| {
        let w = w.clone();
        async move {
            tokio::time::timeout(Duration::from_millis(400), w.woken())
                .await
                .is_err()
        }
    };

    jobs::enqueue(&t.pool, jobs::KIND_METADATA, asset, 1).await.unwrap();
    expect_wake(&foreground, Duration::from_secs(2)).await;
    expect_wake(&everything, Duration::from_secs(2)).await;
    assert!(quiet(&embed).await, "a metadata job must not wake the embed loop");

    jobs::enqueue(&t.pool, jobs::KIND_EMBED, asset, 1).await.unwrap();
    expect_wake(&embed, Duration::from_secs(2)).await;
    expect_wake(&everything, Duration::from_secs(2)).await;
    assert!(
        quiet(&foreground).await,
        "an embed job must not wake the foreground loop"
    );
    t.teardown().await;
}

#[tokio::test]
async fn every_loop_shares_one_listening_connection() {
    let Some(t) = TestDb::new().await else { return };
    let before = listeners(&t.pool).await;
    let (hub, first) = ready_hub(&t.url, &[jobs::KIND_EMBED]).await;
    let others: Vec<_> = (0..5).map(|_| hub.waker("loop", &[jobs::KIND_OCR])).collect();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(listeners(&t.pool).await, before + 1, "six wakers, one LISTEN session");
    drop((first, others));
    t.teardown().await;
}

#[tokio::test]
async fn a_burst_of_enqueues_leaves_a_busy_loop_a_handful_of_wakeups() {
    let Some(t) = TestDb::new().await else { return };
    let (hub, waker) = ready_hub(&t.url, &[jobs::KIND_METADATA]).await;
    let other = hub.waker("other", &[jobs::KIND_OCR]);
    // A loop that takes 40 ms to work through what it finds, counting how often it is woken.
    let wakes = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let consumer = tokio::spawn({
        let (wakes, stop) = (wakes.clone(), stop.clone());
        async move {
            while !stop.load(Ordering::Relaxed) {
                if tokio::time::timeout(Duration::from_millis(100), waker.woken())
                    .await
                    .is_ok()
                {
                    wakes.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            }
        }
    });
    // 400 separate transactions (an upload of 400 photos: each commit notifies), as fast as they go.
    let mut assets = Vec::new();
    for _ in 0..400 {
        assets.push(make_asset(&t.pool).await);
    }
    let started = Instant::now();
    for a in &assets {
        jobs::enqueue(&t.pool, jobs::KIND_METADATA, *a, 1).await.unwrap();
    }
    let burst = started.elapsed();
    tokio::time::sleep(Duration::from_millis(500)).await;
    stop.store(true, Ordering::Relaxed);
    consumer.await.unwrap();
    let n = wakes.load(Ordering::Relaxed);
    // At most one wake-up per 40 ms of work, plus the one that started it: far below one per commit.
    let ceiling = (burst.as_millis() / 40) as usize + 3;
    assert!(
        n >= 1 && n <= ceiling,
        "{n} wake-ups for 400 commits over {burst:?} (ceiling {ceiling})"
    );
    assert!(n < 100, "{n}");
    // The OCR loop heard none of it (no thundering herd across loops).
    assert!(
        tokio::time::timeout(Duration::from_millis(100), other.woken())
            .await
            .is_err()
    );
    t.teardown().await;
}

#[tokio::test]
async fn wait_for_work_says_why_it_returned() {
    let Some(t) = TestDb::new().await else { return };
    let asset = make_asset(&t.pool).await;
    let (_hub, waker) = ready_hub(&t.url, KINDS).await;
    // Nothing queued, no notification: the fallback.
    assert_eq!(
        jobs::wait_for_work(&t.pool, &waker, KINDS, Duration::from_millis(300)).await,
        jobs::Wake::Poll
    );
    // A delayed job due before the fallback: the retry timer.
    jobs::enqueue(&t.pool, jobs::KIND_METADATA, asset, 1).await.unwrap();
    sqlx::query("UPDATE jobs SET run_after = now() + interval '600 milliseconds'")
        .execute(&t.pool)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let _ = tokio::time::timeout(Duration::from_millis(50), waker.woken()).await; // the notifications of the two statements above
    assert_eq!(
        jobs::wait_for_work(&t.pool, &waker, KINDS, Duration::from_secs(30)).await,
        jobs::Wake::Due
    );
    // A notification: the wake-up.
    let waiter = tokio::spawn({
        let (pool, waker) = (t.pool.clone(), waker.clone());
        async move { jobs::wait_for_work(&pool, &waker, &[jobs::KIND_THUMBNAIL], Duration::from_secs(30)).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    jobs::enqueue(&t.pool, jobs::KIND_THUMBNAIL, asset, 1).await.unwrap();
    assert_eq!(waiter.await.unwrap(), jobs::Wake::Notify);
    t.teardown().await;
}

/// The worker's loop in miniature: claim, and when there is nothing, wait for work.
async fn mini_worker(
    pool: PgPool,
    waker: jobs::JobWaker,
    poll: Duration,
    got: tokio::sync::mpsc::UnboundedSender<(i64, Instant)>,
) {
    loop {
        match jobs::claim(&pool, jobs::KIND_METADATA).await.unwrap() {
            Some(job) => {
                let _ = got.send((job.id, Instant::now()));
                jobs::complete(&pool, job.id).await.unwrap();
            }
            None => {
                jobs::wait_for_work(&pool, &waker, &[jobs::KIND_METADATA], poll).await;
            }
        }
    }
}

/// Enqueue `n` jobs at spaced, uneven moments while the mini worker idles; the time from each commit to its claim.
async fn enqueue_to_start(t: &TestDb, waker: jobs::JobWaker, poll: Duration, n: usize) -> Vec<Duration> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let worker = tokio::spawn(mini_worker(t.pool.clone(), waker, poll, tx));
    tokio::time::sleep(Duration::from_millis(300)).await; // idle
    let mut out = Vec::new();
    for i in 0..n {
        let asset = make_asset(&t.pool).await;
        tokio::time::sleep(Duration::from_millis(37 * (1 + (i as u64 * 7) % 11))).await;
        let committed = Instant::now();
        jobs::enqueue(&t.pool, jobs::KIND_METADATA, asset, 1).await.unwrap();
        let (_, started) = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("the job was never started")
            .unwrap();
        out.push(started.duration_since(committed));
    }
    worker.abort();
    out
}

#[tokio::test]
async fn an_idle_worker_starts_a_new_job_far_inside_its_poll_interval() {
    let Some(t) = TestDb::new().await else { return };
    let (_hub, waker) = ready_hub(&t.url, &[jobs::KIND_METADATA]).await;
    // A 30 s poll (the production fallback): only a notification can explain a start within the generous bound.
    let waits = enqueue_to_start(&t, waker, Duration::from_secs(30), 8).await;
    let worst = waits.iter().max().unwrap();
    assert!(*worst < Duration::from_secs(3), "slowest start {worst:?} of {waits:?}");
    t.teardown().await;
}

#[tokio::test]
async fn polling_alone_still_finds_new_jobs_within_its_interval() {
    let Some(t) = TestDb::new().await else { return };
    // No listener (inert waker): the safety net on a 1 s poll.
    let waits = enqueue_to_start(&t, jobs::JobWaker::inert(), Duration::from_secs(1), 4).await;
    let worst = waits.iter().max().unwrap();
    assert!(*worst < Duration::from_secs(4), "slowest start {worst:?} of {waits:?}");
    t.teardown().await;
}

/// `cargo test -p cyanotype-core --test jobs enqueue_to_start_latency -- --ignored --nocapture`: the numbers in docs/observability.md.
#[tokio::test]
#[ignore]
async fn enqueue_to_start_latency() {
    let Some(t) = TestDb::new().await else { return };
    let report = |name: &str, mut v: Vec<Duration>| {
        v.sort();
        let ms = |d: &Duration| d.as_secs_f64() * 1000.0;
        let pct = |p: f64| ms(&v[((v.len() as f64 - 1.0) * p).round() as usize]);
        println!(
            "{name:<28} n={:<3} min {:>7.1} ms  p50 {:>7.1} ms  p95 {:>7.1} ms  max {:>7.1} ms",
            v.len(),
            ms(&v[0]),
            pct(0.5),
            pct(0.95),
            ms(v.last().unwrap())
        );
    };
    let polled = enqueue_to_start(&t, jobs::JobWaker::inert(), Duration::from_secs(2), 40).await;
    report("polling only (2 s interval)", polled);
    let (_hub, waker) = ready_hub(&t.url, &[jobs::KIND_METADATA]).await;
    let notified = enqueue_to_start(&t, waker, Duration::from_secs(30), 40).await;
    report("LISTEN/NOTIFY (30 s poll)", notified);
    t.teardown().await;
}

#[tokio::test]
async fn queue_stats_counts_per_kind_and_ignores_delayed_jobs_for_age() {
    let Some(t) = TestDb::new().await else { return };
    let (a, b, c) = (
        make_asset(&t.pool).await,
        make_asset(&t.pool).await,
        make_asset(&t.pool).await,
    );
    for asset in [a, b, c] {
        jobs::enqueue(&t.pool, jobs::KIND_THUMBNAIL, asset, 1).await.unwrap();
    }
    sqlx::query("UPDATE jobs SET run_after = now() - interval '90 seconds' WHERE asset_id = $1")
        .bind(a)
        .execute(&t.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET state = 'running' WHERE asset_id = $1")
        .bind(b)
        .execute(&t.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET state = 'queued', run_after = now() + interval '1 hour' WHERE asset_id = $1")
        .bind(c)
        .execute(&t.pool)
        .await
        .unwrap();
    jobs::enqueue(&t.pool, jobs::KIND_METADATA, a, 1).await.unwrap();
    sqlx::query("UPDATE jobs SET state = 'failed' WHERE kind = 'metadata'")
        .execute(&t.pool)
        .await
        .unwrap();
    let stats = jobs::queue_stats(&t.pool).await.unwrap();
    let thumb = stats.iter().find(|s| s.kind == "thumbnail").unwrap();
    assert_eq!((thumb.queued, thumb.running, thumb.failed), (2, 1, 0));
    assert!(
        thumb.oldest_queued_age_secs >= 89.0 && thumb.oldest_queued_age_secs < 120.0,
        "{}",
        thumb.oldest_queued_age_secs
    );
    let meta = stats.iter().find(|s| s.kind == "metadata").unwrap();
    assert_eq!((meta.queued, meta.running, meta.failed), (0, 0, 1));
    assert_eq!(meta.oldest_queued_age_secs, 0.0);
    t.teardown().await;
}

#[tokio::test]
async fn stalled_seconds_is_zero_when_idle_or_progressing_and_grows_when_wedged() {
    let Some(t) = TestDb::new().await else { return };
    assert_eq!(jobs::stalled_seconds(&t.pool).await.unwrap(), 0.0);
    let (a, b) = (make_asset(&t.pool).await, make_asset(&t.pool).await);
    jobs::enqueue(&t.pool, jobs::KIND_METADATA, a, 1).await.unwrap();
    // Long-idle queue that just received work: not stalled.
    sqlx::query("UPDATE jobs SET state = 'done', finished_at = now() - interval '2 hours'")
        .execute(&t.pool)
        .await
        .unwrap();
    jobs::enqueue(&t.pool, jobs::KIND_THUMBNAIL, b, 1).await.unwrap();
    assert!(jobs::stalled_seconds(&t.pool).await.unwrap() < 5.0);
    // Work has waited 40 minutes and nothing finished for 2 hours: stalled for the shorter, 40 minutes.
    sqlx::query("UPDATE jobs SET run_after = now() - interval '40 minutes' WHERE state = 'queued'")
        .execute(&t.pool)
        .await
        .unwrap();
    let s = jobs::stalled_seconds(&t.pool).await.unwrap();
    assert!((2395.0..2500.0).contains(&s), "{s}");
    // A recent completion means the queue is moving.
    sqlx::query("UPDATE jobs SET finished_at = now() - interval '1 minute' WHERE state = 'done'")
        .execute(&t.pool)
        .await
        .unwrap();
    let s = jobs::stalled_seconds(&t.pool).await.unwrap();
    assert!((55.0..90.0).contains(&s), "{s}");
    t.teardown().await;
}

/// Migration 0010 requeues the thumbnail jobs the worker refused for memory, and only those.
#[tokio::test]
async fn migration_0010_requeues_only_memory_refusals() {
    let Some(db) = TestDb::new().await else { return };
    let asset = make_asset(&db.pool).await;
    let memory =
        "decoding a 14000x7000 image needs about 477 MB, over the worker memory budget (493 MB available to this job)";
    let rows = [
        ("thumbnail", memory),
        (
            "thumbnail",
            "decoding a 9000x9000 image needs about 1000 MB, over the worker memory budget (400 MB available to this job)",
        ),
        (
            "thumbnail",
            "original is 700 MB, which does not fit the worker memory budget of 640 MB",
        ),
        ("thumbnail", "decode image: unexpected EOF"),
        ("metadata", memory), // same words, different job: left alone
    ];
    // One asset can only have one job per kind and version; use separate versions for the thumbnail rows.
    for (i, (kind, err)) in rows.iter().enumerate() {
        sqlx::query(
            "INSERT INTO jobs (kind, asset_id, version, state, attempts, last_error, finished_at)
             VALUES ($1, $2, $3, 'failed', 3, $4, now())",
        )
        .bind(kind)
        .bind(asset)
        .bind(i as i32 + 1)
        .bind(err)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let done: (i64,) = sqlx::query_as("SELECT count(*) FROM jobs")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(done.0, 5);

    let sql = include_str!("../migrations/0010_requeue_memory_refusals.sql");
    let state = || async {
        sqlx::query_as::<_, (i32, String, i32, Option<String>)>(
            "SELECT version, state, attempts, last_error FROM jobs ORDER BY version",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap()
    };
    sqlx::raw_sql(sql).execute(&db.pool).await.unwrap();
    let after = state().await;
    assert_eq!(
        after.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(),
        ["queued", "queued", "failed", "failed", "failed"]
    );
    assert_eq!(after[0].2, 0, "a fresh set of attempts");
    assert_eq!(after[0].3, None);
    assert!(
        after[2].3.as_deref().unwrap().starts_with("original is"),
        "other errors are kept"
    );

    // Idempotent: a second run changes nothing.
    sqlx::raw_sql(sql).execute(&db.pool).await.unwrap();
    assert_eq!(state().await, after);
    db.teardown().await;
}

/// Insert a group `(first_version, n, priority, age_secs, stale)` of jobs of `kind` for one photo (versions ascending), directly, so state, age and priority can be chosen.
/// `age_secs` is how long ago `run_after` was; `stale` makes it a running job whose worker died an hour ago (attempts 1).
async fn seed(pool: &PgPool, asset: Uuid, kind: &str, group: (i32, i32, i16, i64, bool)) {
    let (first_version, n, priority, age_secs, stale) = group;
    sqlx::query(
        "INSERT INTO jobs (kind, asset_id, version, priority, run_after, state, attempts, locked_at)
         SELECT $1, $2, v, $4, now() - make_interval(secs => $5::float8),
                CASE WHEN $6 THEN 'running' ELSE 'queued' END, CASE WHEN $6 THEN 1 ELSE 0 END,
                CASE WHEN $6 THEN now() - interval '1 hour' END
         FROM generate_series($3::int, $3::int + $7::int - 1) v",
    )
    .bind(kind)
    .bind(asset)
    .bind(first_version)
    .bind(priority)
    .bind(age_secs as f64)
    .bind(stale)
    .bind(n)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn claim_order_is_priority_then_due_then_id_with_stale_jobs_merged_in() {
    let Some(t) = TestDb::new().await else { return };
    let asset = make_asset(&t.pool).await;
    let k = jobs::KIND_EMBED;
    // Each group is (first version, count, priority, age in seconds, stale). Ids ascend in insertion order, so the groups are
    // inserted in an order unrelated to the claim order: a regression in any of the three sort keys changes the sequence.
    seed(&t.pool, asset, k, (100, 3, 10, 500, false)).await; // backfill, old
    seed(&t.pool, asset, k, (200, 3, 0, 50, false)).await; // normal, newer
    seed(&t.pool, asset, k, (300, 3, 0, 900, false)).await; // normal, older: before the group above despite the later ids
    seed(&t.pool, asset, k, (400, 2, 10, 5000, true)).await; // dead worker, backfill, oldest of its priority: first among backfills
    seed(&t.pool, asset, k, (500, 1, 0, 700, true)).await; // dead worker, normal, between the two normal groups
    seed(&t.pool, asset, k, (600, 2, 0, -3600, false)).await; // not due yet
    seed(&t.pool, asset, k, (700, 1, 0, 1000, false)).await; // exhausted attempts: never claimed
    sqlx::query("UPDATE jobs SET attempts = $1 WHERE version = 700")
        .bind(jobs::MAX_ATTEMPTS)
        .execute(&t.pool)
        .await
        .unwrap();
    seed(&t.pool, asset, jobs::KIND_OCR, (1, 2, 0, 9999, false)).await; // another kind

    // The sequence the old single-OR query produced: the same ORDER BY over everything claimable.
    let expected: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM jobs WHERE kind = $1 AND attempts < $2 AND run_after <= now() AND version <> 700
         ORDER BY priority, run_after, id",
    )
    .bind(k)
    .bind(jobs::MAX_ATTEMPTS)
    .fetch_all(&t.pool)
    .await
    .unwrap();
    assert_eq!(expected.len(), 12);
    let mut got = Vec::new();
    while let Some(j) = jobs::claim(&t.pool, k).await.unwrap() {
        got.push(j.id);
    }
    assert_eq!(got, expected);
    // The stale ones went through the same attempt accounting as any claim: 1 -> 2.
    let attempts: Vec<i32> =
        sqlx::query_scalar("SELECT attempts FROM jobs WHERE kind = $1 AND version IN (400, 401, 500) ORDER BY version")
            .bind(k)
            .fetch_all(&t.pool)
            .await
            .unwrap();
    assert_eq!(attempts, [2, 2, 2]);
    // Nothing else of the kind is left, and the other kind was not touched.
    assert!(jobs::claim(&t.pool, k).await.unwrap().is_none());
    let ocr: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE kind = $1 AND state = 'queued'")
        .bind(jobs::KIND_OCR)
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert_eq!(ocr, 2);
    t.teardown().await;
}

#[tokio::test]
async fn claim_batch_takes_the_best_limit_across_queued_and_stale_and_respects_the_limit() {
    let Some(t) = TestDb::new().await else { return };
    let asset = make_asset(&t.pool).await;
    let k = jobs::KIND_EMBED;
    seed(&t.pool, asset, k, (100, 10, 10, 100, false)).await; // queued backfill
    seed(&t.pool, asset, k, (200, 4, 10, 9000, true)).await; // stale backfill, older than every queued one
    seed(&t.pool, asset, k, (300, 2, 0, 10, false)).await; // queued normal

    // Limit 5: the 2 normal jobs first, then the 3 oldest backfills, which are stale ones.
    let batch = jobs::claim_batch(&t.pool, k, 5).await.unwrap();
    assert_eq!(batch.len(), 5);
    let versions: Vec<i32> = batch.iter().map(|j| j.version).collect();
    assert_eq!(versions.iter().filter(|v| (300..302).contains(*v)).count(), 2);
    assert_eq!(versions.iter().filter(|v| (200..204).contains(*v)).count(), 3);
    assert!(
        batch
            .iter()
            .filter(|j| j.version >= 200 && j.version < 204)
            .all(|j| j.attempts == 2)
    );
    // The surplus rows the stale branch looked at were locked only inside the statement: the next claim sees them.
    let batch = jobs::claim_batch(&t.pool, k, 100).await.unwrap();
    assert_eq!(batch.len(), 1 + 10);
    assert!(jobs::claim_batch(&t.pool, k, 100).await.unwrap().is_empty());
    assert!(jobs::claim_batch(&t.pool, k, 0).await.unwrap().is_empty());
    t.teardown().await;
}

#[tokio::test]
async fn a_stale_job_is_not_starved_by_a_large_queued_backlog_of_its_priority() {
    let Some(t) = TestDb::new().await else { return };
    let asset = make_asset(&t.pool).await;
    let k = jobs::KIND_EMBED;
    seed(&t.pool, asset, k, (1000, 500, 10, 60, false)).await;
    seed(&t.pool, asset, k, (1, 1, 10, 7200, true)).await;
    // Fresh lock: not reclaimable yet (the 10 minute bound), so the queued backlog is served.
    sqlx::query("UPDATE jobs SET locked_at = now() - interval '9 minutes' WHERE version = 1")
        .execute(&t.pool)
        .await
        .unwrap();
    assert_eq!(jobs::claim(&t.pool, k).await.unwrap().unwrap().version, 1000);
    // Past it, the very next claim takes it ahead of the 499 queued jobs (it is older), counted as its second attempt.
    sqlx::query("UPDATE jobs SET locked_at = now() - interval '11 minutes' WHERE version = 1")
        .execute(&t.pool)
        .await
        .unwrap();
    let j = jobs::claim(&t.pool, k).await.unwrap().unwrap();
    assert_eq!((j.version, j.attempts), (1, 2));
    t.teardown().await;
}

#[tokio::test]
async fn concurrent_claimers_never_get_the_same_job() {
    let Some(t) = TestDb::new().await else { return };
    let asset = make_asset(&t.pool).await;
    let k = jobs::KIND_EMBED;
    seed(&t.pool, asset, k, (1, 400, 10, 100, false)).await;
    seed(&t.pool, asset, k, (1000, 20, 0, 100, false)).await;
    seed(&t.pool, asset, k, (2000, 20, 10, 9000, true)).await;
    let mut tasks = Vec::new();
    for w in 0..8 {
        let pool = t.pool.clone();
        tasks.push(tokio::spawn(async move {
            let mut ids = Vec::new();
            loop {
                let b = jobs::claim_batch(&pool, k, 3 + w % 4).await.unwrap();
                if b.is_empty() {
                    break;
                }
                ids.extend(b.into_iter().map(|j| j.id));
            }
            ids
        }));
    }
    let mut all = Vec::new();
    for task in tasks {
        all.extend(task.await.unwrap());
    }
    let total = all.len();
    all.sort_unstable();
    all.dedup();
    assert_eq!(all.len(), total, "a job was claimed twice");
    assert_eq!(total, 440, "every job claimed exactly once");
    t.teardown().await;
}

#[tokio::test]
async fn claim_respects_run_after() {
    let Some(t) = TestDb::new().await else { return };
    let asset = make_asset(&t.pool).await;
    let k = jobs::KIND_EMBED;
    seed(&t.pool, asset, k, (1, 3, 0, -3600, false)).await; // due in an hour
    seed(&t.pool, asset, k, (10, 1, 0, 1, false)).await;
    seed(&t.pool, asset, k, (20, 1, 0, -3600, true)).await; // stale lock but not due: also held back, as before
    let got = jobs::claim_batch(&t.pool, k, 10).await.unwrap();
    assert_eq!(got.iter().map(|j| j.version).collect::<Vec<_>>(), [10]);
    t.teardown().await;
}
