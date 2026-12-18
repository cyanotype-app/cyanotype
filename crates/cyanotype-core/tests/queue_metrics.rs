//! Queue metrics: what the claim and the wait report to DogStatsD, and the grouped query behind the queue gauges. Its own test binary,
//! because the metrics sender is process-wide. Needs a real Postgres: set `DATABASE_URL` (the role must be
//! able to CREATE DATABASE). Each test migrates a fresh throwaway database; without
//! `DATABASE_URL` the tests return early.
use std::{
    net::UdpSocket,
    sync::OnceLock,
    time::{Duration, Instant},
};

use cyanotype_core::{db, jobs, metrics};
use sqlx::{Connection, Executor, PgConnection, PgPool};
use uuid::Uuid;

struct TestDb {
    pool: PgPool,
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
        Some(Self { pool, admin_url, name })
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

/// Points the process-wide metrics at a local UDP socket (once) and returns it.
fn capture() -> &'static UdpSocket {
    static SOCKET: OnceLock<UdpSocket> = OnceLock::new();
    SOCKET.get_or_init(|| {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        // SAFETY: set before anything reads the environment, from the only test that calls this first (OnceLock).
        unsafe { std::env::set_var("DOGSTATSD_URL", format!("udp://{}", socket.local_addr().unwrap())) };
        metrics::init("cyanotype-test");
        socket
    })
}

/// Datagrams until `done` is satisfied by the lines seen so far (or 10 s pass): every metric line, split.
fn lines_until(socket: &UdpSocket, done: impl Fn(&[String]) -> bool) -> Vec<String> {
    socket.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    let mut all = Vec::new();
    let mut buf = [0u8; 8192];
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !done(&all) {
        if let Ok(n) = socket.recv(&mut buf) {
            all.extend(String::from_utf8_lossy(&buf[..n]).lines().map(str::to_string));
        }
    }
    all
}

/// The value of the first line named `name` that carries every `tag`.
fn value_of(lines: &[String], name: &str, tags: &[&str]) -> Option<f64> {
    lines.iter().find_map(|l| {
        let (head, rest) = l.split_once(':')?;
        (head == format!("cyanotype.{name}") && tags.iter().all(|t| l.contains(t)))
            .then(|| rest.split('|').next()?.parse().ok())?
    })
}

#[tokio::test]
async fn a_claim_reports_how_long_the_job_waited_by_kind_and_class_and_the_wait_reports_why_it_woke() {
    let Some(t) = TestDb::new().await else { return };
    let socket = capture();
    let asset = make_asset(&t.pool).await;
    jobs::enqueue(&t.pool, jobs::KIND_METADATA, asset, 1).await.unwrap();
    jobs::enqueue_with_priority(&t.pool, jobs::KIND_EMBED, asset, 1, jobs::PRIORITY_BACKFILL)
        .await
        .unwrap();
    jobs::enqueue(&t.pool, jobs::KIND_THUMBNAIL, asset, 1).await.unwrap();
    sqlx::query("UPDATE jobs SET run_after = now() - interval '5 seconds' WHERE kind = 'metadata'")
        .execute(&t.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET run_after = now() - interval '600 seconds' WHERE kind = 'embed'")
        .execute(&t.pool)
        .await
        .unwrap();
    // A job whose worker died: reclaimed, but it was never waiting, so it adds no sample.
    sqlx::query("UPDATE jobs SET state = 'running', locked_at = now() - interval '1 hour' WHERE kind = 'thumbnail'")
        .execute(&t.pool)
        .await
        .unwrap();
    assert_eq!(
        jobs::claim(&t.pool, jobs::KIND_METADATA)
            .await
            .unwrap()
            .unwrap()
            .attempts,
        1
    );
    assert_eq!(jobs::claim_batch(&t.pool, jobs::KIND_EMBED, 8).await.unwrap().len(), 1);
    assert_eq!(
        jobs::claim(&t.pool, jobs::KIND_THUMBNAIL)
            .await
            .unwrap()
            .unwrap()
            .attempts,
        1
    );
    // The wait that follows an idle loop: the fallback.
    let w = jobs::wait_for_work(
        &t.pool,
        &jobs::JobWaker::inert(),
        &[jobs::KIND_PAIR],
        Duration::from_millis(100),
    )
    .await;
    assert_eq!(w, jobs::Wake::Poll);

    let lines = lines_until(socket, |l| {
        value_of(l, "queue.wakeups", &["source:poll"]).is_some()
            && value_of(l, "jobs.queue_wait", &["kind:embed"]).is_some()
            && value_of(l, "jobs.queue_wait", &["kind:metadata"]).is_some()
    });
    let normal = value_of(&lines, "jobs.queue_wait", &["kind:metadata", "class:normal"]).expect("metadata wait");
    assert!((5000.0..15000.0).contains(&normal), "{normal} ms");
    let backfill = value_of(&lines, "jobs.queue_wait", &["kind:embed", "class:backfill"]).expect("embed wait");
    assert!((600_000.0..700_000.0).contains(&backfill), "{backfill} ms");
    assert!(
        value_of(&lines, "jobs.queue_wait", &["kind:thumbnail"]).is_none(),
        "a reclaimed job has no wait: {lines:?}"
    );
    assert_eq!(
        value_of(&lines, "queue.wakeups", &["loop:inert", "source:poll"]),
        Some(1.0)
    );
    t.teardown().await;
}

/// The grouped query behind the queue gauges, on a seeded queue: every kind and state, delayed jobs out of the age, done jobs out of everything.
#[tokio::test]
async fn queue_stats_on_a_seeded_queue() {
    let Some(t) = TestDb::new().await else { return };
    let mut assets = Vec::new();
    for _ in 0..12 {
        assets.push(make_asset(&t.pool).await);
    }
    // (kind, state, run_after offset, how many)
    let seed: &[(&str, &str, &str, usize)] = &[
        ("metadata", "queued", "-30 seconds", 3),
        ("metadata", "running", "-1 minute", 2),
        ("metadata", "done", "-1 hour", 5),
        ("embed", "queued", "-20 minutes", 4),
        ("embed", "queued", "+10 minutes", 2),
        ("embed", "failed", "-2 hours", 1),
    ];
    let mut next = 0;
    let mut version = 1;
    for (kind, state, offset, n) in seed {
        for _ in 0..*n {
            sqlx::query(&format!(
                "INSERT INTO jobs (kind, asset_id, version, state, run_after) VALUES ($1, $2, $3, $4, now() + interval '{offset}')"
            ))
            .bind(kind)
            .bind(assets[next % assets.len()])
            .bind(version)
            .bind(state)
            .execute(&t.pool)
            .await
            .unwrap();
            next += 1;
            version += 1;
        }
    }
    let stats = jobs::queue_stats(&t.pool).await.unwrap();
    let by = |k: &str| {
        stats
            .iter()
            .find(|s| s.kind == k)
            .unwrap_or_else(|| panic!("no row for {k}: {stats:?}"))
    };
    let (m, e) = (by("metadata"), by("embed"));
    assert_eq!((m.queued, m.running, m.failed), (3, 2, 0));
    assert!(
        (29.0..60.0).contains(&m.oldest_queued_age_secs),
        "{}",
        m.oldest_queued_age_secs
    );
    assert_eq!(
        (e.queued, e.running, e.failed),
        (6, 0, 1),
        "delayed retries count as queued"
    );
    assert!(
        (1199.0..1260.0).contains(&e.oldest_queued_age_secs),
        "the delayed ones are not 'waiting': {}",
        e.oldest_queued_age_secs
    );
    assert_eq!(
        stats.len(),
        2,
        "kinds with only done jobs, or none, have no row: {stats:?}"
    );
    t.teardown().await;
}
