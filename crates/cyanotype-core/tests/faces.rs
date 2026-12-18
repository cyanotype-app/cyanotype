//! Face storage, the `faces` job sweep, progress, the purge cascade and the delete-everything command. Need a real Postgres with
//! pgvector: set `DATABASE_URL` (see `tests/jobs.rs`); without it the tests return early.
use cyanotype_core::{
    db,
    faces::{self, NewFace, VERSION},
    jobs,
};
use sqlx::{Connection, Executor, PgConnection, PgPool};
use uuid::Uuid;

const DIM: usize = faces::SFACE.dim;
const MODEL: &str = faces::SFACE.name;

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
        let pool = db::connect(&format!("{base}/{name}")).await.unwrap();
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

async fn user(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("INSERT INTO users (email, password_hash) VALUES ($1, 'x') RETURNING id")
        .bind(format!("{}@example.com", Uuid::new_v4()))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A photo with a preview (thumbhash set) unless `preview` is false.
async fn asset(pool: &PgPool, owner: Uuid, preview: bool) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO assets (owner_id, sha256, original_key, original_name, content_type, size_bytes, thumbhash)
         VALUES ($1, sha256($2::bytea), 'k', 'p.jpg', 'image/jpeg', 1, CASE WHEN $3 THEN '\\x01'::bytea END) RETURNING id",
    )
    .bind(owner)
    .bind(Uuid::new_v4().as_bytes().to_vec())
    .bind(preview)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn unit(seed: usize) -> Vec<f32> {
    let v: Vec<f32> = (0..DIM).map(|i| ((i * 31 + seed * 17) % 97) as f32 - 48.0).collect();
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.into_iter().map(|x| x / n).collect()
}

fn face(seed: usize, embedding: bool) -> NewFace {
    NewFace {
        bbox: [0.1 * seed as f32, 0.2, 0.2, 0.25],
        landmarks: [0.1, 0.2, 0.3, 0.2, 0.2, 0.3, 0.12, 0.4, 0.28, 0.4],
        score: 0.9,
        embedding: embedding.then(|| unit(seed)),
    }
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn storing_twice_replaces_the_rows_and_never_duplicates() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let a = asset(&t.pool, owner, true).await;
    assert!(
        faces::store(
            &t.pool,
            a,
            MODEL,
            VERSION,
            &[face(1, true), face(2, true), face(3, false)]
        )
        .await
        .unwrap()
    );
    assert_eq!(count(&t.pool, "SELECT count(*) FROM faces").await, 3);
    // The same job again with one face fewer: the old rows are gone, not added to.
    faces::store(&t.pool, a, MODEL, VERSION, &[face(4, true), face(5, true)])
        .await
        .unwrap();
    assert_eq!(count(&t.pool, "SELECT count(*) FROM faces").await, 2);
    assert_eq!(count(&t.pool, "SELECT faces::bigint FROM face_scans").await, 2);
    // Owner and model came along; the box and landmarks round-trip; a face without a fingerprint has a NULL one.
    let (o, model, idx, x, lm): (Uuid, String, i16, f32, Vec<f32>) = sqlx::query_as(
        "SELECT owner_id, model, idx, box_x, landmarks FROM faces WHERE asset_id = $1 ORDER BY idx LIMIT 1",
    )
    .bind(a)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!((o, model.as_str(), idx), (owner, MODEL, 0));
    assert!((x - 0.4).abs() < 1e-6 && lm.len() == 10);
    faces::store(&t.pool, a, MODEL, VERSION, &[face(1, false)])
        .await
        .unwrap();
    assert_eq!(
        count(&t.pool, "SELECT count(*) FROM faces WHERE embedding IS NULL").await,
        1
    );
    // A photo with no faces still counts as scanned.
    let b = asset(&t.pool, owner, true).await;
    faces::store(&t.pool, b, MODEL, VERSION, &[]).await.unwrap();
    assert_eq!(count(&t.pool, "SELECT count(*) FROM face_scans").await, 2);
    assert_eq!(count(&t.pool, "SELECT count(*) FROM faces").await, 1);
    t.teardown().await;
}

#[tokio::test]
async fn a_fingerprint_is_stored_as_a_halfvec_the_index_can_search() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let mut ids = Vec::new();
    for s in 1..=5 {
        let a = asset(&t.pool, owner, true).await;
        faces::store(&t.pool, a, MODEL, VERSION, &[face(s, true)])
            .await
            .unwrap();
        ids.push(a);
    }
    // The nearest face to photo 3's own fingerprint is photo 3's face (the query repeats the index's expression and predicate).
    let q = cyanotype_core::embeddings::pg_literal(&unit(3));
    let nearest: Uuid = sqlx::query_scalar(&format!(
        "SELECT asset_id FROM faces WHERE model = '{MODEL}' AND embedding IS NOT NULL
         ORDER BY embedding::halfvec({DIM}) <=> $1::text::halfvec({DIM}) LIMIT 1"
    ))
    .bind(&q)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(nearest, ids[2]);
    // A vector of the wrong size for the model is refused by the index's cast, not stored silently.
    let wrong = faces::store(
        &t.pool,
        ids[0],
        MODEL,
        VERSION,
        &[NewFace {
            embedding: Some(vec![0.5; 7]),
            ..face(1, false)
        }],
    )
    .await;
    assert!(wrong.is_err());
    t.teardown().await;
}

#[tokio::test]
async fn nothing_is_stored_for_a_photo_that_is_being_deleted() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let a = asset(&t.pool, owner, true).await;
    sqlx::query("UPDATE assets SET purging_at = now(), deleted_at = now() WHERE id = $1")
        .bind(a)
        .execute(&t.pool)
        .await
        .unwrap();
    assert!(
        !faces::store(&t.pool, a, MODEL, VERSION, &[face(1, true)])
            .await
            .unwrap()
    );
    assert_eq!(count(&t.pool, "SELECT count(*) FROM faces").await, 0);
    assert_eq!(count(&t.pool, "SELECT count(*) FROM face_scans").await, 0);
    t.teardown().await;
}

#[tokio::test]
async fn the_sweep_queues_unscanned_photos_once_at_backfill_priority() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let scanned = asset(&t.pool, owner, true).await;
    let waiting = asset(&t.pool, owner, true).await;
    let no_preview = asset(&t.pool, owner, false).await;
    let trashed_for_good = asset(&t.pool, owner, true).await;
    sqlx::query("UPDATE assets SET purging_at = now(), deleted_at = now() WHERE id = $1")
        .bind(trashed_for_good)
        .execute(&t.pool)
        .await
        .unwrap();
    faces::store(&t.pool, scanned, MODEL, VERSION, &[]).await.unwrap();

    assert_eq!(faces::missing_count(&t.pool, MODEL, VERSION).await.unwrap(), 1);
    assert_eq!(faces::enqueue_missing(&t.pool, MODEL, VERSION).await.unwrap(), 1);
    // Running the sweep again queues nothing new.
    assert_eq!(faces::enqueue_missing(&t.pool, MODEL, VERSION).await.unwrap(), 0);
    let queued: Vec<(Uuid, i32, i16)> =
        sqlx::query_as("SELECT asset_id, version, priority FROM jobs WHERE kind = 'faces'")
            .fetch_all(&t.pool)
            .await
            .unwrap();
    assert_eq!(queued, vec![(waiting, VERSION, jobs::PRIORITY_BACKFILL)]);
    assert!(!queued.iter().any(|q| q.0 == no_preview));

    // A job that finished without a scan (lost work) is queued again; a failed one is left for the owner's retry.
    sqlx::query("UPDATE jobs SET state = 'done' WHERE kind = 'faces'")
        .execute(&t.pool)
        .await
        .unwrap();
    assert_eq!(faces::enqueue_missing(&t.pool, MODEL, VERSION).await.unwrap(), 1);
    sqlx::query("UPDATE jobs SET state = 'failed' WHERE kind = 'faces'")
        .execute(&t.pool)
        .await
        .unwrap();
    assert_eq!(faces::enqueue_missing(&t.pool, MODEL, VERSION).await.unwrap(), 0);

    // A new model version scans everything again.
    assert_eq!(faces::missing_count(&t.pool, MODEL, VERSION + 1).await.unwrap(), 2);
    t.teardown().await;
}

#[tokio::test]
async fn progress_counts_one_owners_visible_photos_only() {
    let Some(t) = TestDb::new().await else { return };
    let (me, other) = (user(&t.pool).await, user(&t.pool).await);
    let a = asset(&t.pool, me, true).await;
    let _b = asset(&t.pool, me, true).await;
    let _no_preview = asset(&t.pool, me, false).await;
    let theirs = asset(&t.pool, other, true).await;
    faces::store(&t.pool, a, MODEL, VERSION, &[face(1, true), face(2, true)])
        .await
        .unwrap();
    faces::store(&t.pool, theirs, MODEL, VERSION, &[face(3, true)])
        .await
        .unwrap();
    let p = faces::progress(&t.pool, me, MODEL, VERSION).await.unwrap();
    assert_eq!((p.scanned, p.total, p.faces), (1, 2, 2));
    // An older version's scan does not count for the current one.
    let p = faces::progress(&t.pool, me, MODEL, VERSION + 1).await.unwrap();
    assert_eq!((p.scanned, p.total, p.faces), (0, 2, 0));
    t.teardown().await;
}

#[tokio::test]
async fn deleting_a_photo_or_an_account_takes_its_faces_with_it() {
    let Some(t) = TestDb::new().await else { return };
    let (me, other) = (user(&t.pool).await, user(&t.pool).await);
    let a = asset(&t.pool, me, true).await;
    let b = asset(&t.pool, me, true).await;
    let c = asset(&t.pool, other, true).await;
    for x in [a, b, c] {
        faces::store(&t.pool, x, MODEL, VERSION, &[face(1, true)])
            .await
            .unwrap();
    }
    sqlx::query("DELETE FROM assets WHERE id = $1")
        .bind(a)
        .execute(&t.pool)
        .await
        .unwrap();
    assert_eq!(count(&t.pool, "SELECT count(*) FROM faces").await, 2);
    assert_eq!(count(&t.pool, "SELECT count(*) FROM face_scans").await, 2);
    sqlx::query("DELETE FROM assets WHERE owner_id = $1")
        .bind(me)
        .execute(&t.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(me)
        .execute(&t.pool)
        .await
        .unwrap();
    assert_eq!(count(&t.pool, "SELECT count(*) FROM faces").await, 1);
    t.teardown().await;
}

#[tokio::test]
async fn delete_all_counts_first_and_removes_only_face_data() {
    let Some(t) = TestDb::new().await else { return };
    let (me, other) = (user(&t.pool).await, user(&t.pool).await);
    let a = asset(&t.pool, me, true).await;
    let c = asset(&t.pool, other, true).await;
    faces::store(&t.pool, a, MODEL, VERSION, &[face(1, true), face(2, true)])
        .await
        .unwrap();
    faces::store(&t.pool, c, MODEL, VERSION, &[face(3, true)])
        .await
        .unwrap();
    faces::enqueue_for_asset(&t.pool, a, VERSION).await.unwrap();
    jobs::enqueue(&t.pool, jobs::KIND_EMBED, a, 2).await.unwrap();

    let d = faces::delete_all(&t.pool, Some(me), true).await.unwrap();
    assert_eq!((d.faces, d.scans, d.jobs), (2, 1, 1));
    assert_eq!(
        count(&t.pool, "SELECT count(*) FROM faces").await,
        3,
        "a dry run deletes nothing"
    );

    let d = faces::delete_all(&t.pool, Some(me), false).await.unwrap();
    assert_eq!((d.faces, d.scans, d.jobs), (2, 1, 1));
    assert_eq!(
        count(&t.pool, "SELECT count(*) FROM faces").await,
        1,
        "the other account's faces stay"
    );
    assert_eq!(
        count(&t.pool, "SELECT count(*) FROM jobs WHERE kind = 'embed'").await,
        1
    );
    assert_eq!(
        count(&t.pool, "SELECT count(*) FROM assets").await,
        2,
        "photos are untouched"
    );

    let d = faces::delete_all(&t.pool, None, false).await.unwrap();
    assert_eq!((d.faces, d.scans), (1, 1));
    assert_eq!(count(&t.pool, "SELECT count(*) FROM faces").await, 0);
    assert_eq!(count(&t.pool, "SELECT count(*) FROM face_scans").await, 0);
    t.teardown().await;
}

#[tokio::test]
async fn forgetting_a_photos_faces_queues_a_new_scan_only_if_it_had_one() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let scanned = asset(&t.pool, owner, true).await;
    let never = asset(&t.pool, owner, true).await;
    faces::store(&t.pool, scanned, MODEL, VERSION, &[face(1, true)])
        .await
        .unwrap();
    assert!(!faces::forget_and_requeue(&t.pool, never, VERSION, true).await.unwrap());
    assert!(
        faces::forget_and_requeue(&t.pool, scanned, VERSION, true)
            .await
            .unwrap()
    );
    assert_eq!(count(&t.pool, "SELECT count(*) FROM faces").await, 0);
    assert_eq!(
        count(
            &t.pool,
            "SELECT count(*) FROM jobs WHERE kind = 'faces' AND state = 'queued'"
        )
        .await,
        1
    );
    t.teardown().await;
}

#[tokio::test]
async fn superseded_models_are_pruned_when_the_new_one_covers_the_library() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let a = asset(&t.pool, owner, true).await;
    // An older version's rows (same model id, version 0) and the current ones.
    faces::store(&t.pool, a, MODEL, VERSION - 1, &[face(1, true), face(2, true)])
        .await
        .unwrap();
    assert_eq!(faces::missing_count(&t.pool, MODEL, VERSION).await.unwrap(), 1);
    faces::store(&t.pool, a, MODEL, VERSION, &[face(3, true)])
        .await
        .unwrap();
    assert_eq!(faces::missing_count(&t.pool, MODEL, VERSION).await.unwrap(), 0);
    // Same (asset, model) key: storing replaced the old rows already, so there is nothing left to prune.
    assert_eq!(faces::prune_superseded(&t.pool, MODEL, VERSION).await.unwrap(), 0);
    assert_eq!(count(&t.pool, "SELECT count(*) FROM faces").await, 1);
    t.teardown().await;
}

async fn next(pool: &PgPool, skip: &[Uuid]) -> anyhow::Result<Option<faces::SmallCandidate>> {
    faces::next_small_candidate(pool, MODEL, VERSION, faces::SMALL_VERSION, skip).await
}

#[tokio::test]
async fn the_small_face_pass_adds_and_upgrades_without_replacing_and_a_rescan_clears_it() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let a = asset(&t.pool, owner, true).await;
    // Not scanned by the normal pass yet: nothing for the small pass to do.
    assert!(next(&t.pool, &[]).await.unwrap().is_none());
    // Two faces: one fingerprinted, one too small for it.
    faces::store(&t.pool, a, MODEL, VERSION, &[face(1, true), face(2, false)])
        .await
        .unwrap();
    let c = next(&t.pool, &[])
        .await
        .unwrap()
        .expect("a scanned photo the pass has not seen");
    assert_eq!((c.asset_id, c.owner_id, c.edited), (a, owner, false));
    let known = faces::known_faces(&t.pool, a, MODEL).await.unwrap();
    assert_eq!(
        known.iter().map(|k| k.fingerprinted).collect::<Vec<_>>(),
        vec![true, false]
    );
    // The owner has put the small one in a person.
    let person: Uuid = sqlx::query_scalar("INSERT INTO people (owner_id, name) VALUES ($1, 'P') RETURNING id")
        .bind(owner)
        .fetch_one(&t.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE faces SET person_id = $1, assigned_by = 'user' WHERE id = $2")
        .bind(person)
        .bind(known[1].id)
        .execute(&t.pool)
        .await
        .unwrap();
    // ... and the fingerprinted one in another.
    let person2: Uuid = sqlx::query_scalar("INSERT INTO people (owner_id, name) VALUES ($1, 'Q') RETURNING id")
        .bind(owner)
        .fetch_one(&t.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE faces SET person_id = $1, assigned_by = 'user' WHERE id = $2")
        .bind(person2)
        .bind(known[0].id)
        .execute(&t.pool)
        .await
        .unwrap();
    let found = faces::SmallFound {
        upgrades: vec![(known[1].id, face(5, true))],
        added: vec![face(7, true)],
    };
    // The photo moved on (another version of the scan): nothing is written.
    assert!(
        !faces::store_small(&t.pool, a, MODEL, VERSION + 1, faces::SMALL_VERSION, &found, None)
            .await
            .unwrap()
    );
    assert_eq!(count(&t.pool, "SELECT count(*) FROM faces WHERE small").await, 0);
    assert!(
        faces::store_small(&t.pool, a, MODEL, VERSION, faces::SMALL_VERSION, &found, None)
            .await
            .unwrap()
    );
    // The upgraded row is the same row, with the person; the added one is new, after the others, and both are marked.
    #[allow(clippy::type_complexity)]
    let rows: Vec<(Uuid, i16, bool, bool, Option<Uuid>)> = sqlx::query_as(
        "SELECT id, idx, small, embedding IS NOT NULL, person_id FROM faces WHERE asset_id = $1 ORDER BY idx",
    )
    .bind(a)
    .fetch_all(&t.pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        (rows[0].2, rows[0].3),
        (false, true),
        "the fingerprinted face is untouched"
    );
    assert_eq!(
        (rows[1].0, rows[1].2, rows[1].3, rows[1].4),
        (known[1].id, true, true, Some(person))
    );
    assert_eq!((rows[2].1, rows[2].2, rows[2].3), (2, true, true));
    let scan: (i32, Option<i32>, Option<i32>, Option<String>) =
        sqlx::query_as("SELECT faces, small_version, small_faces, small_note FROM face_scans WHERE asset_id = $1")
            .bind(a)
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert_eq!(
        scan,
        (2, Some(faces::SMALL_VERSION), Some(2), None),
        "`faces` still counts the preview pass's"
    );
    assert!(next(&t.pool, &[]).await.unwrap().is_none(), "a photo is visited once");
    let p = faces::small_progress(&t.pool, Some(owner), MODEL, VERSION, faces::SMALL_VERSION)
        .await
        .unwrap();
    assert_eq!((p.scanned, p.total, p.skipped, p.faces), (1, 1, 0, 2));
    // Setting the version of the pass higher visits it again, without a rescan of the preview.
    assert!(
        faces::next_small_candidate(&t.pool, MODEL, VERSION, faces::SMALL_VERSION + 1, &[])
            .await
            .unwrap()
            .is_some()
    );
    // A normal scan (a new model or version of it) replaces every face of the model, the small ones too, and clears the pass. A decision about a face the
    // preview scan finds again is carried (here by fingerprint). One about a small face it cannot find is not lost: that face stays as a face of the model
    // without a fingerprint, at the same place, with the person, until the pass runs again and gives it one in the same row.
    faces::store(&t.pool, a, MODEL, VERSION, &[face(1, true), face(2, false)])
        .await
        .unwrap();
    #[allow(clippy::type_complexity)]
    let after: Vec<(Uuid, Option<Uuid>, bool, bool)> = sqlx::query_as(
        "SELECT id, person_id, small, embedding IS NOT NULL FROM faces WHERE asset_id = $1 ORDER BY idx",
    )
    .bind(a)
    .fetch_all(&t.pool)
    .await
    .unwrap();
    assert_eq!(
        after.iter().map(|r| (r.1, r.2, r.3)).collect::<Vec<_>>(),
        vec![
            (Some(person2), false, true),
            (None, false, false),
            (Some(person), true, false)
        ]
    );
    let c = next(&t.pool, &[])
        .await
        .unwrap()
        .expect("the pass runs again after a rescan");
    let kept_small = after[2].0;
    let known = faces::known_faces(&t.pool, a, MODEL).await.unwrap();
    assert_eq!(known.len(), 3);
    assert!(!known[2].fingerprinted && known[2].id == kept_small);
    // The pass finds it again: the fingerprint arrives in the same row, and the person is still there.
    let again = faces::SmallFound {
        upgrades: vec![(kept_small, face(5, true))],
        added: vec![],
    };
    assert!(
        faces::store_small(&t.pool, a, MODEL, VERSION, faces::SMALL_VERSION, &again, None)
            .await
            .unwrap()
    );
    let row: (Option<Uuid>, bool, bool) =
        sqlx::query_as("SELECT person_id, embedding IS NOT NULL, small FROM faces WHERE id = $1")
            .bind(kept_small)
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert_eq!(row, (Some(person), true, true));
    // A rotate or crop is another matter: the place is the old picture's, so a small face nobody finds again there is not kept.
    assert!(faces::forget_and_requeue(&t.pool, a, VERSION, false).await.unwrap());
    faces::store(&t.pool, a, MODEL, VERSION, &[face(1, true), face(2, false)])
        .await
        .unwrap();
    assert_eq!(count(&t.pool, "SELECT count(*) FROM faces WHERE small").await, 0);
    assert_eq!(
        count(
            &t.pool,
            "SELECT count(*) FROM faces WHERE person_id = (SELECT id FROM people WHERE name = 'P')"
        )
        .await,
        0
    );
    // An edited photo is recorded without a look, whatever its note; a recorded note is counted as skipped.
    sqlx::query("UPDATE assets SET recipe = '{\"rotate\":90}' WHERE id = $1")
        .bind(a)
        .execute(&t.pool)
        .await
        .unwrap();
    assert!(
        !faces::store_small(&t.pool, a, MODEL, VERSION, faces::SMALL_VERSION, &found, None)
            .await
            .unwrap(),
        "an edit came meanwhile: the result is not written"
    );
    let c2 = next(&t.pool, &[]).await.unwrap().unwrap();
    assert!(c2.edited && c2.asset_id == c.asset_id);
    assert!(
        faces::store_small(
            &t.pool,
            a,
            MODEL,
            VERSION,
            faces::SMALL_VERSION,
            &faces::SmallFound::default(),
            Some(faces::NOTE_EDITED)
        )
        .await
        .unwrap()
    );
    let p = faces::small_progress(&t.pool, None, MODEL, VERSION, faces::SMALL_VERSION)
        .await
        .unwrap();
    assert_eq!((p.scanned, p.total, p.skipped, p.faces), (1, 1, 1, 0));
    // Photos that failed in this process are left out of the next pick.
    assert!(
        faces::next_small_candidate(&t.pool, MODEL, VERSION, faces::SMALL_VERSION + 1, &[a])
            .await
            .unwrap()
            .is_none()
    );
    t.teardown().await;
}
